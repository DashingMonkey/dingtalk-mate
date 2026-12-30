//! 解密快照的构建与只读查询。

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use rusqlite::{Connection, OpenFlags, params, types::ValueRef};
use serde_json::Value;

use super::crypto::{self, append_suffix};
use crate::{
    error::{CoreError, Result},
    model::ConversationInfo,
};

pub use crate::pipeline::MAX_MESSAGES_PER_SCAN;

pub struct SnapshotInfo {
    pub path: PathBuf,
    pub size: u64,
    pub wal_frames: usize,
    pub duration_ms: u128,
}

fn cleanup_snapshot(path: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = fs::remove_file(append_suffix(path, suffix));
    }
}

fn finalize_snapshot(path: &Path, wal_stats: crypto::WalDecryptStats) -> Result<()> {
    let conn = Connection::open(path)?;
    // SQLite 的 PRAGMA wal_checkpoint(TRUNCATE) 在成功截断 WAL 后会先清零 mxFrame/nBackfill 再返回值，
    // 导致始终返回 (0, 0, 0)；改用 RESTART 可在保留 log/checkpointed 计数的前提下完成全部合入校验。
    let (busy, log, checkpointed): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(RESTART)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(|e| CoreError::msg(format!("解密后的文件不是有效的数据库（密钥错误？）：{e}")))?;
    if busy != 0
        || checkpointed != log
        || (wal_stats.committed_frames > 0 && log != wal_stats.committed_frames as i64)
    {
        return Err(CoreError::msg(format!(
            "快照 WAL checkpoint 未完整合入（busy={busy}, log={log}, checkpointed={checkpointed}, committed_frames={}, written_frames={}）",
            wal_stats.committed_frames, wal_stats.written_frames
        )));
    }
    let _mode: String = conn.query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))?;
    let n: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='tbconversation'",
        [],
        |row| row.get(0),
    )?;
    if n == 0 {
        return Err(CoreError::msg(
            "解密后的数据库缺少 tbconversation 表（结构不受支持）",
        ));
    }
    let _count: i64 = conn
        .query_row("SELECT count(*) FROM tbconversation", [], |row| row.get(0))
        .map_err(|e| CoreError::msg(format!("解密后的数据库无法读取（密钥错误？）：{e}")))?;
    Ok(())
}

/// 解密账号的消息数据库（+ WAL）为一份新的不可变快照；失败重试 3 次。
pub fn build_snapshot(account_dir: &Path, uid: &str, out_dir: &Path) -> Result<SnapshotInfo> {
    let started = Instant::now();
    fs::create_dir_all(out_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(out_dir, fs::Permissions::from_mode(0o700));
    }
    let key = zeroize::Zeroizing::new(crypto::key_for(account_dir, uid)?);
    let src = account_dir.join("DBFiles").join("dingtalk.db");
    if !src.exists() {
        return Err(CoreError::msg(format!(
            "未找到钉钉数据库：{}",
            src.display()
        )));
    }
    let nonce = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let out = out_dir.join(format!("dingtalk_{}_{}.db", crate::model::now_ms(), nonce));
    let mut last_err: Option<CoreError> = None;

    for attempt in 1..=3u64 {
        let result = (|| -> Result<crypto::WalDecryptStats> {
            let sig_before = crypto::fingerprint_source(&src);
            crypto::decrypt_pages(&src, &out, &key)?;
            let wal_src = append_suffix(&src, "-wal");
            let mut wal_stats = crypto::WalDecryptStats::default();
            if let Ok(meta) = fs::metadata(&wal_src) {
                if meta.len() > 32 {
                    wal_stats =
                        crypto::decrypt_wal(&wal_src, &append_suffix(&out, "-wal"), &key)?;
                }
            }
            let sig_after = crypto::fingerprint_source(&src);
            if sig_before != sig_after {
                return Err(CoreError::msg("拷贝快照期间钉钉源文件发生并发变更，将重试"));
            }
            finalize_snapshot(&out, wal_stats)?;
            Ok(wal_stats)
        })();

        match result {
            Ok(wal_stats) => {
                // WAL 已 checkpoint 合并，清理空的边车文件
                let _ = fs::remove_file(append_suffix(&out, "-wal"));
                let _ = fs::remove_file(append_suffix(&out, "-shm"));
                let size = fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
                return Ok(SnapshotInfo {
                    path: out,
                    size,
                    wal_frames: wal_stats.committed_frames,
                    duration_ms: started.elapsed().as_millis(),
                });
            }
            Err(err) => {
                cleanup_snapshot(&out);
                last_err = Some(err);
                if attempt < 3 {
                    thread::sleep(Duration::from_secs(attempt));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| CoreError::msg("解密快照失败")))
}

#[derive(Debug, Clone)]
pub struct User {
    pub uid: i64,
    pub nick: String,
    pub real_name: String,
    pub user_type: i64,
}

impl User {
    pub fn display_name(&self) -> String {
        if !self.real_name.is_empty() {
            self.real_name.clone()
        } else {
            self.nick.clone()
        }
    }
    pub fn is_bot(&self) -> bool {
        self.user_type != 0
    }
}

#[derive(Debug, Clone)]
pub struct Conversation {
    pub cid: String,
    /// group | single
    pub conv_type: String,
    pub title: String,
    pub nick_name: String,
    pub other_uid: String,
    pub member_count: i64,
    pub last_modify: i64,
    pub is_bot: bool,
}

#[derive(Debug, Clone)]
pub struct ParsedMessage {
    pub mid: i64,
    pub cid: String,
    pub sender_id: i64,
    pub sender_name: String,
    pub sender_is_bot: bool,
    pub created_at: i64,
    pub content_type: i64,
    pub text: String,
    /// 该消息在钉钉本机缓存中已就绪的图片绝对路径（用于多模态发给模型）
    pub images: Vec<String>,
    pub mentions_me: bool,
    pub mentions_all: bool,
    /// 是否明确 @了除本人与 @所有人 之外的其他同事（用于群聊 followup 防串台）
    pub mentions_others: bool,
    pub is_mine: bool,
    pub is_system: bool,
    pub creator_type: i64,
    pub quote_mid: Option<i64>,
}

#[derive(Debug, Clone)]
struct CachedImage {
    /// 从图片 CDN URL 提取的媒体标识（如 iwEcAq...），用于与消息内容中的 authMediaId/url 对应
    media_key: String,
    local_path: String,
    size: i64,
    #[allow(dead_code)]
    image_type: i64,
}

pub struct Snapshot {
    pub path: PathBuf,
    conn: Connection,
    pub my_uid: i64,
    users: HashMap<i64, User>,
    group_nicks: HashMap<(String, i64), String>,
    pub conversations: Vec<Conversation>,
    conv_by_id: HashMap<String, Conversation>,
    tables: Vec<String>,
    images_by_mid: HashMap<i64, Vec<CachedImage>>,
    allowed_image_roots: Vec<PathBuf>,
    self_names_cache: Vec<String>,
}

fn media_key_from_url(url: &str) -> Option<String> {
    let after = url.split("/ddmedia/").nth(1)?;
    let key = after
        .split('.')
        .next()?
        .trim_start_matches(['$', '@']);
    if key.len() >= 8 {
        Some(key.to_string())
    } else {
        None
    }
}

fn load_cached_images(conn: &Connection) -> HashMap<i64, Vec<CachedImage>> {
    let mut map: HashMap<i64, Vec<CachedImage>> = HashMap::new();
    let Ok(mut stmt) =
        conn.prepare("SELECT mid, url, local_path, image_type, size FROM im_image_info")
    else {
        return map;
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((
            val_i64(&row.get_ref(0)?),
            val_string(&row.get_ref(1)?),
            val_string(&row.get_ref(2)?),
            val_i64(&row.get_ref(3)?),
            val_i64(&row.get_ref(4)?),
        ))
    }) else {
        return map;
    };
    for (mid, url, local_path, image_type, size) in rows.flatten() {
        let local_path = local_path.trim().to_string();
        if local_path.is_empty() {
            continue;
        }
        // 同一张图可能有多份缓存（720p 缩略版与更高清版本），按 media_key 归组后择优。
        // 空 url 产生的空 media_key 不作为精确匹配键，避免 `"".find` 在偏移 0 误命中任意消息。
        let media_key = media_key_from_url(&url).unwrap_or_else(|| url.trim().to_string());
        map.entry(mid).or_default().push(CachedImage {
            media_key,
            local_path,
            size,
            image_type,
        });
    }
    map
}

fn is_allowed_image_path(path: &str, allowed_roots: &[PathBuf]) -> Option<(PathBuf, u64)> {
    let trimmed = path.trim();
    if trimmed.is_empty() || allowed_roots.is_empty() {
        return None;
    }
    let canon = fs::canonicalize(trimmed).ok()?;
    if !allowed_roots.iter().any(|root| canon.starts_with(root)) {
        return None;
    }
    let meta = fs::metadata(&canon).ok()?;
    if !meta.is_file() || meta.len() == 0 {
        return None;
    }
    Some((canon, meta.len()))
}

fn select_image_paths(
    rows: &[CachedImage],
    content_type: i64,
    content: &Value,
    allowed_roots: &[PathBuf],
) -> Vec<String> {
    let content_str = content.to_string();
    let choose = |require_match: bool| {
        let mut best: HashMap<&str, (usize, String, u64)> = HashMap::new();
        for row in rows {
            let pos = if row.media_key.is_empty() {
                None
            } else {
                content_str.find(&row.media_key)
            };
            if require_match && pos.is_none() {
                continue;
            }
            let Some((canon, file_len)) = is_allowed_image_path(&row.local_path, allowed_roots)
            else {
                continue;
            };
            // 同一张图优先取文件字节数更大的缓存版本。
            let bytes = file_len.max((row.size.max(0) as u64).saturating_mul(1024));
            let entry = (
                pos.unwrap_or(usize::MAX),
                canon.to_string_lossy().to_string(),
                bytes,
            );
            match best.get(row.media_key.as_str()) {
                Some(existing) if existing.2 >= entry.2 => {}
                _ => {
                    best.insert(row.media_key.as_str(), entry);
                }
            }
        }
        let mut picked: Vec<(usize, String)> = best
            .into_values()
            .map(|(pos, path, _)| (pos, path))
            .collect();
        picked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        picked
    };

    let mut matched = choose(true);
    if matched.is_empty() && content_type == 2 {
        matched = choose(false);
    }
    if matched.is_empty() && content_type == 2 {
        if let Some(blurred) = content.get("blurredPath").and_then(|v| v.as_str()) {
            if let Some((canon, _)) = is_allowed_image_path(blurred, allowed_roots) {
                matched.push((0, canon.to_string_lossy().to_string()));
            }
        }
    }
    matched.into_iter().map(|(_, p)| p).collect()
}

fn val_i64(v: &ValueRef<'_>) -> i64 {
    match v {
        ValueRef::Integer(i) => *i,
        ValueRef::Real(f) => *f as i64,
        ValueRef::Text(b) | ValueRef::Blob(b) => {
            String::from_utf8_lossy(b).trim().parse().unwrap_or(0)
        }
        ValueRef::Null => 0,
    }
}

fn val_string(v: &ValueRef<'_>) -> String {
    match v {
        ValueRef::Text(b) | ValueRef::Blob(b) => String::from_utf8_lossy(b).to_string(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Null => String::new(),
    }
}

fn json_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

fn first_extension(content: &Value) -> Option<&Value> {
    content
        .get("attachments")?
        .as_array()?
        .first()?
        .get("extension")
}

/// 钉钉库里 `attachments[].extension` 往往是**JSON 字符串**（而非嵌套对象），
/// 统一解码为对象，否则富文本（1200/3100 等）的 desc/markdown 永远取不到。
fn normalize_content(mut content: Value) -> Value {
    if let Some(attachments) = content.get_mut("attachments").and_then(|v| v.as_array_mut()) {
        for item in attachments {
            let parsed = item
                .get("extension")
                .and_then(|v| v.as_str())
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
            if let (Some(map), Some(obj)) = (item.as_object_mut(), parsed) {
                if obj.is_object() {
                    map.insert("extension".into(), obj);
                }
            }
        }
    }
    content
}

fn extension_text(ext: &Value, keys: &[&str]) -> String {
    for key in keys {
        if let Some(s) = ext.get(*key).and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                return s.trim().to_string();
            }
        }
    }
    String::new()
}

