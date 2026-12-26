//! 平台无关的聊天领域模型、数据源契约与多源调度中心。

pub mod hub;
pub mod model;
pub mod source;

pub use hub::{
    SourceHub, cursor_floor_meta_key, cursor_meta_key, fingerprint_meta_key, resolved_meta_key,
    self_names_meta_key, status_meta_key,
};
pub use model::{
    ChatConversation, ChatMessage, ConvKind, DEFAULT_DINGTALK_SOURCE_ID, Mentions, MsgRef,
    QuoteRef, SelfIdentity,
};
pub use source::{
    ChatSource, LatestImagesBatch, SourceCaps, SourceConfig, SourceConvActivity, SourceMeta,
    SourceSession, SourceStats,
};
