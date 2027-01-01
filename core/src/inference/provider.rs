//! LLM 传输与协议适配层：`LlmProvider` Trait、OpenAI 兼容多厂商实现、内存 Mock 与录制回放实现。

use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::AtomicBool,
        mpsc::{self, RecvTimeoutError},
    },
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use zeroize::Zeroizing;

use crate::{
    error::{CoreError, Result},
    inference::media::{is_cancelled, sleep_cancellable, strip_images_from_body, tail},
    model::{ModelProbe, ModelSettings, RemoteModelInfo, TokenUsage},
};

const MAX_CHAT_RESPONSE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_META_RESPONSE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatReply {
    pub message: Value,
    pub finish_reason: Option<String>,
    pub usage: Option<TokenUsage>,
}

#[derive(Debug, Clone)]
pub struct ChatRequest<'a> {
    pub settings: &'a ModelSettings,
    pub api_key: &'a str,
    pub messages: &'a [Value],
    pub tools: &'a [Value],
    pub deadline: Option<Instant>,
    pub max_retries: u32,
    pub max_tokens: u32,
    /// 为 true 且未携带 tools 时，自动附带 `response_format: { "type": "json_object" }`（不支持的端点自动降级并缓存）
    pub json_mode: bool,
}

/// 底层单次大模型调用抽象：支持 OpenAI 兼容 HTTP、内存 Mock 与录制回放。
pub trait LlmProvider: Send + Sync {
    /// 是否要求配置非空的 API 地址、模型名与非本机 API Key（Mock/回放实现返回 false）。
    fn requires_endpoint_config(&self) -> bool {
        true
    }
    fn chat(&self, req: &ChatRequest<'_>, cancel: Option<&AtomicBool>) -> Result<ChatReply>;
    fn probe(&self, settings: &ModelSettings, api_key: &str) -> ModelProbe;
    fn fetch_models(&self, base_url: &str, api_key: &str) -> Result<Vec<RemoteModelInfo>>;
}

// --------------------------------------------------------------------------- Collate-style dialect mapping

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThinkingDialect {
    DeepSeek,
    Glm,
    Volcengine,
    DashScope,
    Gemini,
    OpenAi,
    Compatible,
}

fn host_matches_domain(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn detect_dialect(settings: &ModelSettings) -> ThinkingDialect {
    let preset = settings.preset_id.as_str();
    let host = url::Url::parse(settings.base_url.trim())
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default();
    if preset == "deepseek" || host_matches_domain(&host, "deepseek.com") {
        ThinkingDialect::DeepSeek
    } else if preset == "glm"
        || host_matches_domain(&host, "bigmodel.cn")
        || host_matches_domain(&host, "z.ai")
    {
        ThinkingDialect::Glm
    } else if preset == "volcengine" || host_matches_domain(&host, "volces.com") {
        ThinkingDialect::Volcengine
    } else if preset == "dashscope"
        || host_matches_domain(&host, "dashscope.aliyuncs.com")
        || host_matches_domain(&host, "dashscope-intl.aliyuncs.com")
    {
        ThinkingDialect::DashScope
    } else if preset == "gemini" || host == "generativelanguage.googleapis.com" {
        ThinkingDialect::Gemini
    } else if preset == "openai" || host == "api.openai.com" {
        ThinkingDialect::OpenAi
    } else {
        ThinkingDialect::Compatible
    }
}

pub(crate) fn uses_max_completion_tokens(model: &str) -> bool {
    let bare = model
        .trim()
        .to_ascii_lowercase()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string();
    bare.starts_with("gpt-5")
        || bare.starts_with("gpt-6")
        || bare.starts_with("o1")
        || bare.starts_with("o3")
        || bare.starts_with("o4")
}

fn apply_thinking_params(obj: &mut Map<String, Value>, settings: &ModelSettings) {
    let mode = settings.thinking.trim();
    if mode.is_empty() || mode == "default" {
        return;
    }
    match detect_dialect(settings) {
        ThinkingDialect::DeepSeek | ThinkingDialect::Glm | ThinkingDialect::Volcengine => {
            match mode {
                "disabled" => {
                    obj.insert("thinking".into(), json!({ "type": "disabled" }));
                }
                "enabled" => {
                    obj.insert("thinking".into(), json!({ "type": "enabled" }));
                }
                "low" | "medium" | "high" => {
                    obj.insert("thinking".into(), json!({ "type": "enabled" }));
                    obj.insert("reasoning_effort".into(), json!(mode));
                }
                _ => {}
            }
        }
        ThinkingDialect::DashScope => match mode {
            "disabled" => {
                obj.insert("enable_thinking".into(), json!(false));
            }
            "enabled" => {
                obj.insert("enable_thinking".into(), json!(true));
            }
            "low" | "medium" | "high" => {
                obj.insert("enable_thinking".into(), json!(true));
                let budget = match mode {
                    "low" => 2048,
                    "medium" => 8192,
                    _ => 16384,
                };
                obj.insert("thinking_budget".into(), json!(budget));
            }
            _ => {}
        },
        ThinkingDialect::Gemini | ThinkingDialect::OpenAi | ThinkingDialect::Compatible => {
            let effort = match mode {
                "disabled" => "none",
                "enabled" => "medium",
                "low" | "medium" | "high" => mode,
                _ => return,
            };
            obj.insert("reasoning_effort".into(), json!(effort));
        }
    }
}

/// 剥离请求体中由方言注入的 thinking 参数，用于不兼容关闭思考参数的网关自动退回默认模式重试。
pub(crate) fn strip_thinking_from_body(body: &Value) -> Option<Value> {
    let mut stripped = body.clone();
    let obj = stripped.as_object_mut()?;
    let mut removed = false;
    for key in [
        "thinking",
        "enable_thinking",
        "reasoning_effort",
        "thinking_budget",
    ] {
        if obj.remove(key).is_some() {
            removed = true;
        }
    }
    if removed { Some(stripped) } else { None }
}

async fn read_bounded_async_response(
    mut resp: reqwest::Response,
    max_bytes: u64,
) -> std::result::Result<String, RawHttpError> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| RawHttpError {
        timeout: e.is_timeout(),
        message: e.to_string(),
    })? {
        if (buf.len() as u64).saturating_add(chunk.len() as u64) > max_bytes {
            return Err(RawHttpError {
                timeout: false,
                message: format!(
                    "响应体超过上限（{} MiB），已中止读取",
                    max_bytes / (1024 * 1024)
                ),
            });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn error_detail(text: &str) -> String {
    let raw = serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| {
            v.pointer("/error/message")
                .or_else(|| v.get("message"))
                .and_then(|m| m.as_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| tail(text, 300));
    let scrubbed = crate::audit::scrub_secrets_and_pii(&raw);
    let chars: Vec<char> = scrubbed.chars().collect();
    if chars.len() <= 300 {
        scrubbed
    } else {
        format!("{}…", chars[..300].iter().collect::<String>())
    }
}

fn status_hint(code: u16) -> &'static str {
    match code {
        401 => "（鉴权失败：请检查 API Key）",
        403 => "（无权限访问该模型）",
        404 => "（接口地址或模型名不存在）",
        429 => "（请求过快或额度不足）",
        _ => "",
    }
}

struct RawHttpError {
    timeout: bool,
    message: String,
}

struct RawReply {
    status: u16,
    retry_after: Option<u64>,
    body: std::result::Result<String, RawHttpError>,
}

static SHARED_ASYNC_RT: OnceLock<std::result::Result<tokio::runtime::Runtime, String>> =
    OnceLock::new();
static SHARED_ASYNC_HTTP: OnceLock<std::result::Result<reqwest::Client, String>> = OnceLock::new();
static NO_JSON_MODE_CACHE: OnceLock<Mutex<HashSet<(String, String)>>> = OnceLock::new();
static NO_KEEP_ALIVE_CACHE: OnceLock<Mutex<HashSet<(String, String)>>> = OnceLock::new();
static NO_VISION_CACHE: OnceLock<Mutex<HashSet<(String, String)>>> = OnceLock::new();

fn cap_cache_contains(cache: &OnceLock<Mutex<HashSet<(String, String)>>>, url: &str, model: &str) -> bool {
    let lock = cache.get_or_init(|| Mutex::new(HashSet::new()));
    lock.lock()
        .map(|g| g.contains(&(url.to_string(), model.to_string())))
        .unwrap_or(false)
}

fn cap_cache_insert(cache: &OnceLock<Mutex<HashSet<(String, String)>>>, url: &str, model: &str) {
    let lock = cache.get_or_init(|| Mutex::new(HashSet::new()));
    if let Ok(mut g) = lock.lock() {
        if g.len() > 256 {
            g.clear();
        }
        g.insert((url.to_string(), model.to_string()));
    }
}

fn cap_cache_remove(cache: &OnceLock<Mutex<HashSet<(String, String)>>>, url: &str, model: &str) {
    let lock = cache.get_or_init(|| Mutex::new(HashSet::new()));
    if let Ok(mut g) = lock.lock() {
        g.remove(&(url.to_string(), model.to_string()));
    }
}

/// 当用户保存服务商配置或探测模型连接时清理对应 `(url, model)` 的降级缓存，便于服务端升级后恢复能力。
pub(crate) fn clear_compat_caches_for(base_url: &str, model: &str) {
    let normalized = crate::model::normalize_base_url(base_url);
    let trimmed_model = model.trim();
    if normalized.is_empty() || trimmed_model.is_empty() {
        return;
    }
    let url = format!("{normalized}/chat/completions");
    cap_cache_remove(&NO_JSON_MODE_CACHE, &url, trimmed_model);
    cap_cache_remove(&NO_KEEP_ALIVE_CACHE, &url, trimmed_model);
    cap_cache_remove(&NO_VISION_CACHE, &url, trimmed_model);
}

fn strip_field_from_body(body: &Value, key: &str) -> Option<Value> {
    let mut stripped = body.clone();
    let obj = stripped.as_object_mut()?;
    obj.remove(key).map(|_| stripped)
}

fn shared_runtime() -> Result<&'static tokio::runtime::Runtime> {
    SHARED_ASYNC_RT
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("dm-llm-http")
                .enable_all()
                .build()
                .map_err(|e| format!("初始化异步 HTTP 运行时失败：{e}"))
        })
        .as_ref()
        .map_err(|e| CoreError::msg(e.clone()))
}

