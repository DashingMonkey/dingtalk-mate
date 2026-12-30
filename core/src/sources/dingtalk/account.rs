//! 钉钉账号目录发现与真实 UID 解析（对齐 dingtalk-agent 的 config 包）。

use std::{
    collections::BTreeMap,
    env, fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::LazyLock,
};

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::crypto;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub dir: String,
    pub dir_name: String,
    /// v2 | v3
    pub version: String,
    pub modified_ms: i64,
}

pub fn account_version(dir_name: &str) -> Option<&'static str> {
    let n = Path::new(dir_name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(dir_name)
        .to_ascii_lowercase();
    if n.ends_with("_v3") {
        Some("v3")
    } else if n.ends_with("_v2") {
        Some("v2")
    } else {
        None
    }
}

/// 候选钉钉数据根目录（Windows / macOS / Linux）。
pub fn search_bases() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if p.as_os_str().is_empty() {
            return;
        }
        let key = p.to_string_lossy().to_ascii_lowercase();
        if !out
            .iter()
            .any(|x| x.to_string_lossy().to_ascii_lowercase() == key)
        {
            out.push(p);
        }
    };
    if let Ok(v) = env::var("APPDATA") {
        push(PathBuf::from(v).join("DingTalk"));
    }
    if let Ok(v) = env::var("LOCALAPPDATA") {
        push(PathBuf::from(v).join("DingTalk"));
    }
    if let Some(home) = dirs::home_dir() {
        push(home.join("AppData").join("Roaming").join("DingTalk"));
        push(
            home.join("Library")
                .join("Application Support")
                .join("DingTalk"),
        );
        push(
            home.join("Library")
                .join("Application Support")
                .join("DingTalkMac"),
        );
        // macOS 沙盒容器：~/Library/Containers/<TeamID>.com.dingtalk.mac/Data/Library/Application Support/DingTalkMac
        if let Ok(entries) = fs::read_dir(home.join("Library").join("Containers")) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.ends_with("com.dingtalk.mac") {
                    push(
                        entry
                            .path()
                            .join("Data")
                            .join("Library")
                            .join("Application Support")
                            .join("DingTalkMac"),
                    );
                }
            }
        }
        push(home.join(".config").join("DingTalk"));
    }
    out
}

fn modified_ms(path: &Path) -> i64 {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn db_modified_ms(account_dir: &Path) -> i64 {
    let db = account_dir.join("DBFiles").join("dingtalk.db");
    if !db.exists() {
        return 0;
    }
    let mut m = modified_ms(&db);
    let wal = crypto::append_suffix(&db, "-wal");
    if wal.exists() {
        m = m.max(modified_ms(&wal));
    }
    m
}

/// 查找所有 `*_v3` / `*_v2` 且存在 `DBFiles/dingtalk.db` 的账号目录，最近修改的在前。
pub fn discover_accounts() -> Vec<Account> {
    let mut out = Vec::new();
    for base in search_bases() {
        let Ok(entries) = fs::read_dir(&base) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let Some(version) = account_version(&name) else {
                continue;
            };
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let modified = db_modified_ms(&dir);
            if modified == 0 {
                continue;
            }
            out.push(Account {
                dir: dir.to_string_lossy().to_string(),
                dir_name: name,
                version: version.to_string(),
                modified_ms: modified,
            });
        }
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.modified_ms));
    out
}

static UID_PATTERNS: LazyLock<Vec<(Regex, i64)>> = LazyLock::new(|| {
    vec![
        (Regex::new(r"real_uid=(\d{6,14})").unwrap(), 10000),
        (Regex::new(r"myOpenId=(\d{6,14})").unwrap(), 10000),
        (Regex::new(r"[?&]uid=(\d{6,14})").unwrap(), 10),
        (Regex::new(r"&cid=(\d{6,14}):").unwrap(), 1),
    ]
});

fn read_tail(path: &Path, max_bytes: u64) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let len = meta.len();
    if len > max_bytes {
        f.seek(SeekFrom::Start(len - max_bytes)).ok()?;
    }
    let mut buf = Vec::new();
    f.take(max_bytes).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).to_string())
}

fn log_dir_for(account_dir: &Path) -> Option<PathBuf> {
    account_dir.parent().map(|base| base.join("log"))
}

