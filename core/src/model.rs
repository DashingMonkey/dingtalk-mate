use serde::{Deserialize, Serialize};

use crate::chat::{DEFAULT_DINGTALK_SOURCE_ID, SourceConfig};

pub const THEMES: [&str; 3] = ["system", "light", "dark"];
pub const ACCENTS: [&str; 4] = ["blue", "amber", "slate", "rose"];
pub const THINKING_MODES: [&str; 6] = ["default", "disabled", "enabled", "low", "medium", "high"];
pub const INTENTS: [&str; 6] = ["bug", "field", "feasibility", "sql", "general", "chitchat"];
pub const GROUP_TRIGGER_MODES: [&str; 2] = ["mention", "all"];

fn default_group_trigger_mode() -> String {
    "mention".to_string()
}

pub fn default_source_id() -> String {
    DEFAULT_DINGTALK_SOURCE_ID.to_string()
}

fn default_platform() -> String {
    "dingtalk".to_string()
}

/// 应用设置（对应 `settings` 表里的 JSON）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    /// system | light | dark
    pub theme: String,
    /// blue | amber | slate | rose
    pub accent: String,
    /// 兼容旧前端顶层字段：空 = 自动发现钉钉账号目录（自动与 `sources[dingtalk:main]` 双向同步）
    #[serde(default)]
    pub dingtalk_dir: String,
    /// 兼容旧前端顶层字段：空 = 自动从日志解析真实 UID（自动与 `sources[dingtalk:main]` 双向同步）
    #[serde(default)]
    pub uid: String,
    pub poll_interval_secs: u64,
    /// 多数据源实例配置列表（默认包含 `dingtalk:main`）
    #[serde(default)]
    pub sources: Vec<SourceConfig>,
    /// 未在「会话关联」中配置/启用的会话，是否按默认规则（群聊 @我 / 单聊全部）自动识别任务
    #[serde(default = "default_true")]
    pub auto_recognize_unbound: bool,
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
            accent: "blue".into(),
            dingtalk_dir: String::new(),
            uid: String::new(),
            poll_interval_secs: 5,
            sources: vec![SourceConfig::default_dingtalk("", "", 5)],
            auto_recognize_unbound: true,
            fallback_all_projects: true,
            auto_merge_followups: true,
            filter_chitchat: true,
            minimize_to_tray: true,
            audit_enabled: false,
        }
    }
}

impl Settings {
    /// 收敛取值，并将兼容顶层字段 `dingtalk_dir`/`uid`/`poll_interval_secs` 同步到默认钉钉源配置。
    pub fn sanitized(mut self) -> Self {
        if !THEMES.contains(&self.theme.as_str()) {
            self.theme = "system".into();
        }
        if !ACCENTS.contains(&self.accent.as_str()) {
            self.accent = "blue".into();
        }
        self.poll_interval_secs = self.poll_interval_secs.clamp(3, 120);
        self.dingtalk_dir = self.dingtalk_dir.trim().to_string();
        self.uid = self.uid.trim().to_string();
        if self.sources.is_empty() {
            self.sources.push(SourceConfig::default_dingtalk(
                &self.dingtalk_dir,
                &self.uid,
                self.poll_interval_secs,
            ));
        } else {
            for src in &mut self.sources {
                src.id = src.id.trim().to_string();
                src.platform = src.platform.trim().to_lowercase();
                src.poll_interval_secs = src.poll_interval_secs.clamp(3, 120);
            }
            if let Some(dt) = self
                .sources
                .iter_mut()
                .find(|s| s.id == DEFAULT_DINGTALK_SOURCE_ID)
            {
                let opt_dir = dt.option_str("dir");
                let opt_uid = dt.option_str("uid");
                if self.dingtalk_dir.is_empty() && !opt_dir.is_empty() {
                    self.dingtalk_dir = opt_dir;
                }
                if self.uid.is_empty() && !opt_uid.is_empty() {
                    self.uid = opt_uid;
                }
                dt.poll_interval_secs = self.poll_interval_secs;
                if !dt.options.is_object() {
                    dt.options = serde_json::json!({});
                }
                if let Some(obj) = dt.options.as_object_mut() {
                    obj.insert("dir".into(), serde_json::Value::String(self.dingtalk_dir.clone()));
                    obj.insert("uid".into(), serde_json::Value::String(self.uid.clone()));
                }
            }
        }
        self
    }
}

