#![allow(clippy::collapsible_if)]

pub mod builtin;
pub mod dingtalk;
pub mod error;
pub mod ingest;
pub mod model;
pub mod secrets;
pub mod service;
pub mod store;
pub mod updates;

pub use error::{CoreError, Result};
pub use model::{
    Binding, BindingInput, Bootstrap, ConversationInfo, ModelInfo, ModelProbe, ModelProbeInput,
    ModelSaveInput, NewTodo, Project, ProjectInput, RemoteModelInfo, Settings, SourceStatus,
    TaskMessage, Todo, ToolTraceEntry,
};
pub use service::Service;
