//! 检查更新（参考 Collate）：拉取 GitHub Releases API（或显式发布清单），
//! 按当前平台与架构挑选下载产物，并与当前版本做 SemVer 比较。

use std::{cmp::Ordering, io::Read, sync::OnceLock, time::Duration};

use regex::Regex;
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::{CoreError, Result};

/// 发布源配置（`shared/release.json`）：可直接指向仓库的 `releases/latest`，
/// 或指向自维护的 version/notes/assets 清单。
#[derive(Deserialize)]
struct ReleaseConfig {
    feed: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseAsset {
    platform: String,
    arch: String,
    url: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseMetadata {
    version: String,
    notes: String,
    assets: Vec<ReleaseAsset>,
}

/// GitHub Releases API（`/repos/{owner}/{repo}/releases/latest`）的响应子集。
#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

struct ParsedSemver<'a> {
    core: [u64; 3],
    prerelease: Option<&'a str>,
}

fn parse_semver_numeric(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }
    s.parse::<u64>().ok()
}

fn parse_semver(raw: &str) -> Option<ParsedSemver<'_>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_build = trimmed.split('+').next().unwrap_or(trimmed);
    let (core_str, prerelease) = match without_build.split_once('-') {
        Some((core, pre)) => {
            if pre.is_empty() {
                return None;
            }
            for seg in pre.split('.') {
                if seg.is_empty()
                    || !seg
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return None;
                }
                if seg.len() > 1
                    && seg.starts_with('0')
                    && seg.bytes().all(|b| b.is_ascii_digit())
                {
                    return None;
                }
            }
            (core, Some(pre))
        }
        None => (without_build, None),
    };
    let mut parts = core_str.split('.');
    let major = parse_semver_numeric(parts.next()?)?;
    let minor = parse_semver_numeric(parts.next()?)?;
    let patch = parse_semver_numeric(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(ParsedSemver {
        core: [major, minor, patch],
        prerelease,
    })
}

fn compare_prerelease(a: &str, b: &str) -> Ordering {
    let segs_a: Vec<&str> = a.split('.').collect();
    let segs_b: Vec<&str> = b.split('.').collect();
    for (sa, sb) in segs_a.iter().zip(segs_b.iter()) {
        let num_a = sa
            .bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| sa.parse::<u128>().ok())
            .flatten();
        let num_b = sb
            .bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| sb.parse::<u128>().ok())
            .flatten();
        let ord = match (num_a, num_b) {
            (Some(na), Some(nb)) => na.cmp(&nb),
            // SemVer 2.0.0 §11.4.3：纯数字预发布标识符优先级低于非数字标识符。
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => sa.cmp(sb),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    segs_a.len().cmp(&segs_b.len())
}

fn compare_semver(a: &ParsedSemver<'_>, b: &ParsedSemver<'_>) -> Ordering {
    match a.core.cmp(&b.core) {
        Ordering::Equal => match (a.prerelease, b.prerelease) {
            (None, None) => Ordering::Equal,
            // SemVer 2.0.0 §11.3：正式版优先级高于同核心版本的预发布版。
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(pa), Some(pb)) => compare_prerelease(pa, pb),
        },
        other => other,
    }
}

/// 按 SemVer 2.0.0 规则比较版本号：当 `candidate > current` 时返回 `true`。
pub fn newer(candidate: &str, current: &str) -> bool {
    match (parse_semver(candidate), parse_semver(current)) {
        (Some(a), Some(b)) => compare_semver(&a, &b) == Ordering::Greater,
        _ => false,
    }
}

/// 去掉 `v` / `V` 前缀；只接受纯 `x.y.z`，与显式清单的校验口径保持一致。
fn normalize_tag(tag: &str) -> &str {
    tag.trim()
        .strip_prefix('v')
        .or_else(|| tag.trim().strip_prefix('V'))
        .unwrap_or_else(|| tag.trim())
}

