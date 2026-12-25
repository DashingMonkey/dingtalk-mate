//! 具体聊天平台数据源实现（按模块与 Cargo feature 隔离）。

#[cfg(feature = "source-dingtalk")]
pub mod dingtalk;
pub mod fake;
pub mod push_inbox;

pub use fake::FakeSource;
pub use push_inbox::{PushInboxConfig, PushInboxSource};
