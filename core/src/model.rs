use serde::{Deserialize, Serialize};

pub const THEMES: [&str; 3] = ["system", "light", "dark"];
pub const ACCENTS: [&str; 4] = ["jade", "amber", "slate", "rose"];
pub const THINKING_MODES: [&str; 6] = ["default", "disabled", "enabled", "low", "medium", "high"];
pub const INTENTS: [&str; 6] = ["bug", "field", "feasibility", "sql", "general", "chitchat"];

/// 应用设置（对应 `settings` 表里的 JSON）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    /// system | light | dark
    pub theme: String,
    /// jade | amber | slate | rose
    pub accent: String,
    /// 空 = 自动发现钉钉账号目录
    pub dingtalk_dir: String,
    /// 空 = 自动从日志解析真实 UID
    pub uid: String,
    pub poll_interval_secs: u64,
    /// 未命中群/人关联项目时，允许 AI 看到全量项目库做兜底路由
    #[serde(default = "default_true")]
    pub fallback_all_projects: bool,
    /// 允许 AI 将同一会话/联系人的后续相关讨论自动归并到已有未完成任务
    #[serde(default = "default_true")]
    pub auto_merge_followups: bool,
    /// 自动过滤寒暄/确认类非任务消息
    #[serde(default = "default_true")]
    pub filter_chitchat: bool,
    /// 关闭窗口时最小化到系统托盘保持后台监听
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,
    /// 高级选项：开启本地诊断审计（记录规则拦截、AI 分诊与原版回复快照，并显示复盘导出入口）
    #[serde(default)]
    pub audit_enabled: bool,
}

fn default_true() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: "system".into(),
            accent: "jade".into(),
            dingtalk_dir: String::new(),
            uid: String::new(),
            poll_interval_secs: 5,
            fallback_all_projects: true,
            auto_merge_followups: true,
            filter_chitchat: true,
            minimize_to_tray: true,
            audit_enabled: false,
        }
    }
}

impl Settings {
    /// 收敛取值，避免前端/配置文件写入越界值。
    pub fn sanitized(mut self) -> Self {
        if !THEMES.contains(&self.theme.as_str()) {
            self.theme = "system".into();
        }
        if !ACCENTS.contains(&self.accent.as_str()) {
            self.accent = "jade".into();
        }
        self.poll_interval_secs = self.poll_interval_secs.clamp(3, 120);
        self.dingtalk_dir = self.dingtalk_dir.trim().to_string();
        self.uid = self.uid.trim().to_string();
        self
    }
}

/// 单次分析的工具调用轮数上限（对齐 Collate，固定不可配置）。
pub const FIXED_MAX_ROUNDS: u32 = 48;

/// 内置只读模型的连接配置（参考 Collate Provider 配置；API Key 单独加密存本地凭据库）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelSettings {
    /// deepseek | glm | dashscope | volcengine | gemini | openai | ollama | compatible
    #[serde(default = "default_preset")]
    pub preset_id: String,
    pub base_url: String,
    pub model: String,
    /// default | disabled | enabled | low | medium | high
    #[serde(default = "default_thinking")]
    pub thinking: String,
    pub max_rounds: u32,
    pub timeout_secs: u64,
}

fn default_preset() -> String {
    "deepseek".into()
}

fn default_thinking() -> String {
    "default".into()
}

impl Default for ModelSettings {
    fn default() -> Self {
        Self {
            preset_id: "deepseek".into(),
            base_url: "https://api.deepseek.com".into(),
            model: "deepseek-flash".into(),
            thinking: "default".into(),
            max_rounds: FIXED_MAX_ROUNDS,
            timeout_secs: 120,
        }
    }
}

/// 规范化 OpenAI 兼容接口 Base URL：去除结尾 `/` 与误粘贴的 `/chat/completions`，
/// 后端请求时统一再拼一次 `/chat/completions`。
pub fn normalize_base_url(raw: &str) -> String {
    let mut url = raw.trim().trim_end_matches('/').to_string();
    loop {
        let lower = url.to_ascii_lowercase();
        if let Some(prefix) = lower.strip_suffix("/chat/completions") {
            let cut = prefix.len();
            url.truncate(cut);
            url = url.trim_end_matches('/').to_string();
        } else {
            break;
        }
    }
    url
}

