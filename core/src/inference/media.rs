//! 推理层共享的媒体多模态编码、时间格式化、文本截断与取消辅助函数。

use std::{
    collections::HashSet,
    fs,
    io::Read,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use base64::Engine as _;
use serde_json::{Value, json};

use crate::model::Todo;

pub const MAX_IMAGES_PER_REQUEST: usize = 6;
pub const MAX_IMAGE_FILE_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_IMAGE_TOTAL_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

fn canonicalize_roots(allowed_roots: &[PathBuf]) -> Vec<PathBuf> {
    allowed_roots
        .iter()
        .filter_map(|r| fs::canonicalize(r).ok())
        .collect()
}

/// 安全读取本地图片并编码为 `data:<mime>;base64,...`（供前端时间线展示）。
/// 强制执行 Fail-Closed 目录白名单（自动规范化根目录）、单图体积上限与文件头魔数嗅探。
pub(crate) fn read_local_image_data_url(
    path: &str,
    allowed_roots: &[PathBuf],
) -> std::result::Result<(String, &'static str, u64), &'static str> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("图片路径为空");
    }
    let canon_roots = canonicalize_roots(allowed_roots);
    if canon_roots.is_empty() {
        return Err("未解析到允许读取图片的本地目录");
    }
    let canon = fs::canonicalize(trimmed).map_err(|_| "本地图片缓存已失效或不存在")?;
    if !canon_roots.iter().any(|r| canon.starts_with(r)) {
        return Err("图片路径超出允许的数据源目录边界");
    }
    let file = fs::File::open(&canon).map_err(|_| "无法打开本地图片文件")?;
    let meta = file.metadata().map_err(|_| "无法读取图片文件元信息")?;
    if !meta.is_file() || meta.len() == 0 {
        return Err("图片文件无效或为空");
    }
    if meta.len() > MAX_IMAGE_FILE_BYTES {
        return Err("图片超过 8 MB 预览限制");
    }
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_IMAGE_FILE_BYTES) as usize);
    file.take(MAX_IMAGE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "读取本地图片失败")?;
    if bytes.is_empty() {
        return Err("图片文件为空");
    }
    if bytes.len() as u64 > MAX_IMAGE_FILE_BYTES {
        return Err("图片超过 8 MB 预览限制");
    }
    let mime = sniff_image_mime(&bytes).ok_or("不支持的图片格式")?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok((format!("data:{mime};base64,{encoded}"), mime, bytes.len() as u64))
}

/// 跨轮次共享的多模态图片预算（用于初始提问 + 多轮 steer 追问共用 6 张 / 16 MiB 上限）。
#[derive(Default)]
pub(crate) struct ImageBudget {
    pub images_added: usize,
    pub used_bytes: u64,
    pub seen: HashSet<String>,
}

/// 读取本地图片并编码为 OpenAI 兼容的 `image_url` data URL（base64）。
/// 强制执行 Fail-Closed 目录白名单（`allowed_roots` 为空直接拒绝，并在校验前规范化各根目录），
/// 打开句柄后通过 `file.metadata()` 避免二次路径探测 TOCTOU，并用 `.take(MAX+1)` 防止读取期间文件膨胀。
pub(crate) fn image_content_part(
    path: &str,
    allowed_roots: &[PathBuf],
    used_bytes: &mut u64,
    seen: &mut HashSet<String>,
) -> Option<Value> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let canon_roots = canonicalize_roots(allowed_roots);
    if canon_roots.is_empty() {
        return None;
    }
    let canon = fs::canonicalize(trimmed).ok()?;
    if !canon_roots.iter().any(|r| canon.starts_with(r)) {
        return None;
    }
    let canon_key = canon.to_string_lossy().to_string();
    if !seen.insert(canon_key) {
        return None;
    }
    let file = fs::File::open(&canon).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_IMAGE_FILE_BYTES {
        return None;
    }
    if used_bytes.saturating_add(meta.len()) > MAX_IMAGE_TOTAL_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_IMAGE_FILE_BYTES) as usize);
    file.take(MAX_IMAGE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty()
        || bytes.len() as u64 > MAX_IMAGE_FILE_BYTES
        || used_bytes.saturating_add(bytes.len() as u64) > MAX_IMAGE_TOTAL_BYTES
    {
        return None;
    }
    let mime = sniff_image_mime(&bytes)?;
    *used_bytes += bytes.len() as u64;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Some(json!({
        "type": "image_url",
        "image_url": { "url": format!("data:{mime};base64,{encoded}") }
    }))
}

