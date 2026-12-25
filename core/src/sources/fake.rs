//! 内存级可编程聊天数据源（`FakeSource`）：
//! 零磁盘加密库与零网络依赖，用于契约测试、多数据源并发测试及未来聊天模拟器驱动。

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::PathBuf,
    sync::RwLock,
};

use crate::{
    chat::{
        ChatConversation, ChatMessage, ChatSource, LatestImagesBatch, MsgRef, SelfIdentity,
        SourceCaps, SourceConvActivity, SourceMeta, SourceSession, SourceStats,
    },
    error::Result,
};

struct FakeState {
    conversations: HashMap<String, ChatConversation>,
    messages: Vec<ChatMessage>,
    recalled: HashSet<MsgRef>,
    participant_aliases: Vec<Vec<String>>,
    revision: u64,
}

/// 线程安全的内存 `ChatSource` 实现，支持动态推入消息、撤回、多会话与图片白名单校验。
pub struct FakeSource {
    id: String,
    platform: String,
    platform_label: String,
    self_identity: SelfIdentity,
    caps: SourceCaps,
    allowed_image_roots: Vec<PathBuf>,
    state: RwLock<FakeState>,
}

impl FakeSource {
    pub fn new(
        id: impl Into<String>,
        platform: impl Into<String>,
        platform_label: impl Into<String>,
        self_identity: SelfIdentity,
    ) -> Self {
        Self {
            id: id.into(),
            platform: platform.into(),
            platform_label: platform_label.into(),
            self_identity,
            caps: SourceCaps {
                recall_lookup: true,
                history_query: true,
                images: true,
                mentions_me: true,
                quote_ref: true,
                participant_aliases: true,
            },
            allowed_image_roots: Vec::new(),
            state: RwLock::new(FakeState {
                conversations: HashMap::new(),
                messages: Vec::new(),
                recalled: HashSet::new(),
                participant_aliases: Vec::new(),
                revision: 0,
            }),
        }
    }

    pub fn with_allowed_image_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.allowed_image_roots = roots;
        self
    }

    pub fn with_caps(mut self, caps: SourceCaps) -> Self {
        self.caps = caps;
        self
    }

    fn canonical_roots(&self) -> Vec<PathBuf> {
        self.allowed_image_roots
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

    pub fn add_conversation(&self, mut conv: ChatConversation) {
        conv.source = self.id.clone();
        let mut st = self.state.write().unwrap_or_else(|p| p.into_inner());
        st.conversations.insert(conv.conv_id.clone(), conv);
        st.revision = st.revision.saturating_add(1);
    }

    pub fn push_message(&self, mut msg: ChatMessage) {
        msg.msg_ref.source = self.id.clone();
        msg.images = self.filter_allowed_images(msg.images);
        let mut st = self.state.write().unwrap_or_else(|p| p.into_inner());
        if let Some(conv) = st.conversations.get_mut(&msg.msg_ref.conv_id) {
            conv.last_active = conv.last_active.max(msg.created_at);
        }
        if let Some(existing) = st.messages.iter_mut().find(|m| m.msg_ref == msg.msg_ref) {
            *existing = msg;
        } else {
            st.messages.push(msg);
            st.messages.sort_by(|a, b| {
                a.created_at
                    .cmp(&b.created_at)
                    .then(a.msg_id().cmp(b.msg_id()))
            });
        }
        st.revision = st.revision.saturating_add(1);
    }

    pub fn recall(&self, conv_id: &str, msg_id: &str) {
        let msg_ref = MsgRef::new(&self.id, conv_id, msg_id);
        let mut st = self.state.write().unwrap_or_else(|p| p.into_inner());
        st.recalled.insert(msg_ref);
        st.revision = st.revision.saturating_add(1);
    }

    pub fn set_participant_aliases(&self, groups: Vec<Vec<String>>) {
        let mut st = self.state.write().unwrap_or_else(|p| p.into_inner());
        st.participant_aliases = groups;
    }
}

struct FakeSession {
    source_id: String,
    self_identity: SelfIdentity,
    allowed_roots: Vec<PathBuf>,
    conversations: HashMap<String, ChatConversation>,
    messages: Vec<ChatMessage>,
    recalled: HashSet<MsgRef>,
    participant_aliases: Vec<Vec<String>>,
}

impl SourceSession for FakeSession {
    fn me(&self) -> SelfIdentity {
        self.self_identity.clone()
    }

    fn conversations(&self) -> Result<Vec<ChatConversation>> {
        let mut out: Vec<ChatConversation> = self.conversations.values().cloned().collect();
        out.sort_by(|a, b| {
            b.last_active
                .cmp(&a.last_active)
                .then(a.conv_id.cmp(&b.conv_id))
        });
        Ok(out)
    }

    fn conversation(&self, conv_id: &str) -> Result<Option<ChatConversation>> {
        Ok(self.conversations.get(conv_id).cloned())
    }