/// 严格按 URL host 判断是否为本机回环地址（localhost / 127.x.x.x / [::1]），
/// 避免 `localhost.evil.com` 子串绕过并兼容 IPv6 回环地址。
pub fn is_loopback_base_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(trimmed) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    bare.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

impl ModelSettings {
    pub fn sanitized(mut self) -> Self {
        self.preset_id = self.preset_id.trim().to_lowercase();
        if self.preset_id.is_empty() {
            self.preset_id = "compatible".into();
        }
        self.base_url = normalize_base_url(&self.base_url);
        // 核对 preset_id 与 base_url 域名是否一致，避免旧配置默认 deepseek 误套用方言
        let url_lower = self.base_url.to_ascii_lowercase();
        if !url_lower.is_empty() {
            let domain_matches = match self.preset_id.as_str() {
                "deepseek" => url_lower.contains("deepseek.com"),
                "glm" => url_lower.contains("bigmodel.cn") || url_lower.contains("z.ai"),
                "dashscope" => url_lower.contains("dashscope"),
                "volcengine" => url_lower.contains("volces.com"),
                "gemini" => url_lower.contains("generativelanguage.googleapis.com"),
                "openai" => url_lower.contains("api.openai.com"),
                "ollama" => is_loopback_base_url(&self.base_url),
                _ => true,
            };
            if !domain_matches {
                self.preset_id = "compatible".into();
            }
        }
        self.model = self.model.trim().to_string();
        if !THINKING_MODES.contains(&self.thinking.as_str()) {
            self.thinking = "default".into();
        }
        // 固定 48 轮，不允许通过配置修改
        self.max_rounds = FIXED_MAX_ROUNDS;
        self.timeout_secs = self.timeout_secs.clamp(15, 600);
        self
    }
}

/// 回传给前端的模型配置（只告诉有没有 Key，绝不回传 Key 本身）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelInfo {
    pub preset_id: String,
    pub base_url: String,
    pub model: String,
    pub thinking: String,
    pub max_rounds: u32,
    pub timeout_secs: u64,
    pub has_key: bool,
    /// 当前配置的 API 地址是否要求提供 API Key（与后端就绪校验完全同源）
    pub requires_key: bool,
}

