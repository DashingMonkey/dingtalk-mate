#![allow(clippy::collapsible_if)]

pub mod audit;
pub mod builtin;
pub mod chat;
pub mod clock;
pub mod error;
pub mod inference;
pub mod ingest;
pub mod model;
pub mod pipeline;
pub mod secrets;
pub mod service;
pub mod sources;
pub mod store;
pub mod tools;
pub mod updates;

#[cfg(feature = "source-dingtalk")]
pub use sources::dingtalk;

pub use chat::{
    ChatConversation, ChatMessage, ChatSource, ConvKind, DEFAULT_DINGTALK_SOURCE_ID, Mentions,
    MsgRef, QuoteRef, SelfIdentity, SourceCaps, SourceConfig, SourceConvActivity, SourceHub,
    SourceMeta, SourceSession, SourceStats,
};
pub use clock::{Clock, SystemClock, VirtualClock};
pub use error::{CoreError, Result};
pub use inference::{
    BuiltinEngine, LlmProvider, MockLlmProvider, OpenAiCompatProvider, ReasoningEngine,
    RecordReplayProvider,
};
pub use model::{
    AuditConversationSummary, AuditExportInput, AuditExportResult, AuditExportTarget, AuditStats,
    AuditTodoExportInput, Binding, BindingInput, Bootstrap, ConversationInfo, DetectionRunEntry,
    ModelInfo, ModelProbe, ModelProbeInput, ModelSaveInput, NewTodo, Project, ProjectInput,
    RemoteModelInfo, Settings, SourceStatus, TaskMessage, Todo, TodoImageData, TokenUsage,
    ToolTraceEntry, TriageLogEntry,
};
pub use service::Service;
