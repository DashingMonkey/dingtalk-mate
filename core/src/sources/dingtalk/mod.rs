//! 钉钉本地只读数据源适配器：账号发现、AES-ECB/WAL 解密快照、1200 引用归一化与 `ChatSource` 实现。

pub mod account;
pub mod crypto;
pub mod snapshot;

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{
    chat::{
        ChatConversation, ChatMessage, ChatSource, ConvKind, DEFAULT_DINGTALK_SOURCE_ID,
        LatestImagesBatch, Mentions, MsgRef, QuoteRef, SelfIdentity, SourceCaps,
        SourceConvActivity, SourceSession, SourceStats, source::SourceMeta,
    },
    error::{CoreError, Result},
};

use self::snapshot::{Conversation, ParsedMessage, Snapshot, build_snapshot};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DingTalkConfig {
    pub dir: String,
    pub uid: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedAccount {
    pub dir: PathBuf,
    pub version: String,
    pub uid: String,
}

/// 拆分钉钉引用回复（`contentType=1200` 富文本 `> 原文\n#### 回复` / `原文\n\n#### 回复` 或普通 `>` 引用块）
/// 为 `(被引用前缀, 实际回复正文)`。
/// 保证短句确认/寒暄/关键词门禁只检查对方的真实回复，不被我方被引用提问或图片 URL 误伤；
/// 同时排除普通 Markdown 文档（含 `#`/`##`/`###` 标题或代码块），避免误删正文。
pub fn split_quote_and_reply(text: &str) -> (String, String) {
    let lines: Vec<&str> = text.lines().collect();
    if let Some(first_h4) = lines
        .iter()
        .position(|l| l.trim_start().starts_with("#### "))
    {
        if first_h4 > 0 {
            let prefix_lines = &lines[..first_h4];
            let has_md_doc_syntax = prefix_lines.iter().any(|l| {
                let t = l.trim_start();
                t.starts_with("```")
                    || t.starts_with("# ")
                    || t.starts_with("## ")
                    || t.starts_with("### ")
            });
            let reply_has_non_h4_heading = lines[first_h4..].iter().any(|l| {
                let t = l.trim_start();
                t.starts_with("```")
                    || t.starts_with("# ")
                    || t.starts_with("## ")
                    || t.starts_with("### ")
            });
            let first_non_empty_prefix = prefix_lines.iter().find(|l| !l.trim().is_empty());
            let prefix_has_gt = prefix_lines.iter().any(|l| l.trim_start().starts_with('>'));
            let mixed_prose_before_gt = prefix_has_gt
                && first_non_empty_prefix
                    .map(|l| !l.trim_start().starts_with('>'))
                    .unwrap_or(false);
            if !has_md_doc_syntax && !reply_has_non_h4_heading && !mixed_prose_before_gt {
                let quoted = prefix_lines
                    .iter()
                    .map(|l| {
                        let t = l.trim();
                        t.strip_prefix("> ")
                            .or_else(|| t.strip_prefix('>'))
                            .unwrap_or(t)
                            .trim()
                    })
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                let reply = lines[first_h4..]
                    .iter()
                    .map(|l| {
                        let t = l.trim();
                        t.strip_prefix("#### ").unwrap_or(t).trim()
                    })
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                if !quoted.is_empty() && !reply.is_empty() {
                    return (quoted, reply);
                }
            }
        }
    }
    let first_non_quote = lines.iter().position(|l| {
        let t = l.trim();
        !t.is_empty() && !t.starts_with('>')
    });
    if let Some(idx) = first_non_quote {
        let has_leading_quote = lines[..idx].iter().any(|l| l.trim().starts_with('>'));
        if has_leading_quote {
            let quoted = lines[..idx]
                .iter()
                .map(|l| {
                    let t = l.trim();
                    t.strip_prefix("> ")
                        .or_else(|| t.strip_prefix('>'))
                        .unwrap_or(t)
                        .trim()
                })
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            let reply = lines[idx..]
                .iter()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            if !reply.is_empty() {
                return (quoted, reply);
            }
        }
    }
    (String::new(), text.trim().to_string())
}

/// 提取钉钉引用块首行中类似「张三：原文」的发言人前缀（仅接受短人名，排除 URL/JSON/代码与常见业务字段）。
pub fn extract_quote_speaker(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let (sep_idx, _) = trimmed
        .char_indices()
        .find(|&(_, ch)| ch == '：' || ch == ':')?;
    let speaker = trimmed[..sep_idx].trim();
    let count = speaker.chars().count();
    if count == 0 || count > 12 {
        return None;
    }
    if speaker.chars().any(|c| {
        c.is_whitespace()
            || matches!(c, '/' | '\\' | '[' | ']' | '>' | '<' | '"' | '\'' | '(' | ')')
    }) {
        return None;
    }
    if speaker.eq_ignore_ascii_case("http") || speaker.eq_ignore_ascii_case("https") {
        return None;
    }
    let lower = speaker.to_ascii_lowercase();
    const NON_SPEAKER_LABELS: &[&str] = &[
        "订单号", "单号", "表名", "字段", "错误", "报错", "原因", "备注", "提示", "路径", "地址",
        "链接", "问题", "状态", "编号", "代码", "结果", "注意", "说明", "场景", "现象", "结论",
        "建议", "时间", "版本", "环境", "接口", "参数", "标题", "名称", "类型", "sql", "error",
        "warn", "info", "debug", "url", "uri", "id", "code", "msg", "data", "key", "value",
    ];
    if NON_SPEAKER_LABELS.contains(&lower.as_str()) {
        return None;
    }
    Some(speaker.to_string())
}

/// 将钉钉快照的 `ParsedMessage` 归一化为平台无关的 `ChatMessage`。
pub fn parsed_to_chat_message(source_id: &str, m: ParsedMessage) -> ChatMessage {
    let (quoted_text, reply_body) = split_quote_and_reply(&m.text);
    let quote = if m.quote_mid.is_some() || !quoted_text.is_empty() {
        let speaker_name = quoted_text
            .lines()
            .next()
            .and_then(extract_quote_speaker);
        Some(QuoteRef {
            msg_id: m.quote_mid.map(|id| id.to_string()),
            sender_name: speaker_name,
            text: quoted_text,
        })
    } else {
        None
    };
    ChatMessage {
        msg_ref: MsgRef::new(source_id, m.cid, m.mid.to_string()),
        sender_id: m.sender_id.to_string(),
        sender_name: m.sender_name,
        sender_is_bot: m.sender_is_bot,
        created_at: m.created_at,
        text: m.text,
        reply_body,
        quote,
        images: m.images,
        mentions: Mentions {
            me: m.mentions_me,
            all: m.mentions_all,
            others: m.mentions_others,
        },
        is_mine: m.is_mine,
        is_system: m.is_system,
        merge_bucket: if m.content_type == 1200 { 1 } else { 0 },
    }
}

pub fn conv_to_chat_conversation(source_id: &str, c: &Conversation) -> ChatConversation {
    ChatConversation {
        source: source_id.to_string(),
        conv_id: c.cid.clone(),
        kind: ConvKind::from_str_lossy(&c.conv_type),
        title: c.title.clone(),
        nick_name: c.nick_name.clone(),
        peer_id: c.other_uid.clone(),
        member_count: c.member_count,
        last_active: c.last_modify,
        is_bot: c.is_bot,
    }
}

pub(crate) fn ensure_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// 计算允许读取消息图片的根目录：规范化当前钉钉账号目录，
/// 仅在直接父目录属于钉钉数据根目录时追加已知图片/缓存子目录，绝不放开父目录本身，
/// 防止自定义目录位于家目录/桌面或共享父目录时越界读取其他文件或同机其他账号缓存。
pub fn allowed_image_roots_for(account_dir: &Path) -> Vec<PathBuf> {
    let base = fs::canonicalize(account_dir).unwrap_or_else(|_| account_dir.to_path_buf());
    let mut roots = vec![base.clone()];
    if let Some(parent) = base.parent() {
        let is_dingtalk_parent = parent
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.to_ascii_lowercase().contains("dingtalk"))
            .unwrap_or(false);
        if is_dingtalk_parent {
            if let Ok(canon_parent) = fs::canonicalize(parent) {
                for sub in [
                    "ImageFiles",
                    "Images",
                    "Cache",
                    "ImageCache",
                    "FileFiles",
                    "Media",
                    "Thumb",
                    "avatar",
                ] {
                    let candidate = canon_parent.join(sub);
                    let Ok(sym) = fs::symlink_metadata(&candidate) else {
                        continue;
                    };
                    if sym.file_type().is_symlink() || !sym.is_dir() {
                        continue;
                    }
                    if let Ok(canon) = fs::canonicalize(&candidate) {
                        if canon.starts_with(&canon_parent) && !roots.contains(&canon) {
                            roots.push(canon);
                        }
                    }
                }
            }
        }
    }
    roots
}