fn markdown_text(ext: &Value) -> String {
    let Some(md) = ext.get("markdown").and_then(|v| v.as_str()) else {
        return String::new();
    };
    let kept: Vec<&str> = md
        .lines()
        .filter(|line| !line.starts_with("> ###### ") && !line.starts_with("---"))
        .collect();
    kept.join("\n").trim().to_string()
}

fn rich_text(content: &Value) -> String {
    if let Some(ext) = first_extension(content) {
        let md = markdown_text(ext);
        if !md.is_empty() {
            return md;
        }
        let t = extension_text(ext, &["title", "desc"]);
        if !t.is_empty() {
            return t;
        }
    }
    content_text(content)
}

fn quote_text(content: &Value) -> String {
    if let Some(ext) = first_extension(content) {
        let t = extension_text(ext, &["desc", "title"]);
        if !t.is_empty() {
            return t;
        }
    }
    content_text(content)
}

fn approval_text(content: &Value) -> String {
    if let Some(ext) = first_extension(content) {
        let md = markdown_text(ext);
        if !md.is_empty() {
            return md;
        }
        return extension_text(ext, &["title"]);
    }
    String::new()
}

fn work_card_text(content: &Value) -> String {
    if let Some(ext) = first_extension(content) {
        let t = extension_text(ext, &["markdown", "title", "desc", "searchDesc"]);
        if !t.is_empty() {
            return t;
        }
    }
    "[工作通知]".into()
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Object(_) => json_string(content.get("text").unwrap_or(&Value::Null)),
        _ => String::new(),
    }
}

fn extract_text(content_type: i64, content: &Value) -> String {
    match content_type {
        1 => content_text(content),
        2 => "[图片]".into(),
        300 => work_card_text(content),
        501 => "[文件]".into(),
        1200..=1202 => rich_text(content),
        3100 => quote_text(content),
        1400 => approval_text(content),
        1101 => "[通话记录]".into(),
        _ => content_text(content),
    }
}

fn attachment_names(att_raw: &str, content: &Value) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut push = |name: String| {
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    };
    let extract_ext_fname = |item: &Value| -> Option<String> {
        let ext = item.get("extension")?;
        if let Some(name) = ext.get("f_name").and_then(|v| v.as_str()) {
            return Some(name.to_string());
        }
        if let Some(raw) = ext.as_str() {
            if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
                if let Some(name) = parsed.get("f_name").and_then(|v| v.as_str()) {
                    return Some(name.to_string());
                }
            }
        }
        None
    };
    if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(att_raw) {
        for item in items {
            if let Some(name) = extract_ext_fname(&item) {
                push(name);
            }
        }
    }
    if let Some(items) = content.get("attachments").and_then(|v| v.as_array()) {
        for item in items {
            let ext_name = extract_ext_fname(item);
            let top_name = item
                .get("filename")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            if let Some(name) = ext_name.or(top_name) {
                push(name);
            }
        }
    }
    names
}

fn json_positive_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().filter(|&id| id > 0),
        Value::String(s) => s.trim().parse::<i64>().ok().filter(|&id| id > 0),
        _ => None,
    }
}