fn shared_async_http() -> Result<reqwest::Client> {
    SHARED_ASYNC_HTTP
        .get_or_init(|| {
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .pool_idle_timeout(Duration::from_secs(90))
                // 禁止跟随 3xx 重定向，防止 SSRF 跳板以及 Authorization Bearer 跨源泄露
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| format!("初始化 HTTP 客户端失败：{e}"))
        })
        .clone()
        .map_err(CoreError::msg)
}

/// 生产默认实现：OpenAI Chat Completions 兼容异步 HTTP 客户端（复用连接池、真取消立即断连、禁用重定向、多厂商方言、429/5xx 退避重试、参数降级）。
#[derive(Debug, Default, Clone, Copy)]
pub struct OpenAiCompatProvider;

impl OpenAiCompatProvider {
    fn attempt_timeout(configured_secs: u64, deadline: Option<Instant>) -> Result<Duration> {
        let configured = Duration::from_secs(configured_secs.max(1));
        match deadline {
            None => Ok(configured),
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(CoreError::msg(
                        "本次分析总耗时超出上限，已中止以释放队列",
                    ));
                }
                let remaining = deadline.saturating_duration_since(now);
                Ok(configured.min(remaining).max(Duration::from_millis(100)))
            }
        }
    }

    fn post_with_cancel(
        http: &reqwest::Client,
        url: &str,
        body: &Value,
        api_key: &str,
        cancel: Option<&AtomicBool>,
        timeout: Duration,
    ) -> Result<RawReply> {
        let rt = shared_runtime()?;
        let http = http.clone();
        let url = url.to_string();
        let body = body.clone();
        let api_key = Zeroizing::new(api_key.to_string());
        let (tx, rx) = mpsc::sync_channel::<RawReply>(1);
        let handle = rt.spawn(async move {
            let mut req = http
                .post(&url)
                .timeout(timeout)
                .header("Accept", "application/json")
                .json(&body);
            if !api_key.is_empty() {
                req = req.bearer_auth(api_key.as_str());
            }
            let reply = match req.send().await {
                Ok(response) => {
                    let status = response.status().as_u16();
                    let retry_after = response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.trim().parse::<u64>().ok());
                    let body =
                        read_bounded_async_response(response, MAX_CHAT_RESPONSE_BYTES).await;
                    RawReply {
                        status,
                        retry_after,
                        body,
                    }
                }
                Err(e) => RawReply {
                    status: 0,
                    retry_after: None,
                    body: Err(RawHttpError {
                        timeout: e.is_timeout(),
                        message: e.to_string(),
                    }),
                },
            };
            let _ = tx.send(reply);
        });
        loop {
            if is_cancelled(cancel) {
                // 立即中止 Tokio 任务：丢弃 Hyper/Reqwest future、立刻关闭连接并释放请求体与零化密钥
                handle.abort();
                return Err(CoreError::cancelled());
            }
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(reply) => return Ok(reply),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    handle.abort();
                    return Err(CoreError::msg("模型请求任务异常退出"));
                }
            }
        }
    }
}