pub fn canonical_image_roots_for(account_dir: &Path) -> Vec<PathBuf> {
    allowed_image_roots_for(account_dir)
        .into_iter()
        .filter_map(|p| fs::canonicalize(p).ok())
        .collect()
}

pub fn cleanup_snapshots_in_dir(snapshots_dir: &Path, keep: Option<&Path>) {
    let Ok(entries) = fs::read_dir(snapshots_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if Some(path.as_path()) == keep {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("dingtalk_") {
            let _ = fs::remove_file(&path);
        }
    }
}

/// 明文快照生命周期守卫：无论正常返回、`?` 早退还是 panic，离开作用域时都清理临时库。
struct SnapshotGuard {
    path: PathBuf,
}

impl SnapshotGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for SnapshotGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        for suffix in ["-wal", "-shm", "-journal"] {
            let _ = fs::remove_file(crypto::append_suffix(&self.path, suffix));
        }
    }
}

/// 单次只读钉钉快照会话：字段顺序保证 `snapshot`（SQLite 句柄）必然先于 `_guard`（删除文件）释放，
/// 防止 Windows 文件句柄未关闭导致明文快照清理失败。
pub struct DingTalkSession {
    source_id: String,
    snapshot: Snapshot,
    allowed_roots: Vec<PathBuf>,
    _guard: SnapshotGuard,
}