fn find_mid_in_object(obj: &Value, depth: u8) -> Option<i64> {
    const KEYS: &[&str] = &[
        "quoteMsgId",
        "replyMsgId",
        "repliedMsgId",
        "originMid",
        "originMsgId",
        "quoteMid",
        "referenceMsgId",
        "refMsgId",
        "srcMsgId",
        "quoteMessageId",
        "replyMessageId",
        "mid",
        "msgId",
        "messageId",
    ];
    for key in KEYS {
        if let Some(id) = obj.get(*key).and_then(json_positive_i64) {
            return Some(id);
        }
    }
    if depth == 0 {
        return None;
    }
    for nested in [
        "quote",
        "reply",
        "origin",
        "extension",
        "data",
        "payload",
        "payloadV2",
    ] {
        let Some(sub) = obj.get(nested) else {
            continue;
        };
        if sub.is_object() {
            if let Some(id) = find_mid_in_object(sub, depth - 1) {
                return Some(id);
            }
        } else if let Some(raw) = sub.as_str() {
            let trimmed = raw.trim();
            if trimmed.starts_with('{') {
                if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                    if let Some(id) = find_mid_in_object(&parsed, depth - 1) {
                        return Some(id);
                    }
                }
            }
        }
    }
    None
}

fn find_explicit_quote_mid(obj: &Value, depth: u8) -> Option<i64> {
    const EXPLICIT_KEYS: &[&str] = &[
        "quoteMsgId",
        "replyMsgId",
        "repliedMsgId",
        "originMid",
        "originMsgId",
        "quoteMid",
        "referenceMsgId",
        "refMsgId",
        "srcMsgId",
        "quoteMessageId",
        "replyMessageId",
    ];
    for key in EXPLICIT_KEYS {
        if let Some(id) = obj.get(*key).and_then(json_positive_i64) {
            return Some(id);
        }
    }
    if depth == 0 {
        return None;
    }
    for nested in ["quote", "reply", "origin", "extension", "data", "payload", "payloadV2"] {
        let Some(sub) = obj.get(nested) else {
            continue;
        };
        if sub.is_object() {
            if let Some(id) = find_explicit_quote_mid(sub, depth - 1) {
                return Some(id);
            }
        } else if let Some(raw) = sub.as_str() {
            let trimmed = raw.trim();
            if trimmed.starts_with('{') {
                if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                    if let Some(id) = find_explicit_quote_mid(&parsed, depth - 1) {
                        return Some(id);
                    }
                }
            }
        }
    }
    None
}

fn extract_quote_mid(content_type: i64, content: &Value, att_raw: &str) -> Option<i64> {
    if let Some(id) = find_explicit_quote_mid(content, 2) {
        return Some(id);
    }
    let is_rich_or_quote = matches!(content_type, 1200..=1202 | 3100);
    let scan_attachment = |item: &Value| -> Option<i64> {
        let ext = item.get("extension")?;
        let owned;
        let target = if ext.is_object() {
            ext
        } else {
            let raw = ext.as_str()?;
            owned = serde_json::from_str::<Value>(raw).ok()?;
            &owned
        };
        if is_rich_or_quote {
            find_explicit_quote_mid(target, 2).or_else(|| find_mid_in_object(target, 2))
        } else {
            find_explicit_quote_mid(target, 2)
        }
    };
    if let Some(items) = content.get("attachments").and_then(|v| v.as_array()) {
        for item in items {
            if let Some(id) = scan_attachment(item) {
                return Some(id);
            }
        }
    }
    if !att_raw.trim().is_empty() {
        if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(att_raw) {
            for item in items {
                if let Some(id) = scan_attachment(&item) {
                    return Some(id);
                }
            }
        }
    }
    None
}