/// 单次分析的工具调用轮数上限（结合目录预加载与并行调用，收敛为 24 轮防止上下文爆炸）。
pub const FIXED_MAX_ROUNDS: u32 = 24;
/// 默认（兼容旧单模型迁移）的模型服务商配置 ID。
pub const DEFAULT_MODEL_PROVIDER_ID: &str = "default";

fn default_timeout_secs() -> u64 {
    120
}

pub fn default_preset_display_name(preset_id: &str) -> &'static str {
    match preset_id {
        "deepseek" => "DeepSeek",
        "glm" => "智谱 GLM",
        "dashscope" => "阿里云百炼 (Qwen)",
        "volcengine" => "火山方舟 (豆包)",
        "gemini" => "Google Gemini",
        "openai" => "OpenAI",
        "ollama" => "Ollama (本地)",
        _ => "自定义兼容网关",
    }
}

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

/// 严格按 URL 协议与 host 判断是否为本机回环地址（http/https + localhost / 127.x.x.x / [::1]），
/// 避免 `localhost.evil.com` 子串绕过或非 HTTP 协议误判，并兼容 IPv6 回环地址。
pub fn is_loopback_base_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(trimmed) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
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

fn host_matches_domain(host: &str, domain: &str) -> bool {
    host == domain
        || (host.len() > domain.len()
            && host.ends_with(domain)
            && host.as_bytes()[host.len() - domain.len() - 1] == b'.')
}