impl SourceSession for DingTalkSession {
    fn me(&self) -> SelfIdentity {
        SelfIdentity {
            id: self.snapshot.my_uid.to_string(),
            names: self.snapshot.self_names(),
        }
    }

    fn conversations(&self) -> Result<Vec<ChatConversation>> {
        Ok(self
            .snapshot
            .conversations
            .iter()
            .filter(|c| {
                if c.conv_type != "single" {
                    return true;
                }
                if c.is_bot {
                    return false;
                }
                c.other_uid.parse::<i64>().ok() != Some(self.snapshot.my_uid)
            })
            .map(|c| conv_to_chat_conversation(&self.source_id, c))
            .collect())
    }

    fn conversation(&self, conv_id: &str) -> Result<Option<ChatConversation>> {
        Ok(self
            .snapshot
            .conversation(conv_id)
            .map(|c| conv_to_chat_conversation(&self.source_id, c)))
    }

    fn fetch_since(&self, cursor_ms: i64, limit: usize) -> Result<Vec<ChatMessage>> {
        let mut msgs = self.snapshot.fetch_messages(cursor_ms)?;
        if limit > 0 && msgs.len() > limit {
            msgs.truncate(limit);
        }
        Ok(msgs
            .into_iter()
            .map(|m| parsed_to_chat_message(&self.source_id, m))
            .collect())
    }

    fn history(
        &self,
        conv_id: &str,
        since_ms: i64,
        until_ms: i64,
        limit: usize,
    ) -> Result<Vec<ChatMessage>> {
        let msgs = self
            .snapshot
            .conversation_history(conv_id, since_ms, until_ms, limit)?;
        Ok(msgs
            .into_iter()
            .map(|m| parsed_to_chat_message(&self.source_id, m))
            .collect())
    }

    fn recent_before(
        &self,
        conv_id: &str,
        before_or_at_ms: i64,
        window_ms: i64,
        limit: usize,
    ) -> Result<Vec<ChatMessage>> {
        let msgs = self
            .snapshot
            .recent_messages_in_conv(conv_id, before_or_at_ms, window_ms, limit)?;
        Ok(msgs
            .into_iter()
            .map(|m| parsed_to_chat_message(&self.source_id, m))
            .collect())
    }

    fn recalled(&self, refs: &[MsgRef]) -> Result<HashSet<MsgRef>> {
        let pairs: Vec<(String, i64)> = refs
            .iter()
            .filter(|r| r.source == self.source_id)
            .filter_map(|r| {
                let mid = r.msg_id.parse::<i64>().ok()?;
                Some((r.conv_id.clone(), mid))
            })
            .collect();
        if pairs.is_empty() {
            return Ok(HashSet::new());
        }
        let keys = self.snapshot.recalled_msg_keys(&pairs);
        Ok(refs
            .iter()
            .filter(|r| {
                r.source == self.source_id
                    && keys.contains(&format!("{}:{}", r.conv_id, r.msg_id))
            })
            .cloned()
            .collect())
    }