/// 仅检查回复正文（剥离钉钉 1200 引用块）里是否明确 `@了其他中文同事`，
/// 避免把 Java 注解（`@Override`）或邮箱（`a@b.com`）误判为 @他人。
fn reply_body_mentions_other_person(text: &str, self_names: &[String]) -> bool {
    let (_, body) = super::split_quote_and_reply(text);
    let chars: Vec<char> = body.chars().collect();
    let len = chars.len();
    let mut i = 0;
    while i < len {
        if chars[i] == '@' {
            let prev_ok = i == 0 || !chars[i - 1].is_ascii_alphanumeric();
            if prev_ok && i + 1 < len {
                let mut j = i + 1;
                while j < len
                    && !chars[j].is_whitespace()
                    && !matches!(
                        chars[j],
                        ',' | '，' | '.' | '。' | ':' | '：' | ';' | '；' | '!' | '！' | '?' | '？' | '(' | ')' | '（' | '）' | '@'
                    )
                {
                    j += 1;
                }
                let token: String = chars[i + 1..j].iter().collect();
                let has_non_ascii = !token.is_ascii();
                let is_domain_like = token.contains('.');
                let is_self_token = token == "所有人"
                    || token == "我"
                    || self_names
                        .iter()
                        .any(|s| !s.is_empty() && (token == *s || token.starts_with(s.as_str())));
                if has_non_ascii && !is_domain_like && !is_self_token {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn collect_self_names(
    my_uid: i64,
    users: &HashMap<i64, User>,
    group_nicks: &HashMap<(String, i64), String>,
) -> Vec<String> {
    let mut names = Vec::new();
    if my_uid == 0 {
        return names;
    }
    let mut push_unique = |raw: &str| {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !names.iter().any(|x| x == trimmed) {
            names.push(trimmed.to_string());
        }
    };
    if let Some(user) = users.get(&my_uid) {
        push_unique(&user.real_name);
        push_unique(&user.nick);
    }
    let mut g_nicks: Vec<&String> = group_nicks
        .iter()
        .filter_map(|((_, uid), nick)| (*uid == my_uid).then_some(nick))
        .collect();
    g_nicks.sort();
    for nick in g_nicks {
        push_unique(nick);
    }
    names
}

impl Snapshot {
    pub fn open(path: &Path, my_uid: i64) -> Result<Self> {
        Self::open_with_image_roots(path, my_uid, Vec::new())
    }

    /// 打开只读快照并限定消息图片（含 `blurredPath` 与 `im_image_info.local_path`）的允许根目录。
    pub fn open_with_image_roots(
        path: &Path,
        my_uid: i64,
        allowed_image_roots: Vec<PathBuf>,
    ) -> Result<Self> {
        let allowed_image_roots: Vec<PathBuf> = allowed_image_roots
            .into_iter()
            .filter_map(|p| fs::canonicalize(p).ok())
            .collect();
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;

        let tables: Vec<String> = {
            let mut stmt = conn.prepare(
                "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'tbmsg\\_%' ESCAPE '\\'",
            )?;
            let mut list: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(0))?
                .filter_map(|r| r.ok())
                .filter(|n| {
                    n.strip_prefix("tbmsg_")
                        .is_some_and(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()))
                })
                .collect();
            list.sort();
            list
        };
        if tables.is_empty() {
            return Err(CoreError::msg(
                "解密后的数据库中没有 tbmsg_* 消息表（结构不受支持）",
            ));
        }

        let users: HashMap<i64, User> = {
            let mut map = HashMap::new();
            if let Ok(mut stmt) =
                conn.prepare("SELECT uid, nick, realName, userType FROM tbuser_profile_v2")
            {
                if let Ok(rows) = stmt.query_map([], |row| {
                    let uid = val_i64(&row.get_ref(0)?);
                    let nick = val_string(&row.get_ref(1)?);
                    let real_name = val_string(&row.get_ref(2)?);
                    let user_type = val_i64(&row.get_ref(3)?);
                    Ok(User {
                        uid,
                        nick,
                        real_name,
                        user_type,
                    })
                }) {
                    for (uid, user) in rows.flatten().map(|u| (u.uid, u)) {
                        map.insert(uid, user);
                    }
                }
            }
            map
        };

        let group_nicks: HashMap<(String, i64), String> = {
            let mut map = HashMap::new();
            if let Ok(mut stmt) = conn.prepare("SELECT cid, uid, groupNick FROM tbuser_group_nick")
            {
                if let Ok(rows) = stmt.query_map([], |row| {
                    Ok((
                        val_string(&row.get_ref(0)?),
                        val_i64(&row.get_ref(1)?),
                        val_string(&row.get_ref(2)?),
                    ))
                }) {
                    for (cid, uid, nick) in rows.flatten() {
                        if !nick.is_empty() {
                            map.insert((cid, uid), nick);
                        }
                    }
                }
            }
            map
        };

        let mut conversations: Vec<Conversation> = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT cid, type, title, memberCount, createAt, lastModify, unreadCount, top, ownerId, isNotification, extension \
                 FROM tbconversation WHERE status = 1",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    val_string(&row.get_ref(0)?),
                    val_i64(&row.get_ref(1)?),
                    val_string(&row.get_ref(2)?),
                    val_i64(&row.get_ref(3)?),
                    val_i64(&row.get_ref(5)?),
                ))
            })?;
            let my_uid_str = my_uid.to_string();
            for row in rows {
                let (cid, kind, title, member_count, last_modify) = row?;
                let mut conv = Conversation {
                    cid: cid.clone(),
                    conv_type: "group".into(),
                    title,
                    nick_name: String::new(),
                    other_uid: String::new(),
                    member_count,
                    last_modify,
                    is_bot: false,
                };
                if kind == 1 {
                    conv.conv_type = "single".into();
                    if let Some((a, b)) = cid.split_once(':') {
                        let other = if b == my_uid_str { a } else { b };
                        conv.other_uid = other.to_string();
                        if let Ok(uid) = other.parse::<i64>() {
                            if let Some(user) = users.get(&uid) {
                                let name = user.display_name();
                                if !name.is_empty() {
                                    conv.title = name;
                                }
                                let nick = user.nick.trim();
                                if !nick.is_empty() && nick != conv.title {
                                    conv.nick_name = nick.to_string();
                                }
                                conv.is_bot = user.is_bot();
                            }
                        }
                    }
                }
                if conv.title.is_empty() {
                    conv.title = conv.cid.clone();
                }
                conversations.push(conv);
            }
        }
        conversations.sort_by_key(|c| std::cmp::Reverse(c.last_modify));

        let conv_by_id = conversations
            .iter()
            .map(|c| (c.cid.clone(), c.clone()))
            .collect();
        let images_by_mid = load_cached_images(&conn);
        let self_names_cache = collect_self_names(my_uid, &users, &group_nicks);

        Ok(Self {
            path: path.to_path_buf(),
            conn,
            my_uid,
            users,
            group_nicks,
            conversations,
            conv_by_id,
            tables,
            images_by_mid,
            allowed_image_roots,
            self_names_cache,
        })
    }

    pub fn conversation(&self, cid: &str) -> Option<&Conversation> {
        self.conv_by_id.get(cid)
    }

    pub fn user_name(&self, cid: &str, uid: i64) -> String {
        if let Some(nick) = self.group_nicks.get(&(cid.to_string(), uid)) {
            if !nick.is_empty() {
                return nick.clone();
            }
        }
        if let Some(user) = self.users.get(&uid) {
            let name = user.display_name();
            if !name.is_empty() {
                return name;
            }
        }
        if uid == 0 {
            String::new()
        } else {
            uid.to_string()
        }
    }

    /// 返回当前登录账号本人的全部已知名称（realName、nick 与所有群昵称），供脱敏时统一替换为「我」。
    pub fn self_names(&self) -> Vec<String> {
        self.self_names_cache.clone()
    }

    /// 为指定参与者集合返回每人对应的全部名称变体（realName、nick、群昵称），确保脱敏时同一人的不同称呼映射到同一代号。
    pub fn participant_alias_groups(&self, uids: &HashSet<i64>) -> Vec<Vec<String>> {
        let mut sorted_uids: Vec<i64> = uids
            .iter()
            .copied()
            .filter(|&uid| uid != 0 && uid != self.my_uid)
            .collect();
        sorted_uids.sort_unstable();
        let mut groups = Vec::new();
        for uid in sorted_uids {
            let mut aliases = Vec::new();
            let mut push_unique = |raw: &str| {
                let trimmed = raw.trim();
                if !trimmed.is_empty() && !aliases.iter().any(|x| x == trimmed) {
                    aliases.push(trimmed.to_string());
                }
            };
            if let Some(user) = self.users.get(&uid) {
                push_unique(&user.real_name);
                push_unique(&user.nick);
            }
            let mut g_nicks: Vec<&String> = self
                .group_nicks
                .iter()
                .filter_map(|((_, u), nick)| (*u == uid).then_some(nick))
                .collect();
            g_nicks.sort();
            for nick in g_nicks {
                push_unique(nick);
            }
            if !aliases.is_empty() {
                groups.push(aliases);
            }
        }
        groups
    }

    /// 供规则选择器使用的会话列表（跳过与机器人的单聊、以及和自己的单聊）。
    pub fn conversations_info(&self) -> Vec<ConversationInfo> {
        self.conversations
            .iter()
            .filter(|c| {
                if c.conv_type != "single" {
                    return true;
                }
                if c.is_bot {
                    return false;
                }
                // 自己跟自己的单聊不会触发「别人私聊我」，也没法 @我，不放进选择器
                c.other_uid.parse::<i64>().ok() != Some(self.my_uid)
            })
            .map(|c| ConversationInfo {
                source: crate::chat::DEFAULT_DINGTALK_SOURCE_ID.to_string(),
                cid: c.cid.clone(),
                conv_type: c.conv_type.clone(),
                title: c.title.clone(),
                nick_name: c.nick_name.clone(),
                other_uid: c.other_uid.clone(),
                member_count: c.member_count,
                last_modify: c.last_modify,
            })
            .collect()
    }

    /// 扫描 `createdAt >= since_ms` 的所有消息（按时间升序；每分表下推 LIMIT 避免全表积压解析）。
    pub fn fetch_messages(&self, since_ms: i64) -> Result<Vec<ParsedMessage>> {
        let mut out: Vec<ParsedMessage> = Vec::new();
        let per_table_limit = MAX_MESSAGES_PER_SCAN as i64;
        for table in &self.tables {
            // 表名已在 open() 中校验为 tbmsg_ + 3 位数字
            let sql = format!(
                "SELECT mid, cid, senderId, createdAt, contentType, content, atIds, attachments, creatorType \
                 FROM \"{table}\" WHERE createdAt >= ?1 AND recallStatus = 0 ORDER BY createdAt ASC, mid ASC LIMIT ?2"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(params![since_ms, per_table_limit], |row| {
                Ok((
                    val_i64(&row.get_ref(0)?),
                    val_string(&row.get_ref(1)?),
                    val_i64(&row.get_ref(2)?),
                    val_i64(&row.get_ref(3)?),
                    val_i64(&row.get_ref(4)?),
                    val_string(&row.get_ref(5)?),
                    val_string(&row.get_ref(6)?),
                    val_string(&row.get_ref(7)?),
                    val_i64(&row.get_ref(8)?),
                ))
            })?;
            for row in rows {
                let row = row?;
                out.push(self.parse_message(
                    row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8,
                ));
            }
        }
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.mid.cmp(&b.mid)));
        out.truncate(MAX_MESSAGES_PER_SCAN);
        Ok(out)
    }

    /// 按会话取 `[since_ms, until_ms]` 内的最近 `limit` 条消息（时间升序），用于给分诊提供上下文。
    /// `limit > 0` 时下推 SQL `ORDER BY createdAt DESC, mid DESC LIMIT ?4`，避免高活跃大群全量解析后再截断。
    pub fn conversation_history(
        &self,
        cid: &str,
        since_ms: i64,
        until_ms: i64,
        limit: usize,
    ) -> Result<Vec<ParsedMessage>> {
        let mut out: Vec<ParsedMessage> = Vec::new();
        let clamped_limit = limit.min(i64::MAX as usize) as i64;
        for table in &self.tables {
            if limit > 0 {
                let sql = format!(
                    "SELECT mid, cid, senderId, createdAt, contentType, content, atIds, attachments, creatorType \
                     FROM \"{table}\" WHERE cid = ?1 AND createdAt >= ?2 AND createdAt <= ?3 AND recallStatus = 0 \
                     ORDER BY createdAt DESC, mid DESC LIMIT ?4"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let rows =
                    stmt.query_map(params![cid, since_ms, until_ms, clamped_limit], |row| {
                        Ok((
                            val_i64(&row.get_ref(0)?),
                            val_string(&row.get_ref(1)?),
                            val_i64(&row.get_ref(2)?),
                            val_i64(&row.get_ref(3)?),
                            val_i64(&row.get_ref(4)?),
                            val_string(&row.get_ref(5)?),
                            val_string(&row.get_ref(6)?),
                            val_string(&row.get_ref(7)?),
                            val_i64(&row.get_ref(8)?),
                        ))
                    })?;
                for row in rows {
                    let row = row?;
                    out.push(self.parse_message(
                        row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8,
                    ));
                }
            } else {
                let sql = format!(
                    "SELECT mid, cid, senderId, createdAt, contentType, content, atIds, attachments, creatorType \
                     FROM \"{table}\" WHERE cid = ?1 AND createdAt >= ?2 AND createdAt <= ?3 AND recallStatus = 0 \
                     ORDER BY createdAt ASC, mid ASC"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(params![cid, since_ms, until_ms], |row| {
                    Ok((
                        val_i64(&row.get_ref(0)?),
                        val_string(&row.get_ref(1)?),
                        val_i64(&row.get_ref(2)?),
                        val_i64(&row.get_ref(3)?),
                        val_i64(&row.get_ref(4)?),
                        val_string(&row.get_ref(5)?),
                        val_string(&row.get_ref(6)?),
                        val_string(&row.get_ref(7)?),
                        val_i64(&row.get_ref(8)?),
                    ))
                })?;
                for row in rows {
                    let row = row?;
                    out.push(self.parse_message(
                        row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8,
                    ));
                }
            }
        }
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.mid.cmp(&b.mid)));
        if limit > 0 && out.len() > limit {
            let skip = out.len() - limit;
            out.drain(0..skip);
        }
        Ok(out)
    }

    /// 查询某个会话在 `[before_or_at_ms - window_ms, before_or_at_ms]` 内的最近 `limit` 条非系统消息（按时间升序）。
    pub fn recent_messages_in_conv(
        &self,
        cid: &str,
        before_or_at_ms: i64,
        window_ms: i64,
        limit: usize,
    ) -> Result<Vec<ParsedMessage>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let since_ms = before_or_at_ms.saturating_sub(window_ms);
        let per_table_limit = (limit.saturating_mul(2)).max(16).min(i64::MAX as usize) as i64;
        let mut out: Vec<ParsedMessage> = Vec::new();
        for table in &self.tables {
            let sql = format!(
                "SELECT mid, cid, senderId, createdAt, contentType, content, atIds, attachments, creatorType \
                 FROM \"{table}\" WHERE cid = ?1 AND createdAt >= ?2 AND createdAt <= ?3 AND recallStatus = 0 \
                   AND creatorType != 2 AND contentType NOT IN (102, 104, 1202) \
                 ORDER BY createdAt DESC, mid DESC LIMIT ?4"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(
                params![cid, since_ms, before_or_at_ms, per_table_limit],
                |row| {
                    Ok((
                        val_i64(&row.get_ref(0)?),
                        val_string(&row.get_ref(1)?),
                        val_i64(&row.get_ref(2)?),
                        val_i64(&row.get_ref(3)?),
                        val_i64(&row.get_ref(4)?),
                        val_string(&row.get_ref(5)?),
                        val_string(&row.get_ref(6)?),
                        val_string(&row.get_ref(7)?),
                        val_i64(&row.get_ref(8)?),
                    ))
                },
            )?;
            for row in rows {
                let row = row?;
                let parsed = self.parse_message(
                    row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8,
                );
                if !parsed.is_system && (!parsed.text.is_empty() || !parsed.images.is_empty()) {
                    out.push(parsed);
                }
            }
        }
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.mid.cmp(&b.mid)));
        if out.len() > limit {
            let start = out.len() - limit;
            out.drain(0..start);
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_message(
        &self,
        mid: i64,
        cid: String,
        sender_id: i64,
        created_at: i64,
        content_type: i64,
        content_raw: String,
        at_raw: String,
        att_raw: String,
        creator_type: i64,
    ) -> ParsedMessage {
        let content: Value = if content_raw.trim().is_empty() {
            Value::Object(Default::default())
        } else {
            normalize_content(
                serde_json::from_str(&content_raw).unwrap_or(Value::String(content_raw.clone())),
            )
        };

        let mut text = extract_text(content_type, &content);

        let mut mentions_me = false;
        let mut mentions_all = false;
        let mut mentions_others = false;
        let mut at_pairs: Vec<(String, String)> = Vec::new();
        if !at_raw.trim().is_empty() {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&at_raw) {
                let me = self.my_uid.to_string();
                for (k, v) in map {
                    let name = json_string(&v);
                    let is_all = k == "-1" || name == "所有人" || name.eq_ignore_ascii_case("all");
                    let is_me = self.my_uid != 0 && k == me;
                    if is_me {
                        mentions_me = true;
                    }
                    if is_all {
                        mentions_all = true;
                    }
                    if !is_me && !is_all {
                        mentions_others = true;
                    }
                    at_pairs.push((k, name));
                }
            }
        }
        let mut at_pairs_for_text = at_pairs.clone();
        // 按 UID 长度降序替换，防止 `@123` 截断替换 `@123456`
        at_pairs_for_text.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        for (uid, name) in &at_pairs_for_text {
            if !name.is_empty() {
                text = text.replace(&format!("@{uid}"), &format!("@{name}"));
            }
        }
        if text.contains("@所有人") {
            mentions_all = true;
        }

        let names = attachment_names(&att_raw, &content);
        if !names.is_empty() {
            if let Some(pos) = text.find("[文件]") {
                text.replace_range(pos..pos + "[文件]".len(), "");
            }
            text = format!("{} [文件: {}]", text.trim(), names.join(", "));
        }
        let text = text.trim().to_string();
        if !mentions_others && !mentions_all && text.contains('@') {
            if reply_body_mentions_other_person(&text, &self.self_names_cache) {
                mentions_others = true;
            }
        }

        let quote_mid = extract_quote_mid(content_type, &content, &att_raw).filter(|&q| q != mid);

        let is_system = creator_type == 2 || matches!(content_type, 102 | 104 | 1202);
        let is_mine = self.my_uid != 0 && sender_id == self.my_uid;
        let sender_is_bot = self
            .users
            .get(&sender_id)
            .map(|u| u.is_bot())
            .unwrap_or(false);
        let cached_rows = self
            .images_by_mid
            .get(&mid)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let images = select_image_paths(cached_rows, content_type, &content, &self.allowed_image_roots);

        ParsedMessage {
            mid,
            cid: cid.clone(),
            sender_id,
            sender_name: self.user_name(&cid, sender_id),
            sender_is_bot,
            created_at,
            content_type,
            text,
            images,
            mentions_me,
            mentions_all,
            mentions_others,
            is_mine,
            is_system,
            creator_type,
            quote_mid,
        }
    }

    /// 检查给定 `(cid, mid)` 列表中哪些消息已在钉钉里被撤回（`recallStatus != 0`）。
    /// 按每张分表 `mid IN (...)` 批量查询（400 条/批），避免 `表数 × 目标数` 逐条全表扫描。
    pub fn recalled_msg_keys(&self, targets: &[(String, i64)]) -> HashSet<String> {
        let mut recalled = HashSet::new();
        if targets.is_empty() {
            return recalled;
        }
        let target_set: HashSet<(String, i64)> = targets.iter().cloned().collect();
        let mut unique_mids: Vec<i64> = target_set.iter().map(|(_, mid)| *mid).collect();
        unique_mids.sort_unstable();
        unique_mids.dedup();

        for table in &self.tables {
            for chunk in unique_mids.chunks(400) {
                let placeholders = vec!["?"; chunk.len()].join(", ");
                let sql = format!(
                    "SELECT cid, mid FROM \"{table}\" WHERE recallStatus != 0 AND mid IN ({placeholders})"
                );
                let Ok(mut stmt) = self.conn.prepare(&sql) else {
                    continue;
                };
                let params_vec: Vec<rusqlite::types::Value> = chunk
                    .iter()
                    .map(|&m| rusqlite::types::Value::Integer(m))
                    .collect();
                let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(params_vec), |r| {
                    Ok((val_string(&r.get_ref(0)?), val_i64(&r.get_ref(1)?)))
                }) else {
                    continue;
                };
                for (cid, mid) in rows.flatten() {
                    if target_set.contains(&(cid.clone(), mid)) {
                        recalled.insert(format!("{cid}:{mid}"));
                    }
                }
            }
        }
        recalled
    }

    /// 计算当前快照 `im_image_info` 内存缓存表的顺序无关轻量指纹（用于跳过无新缓存时的静默升级扫描）。
    pub fn image_cache_fingerprint(&self) -> String {
        fn fnv1a_bytes(mut h: u64, bytes: &[u8]) -> u64 {
            for &b in bytes {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
            h
        }
        let mut count = 0u64;
        let mut sum = 0u64;
        let mut xor = 0u64;
        for (&mid, rows) in &self.images_by_mid {
            for r in rows {
                count = count.saturating_add(1);
                let mut h = 0xcbf2_9ce4_8422_2325u64;
                h = fnv1a_bytes(h, &mid.to_le_bytes());
                h = fnv1a_bytes(h, r.media_key.as_bytes());
                h = fnv1a_bytes(h, &[0xff]);
                h = fnv1a_bytes(h, r.local_path.as_bytes());
                h = fnv1a_bytes(h, &r.size.to_le_bytes());
                sum = sum.wrapping_add(h);
                xor ^= h.rotate_left(17);
            }
        }
        format!("{count}:{sum:016x}:{xor:016x}")
    }

    /// 针对指定 `(cid, mid, 单条消息自身已存路径)` 批量查询本地 `im_image_info` 缓存中的最新高清图片路径。
    /// 返回 `(最新图片映射, 是否存在缓存表已入库但磁盘文件尚未就绪的新路径)`：
    /// 先用内存中的 `images_by_mid` 过滤，无更高清候选且无真实未就绪文件时直接跳过，零分表查询。
    pub fn latest_images_for(
        &self,
        targets: &[(String, i64, Vec<String>)],
    ) -> (HashMap<(String, i64), Vec<String>>, bool) {
        fn normalize_path_str(p: &str) -> String {
            let trimmed = p.trim();
            let stripped = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
            #[cfg(windows)]
            {
                stripped.to_ascii_lowercase()
            }
            #[cfg(not(windows))]
            {
                stripped.to_string()
            }
        }

        fn normalize_path(p: &str) -> String {
            let trimmed = p.trim();
            if let Ok(canon) = fs::canonicalize(trimmed) {
                normalize_path_str(&canon.to_string_lossy())
            } else {
                normalize_path_str(trimmed)
            }
        }

        /// 判断一个尚未落盘或仍为 0 字节的路径是否位于 `allowed_roots` 目录树内，
        /// 避免将越界路径或非法路径误判为“等待落盘的未就绪图片”。
        fn is_potentially_under_roots(path: &str, allowed_roots: &[PathBuf]) -> bool {
            let trimmed = path.trim();
            if trimmed.is_empty() || allowed_roots.is_empty() {
                return false;
            }
            if let Ok(canon) = fs::canonicalize(trimmed) {
                return allowed_roots.iter().any(|r| canon.starts_with(r));
            }
            let p = Path::new(trimmed);
            let mut rel_components = Vec::new();
            let mut cur = Some(p);
            while let Some(node) = cur {
                if node.exists() {
                    let Ok(canon) = fs::canonicalize(node) else {
                        return false;
                    };
                    if rel_components
                        .iter()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                    {
                        return false;
                    }
                    return allowed_roots.iter().any(|r| canon.starts_with(r));
                }
                if let Some(comp) = node.components().next_back() {
                    rel_components.push(comp);
                }
                cur = node.parent();
            }
            false
        }

        /// 判断缓存行对应的本地文件是否属于“库内已入表但磁盘尚未写完/未落盘”的未就绪状态。
        fn is_row_file_unready(row: &CachedImage, allowed_roots: &[PathBuf]) -> bool {
            let trimmed = row.local_path.trim();
            if trimmed.is_empty() || !is_potentially_under_roots(trimmed, allowed_roots) {
                return false;
            }
            match fs::metadata(trimmed) {
                Ok(meta) => meta.is_file() && meta.len() == 0,
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            }
        }

        fn row_expected_bytes(row: &CachedImage, file_len: Option<u64>) -> u64 {
            let db_bytes = (row.size.max(0) as u64).saturating_mul(1024);
            file_len.unwrap_or(0).max(db_bytes)
        }

        let mut out: HashMap<(String, i64), Vec<String>> = HashMap::new();
        let mut has_unready_files = false;
        if targets.is_empty() || self.allowed_image_roots.is_empty() {
            return (out, has_unready_files);
        }
        let target_set: HashSet<(String, i64)> = targets
            .iter()
            .filter_map(|(cid, mid, existing)| {
                let rows = self.images_by_mid.get(mid)?;
                let known: HashSet<String> = existing.iter().map(|p| normalize_path(p)).collect();
                if known.is_empty() {
                    return Some((cid.clone(), *mid));
                }
                // 计算每个 media_key 在已存路径中已拥有的最大有效字节数，
                // 避免 im_image_info 保留的旧缩略图行反复触发全表扫和误判 unready。
                let mut best_known_by_key: HashMap<&str, u64> = HashMap::new();
                for r in rows {
                    if let Some((canon, file_len)) =
                        is_allowed_image_path(&r.local_path, &self.allowed_image_roots)
                    {
                        let norm = normalize_path_str(&canon.to_string_lossy());
                        if known.contains(&norm) {
                            let bytes = row_expected_bytes(r, Some(file_len));
                            best_known_by_key
                                .entry(r.media_key.as_str())
                                .and_modify(|cur| *cur = (*cur).max(bytes))
                                .or_insert(bytes);
                        }
                    }
                }
                let has_candidate = rows.iter().any(|r| {
                    if let Some((canon, file_len)) =
                        is_allowed_image_path(&r.local_path, &self.allowed_image_roots)
                    {
                        let norm = normalize_path_str(&canon.to_string_lossy());
                        if known.contains(&norm) {
                            return false;
                        }
                        let cand_bytes = row_expected_bytes(r, Some(file_len));
                        return match best_known_by_key.get(r.media_key.as_str()) {
                            Some(&known_bytes) => cand_bytes > known_bytes,
                            None => true,
                        };
                    }
                    if !is_row_file_unready(r, &self.allowed_image_roots) {
                        return false;
                    }
                    let expected = row_expected_bytes(r, None);
                    match best_known_by_key.get(r.media_key.as_str()) {
                        Some(&known_bytes) => expected > known_bytes,
                        None => true,
                    }
                });
                if has_candidate {
                    Some((cid.clone(), *mid))
                } else {
                    None
                }
            })
            .collect();
        if target_set.is_empty() {
            return (out, has_unready_files);
        }
        let mut unique_mids: Vec<i64> = target_set.iter().map(|(_, mid)| *mid).collect();
        unique_mids.sort_unstable();
        unique_mids.dedup();

        for table in &self.tables {
            for chunk in unique_mids.chunks(400) {
                let placeholders = vec!["?"; chunk.len()].join(", ");
                let sql = format!(
                    "SELECT cid, mid, contentType, content FROM \"{table}\" \
                     WHERE recallStatus = 0 AND mid IN ({placeholders})"
                );
                let Ok(mut stmt) = self.conn.prepare(&sql) else {
                    continue;
                };
                let params_vec: Vec<rusqlite::types::Value> = chunk
                    .iter()
                    .map(|&m| rusqlite::types::Value::Integer(m))
                    .collect();
                let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(params_vec), |r| {
                    Ok((
                        val_string(&r.get_ref(0)?),
                        val_i64(&r.get_ref(1)?),
                        val_i64(&r.get_ref(2)?),
                        val_string(&r.get_ref(3)?),
                    ))
                }) else {
                    continue;
                };
                for (cid, mid, content_type, content_raw) in rows.flatten() {
                    let key = (cid, mid);
                    if !target_set.contains(&key) {
                        continue;
                    }
                    let Some(cached_rows) = self.images_by_mid.get(&mid) else {
                        continue;
                    };
                    let content: Value = if content_raw.trim().is_empty() {
                        Value::Object(Default::default())
                    } else {
                        normalize_content(
                            serde_json::from_str(&content_raw)
                                .unwrap_or(Value::String(content_raw)),
                        )
                    };
                    let content_str = content.to_string();
                    let images = select_image_paths(
                        cached_rows,
                        content_type,
                        &content,
                        &self.allowed_image_roots,
                    );
                    // 计算每个 media_key 当前已就绪的最大版本大小，仅对真实缺失或 0 字节且可能更优的匹配行标 unready
                    let mut best_ready_by_key: HashMap<&str, u64> = HashMap::new();
                    for r in cached_rows {
                        if let Some((_, file_len)) =
                            is_allowed_image_path(&r.local_path, &self.allowed_image_roots)
                        {
                            let bytes = row_expected_bytes(r, Some(file_len));
                            best_ready_by_key
                                .entry(r.media_key.as_str())
                                .and_modify(|cur| *cur = (*cur).max(bytes))
                                .or_insert(bytes);
                        }
                    }
                    let msg_has_unready = cached_rows.iter().any(|r| {
                        let key_matches = (!r.media_key.is_empty()
                            && content_str.contains(&r.media_key))
                            || content_type == 2;
                        if !key_matches || !is_row_file_unready(r, &self.allowed_image_roots) {
                            return false;
                        }
                        let expected = row_expected_bytes(r, None);
                        match best_ready_by_key.get(r.media_key.as_str()) {
                            Some(&ready_bytes) => expected > ready_bytes,
                            None => true,
                        }
                    });
                    if msg_has_unready {
                        has_unready_files = true;
                    }
                    if !images.is_empty() {
                        out.insert(key, images);
                    }
                }
            }
        }
        (out, has_unready_files)
    }

    /// 返回 (消息总数, 最新消息时间 ms)。
    pub fn stats(&self) -> (i64, i64) {
        let mut total = 0i64;
        let mut latest = 0i64;
        for table in &self.tables {
            let sql = format!("SELECT COUNT(*), COALESCE(MAX(createdAt), 0) FROM \"{table}\"");
            if let Ok((count, max)) = self.conn.query_row(&sql, [], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            }) {
                total += count;
                latest = latest.max(max);
            }
        }
        (total, latest)
    }

    /// 扫描 `since_ms` 以来在本地库中有非系统消息的会话列表（按最新消息时间倒序）。
    pub fn active_conversations_since(
        &self,
        since_ms: i64,
        include_bots: bool,
    ) -> Result<Vec<SnapshotConvActivity>> {
        let mut agg: HashMap<String, (i64, i64, i64)> = HashMap::new();
        for table in &self.tables {
            let sql = format!(
                "SELECT cid, senderId, createdAt \
                 FROM \"{table}\" \
                 WHERE createdAt >= ?1 AND recallStatus = 0 \
                   AND creatorType != 2 AND contentType NOT IN (102, 104, 1202)"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(params![since_ms], |row| {
                Ok((
                    val_string(&row.get_ref(0)?),
                    val_i64(&row.get_ref(1)?),
                    val_i64(&row.get_ref(2)?),
                ))
            })?;
            for row in rows {
                let (cid, sender_id, created_at) = row?;
                if !include_bots
                    && self
                        .users
                        .get(&sender_id)
                        .map(|u| u.is_bot())
                        .unwrap_or(false)
                {
                    continue;
                }
                let is_mine = self.my_uid != 0 && sender_id == self.my_uid;
                let entry = agg.entry(cid).or_insert((0, 0, 0));
                entry.0 += 1;
                if is_mine {
                    entry.1 += 1;
                }
                if created_at > entry.2 {
                    entry.2 = created_at;
                }
            }
        }

        let mut out: Vec<SnapshotConvActivity> = Vec::new();
        for (cid, (msg_count, my_count, last_msg_at)) in agg {
            if let Some(conv) = self.conv_by_id.get(&cid) {
                if conv.conv_type == "single" {
                    if !include_bots && conv.is_bot {
                        continue;
                    }
                    if conv.other_uid.parse::<i64>().ok() == Some(self.my_uid) && self.my_uid != 0 {
                        continue;
                    }
                }
                out.push(SnapshotConvActivity {
                    cid,
                    conv_type: conv.conv_type.clone(),
                    title: conv.title.clone(),
                    other_uid: conv.other_uid.clone(),
                    message_count: msg_count,
                    my_message_count: my_count,
                    last_message_at: last_msg_at,
                });
            } else {
                let conv_type = if cid.contains(':') { "single" } else { "group" };
                let mut title = cid.clone();
                let mut other_uid = String::new();
                if conv_type == "single" {
                    let my_uid_str = self.my_uid.to_string();
                    if let Some((a, b)) = cid.split_once(':') {
                        let other = if b == my_uid_str { a } else { b };
                        other_uid = other.to_string();
                        if let Ok(uid) = other.parse::<i64>() {
                            if uid == self.my_uid && self.my_uid != 0 {
                                continue;
                            }
                            if let Some(user) = self.users.get(&uid) {
                                if !include_bots && user.is_bot() {
                                    continue;
                                }
                                let name = user.display_name();
                                if !name.is_empty() {
                                    title = name;
                                }
                            }
                        }
                    }
                }
                out.push(SnapshotConvActivity {
                    cid,
                    conv_type: conv_type.to_string(),
                    title,
                    other_uid,
                    message_count: msg_count,
                    my_message_count: my_count,
                    last_message_at: last_msg_at,
                });
            }
        }
        out.sort_by(|a, b| {
            b.last_message_at
                .cmp(&a.last_message_at)
                .then(a.title.cmp(&b.title))
        });
        Ok(out)
    }

    /// 批量拉取多个会话在 `[since_ms, until_ms]` 内的全部非撤回消息（每个会话按时间升序）。
    pub fn messages_for_cids_in_range(
        &self,
        cids: &[String],
        since_ms: i64,
        until_ms: i64,
    ) -> Result<HashMap<String, Vec<ParsedMessage>>> {
        let mut by_cid: HashMap<String, Vec<ParsedMessage>> = HashMap::new();
        if cids.is_empty() {
            return Ok(by_cid);
        }
        // SQLite 单次绑定参数上限保守按 200 分块，避免选了大量会话时超限
        for chunk in cids.chunks(200) {
            let placeholders = (0..chunk.len())
                .map(|i| format!("?{}", i + 3))
                .collect::<Vec<_>>()
                .join(", ");
            for table in &self.tables {
                let sql = format!(
                    "SELECT mid, cid, senderId, createdAt, contentType, content, atIds, attachments, creatorType \
                     FROM \"{table}\" \
                     WHERE cid IN ({placeholders}) AND createdAt >= ?1 AND createdAt <= ?2 AND recallStatus = 0 \
                     ORDER BY createdAt ASC"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let mut bind_vals: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 2);
                bind_vals.push(&since_ms);
                bind_vals.push(&until_ms);
                for cid in chunk {
                    bind_vals.push(cid);
                }
                let rows = stmt.query_map(bind_vals.as_slice(), |row| {
                    Ok((
                        val_i64(&row.get_ref(0)?),
                        val_string(&row.get_ref(1)?),
                        val_i64(&row.get_ref(2)?),
                        val_i64(&row.get_ref(3)?),
                        val_i64(&row.get_ref(4)?),
                        val_string(&row.get_ref(5)?),
                        val_string(&row.get_ref(6)?),
                        val_string(&row.get_ref(7)?),
                        val_i64(&row.get_ref(8)?),
                    ))
                })?;
                for row in rows {
                    let row = row?;
                    let parsed = self.parse_message(
                        row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8,
                    );
                    by_cid.entry(parsed.cid.clone()).or_default().push(parsed);
                }
            }
        }
        for msgs in by_cid.values_mut() {
            msgs.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.mid.cmp(&b.mid)));
        }
        Ok(by_cid)
    }
}