/// 构造兼容 OpenAI Chat Completions 的 user content（共享整次推理的图片数量与字节预算）：
/// 无图片时保持纯字符串（兼容全部厂商），有图片时使用 text + image_url 分片。
pub(crate) fn build_multimodal_content_with_budget(
    text: String,
    labeled_images: &[(String, String)],
    allowed_roots: &[PathBuf],
    budget: &mut ImageBudget,
) -> Value {
    let mut added_here = 0usize;
    let mut parts: Vec<Value> = vec![json!({ "type": "text", "text": text })];
    for (label, path) in labeled_images {
        if budget.images_added >= MAX_IMAGES_PER_REQUEST {
            break;
        }
        let Some(image_part) = image_content_part(
            path,
            allowed_roots,
            &mut budget.used_bytes,
            &mut budget.seen,
        ) else {
            continue;
        };
        if !label.trim().is_empty() {
            parts.push(json!({ "type": "text", "text": label }));
        }
        parts.push(image_part);
        budget.images_added += 1;
        added_here += 1;
    }
    if added_here == 0 {
        match parts.into_iter().next() {
            Some(v) => Value::String(
                v.get("text")
                    .and_then(|t| t.as_str())
                    .unwrap_or_default()
                    .to_string(),
            ),
            None => Value::String(String::new()),
        }
    } else {
        Value::Array(parts)
    }
}

#[cfg(test)]
pub(crate) fn build_multimodal_content(
    text: String,
    labeled_images: &[(String, String)],
    allowed_roots: &[PathBuf],
) -> Value {
    let mut budget = ImageBudget::default();
    build_multimodal_content_with_budget(text, labeled_images, allowed_roots, &mut budget)
}

pub(crate) fn content_with_image_parts(text: String, parts: &[Value]) -> Value {
    if parts.is_empty() {
        return Value::String(text);
    }
    let mut arr = Vec::with_capacity(parts.len() + 1);
    arr.push(json!({ "type": "text", "text": text }));
    arr.extend(parts.iter().cloned());
    Value::Array(arr)
}

pub(crate) fn is_image_url_part(part: &Value) -> bool {
    part.get("type").and_then(|v| v.as_str()) == Some("image_url")
}

/// 把请求体中所有多模态 content 数组降级为纯文本字符串（用于不支持图片的模型重试）。
pub(crate) fn strip_images_from_body(body: &Value) -> Option<Value> {
    let mut stripped = body.clone();
    let messages = stripped.get_mut("messages")?.as_array_mut()?;
    let mut removed = 0usize;
    for msg in messages {
        let Some(content) = msg.get("content") else {
            continue;
        };
        let Value::Array(parts) = content else {
            continue;
        };
        if !parts.iter().any(is_image_url_part) {
            continue;
        }
        let image_count = parts.iter().filter(|p| is_image_url_part(p)).count();
        removed += image_count;
        let mut texts: Vec<String> = parts
            .iter()
            .filter(|p| !is_image_url_part(p))
            .filter_map(|p| p.get("text").and_then(|v| v.as_str()).map(str::to_string))
            .collect();
        texts.push(format!(
            "（注：本机附带的 {image_count} 张截图/图片已省略，当前模型接口未接受图片输入）"
        ));
        if let Some(obj) = msg.as_object_mut() {
            obj.insert("content".into(), Value::String(texts.join("\n")));
        }
    }
    if removed > 0 {
        Some(stripped)
    } else {
        None
    }
}

