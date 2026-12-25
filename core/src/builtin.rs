//! 向后兼容门面：实际实现已拆分为 `crate::tools`（只读工作空间沙箱）与 `crate::inference`（模型协议与三阶段推理引擎）。

pub use crate::inference::{
    BuiltinEngine, CassetteEntry, ChatReply, ChatRequest, DEFAULT_PLATFORM_LABEL, DetectionOutcome,
    DetectionResult, FollowupSupervision, FollowupSupervisionContext, FollowupSupervisionOutcome,
    HISTORY_WINDOW_MS, HistoryMessage, InvestigateContext, InvestigateHooks, LlmProvider,
    MockLlmProvider, OpenAiCompatProvider, ReasoningEngine, RecentChatLine, RecordReplayProvider,
    RecordedRequest, SteerMessage, SteerState, TriageContext, TriageDecision, TriageOutcome,
    build_system_prompt, build_system_prompt_for_platform, build_system_prompt_with_options,
    build_user_prompt, fetch_models, heuristic_triage, is_obvious_chitchat, parse_output,
    parse_output_for_intent, probe_model, run_detection, run_detection_with_progress,
    run_detection_with_provider, run_detection_with_steer, run_detection_with_steer_and_roots,
    run_detection_with_trace, supervise_followup_with_provider, supervise_followup_with_trace,
    triage_message, triage_message_with_provider, triage_message_with_trace,
};
pub use crate::tools::{MultiToolBox, ToolBox, ToolBudget, tool_definitions, tool_definitions_for};