#[derive(Debug, Clone)]
pub struct SnapshotConvActivity {
    pub cid: String,
    pub conv_type: String,
    pub title: String,
    pub other_uid: String,
    pub message_count: i64,
    pub my_message_count: i64,
    pub last_message_at: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_text_from_json_string_extension() {
        // contentType 3100：extension 是 JSON 字符串，内含 desc
        let raw = r#"{"attachments":[{"extension":"{\"desc\":\"这个下拉框的来源是什么\\n[图片]\"}"}],"contentType":3100}"#;
        let content = normalize_content(serde_json::from_str::<Value>(raw).unwrap());
        assert_eq!(extract_text(3100, &content), "这个下拉框的来源是什么\n[图片]");

        // contentType 1200：extension 是 JSON 字符串，内含 markdown
        let raw = r#"{"attachments":[{"extension":"{\"markdown\":\"> ###### 张三\\n> 这个接口报错了\\n---\\n#### 帮忙看下\"}"}],"contentType":1200}"#;
        let content = normalize_content(serde_json::from_str::<Value>(raw).unwrap());
        assert_eq!(extract_text(1200, &content), "> 这个接口报错了\n#### 帮忙看下");
    }

    #[test]
    fn keeps_object_extension_working() {
        let raw = r#"{"attachments":[{"extension":{"desc":"富文本"}}],"contentType":3100}"#;
        let content = normalize_content(serde_json::from_str::<Value>(raw).unwrap());
        assert_eq!(extract_text(3100, &content), "富文本");
    }