fn uid_candidates_with_limits(
    account_dir: &Path,
    max_cef: usize,
    max_gaea: usize,
    tail_bytes: u64,
) -> Vec<String> {
    let Some(log_dir) = log_dir_for(account_dir) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(&log_dir) else {
        return Vec::new();
    };
    let mut cef: Vec<(bool, i64, String)> = Vec::new();
    let mut gaea: Vec<(bool, i64, String)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("cef_debug.log") {
            let is_active = name == "cef_debug.log";
            let mtime = modified_ms(&entry.path());
            cef.push((is_active, mtime, name));
        } else if name.starts_with("gaea.log") {
            let is_active = name == "gaea.log";
            let mtime = modified_ms(&entry.path());
            gaea.push((is_active, mtime, name));
        }
    }
    // 优先保留当前活跃无后缀日志，其余按最近修改时间降序，避免字典序截断丢弃最新的 gaea.log / cef_debug.log
    let sort_logs = |list: &mut Vec<(bool, i64, String)>| {
        list.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(b.2.cmp(&a.2)));
    };
    sort_logs(&mut cef);
    sort_logs(&mut gaea);
    cef.truncate(max_cef);
    gaea.truncate(max_gaea);

    let mut scores: BTreeMap<String, i64> = BTreeMap::new();
    for (_, _, name) in cef.into_iter().chain(gaea) {
        let Some(text) = read_tail(&log_dir.join(name), tail_bytes) else {
            continue;
        };
        for (re, weight) in UID_PATTERNS.iter() {
            for caps in re.captures_iter(&text) {
                if let Some(m) = caps.get(1) {
                    *scores.entry(m.as_str().to_string()).or_insert(0) += weight;
                }
            }
        }
    }
    let mut list: Vec<(String, i64)> = scores.into_iter().collect();
    list.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    list.into_iter().take(30).map(|(k, _)| k).collect()
}

/// 从客户端日志中提取可能的真实 UID 候选，权重高的在前（最多 30 个）。
pub fn uid_candidates(account_dir: &Path) -> Vec<String> {
    uid_candidates_with_limits(account_dir, 12, 3, 16 * 1024 * 1024)
}

/// v2 目录名即 uid。
fn dir_uid(account_dir: &Path) -> Option<String> {
    if account_version(&account_dir.to_string_lossy()) != Some("v2") {
        return None;
    }
    let name = account_dir.file_name()?.to_str()?;
    let lower = name.to_ascii_lowercase();
    if !lower.ends_with("_v2") {
        return None;
    }
    let id = &name[..name.len() - "_v2".len()];
    if !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()) {
        Some(id.to_string())
    } else {
        None
    }
}

fn resolve_uid_with_candidates(
    account_dir: &Path,
    configured_uid: &str,
    log_candidates: Vec<String>,
) -> Option<String> {
    let mut candidates: Vec<String> = Vec::new();
    let configured = configured_uid.trim();
    if !configured.is_empty() {
        candidates.push(configured.to_string());
    }
    if let Some(uid) = dir_uid(account_dir) {
        if !candidates.contains(&uid) {
            candidates.push(uid);
        }
    }
    for c in log_candidates {
        if !candidates.contains(&c) {
            candidates.push(c);
        }
    }
    candidates
        .into_iter()
        .find(|uid| crypto::check_key(account_dir, uid))
}

/// 依次尝试：设置里的 uid → v2 目录名 → 全量日志候选，返回第一个能解密数据库的 uid。
pub fn resolve_uid(account_dir: &Path, configured_uid: &str) -> Option<String> {
    let logs = if !configured_uid.trim().is_empty()
        && crypto::check_key(account_dir, configured_uid.trim())
    {
        Vec::new()
    } else if let Some(uid) = dir_uid(account_dir)
        && crypto::check_key(account_dir, &uid)
    {
        Vec::new()
    } else {
        uid_candidates(account_dir)
    };
    resolve_uid_with_candidates(account_dir, configured_uid, logs)
}

/// 轻量 UID 解析（供冷启动 `bootstrap` 探测）：优先检查配置 UID / v2 目录名，
/// 仅在必要时扫描当前活跃的 `cef_debug.log` 与 `gaea.log` 末尾 1 MiB，避免大日志拖慢窗口首帧显示。
pub fn resolve_uid_light(account_dir: &Path, configured_uid: &str) -> Option<String> {
    let configured = configured_uid.trim();
    if !configured.is_empty() && crypto::check_key(account_dir, configured) {
        return Some(configured.to_string());
    }
    if let Some(uid) = dir_uid(account_dir)
        && crypto::check_key(account_dir, &uid)
    {
        return Some(uid);
    }
    let logs = uid_candidates_with_limits(account_dir, 1, 1, 1024 * 1024);
    resolve_uid_with_candidates(account_dir, configured_uid, logs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_detection() {
        assert_eq!(account_version("0123456789abcdef0123_v3"), Some("v3"));
        assert_eq!(account_version("123456_v2"), Some("v2"));
        assert_eq!(account_version("DingTalk"), None);
        assert_eq!(dir_uid(Path::new("/data/123456_V2")), Some("123456".into()));
    }
}