    fn image_cache_fingerprint(&self) -> Option<String> {
        Some(self.snapshot.image_cache_fingerprint())
    }

    fn latest_images_for(
        &self,
        candidates: &[(MsgRef, Vec<String>)],
    ) -> Result<LatestImagesBatch> {
        let targets: Vec<(String, i64, Vec<String>)> = candidates
            .iter()
            .filter(|(r, _)| r.source == self.source_id)
            .filter_map(|(r, existing)| {
                let mid = r.msg_id.parse::<i64>().ok()?;
                Some((r.conv_id.clone(), mid, existing.clone()))
            })
            .collect();
        if targets.is_empty() {
            return Ok(LatestImagesBatch::default());
        }
        let (found, has_unready_files) = self.snapshot.latest_images_for(&targets);
        let mut images = HashMap::new();
        for (r, _) in candidates {
            if r.source != self.source_id {
                continue;
            }
            if let Ok(mid) = r.msg_id.parse::<i64>() {
                if let Some(paths) = found.get(&(r.conv_id.clone(), mid)) {
                    images.insert(r.clone(), paths.clone());
                }
            }
        }
        Ok(LatestImagesBatch {
            images,
            has_unready_files,
        })
    }

    fn participant_aliases(&self, user_ids: &HashSet<String>) -> Vec<Vec<String>> {
        let uids: HashSet<i64> = user_ids
            .iter()
            .filter_map(|s| s.parse::<i64>().ok())
            .collect();
        self.snapshot.participant_alias_groups(&uids)
    }

    fn active_conversations_since(
        &self,
        since_ms: i64,
        include_bots: bool,
    ) -> Result<Vec<SourceConvActivity>> {
        let list = self
            .snapshot
            .active_conversations_since(since_ms, include_bots)?;
        Ok(list
            .into_iter()
            .map(|item| SourceConvActivity {
                source: self.source_id.clone(),
                conv_id: item.cid,
                kind: ConvKind::from_str_lossy(&item.conv_type),
                title: item.title,
                peer_id: item.other_uid,
                message_count: item.message_count,
                my_message_count: item.my_message_count,
                last_message_at: item.last_message_at,
            })
            .collect())
    }

    fn messages_for_convs_in_range(
        &self,
        conv_ids: &[String],
        since_ms: i64,
        until_ms: i64,
    ) -> Result<HashMap<String, Vec<ChatMessage>>> {
        let map = self
            .snapshot
            .messages_for_cids_in_range(conv_ids, since_ms, until_ms)?;
        Ok(map
            .into_iter()
            .map(|(cid, msgs)| {
                let converted = msgs
                    .into_iter()
                    .map(|m| parsed_to_chat_message(&self.source_id, m))
                    .collect();
                (cid, converted)
            })
            .collect())
    }

    fn stats(&self) -> Result<SourceStats> {
        let (message_count, latest_message_at) = self.snapshot.stats();
        Ok(SourceStats {
            message_count,
            latest_message_at,
        })
    }

    fn allowed_image_roots(&self) -> Vec<PathBuf> {
        self.allowed_roots.clone()
    }
}

const PROBE_POSITIVE_TTL: Duration = Duration::from_secs(30);
const PROBE_NEGATIVE_TTL: Duration = Duration::from_secs(30);

/// 钉钉本地 SQLite 只读数据源。
pub struct DingTalkSource {
    id: String,
    snapshots_dir: PathBuf,
    config: RwLock<DingTalkConfig>,
    config_gen: AtomicU64,
    resolved: Mutex<Option<ResolvedAccount>>,
    probe_cache: Mutex<Option<(u64, Instant, Option<ResolvedAccount>)>>,
    probe_lock: Mutex<()>,
}