    #[test]
    fn media_key_extracts_from_cdn_url() {
        assert_eq!(
            media_key_from_url(
                "https://down.dingtalk.com/ddmedia/iwEcAqNwbm.png_720x720q90.jpg_.webp"
            )
            .as_deref(),
            Some("iwEcAqNwbm")
        );
        assert_eq!(media_key_from_url("https://example.com/a.png"), None);
    }

    #[test]
    fn select_image_paths_picks_best_variant_matching_message() {
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("small.webp");
        let large = dir.path().join("large.webp");
        fs::write(&small, b"123").unwrap();
        fs::write(&large, b"1234567890").unwrap();
        let rows = vec![
            CachedImage {
                media_key: "iwKey123456".into(),
                local_path: small.to_string_lossy().to_string(),
                size: 1,
                image_type: 1,
            },
            CachedImage {
                media_key: "iwKey123456".into(),
                local_path: large.to_string_lossy().to_string(),
                size: 6,
                image_type: 2,
            },
            CachedImage {
                media_key: "iwOther99999".into(),
                local_path: small.to_string_lossy().to_string(),
                size: 1,
                image_type: 1,
            },
        ];
        let content = serde_json::json!({
            "attachments": [{
                "extension": "{\"desc\":\"截图\\n[图片]\",\"payloadV2\":\"{\\\"data\\\":{\\\"authMediaId\\\":\\\"$iwKey123456\\\"}}\"}"
            }],
            "contentType": 3100
        });
        let root = fs::canonicalize(dir.path()).unwrap();
        let picked = select_image_paths(&rows, 3100, &content, &[root]);
        assert_eq!(
            picked,
            vec![fs::canonicalize(&large).unwrap().to_string_lossy().to_string()]
        );
    }