impl ModelSettings {
    pub fn sanitized(mut self) -> Self {
        self.preset_id = self.preset_id.trim().to_lowercase();
        if self.preset_id.is_empty() {
            self.preset_id = "compatible".into();
        }
        self.base_url = normalize_base_url(&self.base_url);
        // 按 URL host 精确核对 preset_id 与域名，避免子串误匹配（如 https://xyz.ai 误命中 z.ai）
        if !self.base_url.is_empty() {
            let host = reqwest::Url::parse(&self.base_url)
                .ok()
                .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
                .unwrap_or_default();
            let domain_matches = match self.preset_id.as_str() {
                "deepseek" => host_matches_domain(&host, "deepseek.com"),
                "glm" => {
                    host_matches_domain(&host, "bigmodel.cn")
                        || host_matches_domain(&host, "z.ai")
                }
                "dashscope" => {
                    host_matches_domain(&host, "aliyuncs.com") && host.contains("dashscope")
                }
                "volcengine" => host_matches_domain(&host, "volces.com"),
                "gemini" => host == "generativelanguage.googleapis.com",
                "openai" => host == "api.openai.com",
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
        // 固定 24 轮，不允许通过配置修改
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
    pub provider_id: Option<String>,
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
    /// 为 true 时忽略本地凭据库已保存的 Key（例如用户点选“清除”后尚未保存前测试连接）
    #[serde(default)]
    pub ignore_stored_key: bool,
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

/// 单个模型服务商配置（多服务商配置池条目；API Key 独立加密存 SecretVault）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelProvider {
    pub id: String,
    pub name: String,
    #[serde(default = "default_preset")]
    pub preset_id: String,
    pub base_url: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default = "default_thinking")]
    pub thinking: String,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

impl ModelProvider {
    pub fn from_legacy(settings: &ModelSettings) -> Self {
        let s = settings.clone().sanitized();
        let models = if s.model.is_empty() {
            Vec::new()
        } else {
            vec![s.model.clone()]
        };
        Self {
            id: DEFAULT_MODEL_PROVIDER_ID.to_string(),
            name: default_preset_display_name(&s.preset_id).to_string(),
            preset_id: s.preset_id,
            base_url: s.base_url,
            models,
            thinking: s.thinking,
            timeout_secs: s.timeout_secs,
        }
    }

    pub fn sanitized(mut self) -> Self {
        self.id = self.id.trim().to_string();
        if self.id.is_empty() {
            self.id = DEFAULT_MODEL_PROVIDER_ID.to_string();
        }
        let probe = ModelSettings {
            preset_id: self.preset_id.clone(),
            base_url: self.base_url.clone(),
            model: self.models.first().cloned().unwrap_or_default(),
            thinking: self.thinking.clone(),
            max_rounds: FIXED_MAX_ROUNDS,
            timeout_secs: self.timeout_secs,
        }
        .sanitized();
        self.preset_id = probe.preset_id;
        self.base_url = probe.base_url;
        self.thinking = probe.thinking;
        self.timeout_secs = probe.timeout_secs;
        self.name = self.name.trim().to_string();
        if self.name.is_empty() {
            self.name = default_preset_display_name(&self.preset_id).to_string();
        }
        let mut deduped = Vec::new();
        for m in self.models {
            let trimmed = m.trim();
            if !trimmed.is_empty() && !deduped.iter().any(|x: &String| x == trimmed) {
                deduped.push(trimmed.to_string());
            }
        }
        self.models = deduped;
        self
    }

    pub fn to_model_settings(&self, model: &str) -> ModelSettings {
        ModelSettings {
            preset_id: self.preset_id.clone(),
            base_url: self.base_url.clone(),
            model: model.trim().to_string(),
            thinking: self.thinking.clone(),
            max_rounds: FIXED_MAX_ROUNDS,
            timeout_secs: self.timeout_secs,
        }
        .sanitized()
    }
}

/// 指向某个已配置服务商下具体模型的引用。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ModelSlotRef {
    pub provider_id: String,
    pub model: String,
}

impl ModelSlotRef {
    pub fn sanitized(mut self) -> Option<Self> {
        self.provider_id = self.provider_id.trim().to_string();
        self.model = self.model.trim().to_string();
        if self.provider_id.is_empty() || self.model.is_empty() {
            None
        } else {
            Some(self)
        }
    }
}

/// 模型分配配置：默认关闭高级设置时共用 `unified`，开启后拆分为 `triage`（任务识别）与 `analyze`（任务分析，可为 None 表示暂不启用）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ModelAllocation {
    #[serde(default)]
    pub advanced_split: bool,
    #[serde(default)]
    pub unified: Option<ModelSlotRef>,
    #[serde(default)]
    pub triage: Option<ModelSlotRef>,
    #[serde(default)]
    pub analyze: Option<ModelSlotRef>,
}

/// 完整多服务商与模型分配持久化结构（对应 `settings` 表中 `key = 'model_config'`）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelConfig {
    #[serde(default)]
    pub providers: Vec<ModelProvider>,
    #[serde(default)]
    pub allocation: ModelAllocation,
}

impl ModelConfig {
    pub fn from_legacy(settings: &ModelSettings) -> Self {
        let provider = ModelProvider::from_legacy(settings);
        let default_slot = provider.models.first().map(|m| ModelSlotRef {
            provider_id: provider.id.clone(),
            model: m.clone(),
        });
        Self {
            providers: vec![provider],
            allocation: ModelAllocation {
                advanced_split: false,
                unified: default_slot.clone(),
                triage: default_slot.clone(),
                analyze: default_slot,
            },
        }
    }