pub(crate) fn todo_image_entries(todo: &Todo) -> Vec<(String, String)> {
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for msg in &todo.messages {
        let who = if msg.is_mine {
            "我".to_string()
        } else {
            msg.sender_name.clone()
        };
        let label = format!(
            "【附图】{} 于 {} 发送的消息包含图片：",
            who,
            format_time(msg.msg_time)
        );
        for path in &msg.images {
            let p = path.trim();
            if !p.is_empty() && seen.insert(p.to_string()) {
                entries.push((label.clone(), p.to_string()));
            }
        }
    }
    let initial_label = format!(
        "【附图】{} 于 {} 发送的消息包含图片：",
        todo.sender_name,
        format_time(todo.msg_time)
    );
    for path in &todo.images {
        let p = path.trim();
        if !p.is_empty() && seen.insert(p.to_string()) {
            entries.push((initial_label.clone(), p.to_string()));
        }
    }
    entries
}

pub(crate) fn todo_has_images(todo: &Todo) -> bool {
    !todo.images.is_empty() || todo.messages.iter().any(|m| !m.images.is_empty())
}

pub(crate) fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel
        .map(|flag| flag.load(Ordering::Relaxed))
        .unwrap_or(false)
}

pub(crate) fn sleep_cancellable(duration: Duration, cancel: Option<&AtomicBool>) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if is_cancelled(cancel) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
}

pub(crate) fn format_time(ms: i64) -> String {
    use chrono::{Local, TimeZone};
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

pub(crate) fn tail(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        text.trim().to_string()
    } else {
        format!(
            "…{}",
            chars[chars.len() - max_chars..]
                .iter()
                .collect::<String>()
                .trim()
        )
    }
}

pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        text.to_string()
    } else {
        format!(
            "{}\n…（输出过长，已截断，原长度 {} 字符）",
            chars[..max_chars].iter().collect::<String>(),
            chars.len()
        )
    }
}

pub(crate) fn summarize_line(text: &str, max_chars: usize) -> String {
    let first = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let chars: Vec<char> = first.chars().collect();
    if chars.len() <= max_chars {
        first.to_string()
    } else {
        format!("{}…", chars[..max_chars].iter().collect::<String>())
    }
}