    #[test]
    fn select_image_paths_falls_back_to_blurred_path_within_allowed_roots_only() {
        let allowed_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let inside_img = allowed_dir.path().join("blurred.webp");
        let outside_img = outside_dir.path().join("secret.png");
        fs::write(&inside_img, b"123").unwrap();
        fs::write(&outside_img, b"456").unwrap();
        let root = fs::canonicalize(allowed_dir.path()).unwrap();

        let ok_content =
            serde_json::json!({ "blurredPath": inside_img.to_string_lossy(), "contentType": 2 });
        let picked = select_image_paths(&[], 2, &ok_content, std::slice::from_ref(&root));
        assert_eq!(
            picked,
            vec![fs::canonicalize(&inside_img).unwrap().to_string_lossy().to_string()]
        );

        let evil_content =
            serde_json::json!({ "blurredPath": outside_img.to_string_lossy(), "contentType": 2 });
        let blocked = select_image_paths(&[], 2, &evil_content, &[root]);
        assert!(blocked.is_empty(), "目录边界外的 blurredPath 必须被拒绝");

        // 允许根目录为空时必须 Fail-Closed，绝不放行任何本地图片路径
        let fail_closed = select_image_paths(&[], 2, &ok_content, &[]);
        assert!(
            fail_closed.is_empty(),
            "allowed_roots 为空时必须 Fail-Closed 拒绝所有图片路径"
        );
    }

    #[test]
    fn extract_quote_mid_handles_1200_nested_payload_and_reply_mentions_others() {
        let raw = r#"{"attachments":[{"extension":"{\"markdown\":\"> 物料编码重复吗\\n#### @赵国兴 先群里反馈下\",\"payloadV2\":\"{\\\"quote\\\":{\\\"repliedMsgId\\\":\\\"987654\\\"}}\"}"}],"contentType":1200}"#;
        let content = normalize_content(serde_json::from_str::<Value>(raw).unwrap());
        assert_eq!(extract_quote_mid(1200, &content, ""), Some(987654));

        // 回复正文 @其他中文同事命中，但 @自己、@所有人、邮箱或 Java 注解不误判
        let self_names = vec!["许继中".to_string()];
        assert!(reply_body_mentions_other_person(
            "> @周玉先 正式接口只有14条\n\n#### @赵国兴 先群里反馈下",
            &self_names
        ));
        assert!(!reply_body_mentions_other_person(
            "> @赵国兴 昨天的接口\n\n#### @许继中 帮看下这个",
            &self_names
        ));
        assert!(!reply_body_mentions_other_person(
            "请联系 test@example.com 或看 @Override 注解",
            &self_names
        ));
    }
}