impl LlmProvider for OpenAiCompatProvider {
    fn chat(&self, req: &ChatRequest<'_>, cancel: Option<&AtomicBool>) -> Result<ChatReply> {
        if is_cancelled(cancel) {
            return Err(CoreError::cancelled());
        }
        let http = shared_async_http()?;
        let url = format!(
            "{}/chat/completions",
            req.settings.base_url.trim_end_matches('/')
        );
        let mut body = json!({
            "model": req.settings.model,
            "messages": req.messages,
            "stream": false
        });
        if let Some(obj) = body.as_object_mut() {
            let max_key = if uses_max_completion_tokens(&req.settings.model) {
                "max_completion_tokens"
            } else {
                "max_tokens"
            };
            obj.insert(max_key.into(), json!(req.max_tokens));
            if !req.tools.is_empty() {
                obj.insert("tools".into(), json!(req.tools));
                obj.insert("tool_choice".into(), json!("auto"));
            } else if req.json_mode && !cap_cache_contains(&NO_JSON_MODE_CACHE, &url, &req.settings.model) {
                obj.insert("response_format".into(), json!({ "type": "json_object" }));
            }
            if req.settings.preset_id == "ollama"
                && crate::model::is_loopback_base_url(&req.settings.base_url)
                && !cap_cache_contains(&NO_KEEP_ALIVE_CACHE, &url, &req.settings.model)
            {
                // 30 秒空闲后自动释放本机 Ollama 显存，避免后台轻量识别常驻吃满显存
                obj.insert("keep_alive".into(), json!("30s"));
            }
            apply_thinking_params(obj, req.settings);
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum CompatDowngrade {
            JsonMode,
            KeepAlive,
            Thinking,
            Images,
        }
        let mut dropped_images = false;
        let mut should_cache_no_vision = false;
        if cap_cache_contains(&NO_VISION_CACHE, &url, &req.settings.model) {
            if let Some(text_only) = strip_images_from_body(&body) {
                body = text_only;
                dropped_images = true;
            }
        }
        let mut dropped_thinking = false;
        let mut dropped_json_mode = false;
        let mut json_mode_confirmed_by_err = false;
        let mut dropped_keep_alive = false;
        let mut keep_alive_confirmed_by_err = false;
        let mut last_downgrade: Option<CompatDowngrade> = None;
        let mut network_attempt: u32 = 0;
        let mut compat_downgrades: u32 = 0;
        loop {
            if is_cancelled(cancel) {
                return Err(CoreError::cancelled());
            }
            let attempt_timeout = Self::attempt_timeout(req.settings.timeout_secs, req.deadline)?;
            let reply = Self::post_with_cancel(
                &http,
                &url,
                &body,
                req.api_key,
                cancel,
                attempt_timeout,
            )?;
            match reply.body {
                Ok(text) => {
                    if (200..300).contains(&reply.status) {
                        let value: Value = serde_json::from_str(&text)
                            .map_err(|e| CoreError::msg(format!("解析模型响应失败：{e}")))?;
                        let message = value
                            .pointer("/choices/0/message")
                            .cloned()
                            .ok_or_else(|| CoreError::msg("模型响应里没有 choices[0].message"))?;
                        let finish_reason = value
                            .pointer("/choices/0/finish_reason")
                            .and_then(Value::as_str)
                            .map(|s| s.to_string());
                        let usage = value.get("usage").and_then(TokenUsage::from_api_value);
                        // 仅在降级重试真正返回 2xx 且该项由错误词明确指认或就是最终生效的那步降级时写入缓存，
                        // 避免多步盲降级把未起作用的参数误写入进程级缓存
                        if dropped_json_mode
                            && (json_mode_confirmed_by_err
                                || last_downgrade == Some(CompatDowngrade::JsonMode))
                        {
                            cap_cache_insert(&NO_JSON_MODE_CACHE, &url, &req.settings.model);
                        }
                        if dropped_keep_alive
                            && (keep_alive_confirmed_by_err
                                || last_downgrade == Some(CompatDowngrade::KeepAlive))
                        {
                            cap_cache_insert(&NO_KEEP_ALIVE_CACHE, &url, &req.settings.model);
                        }
                        if dropped_images && should_cache_no_vision {
                            cap_cache_insert(&NO_VISION_CACHE, &url, &req.settings.model);
                        }
                        return Ok(ChatReply {
                            message,
                            finish_reason,
                            usage,
                        });
                    }
                    let code = reply.status;
                    let err_lower = text.to_ascii_lowercase();
                    let looks_image_only = err_lower.contains("image_url")
                        || err_lower.contains("multimodal")
                        || err_lower.contains("vision")
                        || matches!(code, 413 | 415);
                    let looks_single_image_bad = err_lower.contains("format")
                        || err_lower.contains("mime")
                        || err_lower.contains("size")
                        || err_lower.contains("too large")
                        || err_lower.contains("dimension")
                        || err_lower.contains("resolution")
                        || err_lower.contains("pixel")
                        || err_lower.contains("decode")
                        || err_lower.contains("corrupt");
                    let looks_vision_unsupported = !looks_single_image_bad
                        && (err_lower.contains("image")
                            || err_lower.contains("vision")
                            || err_lower.contains("multimodal")
                            || err_lower.contains("image_url"))
                        && (err_lower.contains("not support")
                            || err_lower.contains("unsupported")
                            || err_lower.contains("does not support")
                            || err_lower.contains("not a multimodal")
                            || err_lower.contains("expected a string")
                            || err_lower.contains("invalid type: sequence"));
                    let looks_json_mode = err_lower.contains("response_format")
                        || err_lower.contains("json_object")
                        || err_lower.contains("structured");
                    let looks_keep_alive = err_lower.contains("keep_alive");

                    if compat_downgrades < 4
                        && !dropped_json_mode
                        && matches!(code, 400 | 422)
                        && looks_json_mode
                    {
                        if let Some(no_json) = strip_field_from_body(&body, "response_format") {
                            dropped_json_mode = true;
                            json_mode_confirmed_by_err = true;
                            last_downgrade = Some(CompatDowngrade::JsonMode);
                            compat_downgrades += 1;
                            body = no_json;
                            continue;
                        }
                    }
                    if compat_downgrades < 4
                        && !dropped_keep_alive
                        && matches!(code, 400 | 422)
                        && looks_keep_alive
                    {
                        if let Some(no_ka) = strip_field_from_body(&body, "keep_alive") {
                            dropped_keep_alive = true;
                            keep_alive_confirmed_by_err = true;
                            last_downgrade = Some(CompatDowngrade::KeepAlive);
                            compat_downgrades += 1;
                            body = no_ka;
                            continue;
                        }
                    }
                    if compat_downgrades < 4
                        && !dropped_thinking
                        && matches!(code, 400 | 422)
                        && !looks_image_only
                    {
                        if let Some(no_thinking) = strip_thinking_from_body(&body) {
                            dropped_thinking = true;
                            last_downgrade = Some(CompatDowngrade::Thinking);
                            compat_downgrades += 1;
                            body = no_thinking;
                            continue;
                        }
                    }
                    if compat_downgrades < 4
                        && !dropped_images
                        && matches!(code, 400 | 413 | 415 | 422)
                    {
                        if let Some(text_only) = strip_images_from_body(&body) {
                            if looks_vision_unsupported {
                                should_cache_no_vision = true;
                            }
                            dropped_images = true;
                            last_downgrade = Some(CompatDowngrade::Images);
                            compat_downgrades += 1;
                            body = text_only;
                            continue;
                        }
                    }
                    if compat_downgrades < 4 && !dropped_json_mode && matches!(code, 400 | 422) {
                        if let Some(no_json) = strip_field_from_body(&body, "response_format") {
                            dropped_json_mode = true;
                            last_downgrade = Some(CompatDowngrade::JsonMode);
                            compat_downgrades += 1;
                            body = no_json;
                            continue;
                        }
                    }
                    if compat_downgrades < 4 && !dropped_keep_alive && matches!(code, 400 | 422) {
                        if let Some(no_ka) = strip_field_from_body(&body, "keep_alive") {
                            dropped_keep_alive = true;
                            last_downgrade = Some(CompatDowngrade::KeepAlive);
                            compat_downgrades += 1;
                            body = no_ka;
                            continue;
                        }
                    }
                    if compat_downgrades < 4 && !dropped_thinking && matches!(code, 400 | 422) {
                        if let Some(no_thinking) = strip_thinking_from_body(&body) {
                            dropped_thinking = true;
                            last_downgrade = Some(CompatDowngrade::Thinking);
                            compat_downgrades += 1;
                            body = no_thinking;
                            continue;
                        }
                    }
                    let last_err = CoreError::msg(format!(
                        "模型接口返回 {code}{}：{}",
                        status_hint(code),
                        error_detail(&text)
                    ));
                    if matches!(code, 429 | 500 | 502 | 503 | 504)
                        && network_attempt < req.max_retries
                    {
                        let shift = network_attempt.min(4);
                        let delay_secs = reply
                            .retry_after
                            .unwrap_or(2u64.saturating_mul(1u64 << shift))
                            .min(15);
                        if let Some(deadline) = req.deadline {
                            if Instant::now() + Duration::from_secs(delay_secs) >= deadline {
                                return Err(CoreError::msg(
                                    "本次分析总耗时超出上限，已中止以释放队列",
                                ));
                            }
                        }
                        if !sleep_cancellable(Duration::from_secs(delay_secs), cancel) {
                            return Err(CoreError::cancelled());
                        }
                        network_attempt += 1;
                        continue;
                    }
                    return Err(last_err);
                }
                Err(err) => {
                    let last_err = if err.timeout {
                        CoreError::msg(format!(
                            "模型请求超时（{} 秒）",
                            attempt_timeout.as_secs()
                        ))
                    } else {
                        CoreError::msg(format!("无法连接模型服务（{url}）：{}", err.message))
                    };
                    if network_attempt < req.max_retries && !err.timeout {
                        let shift = network_attempt.min(4);
                        let delay = Duration::from_secs((1u64 << shift).min(15));
                        if let Some(deadline) = req.deadline {
                            if Instant::now() + delay >= deadline {
                                return Err(CoreError::msg(
                                    "本次分析总耗时超出上限，已中止以释放队列",
                                ));
                            }
                        }
                        if !sleep_cancellable(delay, cancel) {
                            return Err(CoreError::cancelled());
                        }
                        network_attempt += 1;
                        continue;
                    }
                    return Err(last_err);
                }
            }
        }
    }

    fn probe(&self, settings: &ModelSettings, api_key: &str) -> ModelProbe {
        probe_model(settings, api_key)
    }

    fn fetch_models(&self, base_url: &str, api_key: &str) -> Result<Vec<RemoteModelInfo>> {
        fetch_models(base_url, api_key)
    }
}

/// 参考 Collate `fetch_models`：拉取远端 OpenAI 兼容接口的 `/models` 列表（复用共享客户端、禁用重定向）。
pub fn fetch_models(base_url: &str, api_key: &str) -> Result<Vec<RemoteModelInfo>> {
    let trimmed = crate::model::normalize_base_url(base_url);
    if trimmed.is_empty() {
        return Err(CoreError::msg("请先填写 API 地址"));
    }
    let url = format!("{trimmed}/models");
    let http = shared_async_http()?;
    let rt = shared_runtime()?;
    let api_key = Zeroizing::new(api_key.trim().to_string());
    let (tx, rx) = mpsc::sync_channel::<Result<(u16, String)>>(1);
    rt.spawn(async move {
        let mut req = http
            .get(&url)
            .timeout(Duration::from_secs(15))
            .header("Accept", "application/json");
        if !api_key.is_empty() {
            req = req.bearer_auth(api_key.as_str());
        }
        let res = match req.send().await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                match read_bounded_async_response(resp, MAX_META_RESPONSE_BYTES).await {
                    Ok(text) => Ok((status, text)),
                    Err(e) => Err(CoreError::msg(format!("读取模型列表响应失败：{}", e.message))),
                }
            }
            Err(e) => Err(CoreError::msg(format!("拉取模型列表失败：{e}"))),
        };
        let _ = tx.send(res);
    });
    let (status, text) = rx
        .recv()
        .map_err(|_| CoreError::msg("拉取模型列表任务异常退出"))??;
    if !(200..300).contains(&status) {
        return Err(CoreError::msg(format!(
            "拉取模型列表失败（HTTP {status}）：{}",
            error_detail(&text)
        )));
    }
    let payload: Value =
        serde_json::from_str(&text).map_err(|_| CoreError::msg("模型列表响应不是合法 JSON"))?;
    let raw_list = payload
        .as_array()
        .or_else(|| payload.get("data").and_then(Value::as_array))
        .or_else(|| payload.get("models").and_then(Value::as_array))
        .cloned()
        .unwrap_or_default();

    let mut seen: BTreeMap<String, RemoteModelInfo> = BTreeMap::new();
    for item in raw_list {
        let Some(rec) = item.as_object() else {
            continue;
        };
        let id = rec
            .get("id")
            .or_else(|| rec.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if id.is_empty() || id.len() > 200 {
            continue;
        }
        let ctx = rec
            .get("context_length")
            .or_else(|| rec.get("max_context_length"))
            .or_else(|| rec.get("context_window"))
            .and_then(Value::as_u64);
        seen.entry(id.to_string()).or_insert(RemoteModelInfo {
            id: id.to_string(),
            context_tokens: ctx,
        });
    }
    Ok(seen.into_values().collect())
}

