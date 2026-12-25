//! 通用推送型数据源基座（`PushInboxSource`）：
//! 仅对推送型渠道（如微信外部桥接、企业微信/飞书回调或未来聊天模拟器）启用本地 `inbox_messages` 短保留缓存表，
//! 对下游 `Pipeline` 与 `Audit` 暴露与钉钉快照源完全一致的 `ChatSource` / `SourceSession` 契约。

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    chat::{
        ChatConversation, ChatMessage, ChatSource, ConvKind, MsgRef, SelfIdentity, SourceCaps,
        SourceConvActivity, SourceMeta, SourceSession, SourceStats,
    },
    clock::{Clock, SystemClock},
    error::Result,
    model::AUDIT_RETENTION_MS,
    store::{AppStore, INBOX_DEFAULT_RETENTION_MS, InboxMessageRecord},
};

/// 推送型数据源配置（例如微信桥接 / Webhook / 本地推送源）。
#[derive(Debug, Clone)]
pub struct PushInboxConfig {
    pub id: String,
    pub platform: String,
    pub platform_label: String,
    pub self_identity: SelfIdentity,
    /// 允许读取多模态附件图片的根目录白名单（空即 Fail-Closed，拒绝读取任意本地图片）。
    pub allowed_image_roots: Vec<PathBuf>,
}

/// 基于应用 WAL SQLite `inbox_messages` 表的通用推送数据源。
pub struct PushInboxSource {
    db_path: PathBuf,
    config: PushInboxConfig,
    clock: Arc<dyn Clock>,
}

impl PushInboxSource {
    pub fn new(db_path: PathBuf, config: PushInboxConfig, clock: Arc<dyn Clock>) -> Self {
        Self {
            db_path,
            config,
            clock,
        }
    }

    pub fn with_system_clock(db_path: PathBuf, config: PushInboxConfig) -> Self {
        Self::new(db_path, config, Arc::new(SystemClock))
    }

    fn open_write_store(&self) -> Result<AppStore> {
        AppStore::open_existing_with_clock(&self.db_path, self.clock.clone())
    }

    fn open_read_store(&self) -> Result<AppStore> {
        if self.db_path.exists() {
            AppStore::open_readonly_with_clock(&self.db_path, self.clock.clone())
        } else {
            AppStore::open_with_clock(&self.db_path, self.clock.clone())
        }
    }

    fn canonical_roots(&self) -> Vec<PathBuf> {
        self.config
            .allowed_image_roots
            .iter()
            .filter_map(|p| fs::canonicalize(p).ok())
            .collect()
    }

    fn filter_allowed_images(&self, images: Vec<String>) -> Vec<String> {
        let roots = self.canonical_roots();
        if roots.is_empty() {
            return Vec::new();
        }
        images
            .into_iter()
            .filter_map(|raw| {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return None;
                }
                let canon = fs::canonicalize(trimmed).ok()?;
                if !roots.iter().any(|r| canon.starts_with(r)) {
                    return None;
                }
                let meta = fs::metadata(&canon).ok()?;
                if !meta.is_file() || meta.len() == 0 {
                    return None;
                }
                Some(canon.to_string_lossy().to_string())
            })
            .collect()
    }

    /// 推送一条归一化消息到该数据源的本地缓存表（图片路径按 `allowed_image_roots` 严格过滤）。
    pub fn push_message(
        &self,
        mut msg: ChatMessage,
        conv_kind: ConvKind,
        conv_title: impl Into<String>,
        peer_id: impl Into<String>,
    ) -> Result<()> {
        msg.msg_ref.source = self.config.id.clone();
        msg.images = self.filter_allowed_images(msg.images);
        let rec = InboxMessageRecord {
            msg,
            conv_kind,
            conv_title: conv_title.into(),
            peer_id: peer_id.into(),
            received_at: self.clock.now_ms(),
        };
        self.open_write_store()?.upsert_inbox_message(&rec)
    }

    /// 标记一条已推送消息为已撤回。
    pub fn mark_recalled(&self, conv_id: &str, msg_id: &str) -> Result<bool> {
        let msg_ref = MsgRef::new(&self.config.id, conv_id, msg_id);
        self.open_write_store()?
            .mark_inbox_recalled(&msg_ref, self.clock.now_ms())
    }

    /// 按隐私策略清理过期缓存：默认保留 2 小时，开启诊断审计时保留 30 天。
    pub fn prune_expired(&self, audit_enabled: bool) -> Result<usize> {
        let ttl = if audit_enabled {
            AUDIT_RETENTION_MS
        } else {
            INBOX_DEFAULT_RETENTION_MS
        };
        let cutoff = self.clock.now_ms().saturating_sub(ttl);
        self.open_write_store()?
            .prune_inbox_messages(&self.config.id, cutoff)
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }
}

struct PushInboxSession {
    source_id: String,
    self_identity: SelfIdentity,
    allowed_roots: Vec<PathBuf>,
    store: AppStore,
}

impl SourceSession for PushInboxSession {
    fn me(&self) -> SelfIdentity {
        self.self_identity.clone()
    }

    fn conversations(&self) -> Result<Vec<ChatConversation>> {
        self.store.inbox_conversations(&self.source_id)
    }

    fn conversation(&self, conv_id: &str) -> Result<Option<ChatConversation>> {
        self.store.inbox_conversation(&self.source_id, conv_id)
    }

    fn fetch_since(&self, cursor_ms: i64, limit: usize) -> Result<Vec<ChatMessage>> {
        self.store.inbox_fetch_since(&self.source_id, cursor_ms, limit)
    }

    fn history(
        &self,
        conv_id: &str,
        since_ms: i64,
        until_ms: i64,
        limit: usize,
    ) -> Result<Vec<ChatMessage>> {
        self.store
            .inbox_history(&self.source_id, conv_id, since_ms, until_ms, limit)
    }