    fn fetch_since(&self, cursor_ms: i64, limit: usize) -> Result<Vec<ChatMessage>> {
        let mut out: Vec<ChatMessage> = self
            .messages
            .iter()
            .filter(|m| m.created_at >= cursor_ms && !self.recalled.contains(&m.msg_ref))
            .cloned()
            .collect();
        if limit > 0 && out.len() > limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    fn history(
        &self,
        conv_id: &str,
        since_ms: i64,
        until_ms: i64,
        limit: usize,
    ) -> Result<Vec<ChatMessage>> {
        let mut out: Vec<ChatMessage> = self
            .messages
            .iter()
            .filter(|m| {
                m.conv_id() == conv_id
                    && m.created_at >= since_ms
                    && m.created_at <= until_ms
                    && !self.recalled.contains(&m.msg_ref)
            })
            .cloned()
            .collect();
        if limit > 0 && out.len() > limit {
            let start = out.len() - limit;
            out.drain(0..start);
        }
        Ok(out)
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
        let mut out: Vec<ChatMessage> = self
            .messages
            .iter()
            .filter(|m| {
                m.conv_id() == conv_id
                    && m.created_at >= since_ms
                    && m.created_at <= before_or_at_ms
                    && !self.recalled.contains(&m.msg_ref)
                    && !m.is_system
                    && (!m.text.trim().is_empty() || !m.images.is_empty())
            })
            .cloned()
            .collect();
        if out.len() > limit {
            let start = out.len() - limit;
            out.drain(0..start);
        }
        Ok(out)
    }

    fn recalled(&self, refs: &[MsgRef]) -> Result<HashSet<MsgRef>> {
        Ok(refs
            .iter()
            .filter(|r| self.recalled.contains(*r))
            .cloned()
            .collect())
    }

    fn latest_images_for(
        &self,
        candidates: &[(MsgRef, Vec<String>)],
    ) -> Result<LatestImagesBatch> {
        let wanted: HashSet<&MsgRef> = candidates.iter().map(|(r, _)| r).collect();
        let mut images = HashMap::new();
        for m in &self.messages {
            if wanted.contains(&m.msg_ref)
                && !self.recalled.contains(&m.msg_ref)
                && !m.images.is_empty()
            {
                images.insert(m.msg_ref.clone(), m.images.clone());
            }
        }
        Ok(LatestImagesBatch {
            images,
            has_unready_files: false,
        })
    }

    fn participant_aliases(&self, _user_ids: &HashSet<String>) -> Vec<Vec<String>> {
        self.participant_aliases.clone()
    }

    fn active_conversations_since(
        &self,
        since_ms: i64,
        include_bots: bool,
    ) -> Result<Vec<SourceConvActivity>> {
        let mut by_conv: HashMap<&str, (i64, i64, i64)> = HashMap::new();
        for m in &self.messages {
            if m.created_at < since_ms
                || self.recalled.contains(&m.msg_ref)
                || m.is_system
                || (!include_bots && m.sender_is_bot)
            {
                continue;
            }
            let entry = by_conv.entry(m.conv_id()).or_insert((0, 0, 0));
            entry.0 += 1;
            if m.is_mine {
                entry.1 += 1;
            }
            entry.2 = entry.2.max(m.created_at);
        }
        let mut out = Vec::new();
        for (cid, (msg_cnt, my_cnt, last_at)) in by_conv {
            if let Some(conv) = self.conversations.get(cid) {
                if !include_bots && conv.is_bot {
                    continue;
                }
                out.push(SourceConvActivity {
                    source: self.source_id.clone(),
                    conv_id: conv.conv_id.clone(),
                    kind: conv.kind,
                    title: conv.title.clone(),
                    peer_id: conv.peer_id.clone(),
                    message_count: msg_cnt,
                    my_message_count: my_cnt,
                    last_message_at: last_at,
                });
            }
        }
        out.sort_by_key(|a| std::cmp::Reverse(a.last_message_at));
        Ok(out)
    }

    fn messages_for_convs_in_range(
        &self,
        conv_ids: &[String],
        since_ms: i64,
        until_ms: i64,
    ) -> Result<HashMap<String, Vec<ChatMessage>>> {
        let wanted: HashSet<&str> = conv_ids.iter().map(String::as_str).collect();
        let mut map: HashMap<String, Vec<ChatMessage>> = HashMap::new();
        for m in &self.messages {
            if wanted.contains(m.conv_id())
                && m.created_at >= since_ms
                && m.created_at <= until_ms
                && !self.recalled.contains(&m.msg_ref)
            {
                map.entry(m.conv_id().to_string())
                    .or_default()
                    .push(m.clone());
            }
        }
        Ok(map)
    }

    fn stats(&self) -> Result<SourceStats> {
        let mut count = 0i64;
        let mut latest = 0i64;
        for m in &self.messages {
            if !self.recalled.contains(&m.msg_ref) {
                count += 1;
                latest = latest.max(m.created_at);
            }
        }
        Ok(SourceStats {
            message_count: count,
            latest_message_at: latest,
        })
    }

    fn allowed_image_roots(&self) -> Vec<PathBuf> {
        self.allowed_roots.clone()
    }
}

impl ChatSource for FakeSource {
    fn id(&self) -> &str {
        &self.id
    }

    fn platform(&self) -> &str {
        &self.platform
    }

    fn platform_label(&self) -> &str {
        &self.platform_label
    }

    fn capabilities(&self) -> SourceCaps {
        self.caps
    }

    fn inspect_fingerprint(&self) -> Result<(SourceMeta, Option<String>)> {
        let st = self.state.read().unwrap_or_else(|p| p.into_inner());
        let meta = SourceMeta {
            configured: true,
            dir: None,
            version: Some("fake".into()),
            uid: if self.self_identity.id.is_empty() {
                None
            } else {
                Some(self.self_identity.id.clone())
            },
        };
        Ok((meta, Some(format!("rev:{}", st.revision))))
    }

    fn open(&self) -> Result<Box<dyn SourceSession + '_>> {
        let st = self.state.read().unwrap_or_else(|p| p.into_inner());
        Ok(Box::new(FakeSession {
            source_id: self.id.clone(),
            self_identity: self.self_identity.clone(),
            allowed_roots: self.canonical_roots(),
            conversations: st.conversations.clone(),
            messages: st.messages.clone(),
            recalled: st.recalled.clone(),
            participant_aliases: st.participant_aliases.clone(),
        }))
    }

    fn allowed_image_roots(&self) -> Vec<PathBuf> {
        self.canonical_roots()
    }
}