/// 按文件名挑出当前平台/架构的产物：架构标记优先，其次偏好带架构/安装类型标记的产物。
fn pick_github_asset<'a>(
    release: &'a GithubRelease,
    platform: &str,
    arch: &str,
) -> Option<&'a GithubAsset> {
    fn score(name: &str, platform: &str, arch: &str) -> Option<i32> {
        let kind_ok = match platform {
            "darwin" => name.ends_with(".dmg"),
            "win32" => name.ends_with(".exe"),
            _ => false,
        };
        if !kind_ok {
            return None;
        }
        let mut score = 0;
        let arm = name.contains("arm64") || name.contains("aarch64");
        let x64 = name.contains("x64") || name.contains("x86_64") || name.contains("amd64");
        // 明确排除 32 位 x86 安装包，防止 `setup-x86.exe` 得分高于无架构后缀的 64 位绿色版
        let is_x86_32 = !x64
            && (name.contains("i386")
                || name.contains("i686")
                || name.contains("ia32")
                || name.contains("-x86.")
                || name.contains("_x86.")
                || name.contains("-x86-")
                || name.contains("_x86_")
                || name.contains("x86-setup")
                || name.contains("x86_setup"));
        if is_x86_32 {
            return None;
        }
        if arm || x64 {
            if (arch == "arm64" && arm) || (arch == "x64" && x64) {
                score += 2;
            } else {
                return None;
            }
        }
        // 没有架构标记时按通用包处理（例如只发一个 DingTalkMate.exe 绿色版），
        // 得分低于带架构标记的产物。
        if name.contains("setup") || name.contains("installer") {
            score += 1;
        }
        Some(score)
    }

    release
        .assets
        .iter()
        .filter_map(|asset| {
            let name = asset.name.to_ascii_lowercase();
            score(&name, platform, arch).map(|s| (s, asset))
        })
        .max_by_key(|(s, _)| *s)
        .map(|(_, asset)| asset)
}

fn clamp_notes(notes: &str) -> String {
    const LIMIT: usize = 20_000;
    if notes.chars().count() <= LIMIT {
        return notes.to_string();
    }
    notes.chars().take(LIMIT).collect()
}

fn semver_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d+\.\d+\.\d+$").unwrap())
}

/// 读取随包编译的发布源配置；未配置时返回 `None`。
pub fn release_feed() -> Option<String> {
    serde_json::from_str::<ReleaseConfig>(include_str!("../../shared/release.json"))
        .ok()
        .and_then(|c| c.feed)
}

/// 检查更新：成功时返回 `unconfigured` / `current` / `available` 三种状态之一。
pub fn check_updates(
    feed: Option<&str>,
    current: &str,
    platform: &str,
    arch: &str,
) -> Result<Value> {
    check_updates_with_policy(feed, current, platform, arch, false)
}