impl ModelInfo {
    pub fn new(settings: &ModelSettings, has_key: bool) -> Self {
        Self {
            preset_id: settings.preset_id.clone(),
            base_url: settings.base_url.clone(),
            model: settings.model.clone(),
            thinking: settings.thinking.clone(),
            max_rounds: settings.max_rounds,
            timeout_secs: settings.timeout_secs,
            has_key,
            requires_key: !is_loopback_base_url(&settings.base_url),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSaveInput {
    #[serde(default)]
    pub preset_id: Option<String>,
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// 留空/省略表示不修改已保存的 Key
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_key: bool,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ModelProbeInput {
    #[serde(default)]
    pub preset_id: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub api_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelProbe {
    pub ok: bool,
    pub message: String,
    pub latency_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteModelInfo {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
}

/// 项目资产：名称、别名、备注、本地文件地址。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub path: String,
    #[serde(default)]
    pub notes: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectInput {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub path: String,
    #[serde(default)]
    pub notes: String,
}

/// 群聊/联系人 ↔ 项目的多对多关联。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Binding {
    pub id: String,
    /// group | direct
    pub kind: String,
    /// 会话 cid 或对方 uid
    pub target_id: String,
    pub target_name: String,
    #[serde(default)]
    pub project_ids: Vec<String>,
    /// 由「完成/复制答案」自动沉淀的关联项目 ID（手动编辑保存后保留来源标记）
    #[serde(default)]
    pub auto_project_ids: Vec<String>,
    /// 该会话专属的补充说明（如指定分支、客户环境等）
    #[serde(default)]
    pub hint: String,
    pub enabled: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BindingInput {
    #[serde(default)]
    pub id: Option<String>,
    pub kind: String,
    pub target_id: String,
    pub target_name: String,
    #[serde(default)]
    pub project_ids: Vec<String>,
    #[serde(default)]
    pub hint: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConversationInfo {
    pub cid: String,
    #[serde(rename = "type")]
    pub conv_type: String,
    pub title: String,
    pub other_uid: String,
    pub member_count: i64,
    pub last_modify: i64,
}

/// 归属在某个任务时间线下的单条钉钉消息。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TaskMessage {
    pub id: String,
    pub task_id: String,
    pub msg_key: String,
    pub sender_id: i64,
    pub sender_name: String,
    pub is_mine: bool,
    pub content: String,
    /// 该条消息附带的本地图片绝对路径（供多模态模型读取）
    #[serde(default)]
    pub images: Vec<String>,
    pub msg_time: i64,
    pub auto_merged: bool,
}

/// AI 只读工具调用轨迹条目。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ToolTraceEntry {
    pub tool: String,
    pub project: String,
    pub args: String,
    pub result_summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Todo {
    pub id: String,
    pub msg_key: String,
    pub msg_id: i64,
    pub cid: String,
    pub conv_type: String,
    pub conv_title: String,
    pub sender_id: i64,
    pub sender_name: String,
    /// AI 归纳的任务标题
    pub title: String,
    /// bug | field | feasibility | sql | general | chitchat
    pub intent: String,
    /// 主项目路径（兼容旧字段与快速打开目录）
    pub project_path: String,
    /// 命中的所有项目 ID
    #[serde(default)]
    pub project_ids: Vec<String>,
    /// bound | fallback
    pub routing_mode: String,
    /// AI 路由/归并理由
    pub routing_reason: String,
    pub content: String,
    /// 触发本任务的原始消息图片本地路径
    #[serde(default)]
    pub images: Vec<String>,
    pub msg_time: i64,
    /// mention | direct | mention_all | followup
    pub trigger: String,
    /// pending | detecting | reviewing | failed | stopped | done | voided | ignored
    pub status: String,
    pub error: Option<String>,
    pub report_md: Option<String>,
    pub reply_draft: Option<String>,
    pub sql_snippet: Option<String>,
    #[serde(default)]
    pub tool_trace: Vec<ToolTraceEntry>,
    #[serde(default)]
    pub messages: Vec<TaskMessage>,
    pub duration_ms: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    pub copied_at: Option<i64>,
    pub completed_at: Option<i64>,
    #[serde(default)]
    pub custom_prompt: String,
    /// 分诊 AI 根据最近会话历史生成的上下文摘要（用于分析时理解指代与短消息）
    #[serde(default)]
    pub context_summary: String,
}

/// 新建待办的内部入参。
#[derive(Debug, Clone)]
pub struct NewTodo {
    pub msg_key: String,
    pub msg_id: i64,
    pub cid: String,
    pub conv_type: String,
    pub conv_title: String,
    pub sender_id: i64,
    pub sender_name: String,
    pub title: String,
    pub intent: String,
    pub project_path: String,
    pub project_ids: Vec<String>,
    pub routing_mode: String,
    pub routing_reason: String,
    pub content: String,
    pub images: Vec<String>,
    pub msg_time: i64,
    pub trigger: String,
    pub created_at: i64,
    pub custom_prompt: String,
    pub context_summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SourceStatus {
    pub configured: bool,
    pub dir: Option<String>,
    pub version: Option<String>,
    pub uid: Option<String>,
    pub ok: bool,
    pub error: Option<String>,
    /// 未添加项目或未配置 AI 引擎时暂停监听（不读取聊天记录、不建任务）
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub pause_reason: Option<String>,
    pub last_sync_at: Option<i64>,
    pub last_sync_error: Option<String>,
    pub conversation_count: i64,
    pub message_count: i64,
    pub latest_message_at: Option<i64>,
    pub cursor_ms: Option<i64>,
    pub fingerprint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bootstrap {
    pub settings: Settings,
    pub projects: Vec<Project>,
    pub bindings: Vec<Binding>,
    pub todos: Vec<Todo>,
    pub conversations: Vec<ConversationInfo>,
    pub source: SourceStatus,
    pub model: ModelInfo,
    pub cursor_ms: Option<i64>,
    pub app_version: String,
}

pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 审计日志保留天数（与批量导出近 30 天窗口一致）。
pub const AUDIT_RETENTION_DAYS: i64 = 30;
pub const AUDIT_RETENTION_MS: i64 = AUDIT_RETENTION_DAYS * 24 * 60 * 60 * 1000;

/// 入站消息的规则判定 / AI 分诊审计流水（仅在开启诊断审计时写入）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TriageLogEntry {
    pub id: String,
    pub cid: String,
    pub conv_type: String,
    pub conv_title: String,
    pub sender_id: i64,
    pub sender_name: String,
    #[serde(default)]
    pub msg_keys: Vec<String>,
    pub first_msg_time: i64,
    pub last_msg_time: i64,
    pub content: String,
    pub image_count: i64,
    pub mentions_me: bool,
    pub mentions_all: bool,
    pub quote_mid: Option<i64>,
    pub trigger: String,
    pub is_outbound_reply: bool,
    /// fast_path | rule_filter | ai_triage | heuristic_fallback
    pub stage: String,
    /// create | append | append_closed | ignore | ignore_closed | skip
    pub outcome: String,
    pub matched_rule: String,
    pub target_todo_id: Option<String>,
    pub model: String,
    pub raw_response: String,
    pub decision_json: String,
    pub duration_ms: i64,
    pub created_at: i64,
}

/// AI 只读分析的单次运行不可变快照（不被重新分析或人工编辑草稿覆盖）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DetectionRunEntry {
    pub id: String,
    pub todo_id: String,
    pub run_seq: i64,
    pub model: String,
    pub thinking: String,
    #[serde(default)]
    pub project_ids: Vec<String>,
    #[serde(default)]
    pub project_names: Vec<String>,
    pub allow_expand: bool,
    pub expanded: bool,
    pub rounds: i64,
    pub finish_reason: Option<String>,
    /// ok | failed | cancelled
    pub status: String,
    pub duration_ms: i64,
    #[serde(default)]
    pub tool_trace: Vec<ToolTraceEntry>,
    pub raw_output: String,
    pub report_md: Option<String>,
    pub ai_reply_draft: Option<String>,
    pub sql_snippet: Option<String>,
    pub error: Option<String>,
    pub created_at: i64,
}

/// 批量复盘导出弹窗中的活跃会话概要（近 N 天内有消息的群聊 / 单聊）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AuditConversationSummary {
    pub cid: String,
    #[serde(rename = "type")]
    pub conv_type: String,
    pub title: String,
    pub other_uid: String,
    pub message_count: i64,
    pub my_message_count: i64,
    pub todo_count: i64,
    pub triage_count: i64,
    pub last_message_at: i64,
    #[serde(default)]
    pub bound_project_names: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditExportInput {
    #[serde(default)]
    pub cids: Vec<String>,
    #[serde(default = "default_audit_days")]
    pub days: u32,
    #[serde(default = "default_true")]
    pub redact: bool,
    #[serde(default)]
    pub redact_projects: bool,
    #[serde(default)]
    pub include_bots: bool,
}

fn default_audit_days() -> u32 {
    30
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditTodoExportInput {
    pub todo_id: String,
    #[serde(default = "default_true")]
    pub redact: bool,
    #[serde(default)]
    pub redact_projects: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditExportResult {
    pub markdown: String,
    pub suggested_filename: String,
    pub conversation_count: usize,
    pub message_count: usize,
    pub todo_count: usize,
    pub triage_count: usize,
    pub detection_run_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_dir: Option<String>,
    #[serde(default)]
    pub cancelled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AuditStats {
    pub triage_log_count: i64,
    pub detection_run_count: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_base_url_handles_ipv6_and_blocks_evil_subdomains() {
        assert!(is_loopback_base_url("http://localhost:11434/v1"));
        assert!(is_loopback_base_url("http://127.0.0.1:11434/v1"));
        assert!(is_loopback_base_url("http://[::1]:11434/v1"));
        assert!(!is_loopback_base_url("http://localhost.evil.com/v1"));
        assert!(!is_loopback_base_url("https://api.example.com/127.0.0.1"));
        assert!(!is_loopback_base_url(""));
    }
}
