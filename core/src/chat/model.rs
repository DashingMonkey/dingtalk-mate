//! 平台无关的聊天领域类型：统一采用字符串 ID 与显式结构化引用/@ 标记。

use serde::{Deserialize, Serialize};

use crate::model::ConversationInfo;

/// 默认本机钉钉数据源实例 ID。
pub const DEFAULT_DINGTALK_SOURCE_ID: &str = "dingtalk:main";

/// 全局唯一的消息引用（禁止从拼接字符串反解析 ID）。
#[derive(Debug, Clone, Hash, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MsgRef {
    /// 数据源实例 ID，如 `dingtalk:main`、`wechat:default`、`sim:local`。
    pub source: String,
    /// 平台会话 ID。
    pub conv_id: String,
    /// 平台消息 ID（统一字符串，兼容钉钉数字、微信/飞书/Slack 字符串 ID）。
    pub msg_id: String,
}

impl MsgRef {
    pub fn new(
        source: impl Into<String>,
        conv_id: impl Into<String>,
        msg_id: impl Into<String>,
    ) -> Self {
        Self {
            source: source.into(),
            conv_id: conv_id.into(),
            msg_id: msg_id.into(),
        }
    }

    /// 仅供展示或兼容旧前端 `msgKey` 字段使用；核心业务逻辑禁止反解析此字符串。
    pub fn display_key(&self) -> String {
        if self.source == DEFAULT_DINGTALK_SOURCE_ID {
            format!("{}:{}", self.conv_id, self.msg_id)
        } else {
            format!("{}|{}|{}", self.source, self.conv_id, self.msg_id)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConvKind {
    Group,
    #[serde(rename = "single", alias = "direct")]
    Direct,
}

impl ConvKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Group => "group",
            Self::Direct => "single",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        if raw.eq_ignore_ascii_case("single") || raw.eq_ignore_ascii_case("direct") {
            Self::Direct
        } else {
            Self::Group
        }
    }
}

/// 结构化引用信息（由各平台适配器从各自原生格式归一化而来）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuoteRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_name: Option<String>,
    #[serde(default)]
    pub text: String,
}

/// 结构化 @ 提醒标记。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Mentions {
    pub me: bool,
    pub all: bool,
    /// 是否明确 @了除本人与 @所有人 之外的其他同事（用于群聊 followup 防串台）。
    pub others: bool,
}

/// 平台无关的会话实体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatConversation {
    pub source: String,
    pub conv_id: String,
    pub kind: ConvKind,
    pub title: String,
    /// 单聊时的对方原始昵称/花名（与姓名/备注不同时用于名称旁辅助展示和搜索）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub nick_name: String,
    /// 单聊时的对方用户 ID（群聊为空）。
    #[serde(default)]
    pub peer_id: String,
    pub member_count: i64,
    pub last_active: i64,
    #[serde(default)]
    pub is_bot: bool,
}

impl ChatConversation {
    pub fn to_conversation_info(&self) -> ConversationInfo {
        ConversationInfo {
            source: self.source.clone(),
            cid: self.conv_id.clone(),
            conv_type: self.kind.as_str().to_string(),
            title: self.title.clone(),
            nick_name: self.nick_name.clone(),
            other_uid: self.peer_id.clone(),
            member_count: self.member_count,
            last_modify: self.last_active,
        }
    }
}

/// 平台无关的归一化聊天消息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    pub msg_ref: MsgRef,
    pub sender_id: String,
    pub sender_name: String,
    pub sender_is_bot: bool,
    pub created_at: i64,
    /// 完整可读文本（适配器已渲染 @ 名称与附件文件名提示）。
    pub text: String,
    /// 剥离平台引用前缀后的实际回复正文（由适配器提前归一化，分诊层不再猜文本格式）。
    pub reply_body: String,
    /// 结构化引用信息。
    pub quote: Option<QuoteRef>,
    /// 本机可读图片绝对路径（必须受适配器 `allowed_image_roots` 约束）。
    pub images: Vec<String>,
    pub mentions: Mentions,
    pub is_mine: bool,
    pub is_system: bool,
    /// 平台合批分桶标签：相同分桶且引用目标一致的连续消息才能合批（如钉钉 1200 富文本引用与普通文本分桶隔离）。
    pub merge_bucket: u8,
}

impl ChatMessage {
    pub fn conv_id(&self) -> &str {
        &self.msg_ref.conv_id
    }

    pub fn msg_id(&self) -> &str {
        &self.msg_ref.msg_id
    }

    pub fn source(&self) -> &str {
        &self.msg_ref.source
    }

    pub fn quote_msg_id(&self) -> Option<&str> {
        self.quote.as_ref().and_then(|q| q.msg_id.as_deref())
    }

    pub fn quoted_text(&self) -> &str {
        self.quote.as_ref().map(|q| q.text.as_str()).unwrap_or("")
    }

    pub fn effective_reply_body(&self) -> &str {
        if self.reply_body.is_empty() && self.quote.is_none() {
            self.text.trim()
        } else {
            self.reply_body.trim()
        }
    }
}

/// 当前登录账号身份信息（供我方判定、引用匹配与审计脱敏）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelfIdentity {
    pub id: String,
    #[serde(default)]
    pub names: Vec<String>,
}