impl DingTalkSource {
    pub fn new(
        id: impl Into<String>,
        snapshots_dir: PathBuf,
        config: DingTalkConfig,
        initial_resolved: Option<ResolvedAccount>,
    ) -> Result<Self> {
        ensure_private_dir(&snapshots_dir)?;
        let audit_dir = snapshots_dir.join("audit");
        if audit_dir.exists() {
            let _ = ensure_private_dir(&audit_dir);
        }
        // 启动时无条件清理异常退出/强杀可能残留的历史明文快照
        cleanup_snapshots_in_dir(&snapshots_dir, None);
        cleanup_snapshots_in_dir(&audit_dir, None);
        Ok(Self {
            id: id.into(),
            snapshots_dir,
            config: RwLock::new(config),
            config_gen: AtomicU64::new(0),
            resolved: Mutex::new(initial_resolved),
            probe_cache: Mutex::new(None),
            probe_lock: Mutex::new(()),
        })
    }

    pub fn default_main(
        snapshots_dir: PathBuf,
        dir: String,
        uid: String,
        initial_resolved: Option<ResolvedAccount>,
    ) -> Result<Self> {
        Self::new(
            DEFAULT_DINGTALK_SOURCE_ID,
            snapshots_dir,
            DingTalkConfig { dir, uid },
            initial_resolved,
        )
    }

    pub fn update_config(&self, dir: String, uid: String) {
        let next_dir = dir.trim().to_string();
        let next_uid = uid.trim().to_string();
        let mut cfg = self.config.write().unwrap_or_else(|p| p.into_inner());
        let changed = cfg.dir != next_dir || cfg.uid != next_uid;
        if changed {
            cfg.dir = next_dir;
            cfg.uid = next_uid;
            self.config_gen.fetch_add(1, Ordering::SeqCst);
            *self.resolved.lock().unwrap_or_else(|p| p.into_inner()) = None;
            *self.probe_cache.lock().unwrap_or_else(|p| p.into_inner()) = None;
        }
    }