    pub fn sanitized(mut self) -> Self {
        let mut seen_ids = std::collections::HashSet::new();
        let mut clean_providers = Vec::new();
        for p in self.providers {
            let p = p.sanitized();
            if seen_ids.insert(p.id.clone()) {
                clean_providers.push(p);
            }
        }
        if clean_providers.is_empty() {
            clean_providers.push(ModelProvider::from_legacy(&ModelSettings::default()));
        }
        self.providers = clean_providers;

        let first_slot = self.providers.iter().find_map(|p| {
            p.models.first().map(|m| ModelSlotRef {
                provider_id: p.id.clone(),
                model: m.clone(),
            })
        });
        let validate_slot = |slot: Option<ModelSlotRef>| -> Option<ModelSlotRef> {
            let s = slot.and_then(ModelSlotRef::sanitized)?;
            let prov = self.providers.iter().find(|p| p.id == s.provider_id)?;
            if prov.models.iter().any(|m| m == &s.model) {
                Some(s)
            } else {
                // 若原服务商仍存在只是勾选的模型列表有调整，原地回退到该服务商的首个可用模型，避免跳到其他服务商或意外停用分析
                prov.models.first().map(|m| ModelSlotRef {
                    provider_id: prov.id.clone(),
                    model: m.clone(),
                })
            }
        };

        self.allocation.unified = validate_slot(self.allocation.unified).or_else(|| first_slot.clone());
        self.allocation.triage = validate_slot(self.allocation.triage);
        self.allocation.analyze = validate_slot(self.allocation.analyze);
        if self.allocation.advanced_split {
            if self.allocation.triage.is_none() {
                self.allocation.triage = self.allocation.unified.clone().or(first_slot);
            }
        } else if self.allocation.triage.is_none() && self.allocation.analyze.is_none() {
            self.allocation.triage = self.allocation.unified.clone();
            self.allocation.analyze = self.allocation.unified.clone();
        }
        self
    }

    pub fn effective_triage_slot(&self) -> Option<&ModelSlotRef> {
        if self.allocation.advanced_split {
            self.allocation.triage.as_ref()
        } else {
            self.allocation.unified.as_ref()
        }
    }

    /// 返回当前生效的任务分析槽位；当开启高级设置且用户选了「暂不启用」时返回 `None`。
    pub fn effective_analyze_slot(&self) -> Option<&ModelSlotRef> {
        if self.allocation.advanced_split {
            self.allocation.analyze.as_ref()
        } else {
            self.allocation.unified.as_ref()
        }
    }

    pub fn is_analyze_enabled(&self) -> bool {
        !self.allocation.advanced_split || self.allocation.analyze.is_some()
    }

    pub fn resolve_slot(&self, slot: &ModelSlotRef) -> Option<(&ModelProvider, ModelSettings)> {
        let prov = self.providers.iter().find(|p| p.id == slot.provider_id)?;
        Some((prov, prov.to_model_settings(&slot.model)))
    }
}

/// 回传给前端的单个服务商脱敏视图（绝不回传 API Key）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelProviderInfo {
    pub id: String,
    pub name: String,
    pub preset_id: String,
    pub base_url: String,
    pub models: Vec<String>,
    pub thinking: String,
    pub max_rounds: u32,
    pub timeout_secs: u64,
    pub has_key: bool,
    pub requires_key: bool,
}

impl ModelProviderInfo {
    pub fn new(provider: &ModelProvider, has_key: bool) -> Self {
        Self {
            id: provider.id.clone(),
            name: provider.name.clone(),
            preset_id: provider.preset_id.clone(),
            base_url: provider.base_url.clone(),
            models: provider.models.clone(),
            thinking: provider.thinking.clone(),
            max_rounds: FIXED_MAX_ROUNDS,
            timeout_secs: provider.timeout_secs,
            has_key,
            requires_key: !is_loopback_base_url(&provider.base_url),
        }
    }
}

/// 回传给前端的完整模型配置与两阶段就绪状态。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelConfigInfo {
    pub providers: Vec<ModelProviderInfo>,
    pub allocation: ModelAllocation,
    pub triage_ready: bool,
    pub analyze_enabled: bool,
    pub analyze_ready: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelProviderSaveInput {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub preset_id: Option<String>,
    pub base_url: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_key: bool,
}