/// 测试连接：发一条极小的 chat 请求验证地址、模型与 Key（复用共享客户端、禁用重定向）。
pub fn probe_model(settings: &ModelSettings, api_key: &str) -> ModelProbe {
    let settings = settings.clone().sanitized();
    if settings.base_url.is_empty() || settings.model.is_empty() {
        return ModelProbe {
            ok: false,
            message: "请先填写 API 地址与模型名".into(),
            latency_ms: None,
        };
    }
    let is_local = crate::model::is_loopback_base_url(&settings.base_url);
    if api_key.trim().is_empty() && !is_local {
        return ModelProbe {
            ok: false,
            message: "尚未填写 API Key".into(),
            latency_ms: None,
        };
    }
    let started = Instant::now();
    let http = match shared_async_http() {
        Ok(client) => client,
        Err(e) => {
            return ModelProbe {
                ok: false,
                message: e.to_string(),
                latency_ms: None,
            };
        }
    };
    let rt = match shared_runtime() {
        Ok(r) => r,
        Err(e) => {
            return ModelProbe {
                ok: false,
                message: e.to_string(),
                latency_ms: None,
            };
        }
    };
    let url = format!(
        "{}/chat/completions",
        settings.base_url.trim_end_matches('/')
    );
    let max_key = if uses_max_completion_tokens(&settings.model) {
        "max_completion_tokens"
    } else {
        "max_tokens"
    };
    let mut body = json!({
        "model": settings.model,
        "messages": [{ "role": "user", "content": "ping" }],
        "stream": false
    });
    if let Some(obj) = body.as_object_mut() {
        obj.insert(max_key.into(), json!(16));
    }
    let timeout = Duration::from_secs(settings.timeout_secs.min(60));
    let api_key = Zeroizing::new(api_key.trim().to_string());
    let (tx, rx) = mpsc::sync_channel::<RawReply>(1);
    rt.spawn(async move {
        let mut req = http
            .post(&url)
            .timeout(timeout)
            .header("Accept", "application/json")
            .json(&body);
        if !api_key.is_empty() {
            req = req.bearer_auth(api_key.as_str());
        }
        let reply = match req.send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                let body = read_bounded_async_response(response, MAX_META_RESPONSE_BYTES).await;
                RawReply {
                    status,
                    retry_after: None,
                    body,
                }
            }
            Err(e) => RawReply {
                status: 0,
                retry_after: None,
                body: Err(RawHttpError {
                    timeout: e.is_timeout(),
                    message: e.to_string(),
                }),
            },
        };
        let _ = tx.send(reply);
    });
    let reply = match rx.recv() {
        Ok(r) => r,
        Err(_) => {
            return ModelProbe {
                ok: false,
                message: "连接测试任务异常退出".into(),
                latency_ms: None,
            };
        }
    };
    let latency = Some(started.elapsed().as_millis() as u64);
    match reply.body {
        Ok(text) => {
            if (200..300).contains(&reply.status) {
                match serde_json::from_str::<Value>(&text) {
                    Ok(v) if v.get("choices").is_some() => ModelProbe {
                        ok: true,
                        message: format!("连接成功：{} / {}", settings.base_url, settings.model),
                        latency_ms: latency,
                    },
                    _ => ModelProbe {
                        ok: false,
                        message: format!("响应格式不像 Chat Completions：{}", tail(&text, 200)),
                        latency_ms: latency,
                    },
                }
            } else {
                let code = reply.status;
                ModelProbe {
                    ok: false,
                    message: format!(
                        "接口返回 {code}{}：{}",
                        status_hint(code),
                        error_detail(&text)
                    ),
                    latency_ms: latency,
                }
            }
        }
        Err(e) => ModelProbe {
            ok: false,
            message: if e.timeout {
                "连接超时".into()
            } else if reply.status != 0 {
                format!("读取响应失败：{}", e.message)
            } else {
                format!("连接失败：{}", e.message)
            },
            latency_ms: if reply.status != 0 { latency } else { None },
        },
    }
}