    pub fn current_resolved(&self) -> Option<ResolvedAccount> {
        self.resolved
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 轻量探测本机钉钉账号与离线派生密钥是否已自动就绪：
    /// - 命中同世代缓存且在 TTL（30s）内直接返回；
    /// - 使用 `probe_lock` 单飞保护防止并发 bootstrap/status 风暴重复扫盘；
    /// - 仅扫描活跃日志末尾 1 MiB + 验证数据库首页 16 字节，避免冷启动拖慢窗口显示。
    pub fn inspect_account_light(&self) -> Option<ResolvedAccount> {
        let check_cache = |current_gen: u64| -> Option<Option<ResolvedAccount>> {
            let guard = self.probe_cache.lock().unwrap_or_else(|p| p.into_inner());
            let (cached_gen, probed_at, cached) = guard.as_ref()?;
            if *cached_gen != current_gen {
                return None;
            }
            match cached {
                Some(acc) => {
                    if probed_at.elapsed() < PROBE_POSITIVE_TTL
                        && acc.dir.join("DBFiles").join("dingtalk.db").exists()
                    {
                        Some(Some(acc.clone()))
                    } else {
                        None
                    }
                }
                None => (probed_at.elapsed() < PROBE_NEGATIVE_TTL).then_some(None),
            }
        };

        let current_gen = self.config_gen.load(Ordering::SeqCst);
        if let Some(hit) = check_cache(current_gen) {
            return hit;
        }
        let _singleflight = self.probe_lock.lock().unwrap_or_else(|p| p.into_inner());
        let current_gen = self.config_gen.load(Ordering::SeqCst);
        if let Some(hit) = check_cache(current_gen) {
            return hit;
        }
        self.resolve_account_inner(true).ok()
    }

    fn same_path(a: &Path, b: &Path) -> bool {
        a.to_string_lossy()
            .trim_end_matches(['/', '\\'])
            .eq_ignore_ascii_case(b.to_string_lossy().trim_end_matches(['/', '\\']))
    }

    pub fn resolve_account(&self) -> Result<ResolvedAccount> {
        self.resolve_account_inner(false)
    }

    fn store_probe_result(&self, gen_before: u64, value: Option<ResolvedAccount>) {
        // 必须在持有 config 读锁时再校验世代并写入 resolved/probe_cache，防止并发 update_config 覆盖新配置
        let _cfg_guard = self.config.read().unwrap_or_else(|p| p.into_inner());
        if self.config_gen.load(Ordering::SeqCst) == gen_before {
            *self.resolved.lock().unwrap_or_else(|p| p.into_inner()) = value.clone();
            *self.probe_cache.lock().unwrap_or_else(|p| p.into_inner()) =
                Some((gen_before, Instant::now(), value));
        }
    }

    fn resolve_account_inner(&self, light_log_scan: bool) -> Result<ResolvedAccount> {
        let (gen_before, cfg) = {
            let cfg_guard = self.config.read().unwrap_or_else(|p| p.into_inner());
            (self.config_gen.load(Ordering::SeqCst), cfg_guard.clone())
        };
        let existing = self
            .resolved
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();

        let configured_dir = if cfg.dir.is_empty() {
            None
        } else {
            Some(PathBuf::from(&cfg.dir))
        };
        let discovered_dir = if configured_dir.is_none() {
            account::discover_accounts()
                .first()
                .map(|a| PathBuf::from(&a.dir))
        } else {
            None
        };
        let target_dir = configured_dir.as_ref().or(discovered_dir.as_ref());

        if let Some(existing) = &existing {
            let same_dir = target_dir
                .map(|d| Self::same_path(d, &existing.dir))
                .unwrap_or(true);
            let uid_ok = cfg.uid.is_empty() || cfg.uid == existing.uid;
            let db = existing.dir.join("DBFiles").join("dingtalk.db");
            if same_dir && uid_ok && db.exists() && crypto::check_key(&existing.dir, &existing.uid)
            {
                self.store_probe_result(gen_before, Some(existing.clone()));
                return Ok(existing.clone());
            }
        }

        let dir = match configured_dir {
            Some(dir) => {
                if !dir.join("DBFiles").join("dingtalk.db").exists() {
                    self.store_probe_result(gen_before, None);
                    return Err(CoreError::msg(format!(
                        "指定的钉钉数据目录无效（缺少 DBFiles/dingtalk.db）：{}",
                        dir.display()
                    )));
                }
                dir
            }
            None => match discovered_dir {
                Some(dir) => dir,
                None => {
                    self.store_probe_result(gen_before, None);
                    return Err(CoreError::msg(
                        "未找到本机钉钉账号目录（请先登录钉钉桌面端，或在设置中指定数据目录）",
                    ));
                }
            },
        };

        let uid_opt = if light_log_scan {
            account::resolve_uid_light(&dir, &cfg.uid)
        } else {
            account::resolve_uid(&dir, &cfg.uid)
        };
        let Some(uid) = uid_opt else {
            self.store_probe_result(gen_before, None);
            return Err(CoreError::msg(
                "无法解析钉钉账号 UID 或密钥不匹配（请确认本机钉钉已登录，或在设置中手动填写 UID）",
            ));
        };
        let version = if crypto::is_v2(&dir) { "v2" } else { "v3" };
        let resolved = ResolvedAccount {
            dir,
            version: version.to_string(),
            uid,
        };
        self.store_probe_result(gen_before, Some(resolved.clone()));
        Ok(resolved)
    }

    fn open_resolved_in_dir(
        &self,
        resolved: &ResolvedAccount,
        out_dir: &Path,
        clean_first: bool,
    ) -> Result<DingTalkSession> {
        ensure_private_dir(out_dir)?;
        if clean_first {
            cleanup_snapshots_in_dir(out_dir, None);
        }
        let info = build_snapshot(&resolved.dir, &resolved.uid, out_dir)?;
        let guard = SnapshotGuard::new(info.path.clone());
        let my_uid = resolved.uid.parse::<i64>().unwrap_or(0);
        let raw_roots = allowed_image_roots_for(&resolved.dir);
        let canon_roots = canonical_image_roots_for(&resolved.dir);
        let snapshot = Snapshot::open_with_image_roots(&info.path, my_uid, raw_roots)?;
        Ok(DingTalkSession {
            source_id: self.id.clone(),
            snapshot,
            allowed_roots: canon_roots,
            _guard: guard,
        })
    }

    fn open_in_dir(&self, out_dir: &Path, clean_first: bool) -> Result<Box<dyn SourceSession + '_>> {
        let resolved = self.resolve_account()?;
        Ok(Box::new(self.open_resolved_in_dir(
            &resolved,
            out_dir,
            clean_first,
        )?))
    }
}

impl ChatSource for DingTalkSource {
    fn id(&self) -> &str {
        &self.id
    }

    fn platform(&self) -> &str {
        "dingtalk"
    }

    fn platform_label(&self) -> &str {
        "钉钉"
    }