fn check_updates_with_policy(
    feed: Option<&str>,
    current: &str,
    platform: &str,
    arch: &str,
    allow_loopback_http: bool,
) -> Result<Value> {
    let Some(feed_url) = feed.filter(|s| !s.trim().is_empty()) else {
        return Ok(json!({ "state": "unconfigured" }));
    };
    let url = Url::parse(feed_url)
        .map_err(|_| CoreError::msg("更新源配置无效：必须使用 HTTPS 地址。"))?;
    let loopback_allowed = allow_loopback_http
        && url.scheme() == "http"
        && matches!(url.host_str(), Some("127.0.0.1" | "localhost"));
    if (url.scheme() != "https" && !loopback_allowed)
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(CoreError::msg("更新源配置无效：必须使用 HTTPS 地址。"));
    }

    let mut builder = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none());
    if loopback_allowed {
        // 仅测试用的回环地址不经过系统代理。
        builder = builder.no_proxy();
    }
    let client = builder
        .build()
        .map_err(|_| CoreError::msg("检查更新失败，请稍后重试。"))?;

    let resp = client
        .get(url.clone())
        // GitHub API 要求所有请求带 User-Agent；缺失时会直接返回 403。
        .header(
            reqwest::header::USER_AGENT,
            format!("DingTalkMate/{}", env!("CARGO_PKG_VERSION")),
        )
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .map_err(|_| CoreError::msg("检查更新失败，请检查网络后重试。"))?;

    if !resp.status().is_success() {
        return Err(CoreError::msg(format!(
            "检查更新失败（HTTP {}）。",
            resp.status().as_u16()
        )));
    }

    const MAX_FEED_BYTES: usize = 256 * 1024;
    let mut body = Vec::new();
    resp.take((MAX_FEED_BYTES + 1) as u64)
        .read_to_end(&mut body)
        .map_err(|_| CoreError::msg("检查更新失败，请检查网络后重试。"))?;
    if body.len() > MAX_FEED_BYTES {
        return Err(CoreError::msg("更新元数据过大，已中止检查。"));
    }

    // 两种 feed 形态：显式清单（version/notes/assets），或 GitHub Releases API 响应。
    // 后者让发布源直接指向仓库，不必为每次发版额外维护一份清单文件。
    let (version, notes, download_url) =
        if let Ok(meta) = serde_json::from_slice::<ReleaseMetadata>(&body) {
            if !semver_re().is_match(&meta.version)
                || meta.notes.chars().count() > 20_000
                || meta.assets.len() > 10
            {
                return Err(CoreError::msg("更新元数据格式无效。"));
            }
            let Some(asset) = meta.assets.iter().find(|a| {
                matches!(a.platform.as_str(), "darwin" | "win32")
                    && matches!(a.arch.as_str(), "arm64" | "x64")
                    && a.platform == platform
                    && a.arch == arch
            }) else {
                return Ok(json!({ "state": "current" }));
            };
            (meta.version, meta.notes, asset.url.clone())
        } else if let Ok(release) = serde_json::from_slice::<GithubRelease>(&body) {
            if release.draft || release.prerelease {
                return Ok(json!({ "state": "current" }));
            }
            let version = normalize_tag(&release.tag_name).to_string();
            if !semver_re().is_match(&version) {
                return Err(CoreError::msg("更新元数据格式无效。"));
            }
            let Some(asset) = pick_github_asset(&release, platform, arch) else {
                return Ok(json!({ "state": "current" }));
            };
            let notes = clamp_notes(release.body.as_deref().unwrap_or_default());
            (version, notes, asset.browser_download_url.clone())
        } else {
            return Err(CoreError::msg("更新元数据格式无效。"));
        };

    if !newer(&version, current) {
        return Ok(json!({ "state": "current" }));
    }

    let download = Url::parse(&download_url)
        .map_err(|_| CoreError::msg("更新元数据格式无效：下载地址不是合法链接。"))?;
    if download.scheme() != "https"
        || !download.username().is_empty()
        || download.password().is_some()
    {
        return Err(CoreError::msg(
            "更新元数据格式无效：下载地址必须使用 HTTPS。",
        ));
    }
    if !loopback_allowed && !is_trusted_download_host(&url, &download) {
        return Err(CoreError::msg(
            "更新元数据格式无效：下载地址域名与受信任的发布源不匹配。",
        ));
    }

    Ok(json!({
        "state": "available",
        "version": version,
        "url": download.as_str(),
        "notes": notes,
    }))
}

fn extract_github_owner_repo(feed: &Url) -> Option<(String, String)> {
    let host = feed.host_str()?.to_ascii_lowercase();
    let segs: Vec<&str> = feed
        .path_segments()?
        .filter(|s| !s.is_empty())
        .collect();
    if host == "api.github.com" {
        if segs.len() >= 3 && segs[0].eq_ignore_ascii_case("repos") {
            return Some((segs[1].to_ascii_lowercase(), segs[2].to_ascii_lowercase()));
        }
    } else if host == "github.com" && segs.len() >= 2 {
        return Some((segs[0].to_ascii_lowercase(), segs[1].to_ascii_lowercase()));
    }
    None
}