// --------------------------------------------------------------------------- Mock & Record-Replay Providers

/// 录制的请求快照，用于单测断言与离线回放。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordedRequest {
    pub model: String,
    pub messages: Vec<Value>,
    pub has_tools: bool,
    pub max_tokens: u32,
}

type MockHandler = Box<dyn Fn(&ChatRequest<'_>) -> Result<ChatReply> + Send + Sync>;

/// 内存 Mock Provider：支持 FIFO 队列回复或自定义回调，记录全部请求供断言，彻底摆脱手搓 TCP 服务器。
pub struct MockLlmProvider {
    queue: Mutex<VecDeque<Result<ChatReply>>>,
    handler: Option<MockHandler>,
    recorded: Mutex<Vec<RecordedRequest>>,
}

impl MockLlmProvider {
    pub fn from_replies(replies: impl IntoIterator<Item = Result<ChatReply>>) -> Self {
        Self {
            queue: Mutex::new(replies.into_iter().collect()),
            handler: None,
            recorded: Mutex::new(Vec::new()),
        }
    }

    pub fn from_handler<F>(handler: F) -> Self
    where
        F: Fn(&ChatRequest<'_>) -> Result<ChatReply> + Send + Sync + 'static,
    {
        Self {
            queue: Mutex::new(VecDeque::new()),
            handler: Some(Box::new(handler)),
            recorded: Mutex::new(Vec::new()),
        }
    }

    pub fn push_reply(&self, reply: Result<ChatReply>) {
        self.queue
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push_back(reply);
    }

    pub fn recorded_requests(&self) -> Vec<RecordedRequest> {
        self.recorded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 快捷构造纯文本回复。
    pub fn text_reply(content: impl Into<String>) -> ChatReply {
        ChatReply {
            message: json!({
                "role": "assistant",
                "content": content.into(),
            }),
            finish_reason: Some("stop".into()),
            usage: None,
        }
    }

    /// 快捷构造带工具调用的回复。
    pub fn tool_call_reply(calls: Vec<Value>) -> ChatReply {
        ChatReply {
            message: json!({
                "role": "assistant",
                "content": "",
                "tool_calls": calls,
            }),
            finish_reason: Some("tool_calls".into()),
            usage: None,
        }
    }
}

impl LlmProvider for MockLlmProvider {
    fn requires_endpoint_config(&self) -> bool {
        false
    }

    fn chat(&self, req: &ChatRequest<'_>, cancel: Option<&AtomicBool>) -> Result<ChatReply> {
        if is_cancelled(cancel) {
            return Err(CoreError::cancelled());
        }
        self.recorded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(RecordedRequest {
                model: req.settings.model.clone(),
                messages: req.messages.to_vec(),
                has_tools: !req.tools.is_empty(),
                max_tokens: req.max_tokens,
            });
        if let Some(reply) = self
            .queue
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop_front()
        {
            return reply;
        }
        if let Some(ref handler) = self.handler {
            return handler(req);
        }
        Err(CoreError::msg("MockLlmProvider 队列已耗尽且未配置回调"))
    }

    fn probe(&self, settings: &ModelSettings, _api_key: &str) -> ModelProbe {
        ModelProbe {
            ok: true,
            message: format!("Mock 连接成功：{}", settings.model),
            latency_ms: Some(1),
        }
    }

    fn fetch_models(&self, _base_url: &str, _api_key: &str) -> Result<Vec<RemoteModelInfo>> {
        Ok(vec![RemoteModelInfo {
            id: "mock-model".into(),
            context_tokens: Some(128_000),
        }])
    }
}

/// 录制回放磁带条目（可序列化为 JSON 持久化，用于 0 Token 成本回归测试）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CassetteEntry {
    pub request: RecordedRequest,
    pub reply: ChatReply,
}

enum ReplayMode {
    Record {
        inner: Arc<dyn LlmProvider>,
        entries: Mutex<Vec<CassetteEntry>>,
    },
    Replay {
        queue: Mutex<VecDeque<CassetteEntry>>,
    },
}

/// 录制 / 回放 Provider：第一次运行真实模型录成 JSON，后续离线秒级回放。
pub struct RecordReplayProvider {
    mode: ReplayMode,
}

impl RecordReplayProvider {
    pub fn recorder(inner: Arc<dyn LlmProvider>) -> Self {
        Self {
            mode: ReplayMode::Record {
                inner,
                entries: Mutex::new(Vec::new()),
            },
        }
    }

    pub fn replayer(entries: Vec<CassetteEntry>) -> Self {
        Self {
            mode: ReplayMode::Replay {
                queue: Mutex::new(entries.into_iter().collect()),
            },
        }
    }

    pub fn from_json(raw: &str) -> Result<Self> {
        let entries: Vec<CassetteEntry> = serde_json::from_str(raw)?;
        Ok(Self::replayer(entries))
    }

    pub fn export_entries(&self) -> Vec<CassetteEntry> {
        match &self.mode {
            ReplayMode::Record { entries, .. } => entries
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
            ReplayMode::Replay { queue } => queue
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .cloned()
                .collect(),
        }
    }

    pub fn export_json(&self) -> Result<String> {
        Ok(serde_json::to_string_pretty(&self.export_entries())?)
    }
}

impl LlmProvider for RecordReplayProvider {
    fn requires_endpoint_config(&self) -> bool {
        match &self.mode {
            ReplayMode::Record { inner, .. } => inner.requires_endpoint_config(),
            ReplayMode::Replay { .. } => false,
        }
    }

    fn chat(&self, req: &ChatRequest<'_>, cancel: Option<&AtomicBool>) -> Result<ChatReply> {
        if is_cancelled(cancel) {
            return Err(CoreError::cancelled());
        }
        match &self.mode {
            ReplayMode::Record { inner, entries } => {
                let reply = inner.chat(req, cancel)?;
                entries
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(CassetteEntry {
                        request: RecordedRequest {
                            model: req.settings.model.clone(),
                            messages: req.messages.to_vec(),
                            has_tools: !req.tools.is_empty(),
                            max_tokens: req.max_tokens,
                        },
                        reply: reply.clone(),
                    });
                Ok(reply)
            }
            ReplayMode::Replay { queue } => queue
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .pop_front()
                .map(|entry| entry.reply)
                .ok_or_else(|| CoreError::msg("RecordReplayProvider 回放磁带已耗尽")),
        }
    }

    fn probe(&self, settings: &ModelSettings, api_key: &str) -> ModelProbe {
        match &self.mode {
            ReplayMode::Record { inner, .. } => inner.probe(settings, api_key),
            ReplayMode::Replay { .. } => ModelProbe {
                ok: true,
                message: format!("回放模式就绪：{}", settings.model),
                latency_ms: Some(0),
            },
        }
    }

    fn fetch_models(&self, base_url: &str, api_key: &str) -> Result<Vec<RemoteModelInfo>> {
        match &self.mode {
            ReplayMode::Record { inner, .. } => inner.fetch_models(base_url, api_key),
            ReplayMode::Replay { .. } => Ok(vec![]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn cancellation_short_circuits_chat_and_sleep() {
        let settings = ModelSettings {
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "test-model".into(),
            ..Default::default()
        };
        let provider = OpenAiCompatProvider;
        let cancel = AtomicBool::new(true);
        let started = Instant::now();
        let msgs = [json!({ "role": "user", "content": "hi" })];
        let req = ChatRequest {
            settings: &settings,
            api_key: "test-key",
            messages: &msgs,
            tools: &[],
            deadline: None,
            max_retries: 0,
            max_tokens: 256,
            json_mode: false,
        };
        let err = provider.chat(&req, Some(&cancel)).unwrap_err();
        assert!(err.is_cancelled());
        assert!(!sleep_cancellable(Duration::from_secs(5), Some(&cancel)));
        assert!(started.elapsed() < Duration::from_millis(300));
    }

    #[test]
    fn chat_aborts_in_flight_request_once_cancelled() {
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                thread::sleep(Duration::from_secs(3));
            }
        });
        let settings = ModelSettings {
            base_url: format!("http://{addr}/v1"),
            model: "test-model".into(),
            timeout_secs: 30,
            ..Default::default()
        };
        let provider = OpenAiCompatProvider;
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            flag.store(true, Ordering::SeqCst);
        });

        let started = Instant::now();
        let msgs = [json!({ "role": "user", "content": "hi" })];
        let req = ChatRequest {
            settings: &settings,
            api_key: "test-key",
            messages: &msgs,
            tools: &[],
            deadline: None,
            max_retries: 0,
            max_tokens: 256,
            json_mode: false,
        };
        let err = provider.chat(&req, Some(&cancel)).unwrap_err();
        assert!(err.is_cancelled());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "取消后应立即返回，而不是等待请求超时"
        );
    }

    #[test]
    fn chat_400_strips_thinking_before_images_and_decouples_retry_budget() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let req_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let req_count_srv = req_count.clone();
        thread::spawn(move || {
            for incoming in listener.incoming().take(3) {
                let Ok(mut stream) = incoming else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                    if header_end.is_none()
                        && let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&req[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && req.len() >= end + content_len
                    {
                        break;
                    }
                }
                let body_bytes = header_end.map(|e| &req[e..]).unwrap_or(&[]);
                let parsed: Value = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);
                req_count_srv.fetch_add(1, Ordering::SeqCst);
                let has_thinking =
                    parsed.get("thinking").is_some() || parsed.get("reasoning_effort").is_some();
                let has_image = parsed
                    .pointer("/messages/0/content")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .any(|p| p.get("type").and_then(|t| t.as_str()) == Some("image_url"))
                    })
                    .unwrap_or(false);
                let (status, resp_body) = if has_thinking {
                    (
                        "400 Bad Request",
                        r#"{"error":{"message":"unsupported reasoning_effort"}}"#.to_string(),
                    )
                } else {
                    assert!(
                        has_image,
                        "优先剥离 thinking 参数时，不得误丢原始截图：{parsed}"
                    );
                    (
                        "200 OK",
                        r#"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"ok-with-image"}}]}"#
                            .to_string(),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let settings = ModelSettings {
            preset_id: "compatible".into(),
            base_url: format!("http://{addr}/v1"),
            model: "vision-model".into(),
            thinking: "disabled".into(),
            max_rounds: 6,
            timeout_secs: 15,
        };
        let provider = OpenAiCompatProvider;
        let messages = vec![json!({
            "role": "user",
            "content": [
                { "type": "text", "text": "看下截图" },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } }
            ]
        })];
        let req = ChatRequest {
            settings: &settings,
            api_key: "",
            messages: &messages,
            tools: &[],
            deadline: None,
            max_retries: 0,
            max_tokens: 256,
            json_mode: false,
        };
        let reply = provider.chat(&req, None).unwrap();
        assert_eq!(
            reply.message.get("content").and_then(|v| v.as_str()),
            Some("ok-with-image")
        );
        assert_eq!(req_count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn strip_thinking_removes_all_dialect_keys() {
        let body = json!({
            "model": "deepseek-flash",
            "thinking": { "type": "disabled" },
            "reasoning_effort": "none",
            "messages": []
        });
        let stripped = strip_thinking_from_body(&body).unwrap();
        assert!(stripped.get("thinking").is_none());
        assert!(stripped.get("reasoning_effort").is_none());
        assert!(strip_thinking_from_body(&stripped).is_none());
    }

    #[test]
    fn record_and_replay_provider_roundtrips_json_cassette() {
        let mock = Arc::new(MockLlmProvider::from_replies([
            Ok(MockLlmProvider::text_reply("first")),
            Ok(MockLlmProvider::text_reply("second")),
        ]));
        let recorder = RecordReplayProvider::recorder(mock);
        let settings = ModelSettings::default();
        let msgs = [json!({ "role": "user", "content": "ping" })];
        let req = ChatRequest {
            settings: &settings,
            api_key: "",
            messages: &msgs,
            tools: &[],
            deadline: None,
            max_retries: 0,
            max_tokens: 64,
            json_mode: false,
        };
        assert_eq!(
            recorder.chat(&req, None).unwrap().message["content"],
            "first"
        );
        assert_eq!(
            recorder.chat(&req, None).unwrap().message["content"],
            "second"
        );
        let cassette_json = recorder.export_json().unwrap();
        let replayer = RecordReplayProvider::from_json(&cassette_json).unwrap();
        assert_eq!(
            replayer.chat(&req, None).unwrap().message["content"],
            "first"
        );
        assert_eq!(
            replayer.chat(&req, None).unwrap().message["content"],
            "second"
        );
        assert!(replayer.chat(&req, None).is_err());
    }

    #[test]
    fn chat_400_downgrades_json_mode_and_caches_unsupported_endpoint() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let total_reqs = Arc::new(AtomicUsize::new(0));
        let json_mode_reqs = Arc::new(AtomicUsize::new(0));
        let total_srv = total_reqs.clone();
        let jm_srv = json_mode_reqs.clone();

        std::thread::spawn(move || {
            for incoming in listener.incoming().take(3) {
                let Ok(mut stream) = incoming else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                    if header_end.is_none()
                        && let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&req[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && req.len() >= end + content_len
                    {
                        break;
                    }
                }
                let body_bytes = header_end.map(|e| &req[e..]).unwrap_or(&[]);
                let parsed: Value = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);
                total_srv.fetch_add(1, Ordering::SeqCst);
                let has_json_mode = parsed.get("response_format").is_some();
                if has_json_mode {
                    jm_srv.fetch_add(1, Ordering::SeqCst);
                }
                let (status, resp_body) = if has_json_mode {
                    (
                        "400 Bad Request",
                        r#"{"error":{"message":"response_format json_object is not supported"}}"#
                            .to_string(),
                    )
                } else {
                    (
                        "200 OK",
                        r#"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"{\"action\":\"ignore\"}"}}]}"#
                            .to_string(),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let settings = ModelSettings {
            preset_id: "compatible".into(),
            base_url: format!("http://{addr}/v1"),
            model: "local-no-json-mode".into(),
            thinking: "default".into(),
            max_rounds: 6,
            timeout_secs: 15,
        };
        let provider = OpenAiCompatProvider;
        let messages = vec![json!({ "role": "user", "content": "test" })];
        let req = ChatRequest {
            settings: &settings,
            api_key: "",
            messages: &messages,
            tools: &[],
            deadline: None,
            max_retries: 0,
            max_tokens: 128,
            json_mode: true,
        };
        // 首次调用：先带 response_format 被 400 拒绝，自动降级重试成功（共 2 次请求）
        let reply1 = provider.chat(&req, None).unwrap();
        assert_eq!(
            reply1.message.get("content").and_then(|v| v.as_str()),
            Some("{\"action\":\"ignore\"}")
        );
        assert_eq!(total_reqs.load(Ordering::SeqCst), 2);
        assert_eq!(json_mode_reqs.load(Ordering::SeqCst), 1);

        // 第二次调用：命中能力降级缓存，直接省略 response_format，一次成功
        let reply2 = provider.chat(&req, None).unwrap();
        assert_eq!(
            reply2.message.get("content").and_then(|v| v.as_str()),
            Some("{\"action\":\"ignore\"}")
        );
        assert_eq!(total_reqs.load(Ordering::SeqCst), 3);
        assert_eq!(json_mode_reqs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn unrelated_400_does_not_poison_json_mode_cache() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let json_mode_reqs = Arc::new(AtomicUsize::new(0));
        let req_seq = Arc::new(AtomicUsize::new(0));
        let jm_srv = json_mode_reqs.clone();
        let seq_srv = req_seq.clone();

        std::thread::spawn(move || {
            for incoming in listener.incoming().take(3) {
                let Ok(mut stream) = incoming else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                    if header_end.is_none()
                        && let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&req[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && req.len() >= end + content_len
                    {
                        break;
                    }
                }
                let body_bytes = header_end.map(|e| &req[e..]).unwrap_or(&[]);
                let parsed: Value = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);
                let idx = seq_srv.fetch_add(1, Ordering::SeqCst);
                if parsed.get("response_format").is_some() {
                    jm_srv.fetch_add(1, Ordering::SeqCst);
                }
                // 前 2 次模拟无关错误（如 context_length_exceeded，降级重试仍失败），第 3 次（新请求）返回 200
                let (status, resp_body) = if idx < 2 {
                    (
                        "400 Bad Request",
                        r#"{"error":{"message":"context_length_exceeded"}}"#.to_string(),
                    )
                } else {
                    (
                        "200 OK",
                        r#"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"{\"action\":\"ignore\"}"}}]}"#
                            .to_string(),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let settings = ModelSettings {
            preset_id: "compatible".into(),
            base_url: format!("http://{addr}/v1"),
            model: "transient-400-model".into(),
            thinking: "default".into(),
            max_rounds: 6,
            timeout_secs: 15,
        };
        let provider = OpenAiCompatProvider;
        let messages = vec![json!({ "role": "user", "content": "test" })];
        let req = ChatRequest {
            settings: &settings,
            api_key: "",
            messages: &messages,
            tools: &[],
            deadline: None,
            max_retries: 0,
            max_tokens: 128,
            json_mode: true,
        };
        // 首次调用因无关 400 失败，绝不得污染 NO_JSON_MODE_CACHE
        assert!(provider.chat(&req, None).is_err());
        // 第二次调用必须仍携带 response_format
        assert!(provider.chat(&req, None).is_ok());
        assert_eq!(
            json_mode_reqs.load(Ordering::SeqCst),
            2,
            "无关 400 失败不得污染 NO_JSON_MODE_CACHE，下次正常请求必须仍带 response_format"
        );
    }
}