    fn capabilities(&self) -> SourceCaps {
        SourceCaps {
            recall_lookup: true,
            history_query: true,
            images: true,
            mentions_me: true,
            quote_ref: true,
            participant_aliases: true,
        }
    }

    fn inspect_fingerprint(&self) -> Result<(SourceMeta, Option<String>)> {
        let resolved = self.resolve_account()?;
        let db_path = resolved.dir.join("DBFiles").join("dingtalk.db");
        let fp = format!("{}|{}", crypto::fingerprint_source(&db_path), resolved.uid);
        let meta = SourceMeta {
            configured: true,
            dir: Some(resolved.dir.to_string_lossy().to_string()),
            version: Some(resolved.version),
            uid: Some(resolved.uid),
        };
        Ok((meta, Some(fp)))
    }

    fn open(&self) -> Result<Box<dyn SourceSession + '_>> {
        // 启动时已统一清理历史残留快照，且每次会话的 SnapshotGuard 会在 Drop 时按唯一路径自清；
        // 不在 open() 中清空整个目录，确保 ChatSource: Sync 并发安全。
        self.open_in_dir(&self.snapshots_dir, false)
    }

    fn open_for_audit(&self) -> Result<Box<dyn SourceSession + '_>> {
        self.open_in_dir(&self.snapshots_dir.join("audit"), false)
    }

    /// 复用单次 `resolve_account()` 与临时快照拉取会话目录，避免默认实现的二次解析与无用指纹计算。
    fn list_conversations_only(&self) -> Result<(SourceMeta, Vec<ChatConversation>)> {
        let resolved = self.resolve_account()?;
        let session = self.open_resolved_in_dir(&resolved, &self.snapshots_dir, false)?;
        let conversations = session.conversations()?;
        let meta = SourceMeta {
            configured: true,
            dir: Some(resolved.dir.to_string_lossy().to_string()),
            version: Some(resolved.version),
            uid: Some(resolved.uid),
        };
        Ok((meta, conversations))
    }

    fn allowed_image_roots(&self) -> Vec<PathBuf> {
        if let Some(resolved) = self.current_resolved() {
            return canonical_image_roots_for(&resolved.dir);
        }
        let dir = self
            .config
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .dir
            .clone();
        if !dir.is_empty() {
            return canonical_image_roots_for(Path::new(&dir));
        }
        Vec::new()
    }

    fn cleanup(&self) {
        cleanup_snapshots_in_dir(&self.snapshots_dir, None);
        cleanup_snapshots_in_dir(&self.snapshots_dir.join("audit"), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dingtalk_quote_1200_splitting_populates_quote_ref_and_reply_body() {
        let q1 = "> 物料里允不允许ERP编码重复\n\n\n#### 嗯嗯，不允许";
        let (quoted, reply) = split_quote_and_reply(q1);
        assert_eq!(quoted, "物料里允不允许ERP编码重复");
        assert_eq!(reply, "嗯嗯，不允许");

        let q_img = "> ![FromImage](https://down.dingtalk.com/ddmedia/abc1234567890.png_720x720q90.jpg_.webp)\n\n#### 我反馈下。";
        assert_eq!(split_quote_and_reply(q_img).1, "我反馈下。");

        let q_self_prefix =
            "许继中：测试发现，只要提交审批后，主表内容都被快照暂存了\n\n#### 哦，再想想办法吧。";
        let parsed = ParsedMessage {
            mid: 42,
            cid: "1000:2000".into(),
            sender_id: 2000,
            sender_name: "李四".into(),
            sender_is_bot: false,
            created_at: 123_456,
            content_type: 1200,
            text: q_self_prefix.into(),
            images: vec![],
            mentions_me: false,
            mentions_all: false,
            mentions_others: false,
            is_mine: false,
            is_system: false,
            creator_type: 0,
            quote_mid: Some(10),
        };
        let chat = parsed_to_chat_message(DEFAULT_DINGTALK_SOURCE_ID, parsed);
        assert_eq!(chat.reply_body, "哦，再想想办法吧。");
        assert_eq!(chat.merge_bucket, 1);
        let q = chat.quote.expect("应解析出结构化 QuoteRef");
        assert_eq!(q.msg_id.as_deref(), Some("10"));
        assert_eq!(q.sender_name.as_deref(), Some("许继中"));
        assert!(q.text.contains("主表内容都被快照暂存了"));
    }
}
