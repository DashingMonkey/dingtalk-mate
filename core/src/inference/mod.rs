//! 推理引擎模块：将底层模型传输 (`LlmProvider`) 与三阶段推理编排 (`ReasoningEngine`) 解耦。

pub mod investigator;
pub mod media;
pub mod prompts;
pub mod provider;
pub mod supervisor;
pub mod triage;

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::{
    error::Result,
    model::{ModelProbe, ModelSettings, RemoteModelInfo, TokenUsage, ToolTraceEntry},
};

pub use investigator::{
    InvestigateContext, InvestigateHooks, run_detection, run_detection_with_progress,
    run_detection_with_provider, run_detection_with_steer, run_detection_with_steer_and_roots,
    run_detection_with_trace,
};
pub use prompts::{
    build_system_prompt, build_system_prompt_for_platform, build_system_prompt_with_options,
    build_user_prompt, parse_output, parse_output_for_intent,
};
pub use provider::{
    CassetteEntry, ChatReply, ChatRequest, LlmProvider, MockLlmProvider, OpenAiCompatProvider,
    RecordReplayProvider, RecordedRequest, fetch_models, probe_model,
};
pub use supervisor::{
    FollowupSupervisionContext, supervise_followup_with_provider, supervise_followup_with_trace,
};
pub use triage::{
    HISTORY_WINDOW_MS, TriageContext, heuristic_triage, is_obvious_chitchat, triage_message,
    triage_message_with_provider, triage_message_with_trace,
};

pub const DEFAULT_PLATFORM_LABEL: &str = "钉钉";
pub(crate) const MAX_TOOL_CALLS_PER_ROUND: usize = 8;
pub(crate) const MAX_CONTEXT_CHARS: usize = 80_000;
pub(crate) const MAX_HTTP_RETRIES: u32 = 3;
pub(crate) const MAX_TRIAGE_RETRIES: u32 = 1;
pub(crate) const STAGE1_MAX_TOKENS: u32 = 1024;
pub(crate) const SUPERVISOR_MAX_TOKENS: u32 = 256;
pub(crate) const STAGE2_MAX_TOKENS: u32 = 8192;

/// 剥离 Qwen3 / DeepSeek-R1 等模型在输出前缀中夹带的 `<think>...</think>` 思维链块，
/// 避免思考过程里出现的花括号干扰 JSON 抽取。
pub(crate) fn strip_thinking_blocks(raw: &str) -> String {
    let mut rest = raw;
    let mut out = String::with_capacity(raw.len());
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(start) = lower.find("<think") else {
            out.push_str(rest);
            break;
        };
        let after_tag = &rest[start + 6..];
        if !after_tag.starts_with('>') && !after_tag.starts_with(|c: char| c.is_ascii_whitespace()) {
            out.push_str(&rest[..start + 6]);
            rest = after_tag;
            continue;
        }
        let Some(open_end_rel) = after_tag.find('>') else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let body_start = start + 6 + open_end_rel + 1;
        let lower_body = rest[body_start..].to_ascii_lowercase();
        if let Some(close_rel) = lower_body.find("</think>") {
            rest = &rest[body_start + close_rel + 8..];
        } else {
            // 未闭合的 <think> 直接截断其后内容
            break;
        }
    }
    out
}