fn is_shared_hosting_suffix(host: &str) -> bool {
    const SHARED_SUFFIXES: &[&str] = &[
        "github.io",
        "githubusercontent.com",
        "gitlab.io",
        "vercel.app",
        "netlify.app",
        "pages.dev",
        "workers.dev",
        "r2.dev",
        "fly.dev",
        "onrender.com",
        "amazonaws.com",
        "cloudfront.net",
        "azurewebsites.net",
        "windows.net",
        "googleapis.com",
        "appspot.com",
        "firebaseapp.com",
        "web.app",
        "herokuapp.com",
        "aliyuncs.com",
        "myqcloud.com",
        "huaweicloud.com",
    ];
    SHARED_SUFFIXES
        .iter()
        .any(|s| host == *s || host.ends_with(&format!(".{s}")))
}

fn registrable_domain(host: &str) -> Option<String> {
    let trimmed = host.trim_end_matches('.');
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.len() < 2 || parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    const MULTI_LABEL_PUBLIC_SUFFIXES: &[&str] = &[
        "co.uk", "org.uk", "ac.uk", "gov.uk", "com.cn", "net.cn", "org.cn", "gov.cn", "edu.cn",
        "com.hk", "com.tw", "com.sg", "com.au", "net.au", "org.au", "co.jp", "ne.jp", "or.jp",
        "co.kr", "com.br", "com.mx", "co.in", "co.nz", "co.za",
    ];
    let last_two = format!("{}.{}", parts[parts.len() - 2], parts[parts.len() - 1]);
    if MULTI_LABEL_PUBLIC_SUFFIXES.contains(&last_two.as_str()) {
        if parts.len() < 3 {
            return None;
        }
        return Some(format!("{}.{last_two}", parts[parts.len() - 3]));
    }
    Some(last_two)
}