    fn recent_before(
        &self,
        conv_id: &str,
        before_or_at_ms: i64,
        window_ms: i64,
        limit: usize,
    ) -> Result<Vec<ChatMessage>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let since_ms = before_or_at_ms.saturating_sub(window_ms);
        let rows = self.store.inbox_history(
            &self.source_id,
            conv_id,
            since_ms,
            before_or_at_ms,
            limit.saturating_mul(2).max(16),
        )?;
        let mut filtered: Vec<ChatMessage> = rows
            .into_iter()
            .filter(|m| !m.is_system && (!m.text.trim().is_empty() || !m.images.is_empty()))
            .collect();
        if filtered.len() > limit {
            let start = filtered.len() - limit;
            filtered.drain(0..start);
        }
        Ok(filtered)
    }

    fn recalled(&self, refs: &[MsgRef]) -> Result<HashSet<MsgRef>> {
        self.store.inbox_recalled(&self.source_id, refs)
    }

    fn active_conversations_since(
        &self,
        since_ms: i64,
        include_bots: bool,
    ) -> Result<Vec<SourceConvActivity>> {
        self.store
            .inbox_active_conversations_since(&self.source_id, since_ms, include_bots)
    }

    fn messages_for_convs_in_range(
        &self,
        conv_ids: &[String],
        since_ms: i64,
        until_ms: i64,
    ) -> Result<HashMap<String, Vec<ChatMessage>>> {
        self.store.inbox_messages_for_convs_in_range(
            &self.source_id,
            conv_ids,
            since_ms,
            until_ms,
        )
    }

    fn stats(&self) -> Result<SourceStats> {
        self.store.inbox_stats(&self.source_id)
    }

    fn allowed_image_roots(&self) -> Vec<PathBuf> {
        self.allowed_roots.clone()
    }
}

impl ChatSource for PushInboxSource {
    fn id(&self) -> &str {
        &self.config.id
    }

    fn platform(&self) -> &str {
        &self.config.platform
    }

    fn platform_label(&self) -> &str {
        &self.config.platform_label
    }

    fn capabilities(&self) -> SourceCaps {
        SourceCaps {
            recall_lookup: true,
            history_query: true,
            images: !self.config.allowed_image_roots.is_empty(),
            mentions_me: true,
            quote_ref: true,
            participant_aliases: false,
        }
    }

    fn inspect_fingerprint(&self) -> Result<(SourceMeta, Option<String>)> {
        let store = self.open_read_store()?;
        let fp = store.inbox_watermark(&self.config.id)?;
        let meta = SourceMeta {
            configured: true,
            dir: None,
            version: Some("push".into()),
            uid: if self.config.self_identity.id.is_empty() {
                None
            } else {
                Some(self.config.self_identity.id.clone())
            },
        };
        Ok((meta, Some(fp)))
    }

    fn open(&self) -> Result<Box<dyn SourceSession + '_>> {
        let store = self.open_read_store()?;
        Ok(Box::new(PushInboxSession {
            source_id: self.config.id.clone(),
            self_identity: self.config.self_identity.clone(),
            allowed_roots: self.canonical_roots(),
            store,
        }))
    }

    fn allowed_image_roots(&self) -> Vec<PathBuf> {
        self.canonical_roots()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{chat::Mentions, clock::VirtualClock};

    #[test]
    fn push_inbox_source_enforces_image_roots_and_ttl() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("app.db");
        let allowed_dir = dir.path().join("media");
        let outside_dir = dir.path().join("outside");
        fs::create_dir_all(&allowed_dir).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();
        let ok_img = allowed_dir.join("shot.png");
        let bad_img = outside_dir.join("secret.png");
        fs::write(&ok_img, b"\x89PNG\r\n\x1a\n1234").unwrap();
        fs::write(&bad_img, b"\x89PNG\r\n\x1a\n9999").unwrap();

        let clock = Arc::new(VirtualClock::new(1_700_000_000_000));
        let _store = AppStore::open_with_clock(&db, clock.clone()).unwrap();
        let src = PushInboxSource::new(
            db,
            PushInboxConfig {
                id: "wechat:default".into(),
                platform: "wechat".into(),
                platform_label: "微信".into(),
                self_identity: SelfIdentity {
                    id: "wxid_me".into(),
                    names: vec!["我".into()],
                },
                allowed_image_roots: vec![allowed_dir],
            },
            clock.clone(),
        );

        let msg = ChatMessage {
            msg_ref: MsgRef::new("wechat:default", "room@chatroom", "wx_m1"),
            sender_id: "wxid_zhangsan".into(),
            sender_name: "张三".into(),
            sender_is_bot: false,
            created_at: clock.now_ms(),
            text: "帮忙看截图".into(),
            reply_body: "帮忙看截图".into(),
            quote: None,
            images: vec![
                ok_img.to_string_lossy().to_string(),
                bad_img.to_string_lossy().to_string(),
            ],
            mentions: Mentions {
                me: true,
                all: false,
                others: false,
            },
            is_mine: false,
            is_system: false,
            merge_bucket: 0,
        };
        src.push_message(msg, ConvKind::Group, "微信交付群", "")
            .unwrap();

        let sess = src.open().unwrap();
        let rows = sess.fetch_since(0, 100).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].images.len(), 1, "只允许保留白名单目录内的图片");
        assert!(rows[0].images[0].ends_with("shot.png"));
        drop(sess);

        // 推进 3 小时后按非审计 2h TTL 清理
        clock.advance_mins(180);
        assert_eq!(src.prune_expired(false).unwrap(), 1);
        let sess2 = src.open().unwrap();
        assert!(sess2.fetch_since(0, 100).unwrap().is_empty());
    }
}