fn extract_json_inner<T: serde::de::DeserializeOwned>(trimmed: &str) -> Option<T> {
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(parsed) = serde_json::from_str::<T>(trimmed) {
        return Some(parsed);
    }
    // 尝试提取 Markdown 围栏中的 JSON 块
    let mut cursor = trimmed;
    while let Some(pos) = cursor.find("```") {
        let rest = &cursor[pos + 3..];
        let body = rest.find('\n').map(|i| &rest[i + 1..]).unwrap_or(rest);
        if let Some(end) = body.find("```") {
            let candidate = body[..end].trim();
            if let Ok(parsed) = serde_json::from_str::<T>(candidate) {
                return Some(parsed);
            }
            cursor = &body[end + 3..];
        } else {
            break;
        }
    }
    // 逐个扫描字符串感知的平衡 `{ ... }` 对象（优先尝试靠后的完整对象，适配推理前缀含花括号的场景）
    let mut slices: Vec<&str> = Vec::new();
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let start = i;
            let mut depth = 0usize;
            let mut in_str = false;
            let mut escaped = false;
            let mut j = i;
            while j < bytes.len() {
                let b = bytes[j];
                if in_str {
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'"' {
                        in_str = false;
                    }
                } else {
                    match b {
                        b'"' => in_str = true,
                        b'{' => depth += 1,
                        b'}' => {
                            depth -= 1;
                            if depth == 0 {
                                slices.push(&trimmed[start..=j]);
                                i = j;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                j += 1;
            }
        }
        i += 1;
    }
    for slice in slices.into_iter().rev() {
        if let Ok(parsed) = serde_json::from_str::<T>(slice) {
            return Some(parsed);
        }
    }
    None
}

/// 从可能包含前后推理文字、`<think>` 块或 Markdown 代码围栏的模型输出中精确提取并反序列化 JSON 对象，
/// 使用字符串字面量感知的括号平衡扫描，避免被推理文本中的孤立 `{`/`}` 破坏。
pub(crate) fn extract_json_object<T: serde::de::DeserializeOwned>(raw: &str) -> Option<T> {
    let raw_trimmed = raw.trim();
    if raw_trimmed.is_empty() {
        return None;
    }
    // 优先直接解析完整 JSON，避免字段值内部包含字面量 `<think>` 时被误截断
    if let Ok(parsed) = serde_json::from_str::<T>(raw_trimmed) {
        return Some(parsed);
    }
    // 先剥离前置 `<think>...</think>` 再解析；若剥离后因字符串字段内字面量 `<think>` 被截断而失败，回退原始文本扫描
    let cleaned = strip_thinking_blocks(raw_trimmed);
    extract_json_inner(cleaned.trim()).or_else(|| extract_json_inner(raw_trimmed))
}

/// 传给分诊的会话历史消息（仅作上下文参考，不直接为旧消息重复建任务）。
#[derive(Debug, Clone)]
pub struct HistoryMessage {
    pub sender_name: String,
    pub is_mine: bool,
    pub text: String,
    pub created_at: i64,
}

/// 传给 Triage 的单条近期原始聊天记录（极简格式）。
#[derive(Debug, Clone)]
pub struct RecentChatLine {
    pub msg_time: i64,
    pub sender_name: String,
    pub is_mine: bool,
    pub text: String,
}

/// 运行中中途注入（OpenClaw `steer` 模式）的单条补充消息。
#[derive(Debug, Clone)]
pub struct SteerMessage {
    pub sender_name: String,
    pub msg_time: i64,
    pub content: String,
    pub images: Vec<String>,
}

/// 活跃分析任务的中途注入队列状态（由同一互斥锁保护 `accepting` 与 `queue`，杜绝竞态丢消息）。
#[derive(Debug)]
pub struct SteerState {
    pub accepting: bool,
    pub queue: Vec<SteerMessage>,
}

impl Default for SteerState {
    fn default() -> Self {
        Self {
            accepting: true,
            queue: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DetectionResult {
    pub report_md: String,
    pub reply_draft: String,
    pub sql_snippet: Option<String>,
    pub tool_trace: Vec<ToolTraceEntry>,
    /// 是否在分析过程中调用了 expand_projects 升级到全量项目库
    pub expanded: bool,
    /// 成功读取/搜索命中的结构化文件证据 `(project_name, relative_path)`，供扩库归并做准确证据校验
    pub accessed_files: Vec<(String, String)>,
}

/// 带审计轨迹的分析输出（无论成功、失败还是取消，都保留轮数、工具轨迹与原始返回）。
#[derive(Debug)]
pub struct DetectionOutcome {
    pub result: Result<DetectionResult>,
    pub rounds: u32,
    pub finish_reason: Option<String>,
    pub tool_trace: Vec<ToolTraceEntry>,
    pub expanded: bool,
    pub raw_output: String,
    pub usage: Option<TokenUsage>,
}

/// 带审计轨迹的分诊输出。
#[derive(Debug, Clone)]
pub struct TriageOutcome {
    pub decision: TriageDecision,
    /// rule_filter | ai_triage | heuristic_fallback
    pub stage: String,
    pub matched_rule: String,
    pub raw_response: String,
    pub duration_ms: i64,
    pub usage: Option<TokenUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TriageDecision {
    /// create | append | append_silent | stop_resolved | ignore | ignore_closed
    pub action: String,
    #[serde(default)]
    pub target_task_id: Option<String>,
    /// bug | field | feasibility | sql | general | chitchat
    #[serde(default = "default_intent")]
    pub intent: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub project_ids: Vec<String>,
    /// 仅提供关联项目时，模型判断关联项目都不相关、请求开放全量项目库
    #[serde(default)]
    pub need_fallback: bool,
    /// 当前消息是否依赖前文原始上下文（指代词/短回复/承接前文话题），为 true 时将短窗口一手前文直接交给任务分析模型
    #[serde(default)]
    pub needs_context: bool,
    /// 当前消息依赖前文时，由任务识别模型归纳的一句上下文摘要（辅助参考）
    #[serde(default)]
    pub context_summary: String,
    /// bound | fallback | unassigned
    #[serde(default = "default_bound")]
    pub routing_mode: String,
    #[serde(default)]
    pub routing_reason: String,
}

fn default_intent() -> String {
    "general".into()
}

fn default_bound() -> String {
    "bound".into()
}

/// 独立轻量 AI 后续交流裁判决策。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FollowupSupervision {
    pub action: String,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct FollowupSupervisionOutcome {
    pub decision: FollowupSupervision,
    pub raw_response: String,
    pub duration_ms: i64,
    pub usage: Option<TokenUsage>,
    pub fallback_used: bool,
}

/// 高层三阶段推理引擎抽象：将分诊、轻量裁判与多轮只读定位解耦于具体模型实现，
/// 支持替换为内置 OpenAI 兼容引擎、Mock/回放引擎或未来外部 Agent 引擎。
pub trait ReasoningEngine: Send + Sync {
    /// 校验当前配置是否满足开始监听/分析的 AI 就绪条件。
    fn is_ready(&self, settings: &ModelSettings, has_key: bool) -> bool;

    fn triage(
        &self,
        settings: &ModelSettings,
        api_key: &str,
        ctx: &TriageContext<'_>,
    ) -> TriageOutcome;

    fn supervise(
        &self,
        settings: &ModelSettings,
        api_key: &str,
        ctx: &FollowupSupervisionContext<'_>,
    ) -> FollowupSupervisionOutcome;

    fn investigate(
        &self,
        settings: &ModelSettings,
        api_key: &str,
        ctx: &InvestigateContext<'_>,
        hooks: &mut InvestigateHooks<'_>,
    ) -> DetectionOutcome;

    fn probe(&self, settings: &ModelSettings, api_key: &str) -> ModelProbe;
    fn fetch_models(&self, base_url: &str, api_key: &str) -> Result<Vec<RemoteModelInfo>>;
}

/// 默认内置只读推理引擎，通过注入 `LlmProvider` 支持真实 HTTP / Mock / 录制回放。
pub struct BuiltinEngine {
    provider: Arc<dyn LlmProvider>,
}

impl BuiltinEngine {
    pub fn new(provider: Arc<dyn LlmProvider>) -> Self {
        Self { provider }
    }

    pub fn openai_compat() -> Self {
        Self::new(Arc::new(OpenAiCompatProvider))
    }

    pub fn provider(&self) -> &Arc<dyn LlmProvider> {
        &self.provider
    }
}

impl ReasoningEngine for BuiltinEngine {
    fn is_ready(&self, settings: &ModelSettings, has_key: bool) -> bool {
        if !self.provider.requires_endpoint_config() {
            return true;
        }
        let base_url = settings.base_url.trim();
        let is_local = crate::model::is_loopback_base_url(base_url);
        !base_url.is_empty() && !settings.model.trim().is_empty() && (is_local || has_key)
    }

    fn triage(
        &self,
        settings: &ModelSettings,
        api_key: &str,
        ctx: &TriageContext<'_>,
    ) -> TriageOutcome {
        triage_message_with_provider(self.provider.as_ref(), settings, api_key, ctx)
    }

    fn supervise(
        &self,
        settings: &ModelSettings,
        api_key: &str,
        ctx: &FollowupSupervisionContext<'_>,
    ) -> FollowupSupervisionOutcome {
        supervise_followup_with_provider(self.provider.as_ref(), settings, api_key, ctx)
    }

    fn investigate(
        &self,
        settings: &ModelSettings,
        api_key: &str,
        ctx: &InvestigateContext<'_>,
        hooks: &mut InvestigateHooks<'_>,
    ) -> DetectionOutcome {
        run_detection_with_provider(self.provider.as_ref(), settings, api_key, ctx, hooks)
    }

    fn probe(&self, settings: &ModelSettings, api_key: &str) -> ModelProbe {
        self.provider.probe(settings, api_key)
    }

    fn fetch_models(&self, base_url: &str, api_key: &str) -> Result<Vec<RemoteModelInfo>> {
        self.provider.fetch_models(base_url, api_key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_json_object_strips_think_blocks_with_braces() {
        let raw = "<think>用户提到 {\"fake\": 1} 应该是 bug 吧</think>\n```json\n{\"action\":\"create\",\"intent\":\"bug\",\"title\":\"导出报错\",\"needsContext\":true}\n```";
        let parsed: TriageDecision = extract_json_object(raw).expect("should parse json after think");
        assert_eq!(parsed.action, "create");
        assert_eq!(parsed.intent, "bug");
        assert_eq!(parsed.title, "导出报错");
        assert!(parsed.needs_context);

        // 大小写混合及带属性的 <THINK> 也应正确剥离
        let raw_upper = "<THINK lang=\"zh\">推理 {x: y}</think>{\"action\":\"ignore\",\"intent\":\"chitchat\",\"title\":\"\"}";
        let parsed2: TriageDecision = extract_json_object(raw_upper).expect("should parse after upper think");
        assert_eq!(parsed2.action, "ignore");

        // 不应误伤 <thinker> 等非 think 标签，且合法 JSON 字段值中含字面量 <think> 也不得被截断
        let raw_non_think = "{\"action\":\"create\",\"intent\":\"general\",\"title\":\"<thinker>组件报错\"}";
        let parsed3: TriageDecision = extract_json_object(raw_non_think).expect("should keep <thinker>");
        assert_eq!(parsed3.title, "<thinker>组件报错");

        let raw_literal_think = "{\"action\":\"create\",\"intent\":\"bug\",\"title\":\"修复 <think> 标签解析异常\"}";
        let parsed4: TriageDecision = extract_json_object(raw_literal_think)
            .expect("valid json with literal <think> in string value must not be truncated");
        assert_eq!(parsed4.title, "修复 <think> 标签解析异常");

        let fenced_literal_think = "```json\n{\"action\":\"create\",\"intent\":\"bug\",\"title\":\"修复 <think> 围栏解析\"}\n```";
        let parsed5: TriageDecision = extract_json_object(fenced_literal_think)
            .expect("fenced json with literal <think> in string value must still parse");
        assert_eq!(parsed5.title, "修复 <think> 围栏解析");
    }
}