/// 工具轨迹摘要：跳过工具结果的 `[项目: X]` 前缀行，取真正的首条命中/错误信息。
pub(crate) fn summarize_tool_result(text: &str, max_chars: usize) -> String {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next().unwrap_or("");
    let body_line = if first.starts_with("[项目: ") {
        lines.next().unwrap_or(first)
    } else {
        first
    };
    let chars: Vec<char> = body_line.chars().collect();
    if chars.len() <= max_chars {
        body_line.to_string()
    } else {
        format!("{}…", chars[..max_chars].iter().collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multimodal_content_encodes_local_image_as_data_url() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("shot.png");
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend_from_slice(b"fake-png-body");
        fs::write(&png, &bytes).unwrap();
        let entries = vec![(
            "【附图】张三 发送的图片：".to_string(),
            png.to_string_lossy().to_string(),
        )];
        let content = build_multimodal_content(
            "看看这个截图".into(),
            &entries,
            &[dir.path().to_path_buf()],
        );
        let Value::Array(parts) = content else {
            panic!("有图片时应输出 content 数组");
        };
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[1]["text"], "【附图】张三 发送的图片：");
        assert_eq!(parts[2]["type"], "image_url");
        let url = parts[2]["image_url"]["url"].as_str().unwrap();
        assert!(url.starts_with("data:image/png;base64,"));
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(url.split_once(',').unwrap().1)
            .unwrap();
        assert_eq!(decoded, bytes);
    }

    #[test]
    fn multimodal_content_without_readable_images_stays_plain_text() {
        let content = build_multimodal_content(
            "纯文本".into(),
            &[(
                "【附图】".into(),
                "D:/not-exists/definitely-missing.png".into(),
            )],
            &[],
        );
        assert_eq!(content, Value::String("纯文本".into()));
    }

    #[test]
    fn strip_images_from_body_falls_back_to_plain_text() {
        let body = json!({
            "model": "text-only",
            "messages": [
                { "role": "system", "content": "sys" },
                { "role": "user", "content": [
                    { "type": "text", "text": "看看这个截图" },
                    { "type": "text", "text": "【附图】" },
                    { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } }
                ]}
            ]
        });
        let stripped = strip_images_from_body(&body).expect("应生成纯文本降级请求");
        let user = &stripped["messages"][1]["content"];
        let text = user.as_str().expect("降级后 content 必须是字符串");
        assert!(text.contains("看看这个截图"));
        assert!(text.contains("1 张截图/图片已省略"));
        assert!(stripped["messages"][0]["content"].is_string());
    }

    #[test]
    fn image_content_part_fail_closed_with_empty_or_outside_roots() {
        let allowed = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let ok_img = allowed.path().join("ok.png");
        let ext_img = outside.path().join("secret.png");
        fs::write(&ok_img, b"\x89PNG\r\n\x1a\n1234").unwrap();
        fs::write(&ext_img, b"\x89PNG\r\n\x1a\n5678").unwrap();
        let root = fs::canonicalize(allowed.path()).unwrap();

        let mut used = 0u64;
        let mut seen = HashSet::new();
        assert!(image_content_part(ok_img.to_str().unwrap(), &[], &mut used, &mut seen).is_none());
        assert!(
            image_content_part(
                ext_img.to_str().unwrap(),
                std::slice::from_ref(&root),
                &mut used,
                &mut seen
            )
            .is_none()
        );
        // 传入未规范化的 allowed.path() 也应自动规范化并匹配成功
        assert!(
            image_content_part(
                ok_img.to_str().unwrap(),
                &[allowed.path().to_path_buf()],
                &mut used,
                &mut seen
            )
            .is_some()
        );
    }

    #[test]
    fn read_local_image_data_url_enforces_roots_and_magic_bytes() {
        let allowed = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let ok_img = allowed.path().join("shot.png");
        let fake_img = allowed.path().join("fake.png");
        let ext_img = outside.path().join("ext.png");
        let png_bytes = b"\x89PNG\r\n\x1a\nhello-png";
        fs::write(&ok_img, png_bytes).unwrap();
        fs::write(&fake_img, b"not actually a png").unwrap();
        fs::write(&ext_img, png_bytes).unwrap();
        let root = fs::canonicalize(allowed.path()).unwrap();

        assert!(read_local_image_data_url(ok_img.to_str().unwrap(), &[]).is_err());
        assert!(
            read_local_image_data_url(ext_img.to_str().unwrap(), std::slice::from_ref(&root))
                .is_err()
        );
        assert!(
            read_local_image_data_url(fake_img.to_str().unwrap(), std::slice::from_ref(&root))
                .is_err()
        );
        let (data_url, mime, bytes) =
            read_local_image_data_url(ok_img.to_str().unwrap(), std::slice::from_ref(&root))
                .unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(bytes, png_bytes.len() as u64);
        assert!(data_url.starts_with("data:image/png;base64,"));
    }

    #[test]
    fn trace_summary_skips_project_prefix() {
        assert_eq!(
            summarize_tool_result("[项目: OMS]\nOrderService.java:88: getCoupon()", 140),
            "OrderService.java:88: getCoupon()"
        );
        assert_eq!(
            summarize_tool_result("工具执行失败：路径不存在", 140),
            "工具执行失败：路径不存在"
        );
    }
}