fn deserialize_optional_nullable<'de, D, T>(deserializer: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelAllocationInput {
    #[serde(default)]
    pub advanced_split: bool,
    #[serde(default)]
    pub unified: Option<ModelSlotRef>,
    #[serde(default)]
    pub triage: Option<ModelSlotRef>,
    /// 省略字段（`None`）表示保留当前已保存的分析槽位；显式传 `null`（`Some(None)`）表示停用任务分析。
    #[serde(default, deserialize_with = "deserialize_optional_nullable")]
    pub analyze: Option<Option<ModelSlotRef>>,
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
    /// 所属数据源实例 ID（如 `dingtalk:main`、`wechat:default`）
    #[serde(default = "default_source_id")]
    pub source: String,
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
    /// 群聊触发时机：`mention`（仅 @我 时） | `all`（群内所有消息，不含明确 @他人）；单聊忽略此字段
    #[serde(default = "default_group_trigger_mode")]
    pub trigger_mode: String,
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
    /// 更新已有绑定时若省略或留空，保留原记录的 `source`；新建时若省略，默认 `dingtalk:main`。
    #[serde(default)]
    pub source: Option<String>,
    pub kind: String,
    pub target_id: String,
    pub target_name: String,
    #[serde(default)]
    pub project_ids: Vec<String>,
    /// 群聊触发时机：`mention` | `all`；更新已有规则时省略则保留原值，新建省略默认 `mention`。
    #[serde(default)]
    pub trigger_mode: Option<String>,
    #[serde(default)]
    pub hint: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConversationInfo {
    #[serde(default = "default_source_id")]
    pub source: String,
    pub cid: String,
    #[serde(rename = "type")]
    pub conv_type: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub nick_name: String,
    pub other_uid: String,
    pub member_count: i64,
    pub last_modify: i64,
}

/// 归属在某个任务时间线下的单条聊天消息。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TaskMessage {
    pub id: String,
    pub task_id: String,
    #[serde(default = "default_source_id")]
    pub source: String,
    #[serde(default)]
    pub cid: String,
    #[serde(default)]
    pub msg_id: String,
    pub msg_key: String,
    pub sender_id: String,
    pub sender_name: String,
    pub is_mine: bool,
    pub content: String,
    /// 适配器归一化后的实际回复正文（剥离平台引用前缀，供实时接管判定等规则复用）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reply_body: String,
    /// 该条消息附带的本地图片绝对路径（供多模态模型读取）
    #[serde(default)]
    pub images: Vec<String>,
    pub msg_time: i64,
    pub auto_merged: bool,
}

impl TaskMessage {
    pub fn effective_reply_body(&self) -> &str {
        if !self.reply_body.trim().is_empty() {
            self.reply_body.trim()
        } else {
            self.content.trim()
        }
    }
}

/// 单次或累计的模型 Token 用量（参考 Collate NormalizedUsage 结构，统一兼容多厂商字段）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