fn is_trusted_download_host(feed: &Url, download: &Url) -> bool {
    let (Some(feed_host), Some(dl_host)) = (feed.host(), download.host()) else {
        return false;
    };
    let (Some(fh_raw), Some(dh_raw)) = (feed.host_str(), download.host_str()) else {
        return false;
    };
    let fh = fh_raw.trim_end_matches('.').to_ascii_lowercase();
    let dh = dh_raw.trim_end_matches('.').to_ascii_lowercase();

    // GitHub 发布源：严格校验 `https://github.com/{owner}/{repo}/releases/download/`，移除通配 `*.githubusercontent.com`
    if fh == "api.github.com" || fh == "github.com" {
        if dh != "github.com" || download.port_or_known_default() != Some(443) {
            return false;
        }
        let Some((owner, repo)) = extract_github_owner_repo(feed) else {
            return false;
        };
        let expected_prefix = format!("/{owner}/{repo}/releases/download/");
        return download
            .path()
            .to_ascii_lowercase()
            .starts_with(&expected_prefix);
    }

    // IP 地址不允许做点分后缀匹配（防 192.0.2.10 与 198.51.2.10 碰撞），必须精确同主机且同端口
    if !matches!(feed_host, url::Host::Domain(_)) || !matches!(dl_host, url::Host::Domain(_)) {
        return fh == dh && feed.port_or_known_default() == download.port_or_known_default();
    }

    if fh == dh {
        return feed.port_or_known_default() == download.port_or_known_default();
    }

    // 多租户公共托管后缀（github.io / vercel.app / s3 等）必须严格同主机名
    if is_shared_hosting_suffix(&fh) || is_shared_hosting_suffix(&dh) {
        return false;
    }

    if feed.port_or_known_default() != download.port_or_known_default() {
        return false;
    }

    // 自定义发布源：允许同一独立注册域（含多段公共后缀识别，防 .co.uk/.com.cn 碰撞）
    registrable_domain(&fh).is_some() && registrable_domain(&fh) == registrable_domain(&dh)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Write,
        net::{Shutdown, TcpListener},
        thread,
    };

    fn spawn_once(status: &str, extra_headers: &str, body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let status = status.to_string();
        let extra_headers = extra_headers.to_string();
        thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 2048];
            let _ = socket.read(&mut req_buf);
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n",
                body.len()
            );
            let _ = socket.write_all(header.as_bytes());
            let _ = socket.write_all(&body);
            let _ = socket.shutdown(Shutdown::Both);
        });
        format!("http://127.0.0.1:{}/feed.json", addr.port())
    }

    #[test]
    fn sends_user_agent_required_by_github_api() {
        use std::sync::{Arc, Mutex};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&captured);
        thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = socket.read(&mut buf).unwrap();
            *sink.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = r#"{"tag_name":"v1.0.0","assets":[]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(resp.as_bytes());
        });
        let url = format!("http://127.0.0.1:{}/feed.json", addr.port());
        check_updates_with_policy(Some(&url), "0.9.0", "win32", "x64", true).unwrap();
        let req = captured.lock().unwrap().to_ascii_lowercase();
        assert!(req.contains("user-agent: dingtalkmate/"), "{req}");
    }

    #[test]
    fn compares_semver_versions() {
        assert!(newer("0.2.0", "0.1.9"));
        assert!(newer("1.0.0", "0.9.9"));
        assert!(!newer("0.1.0", "0.1.0"));
        assert!(!newer("0.0.9", "0.1.0"));
        assert!(newer("1.4.1", "1.4.1-rc.1"));
        assert!(!newer("1.4.1-rc.1", "1.4.1"));
    }

    #[test]
    fn handles_unconfigured_feed_and_rejects_unsafe_feed_urls() {
        assert_eq!(
            check_updates(None, "0.1.0", "win32", "x64").unwrap(),
            json!({ "state": "unconfigured" })
        );
        assert_eq!(
            check_updates(Some("   "), "0.1.0", "win32", "x64").unwrap(),
            json!({ "state": "unconfigured" })
        );

        let http_err = check_updates(
            Some("http://updates.example.com/feed.json"),
            "0.1.0",
            "win32",
            "x64",
        )
        .unwrap_err();
        assert!(http_err.to_string().contains("HTTPS"));

        let cred_err = check_updates(
            Some("https://user:pass@updates.example.com/feed.json"),
            "0.1.0",
            "win32",
            "x64",
        )
        .unwrap_err();
        assert!(cred_err.to_string().contains("HTTPS"));
    }

    #[test]
    fn enforces_update_feed_trust_boundaries() {
        // 1. 禁止自动跟随重定向（302 返回 HTTP 错误）
        let redirect_url = spawn_once(
            "302 Found",
            "Location: https://evil.example.com/feed.json\r\n",
            Vec::new(),
        );
        let redirect_err =
            check_updates_with_policy(Some(&redirect_url), "0.1.0", "win32", "x64", true)
                .unwrap_err();
        assert!(redirect_err.to_string().contains("HTTP 302"));

        // 2. 超过 256 KiB 响应体拒绝
        let oversize_url = spawn_once("200 OK", "", vec![b'x'; 256 * 1024 + 1]);
        let oversize_err =
            check_updates_with_policy(Some(&oversize_url), "0.1.0", "win32", "x64", true)
                .unwrap_err();
        assert!(oversize_err.to_string().contains("过大"));

        // 2.5 下载链接宿主信任边界校验
        let gh_feed = Url::parse("https://api.github.com/repos/a/b/releases/latest").unwrap();
        let gh_ok = Url::parse("https://github.com/a/b/releases/download/v1.0.0/app.dmg").unwrap();
        let gh_evil = Url::parse("https://evil.example.org/app.dmg").unwrap();
        assert!(is_trusted_download_host(&gh_feed, &gh_ok));
        assert!(!is_trusted_download_host(&gh_feed, &gh_evil));
        let custom_feed = Url::parse("https://updates.example.com/feed.json").unwrap();
        let custom_ok = Url::parse("https://downloads.example.com/app.exe").unwrap();
        assert!(is_trusted_download_host(&custom_feed, &custom_ok));
        assert!(!is_trusted_download_host(&custom_feed, &gh_evil));

        // 3. 未知字段被 deny_unknown_fields 拒绝
        let unknown_field_body = serde_json::to_vec(&json!({
            "version": "0.2.0",
            "notes": "release",
            "assets": [],
            "extra": true
        }))
        .unwrap();
        let unknown_url = spawn_once("200 OK", "", unknown_field_body);
        let unknown_err =
            check_updates_with_policy(Some(&unknown_url), "0.1.0", "win32", "x64", true)
                .unwrap_err();
        assert!(unknown_err.to_string().contains("格式无效"));

        // 4. 非 https 下载链接被拒绝
        let http_download_body = serde_json::to_vec(&json!({
            "version": "0.2.0",
            "notes": "release",
            "assets": [{
                "platform": "win32",
                "arch": "x64",
                "url": "http://downloads.example.com/DingTalkMate.exe"
            }]
        }))
        .unwrap();
        let bad_dl_url = spawn_once("200 OK", "", http_download_body);
        let bad_dl_err =
            check_updates_with_policy(Some(&bad_dl_url), "0.1.0", "win32", "x64", true)
                .unwrap_err();
        assert!(bad_dl_err.to_string().contains("HTTPS"));

        // 5. 合法新版本返回 available，同版本返回 current
        let valid_body = serde_json::to_vec(&json!({
            "version": "0.2.0",
            "notes": "bug fixes",
            "assets": [{
                "platform": "win32",
                "arch": "x64",
                "url": "https://downloads.example.com/DingTalkMate-0.2.0.exe"
            }]
        }))
        .unwrap();
        let ok_url = spawn_once("200 OK", "", valid_body.clone());
        let available = check_updates_with_policy(Some(&ok_url), "0.1.0", "win32", "x64", true)
            .unwrap();
        assert_eq!(available["state"], json!("available"));
        assert_eq!(available["version"], json!("0.2.0"));

        let same_url = spawn_once("200 OK", "", valid_body);
        let current = check_updates_with_policy(Some(&same_url), "0.2.0", "win32", "x64", true)
            .unwrap();
        assert_eq!(current, json!({ "state": "current" }));
    }

    #[test]
    fn reads_github_release_payloads() {
        // 发布源直接指向 api.github.com/.../releases/latest 时，按 tag 取版本、按文件名挑产物。
        let body = serde_json::to_vec(&json!({
            "tag_name": "v0.4.0",
            "name": "DingTalkMate v0.4.0",
            "body": "## 新增\n- 更新检查",
            "draft": false,
            "prerelease": false,
            "assets": [
                {
                    "name": "DingTalkMate.exe",
                    "browser_download_url": "https://github.com/DashingMonkey/dingtalk-mate/releases/download/v0.4.0/DingTalkMate.exe"
                },
                {
                    "name": "DingTalkMate-0.4.0-mac-arm64.dmg",
                    "browser_download_url": "https://github.com/DashingMonkey/dingtalk-mate/releases/download/v0.4.0/DingTalkMate-0.4.0-mac-arm64.dmg"
                }
            ]
        }))
        .unwrap();

        let url = spawn_once("200 OK", "", body.clone());
        let mac = check_updates_with_policy(Some(&url), "0.3.0", "darwin", "arm64", true)
            .unwrap();
        assert_eq!(mac["state"], json!("available"));
        assert_eq!(mac["version"], json!("0.4.0"));
        assert_eq!(
            mac["url"],
            json!(
                "https://github.com/DashingMonkey/dingtalk-mate/releases/download/v0.4.0/DingTalkMate-0.4.0-mac-arm64.dmg"
            )
        );
        assert_eq!(mac["notes"], json!("## 新增\n- 更新检查"));

        // Windows 侧匹配无架构标记的通用绿色版 exe
        let win_url = spawn_once("200 OK", "", body);
        let win = check_updates_with_policy(Some(&win_url), "0.3.0", "win32", "x64", true)
            .unwrap();
        assert_eq!(
            win["url"],
            json!(
                "https://github.com/DashingMonkey/dingtalk-mate/releases/download/v0.4.0/DingTalkMate.exe"
            )
        );

        // 已是最新时返回 current
        let current_body = serde_json::to_vec(&json!({
            "tag_name": "v0.3.0",
            "assets": [{
                "name": "DingTalkMate.exe",
                "browser_download_url": "https://example.com/DingTalkMate.exe"
            }]
        }))
        .unwrap();
        let current_url = spawn_once("200 OK", "", current_body);
        let current =
            check_updates_with_policy(Some(&current_url), "0.3.0", "win32", "x64", true).unwrap();
        assert_eq!(current, json!({ "state": "current" }));

        // 没有当前平台产物时也视为暂无更新
        let other_platform = serde_json::to_vec(&json!({
            "tag_name": "v0.4.0",
            "assets": [{
                "name": "DingTalkMate-0.4.0-mac-arm64.dmg",
                "browser_download_url": "https://example.com/DingTalkMate-0.4.0-mac-arm64.dmg"
            }]
        }))
        .unwrap();
        let other_url = spawn_once("200 OK", "", other_platform);
        let other =
            check_updates_with_policy(Some(&other_url), "0.3.0", "win32", "x64", true).unwrap();
        assert_eq!(other, json!({ "state": "current" }));
    }

    #[test]
    fn release_metadata_notes_limit_counts_unicode_chars_consistently() {
        // 8,000 个中文字符约 24,000 UTF-8 字节，按字符数未超过 20,000 上限，应合法通过。
        let chinese_notes = "更".repeat(8_000);
        let body = serde_json::to_vec(&json!({
            "version": "1.2.0",
            "notes": chinese_notes,
            "assets": [{
                "platform": "win32",
                "arch": "x64",
                "url": "https://downloads.example.com/DingTalkMate-1.2.0.exe"
            }]
        }))
        .unwrap();
        let url = spawn_once("200 OK", "", body);
        let res = check_updates_with_policy(Some(&url), "1.1.0", "win32", "x64", true).unwrap();
        assert_eq!(res["state"], json!("available"));
        assert_eq!(res["notes"].as_str().unwrap().chars().count(), 8_000);
    }

    #[test]
    fn skips_draft_and_prerelease_github_releases() {
        for flag in ["draft", "prerelease"] {
            let mut obj = json!({
                "tag_name": "v0.9.0",
                "assets": [{
                    "name": "DingTalkMate-0.9.0-win-x64.exe",
                    "browser_download_url": "https://example.com/DingTalkMate-0.9.0-win-x64.exe"
                }]
            });
            obj[flag] = json!(true);
            let url = spawn_once("200 OK", "", serde_json::to_vec(&obj).unwrap());
            let res = check_updates_with_policy(Some(&url), "0.3.0", "win32", "x64", true).unwrap();
            assert_eq!(res, json!({ "state": "current" }));
        }
    }

    #[test]
    fn trusted_download_host_blocks_trailing_dot_shared_hosting_bypass() {
        let feed_a = Url::parse("https://a.github.io./feed.json").unwrap();
        let dl_b = Url::parse("https://b.github.io./DingTalkMate.dmg").unwrap();
        let dl_a = Url::parse("https://a.github.io./DingTalkMate.dmg").unwrap();
        assert!(
            !is_trusted_download_host(&feed_a, &dl_b),
            "带尾点的共享托管子域绝不可跨租户放行"
        );
        assert!(
            is_trusted_download_host(&feed_a, &dl_a),
            "同主机带尾点应正常放行"
        );
    }
}