impl TokenUsage {
    fn pick_u64(obj: &serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> Option<u64> {
        for key in keys {
            let Some(val) = obj.get(*key) else {
                continue;
            };
            if let Some(u) = val.as_u64() {
                return Some(u);
            }
            if let Some(f) = val.as_f64() {
                if f.is_finite() && f >= 0.0 && f <= u64::MAX as f64 {
                    return Some(f.round() as u64);
                }
            }
        }
        None
    }

    /// 从 OpenAI 兼容 `/chat/completions`（含 DeepSeek / GLM / DashScope / Gemini OpenAI 兼容端点及常见网关）
    /// 的 `usage` 对象提取并归一化用量；若未返回任何有效正数用量，返回 `None`，避免界面出现误导性的 `0 tokens`。
    pub fn from_api_value(raw: &serde_json::Value) -> Option<Self> {
        let obj = raw.as_object()?;
        let input_tokens =
            Self::pick_u64(obj, &["prompt_tokens", "input_tokens", "inputTokens"]).unwrap_or(0);
        let output_tokens = Self::pick_u64(
            obj,
            &["completion_tokens", "output_tokens", "outputTokens"],
        )
        .unwrap_or(0);
        let summed = input_tokens.saturating_add(output_tokens);
        let raw_total = Self::pick_u64(obj, &["total_tokens", "totalTokens"]);
        let total_tokens = match raw_total {
            Some(t) if t > 0 => t.max(summed),
            _ => summed,
        };
        if total_tokens == 0 {
            return None;
        }

        let prompt_details = obj
            .get("prompt_tokens_details")
            .or_else(|| obj.get("input_tokens_details"))
            .and_then(|v| v.as_object());
        let completion_details = obj
            .get("completion_tokens_details")
            .or_else(|| obj.get("output_tokens_details"))
            .and_then(|v| v.as_object());

        let raw_cached = prompt_details
            .and_then(|d| Self::pick_u64(d, &["cached_tokens", "cachedTokens"]))
            .or_else(|| {
                Self::pick_u64(
                    obj,
                    &[
                        "prompt_cache_hit_tokens",
                        "cache_read_input_tokens",
                        "cached_tokens",
                        "cachedInputTokens",
                    ],
                )
            });
        let raw_reasoning = completion_details
            .and_then(|d| Self::pick_u64(d, &["reasoning_tokens", "reasoningTokens"]))
            .or_else(|| Self::pick_u64(obj, &["reasoning_tokens", "reasoningTokens"]));

        let cached_input_tokens = raw_cached.filter(|&v| v > 0).map(|v| {
            if input_tokens > 0 {
                v.min(input_tokens)
            } else {
                v
            }
        });
        let reasoning_tokens = raw_reasoning.filter(|&v| v > 0).map(|v| {
            if output_tokens > 0 {
                v.min(output_tokens)
            } else {
                v
            }
        });

        Some(Self {
            input_tokens,
            output_tokens,
            total_tokens,
            cached_input_tokens,
            reasoning_tokens,
        })
    }

    pub fn is_positive(&self) -> bool {
        self.total_tokens > 0
    }

    pub fn add_assign_usage(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        let summed = self.input_tokens.saturating_add(self.output_tokens);
        self.total_tokens = self
            .total_tokens
            .saturating_add(other.total_tokens)
            .max(summed);
        let cached = self
            .cached_input_tokens
            .unwrap_or(0)
            .saturating_add(other.cached_input_tokens.unwrap_or(0));
        self.cached_input_tokens = (cached > 0).then_some(if self.input_tokens > 0 {
            cached.min(self.input_tokens)
        } else {
            cached
        });
        let reasoning = self
            .reasoning_tokens
            .unwrap_or(0)
            .saturating_add(other.reasoning_tokens.unwrap_or(0));
        self.reasoning_tokens = (reasoning > 0).then_some(if self.output_tokens > 0 {
            reasoning.min(self.output_tokens)
        } else {
            reasoning
        });
    }

    pub fn merge(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        match (a, b) {
            (Some(mut lhs), Some(rhs)) => {
                lhs.add_assign_usage(&rhs);
                lhs.is_positive().then_some(lhs)
            }
            (Some(lhs), None) => lhs.is_positive().then_some(lhs),
            (None, Some(rhs)) => rhs.is_positive().then_some(rhs),
            (None, None) => None,
        }
    }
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
    #[serde(default = "default_source_id")]
    pub source: String,
    pub msg_key: String,
    pub msg_id: String,
    pub cid: String,
    pub conv_type: String,
    pub conv_title: String,
    pub sender_id: String,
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
    /// 本任务累计消耗的模型 Token 用量（含分诊与各轮只读分析）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    /// 最近一次产生 Token 消耗的模型名
    #[serde(default)]
    pub usage_model: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub copied_at: Option<i64>,
    pub completed_at: Option<i64>,
    #[serde(default)]
    pub custom_prompt: String,
    /// 任务识别阶段根据最近会话历史生成的上下文摘要（辅助参考）
    #[serde(default)]
    pub context_summary: String,
    /// 触发本任务前短窗口内的原始会话前文摘录（直接交由任务分析模型阅读一手上下文）
    #[serde(default)]
    pub recent_context: String,
}

/// 新建待办的内部入参。
#[derive(Debug, Clone)]
pub struct NewTodo {
    pub source: String,
    pub msg_key: String,
    pub msg_id: String,
    pub cid: String,
    pub conv_type: String,
    pub conv_title: String,
    pub sender_id: String,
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
    pub recent_context: String,
    pub usage: Option<TokenUsage>,
    pub usage_model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SourceStatus {
    #[serde(default = "default_source_id")]
    pub source_id: String,
    #[serde(default = "default_platform")]
    pub platform: String,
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

impl Default for SourceStatus {
    fn default() -> Self {
        Self {
            source_id: default_source_id(),
            platform: default_platform(),
            configured: false,
            dir: None,
            version: None,
            uid: None,
            ok: false,
            error: None,
            paused: false,
            pause_reason: None,
            last_sync_at: None,
            last_sync_error: None,
            conversation_count: 0,
            message_count: 0,
            latest_message_at: None,
            cursor_ms: None,
            fingerprint: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bootstrap {
    pub settings: Settings,
    pub projects: Vec<Project>,
    pub bindings: Vec<Binding>,
    pub todos: Vec<Todo>,
    pub conversations: Vec<ConversationInfo>,
    /// 兼容旧前端：主活跃数据源状态
    pub source: SourceStatus,
    /// 多数据源完整状态列表
    #[serde(default)]
    pub sources: Vec<SourceStatus>,
    pub model: ModelInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_config: Option<ModelConfigInfo>,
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
    #[serde(default = "default_source_id")]
    pub source: String,
    pub cid: String,
    pub conv_type: String,
    pub conv_title: String,
    pub sender_id: String,
    pub sender_name: String,
    #[serde(default)]
    pub msg_keys: Vec<String>,
    pub first_msg_time: i64,
    pub last_msg_time: i64,
    pub content: String,
    pub image_count: i64,
    pub mentions_me: bool,
    pub mentions_all: bool,
    pub quote_mid: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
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
    #[serde(default = "default_source_id")]
    pub source: String,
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

/// 批量导出按数据源精确指定的会话目标（多数据源同名 cid 时避免串台）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuditExportTarget {
    pub source: String,
    pub cid: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditExportInput {
    #[serde(default)]
    pub cids: Vec<String>,
    /// 可选精确 `(source, cid)` 列表；非空时优先于旧 `cids` 字段，完全消除多源同名 `cid` 串台。
    #[serde(default)]
    pub targets: Vec<AuditExportTarget>,
    #[serde(default = "default_audit_days")]
    pub days: u32,
    #[serde(default = "default_true")]
    pub redact: bool,
    #[serde(default)]
    pub redact_projects: bool,
    #[serde(default)]
    pub include_bots: bool,
    /// 精简复盘模式：仅保留有任务/分诊流水的会话，且每个会话只导出任务/分诊前后 15 分钟窗口内的聊天
    #[serde(default)]
    pub compact: bool,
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TodoImageData {
    pub data_url: String,
    pub mime: String,
    pub bytes: u64,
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

    #[test]
    fn token_usage_normalizes_dialects_and_merges() {
        assert!(TokenUsage::from_api_value(&serde_json::json!({})).is_none());
        assert!(
            TokenUsage::from_api_value(&serde_json::json!({
                "prompt_tokens": 0,
                "completion_tokens": 0,
                "total_tokens": 0
            }))
            .is_none()
        );

        let openai = TokenUsage::from_api_value(&serde_json::json!({
            "prompt_tokens": 12000,
            "completion_tokens": 3000,
            "total_tokens": 15000,
            "prompt_tokens_details": { "cached_tokens": 8000 },
            "completion_tokens_details": { "reasoning_tokens": 1200 }
        }))
        .unwrap();
        assert_eq!(openai.input_tokens, 12000);
        assert_eq!(openai.output_tokens, 3000);
        assert_eq!(openai.total_tokens, 15000);
        assert_eq!(openai.cached_input_tokens, Some(8000));
        assert_eq!(openai.reasoning_tokens, Some(1200));

        let deepseek = TokenUsage::from_api_value(&serde_json::json!({
            "prompt_tokens": 5000,
            "completion_tokens": 1000,
            "prompt_cache_hit_tokens": 3500
        }))
        .unwrap();
        assert_eq!(deepseek.total_tokens, 6000);
        assert_eq!(deepseek.cached_input_tokens, Some(3500));
        assert_eq!(deepseek.reasoning_tokens, None);

        let merged = TokenUsage::merge(Some(openai), Some(deepseek)).unwrap();
        assert_eq!(merged.input_tokens, 17000);
        assert_eq!(merged.output_tokens, 4000);
        assert_eq!(merged.total_tokens, 21000);
        assert_eq!(merged.cached_input_tokens, Some(11500));
        assert_eq!(merged.reasoning_tokens, Some(1200));
    }
}
