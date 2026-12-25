//! 面向 RPC 的用例编排：钉钉本地 SQLite 只读采集、项目库、多对多关联、两阶段 AI 路由与只读分析。

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering},
    },
};

use serde::{Deserialize, Serialize};

use crate::{
    audit,
    builtin::{self, DetectionOutcome, DetectionResult},
    dingtalk::{
        account, crypto,
        snapshot::{MAX_MESSAGES_PER_SCAN, ParsedMessage, Snapshot, build_snapshot},
    },
    error::{CoreError, Result},
    ingest,
    model::{
        AUDIT_RETENTION_MS, AuditConversationSummary, AuditExportInput, AuditExportResult,
        AuditStats, AuditTodoExportInput, Binding, BindingInput, Bootstrap, ConversationInfo,
        DetectionRunEntry, FIXED_MAX_ROUNDS, ModelInfo, ModelProbe, ModelProbeInput,
        ModelSaveInput, ModelSettings, NewTodo, Project, ProjectInput, RemoteModelInfo, Settings,
        SourceStatus, Todo, TokenUsage, ToolTraceEntry, TriageLogEntry, now_ms,
    },
    secrets::{MODEL_API_KEY, SecretVault},
    store::{AppStore, PrecedingMessage},
};

struct AppliedTriage {
    changed: bool,
    outcome: &'static str,
    target_todo_id: Option<String>,
}

struct TriageAuditParams<'a> {
    store: &'a AppStore,
    audit_enabled: bool,
    batch: &'a ingest::MessageBatch,
    conv_type: &'a str,
    conv_title: &'a str,
    trigger: &'a str,
    is_outbound_reply: bool,
    stage: &'a str,
    outcome: &'a str,
    matched_rule: &'a str,
    target_todo_id: Option<String>,
    model: &'a str,
    raw_response: &'a str,
    decision_json: &'a str,
    duration_ms: i64,
    usage: Option<TokenUsage>,
}

fn record_triage_audit(params: TriageAuditParams<'_>) {
    if !params.audit_enabled {
        return;
    }
    let msg_keys: Vec<String> = params
        .batch
        .messages
        .iter()
        .map(|m| format!("{}:{}", m.cid, m.mid))
        .collect();
    let entry = TriageLogEntry {
        id: String::new(),
        cid: params.batch.cid.clone(),
        conv_type: params.conv_type.to_string(),
        conv_title: params.conv_title.to_string(),
        sender_id: params.batch.sender_id,
        sender_name: params.batch.sender_name.clone(),
        msg_keys,
        first_msg_time: params.batch.first_time,
        last_msg_time: params.batch.last_time,
        content: params.batch.combined_text.clone(),
        image_count: params.batch.images.len() as i64,
        mentions_me: params.batch.mentions_me,
        mentions_all: params.batch.messages.iter().any(|m| m.mentions_all),
        quote_mid: params.batch.quote_mid,
        trigger: params.trigger.to_string(),
        is_outbound_reply: params.is_outbound_reply,
        stage: params.stage.to_string(),
        outcome: params.outcome.to_string(),
        matched_rule: params.matched_rule.to_string(),
        target_todo_id: params.target_todo_id,
        model: params.model.to_string(),
        raw_response: params.raw_response.to_string(),
        decision_json: params.decision_json.to_string(),
        duration_ms: params.duration_ms,
        usage: params.usage,
        created_at: now_ms(),
    };
    let _ = params.store.insert_triage_log(&entry);
}

/// 比较两个 API Base URL 是否属于同一来源（协议 + 主机 + 有效端口一致，且禁止凭据跨越不同来源）。
fn same_api_origin(saved_url: &str, target_url: &str) -> bool {
    let Ok(saved) = reqwest::Url::parse(saved_url.trim()) else {
        return false;
    };
    let Ok(target) = reqwest::Url::parse(target_url.trim()) else {
        return false;
    };
    if !matches!(saved.scheme(), "http" | "https") || !matches!(target.scheme(), "http" | "https") {
        return false;
    }
    let (Some(sh), Some(th)) = (saved.host_str(), target.host_str()) else {
        return false;
    };
    saved.scheme().eq_ignore_ascii_case(target.scheme())
        && sh.eq_ignore_ascii_case(th)
        && saved.port_or_known_default() == target.port_or_known_default()
}

/// 规范化允许读取消息图片的根目录列表，用于多模态外发前二次路径白名单校验。
fn canonical_image_roots_for(account_dir: &Path) -> Vec<PathBuf> {
    allowed_image_roots_for(account_dir)
        .into_iter()
        .filter_map(|p| fs::canonicalize(p).ok())
        .collect()
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// 计算允许读取消息图片的根目录（当前钉钉账号目录及其直接父级钉钉数据根目录），
/// 防止消息 JSON 中的 `blurredPath` 指向任意本地敏感图片并被外传给云端模型。
fn allowed_image_roots_for(account_dir: &Path) -> Vec<PathBuf> {
    let mut roots = vec![account_dir.to_path_buf()];
    if let Some(parent) = account_dir.parent() {
        // 仅当父目录是正常的钉钉数据目录（非根目录本身）时加入，兼容同级共享图片缓存目录
        if parent.parent().is_some() {
            roots.push(parent.to_path_buf());
        }
    }
    roots
}

/// 把「我主动发起」的上下文消息转换为待写入时间线的结构。
fn preceding_for_store(rows: Vec<&ParsedMessage>) -> Vec<PrecedingMessage> {
    rows.into_iter()
        .map(|m| PrecedingMessage {
            msg_key: format!("{}:{}", m.cid, m.mid),
            sender_id: m.sender_id,
            sender_name: "我".to_string(),
            content: m.text.clone(),
            msg_time: m.created_at,
            images: m.images.clone(),
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedAccount {
    pub dir: PathBuf,
    pub version: String,
    pub uid: String,
}

struct Inner {
    store: AppStore,
    settings: Settings,
    source: SourceStatus,
    resolved: Option<ResolvedAccount>,
    has_deferred_batches: bool,
    settled_msg_keys: HashSet<String>,
    settled_msg_order: VecDeque<String>,
}

impl Inner {
    fn mark_settled(&mut self, msg_key: String) {
        if !self.settled_msg_keys.insert(msg_key.clone()) {
            return;
        }
        self.settled_msg_order.push_back(msg_key);
        while self.settled_msg_order.len() > 2000 {
            if let Some(oldest) = self.settled_msg_order.pop_front() {
                self.settled_msg_keys.remove(&oldest);
            }
        }
    }
}

const CANCEL_REASON_STOPPED: &str = "已停止分析";
const CANCEL_REASON_FOLLOWUP: &str = "因新追问消息归并重新分析";
const CANCEL_REASON_HUMAN_TAKEOVER: &str = "我方已在钉钉实时回复，已自动暂停分析";
const CANCEL_REASON_RESOLVED_BY_SENDER: &str = "对方确认问题已解决，已自动停止分析";
const CANCEL_REASON_RECALLED: &str = "原消息已被对方撤回";

/// 当前正在进行的分析任务及其停止信号与运行中追问注入通道（OpenClaw `steer` 模式）。
struct ActiveDetection {
    todo_id: String,
    cancel: Arc<AtomicBool>,
    reason: Option<&'static str>,
    rounds_completed: Arc<AtomicU32>,
    steer_state: Arc<Mutex<builtin::SteerState>>,
}

/// 明文快照生命周期守卫：无论正常返回、`?` 早退还是 panic，离开作用域时都清理临时库。
/// 必须在 `Snapshot` 之前声明，确保连接先关闭再删除（Windows 文件句柄约束）。
struct SnapshotGuard {
    path: PathBuf,
}

impl SnapshotGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for SnapshotGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        for suffix in ["-wal", "-shm", "-journal"] {
            let _ = fs::remove_file(crypto::append_suffix(&self.path, suffix));
        }
    }
}

/// 明文快照句柄与临时文件生命周期绑定：Rust 按字段声明顺序析构，
/// 确保 `snapshot`（SQLite 连接）必然先于 `_guard`（文件删除）释放，
/// 避免 Windows 句柄未关闭导致明文快照清理失败。
struct GuardedSnapshot {
    snapshot: Snapshot,
    _guard: SnapshotGuard,
}

impl std::ops::Deref for GuardedSnapshot {
    type Target = Snapshot;

    fn deref(&self) -> &Self::Target {
        &self.snapshot
    }
}

/// 活跃分析任务 RAII 守卫：无论正常结束、`?` 提前返回还是 panic，离开作用域时都关闭 steer 接收、
/// 清理 `active_detection` 槽位，并在未解除守卫（异常 panic）时将任务标记为 failed，避免永久卡在 detecting。
struct ActiveDetectionGuard<'a> {
    service: &'a Service,
    todo_id: String,
    status_version: i64,
    cancel: Arc<AtomicBool>,
    disarmed: bool,
}

impl<'a> ActiveDetectionGuard<'a> {
    fn disarm_and_take_reason(&mut self) -> Option<&'static str> {
        self.disarmed = true;
        self.service
            .clear_active_detection(&self.todo_id, &self.cancel)
    }
}

impl Drop for ActiveDetectionGuard<'_> {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        let _ = self
            .service
            .clear_active_detection(&self.todo_id, &self.cancel);
        let inner = self.service.lock();
        let _ = inner.store.fail_detection_if_active(
            &self.todo_id,
            self.status_version,
            "AI 分析执行意外中断，请重试",
        );
    }
}

fn cleanup_snapshots_in_dir(snapshots_dir: &Path, keep: Option<&Path>) {
    let Ok(entries) = fs::read_dir(snapshots_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if Some(path.as_path()) == keep {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("dingtalk_") {
            let _ = fs::remove_file(&path);
        }
    }
}

pub struct Service {
    #[allow(dead_code)]
    data_dir: PathBuf,
    snapshots_dir: PathBuf,
    app_version: String,
    vault: SecretVault,
    minimize_to_tray: AtomicBool,
    last_audit_prune_ms: AtomicI64,
    poll_lock: Mutex<()>,
    detect_lock: Mutex<()>,
    active_detection: Mutex<Option<ActiveDetection>>,
    inner: Mutex<Inner>,
}

impl Service {
    pub fn new(data_dir: &Path, app_version: &str) -> Result<Self> {
        fs::create_dir_all(data_dir)?;
        let snapshots_dir = data_dir.join("snapshots");
        ensure_private_dir(&snapshots_dir)?;
        let audit_snapshots_dir = snapshots_dir.join("audit");
        if audit_snapshots_dir.exists() {
            let _ = ensure_private_dir(&audit_snapshots_dir);
        }
        // 启动时无条件清理异常退出/强杀可能残留的历史明文快照（即使当前处于暂停监听状态）
        cleanup_snapshots_in_dir(&snapshots_dir, None);
        cleanup_snapshots_in_dir(&audit_snapshots_dir, None);
        let store = AppStore::open(&data_dir.join("dingtalkmate.db"))?;
        let init_now = now_ms();
        // 启动时自动清理超过 30 天的过期审计日志（即使已关闭审计开关也不让旧日志长期滞留）
        let _ = store.prune_audit_logs(init_now.saturating_sub(AUDIT_RETENTION_MS));
        let _ = store.conn().execute(
            "UPDATE todos SET status = 'pending' WHERE status = 'detecting'",
            [],
        );

        // 解析升级：v2 富文本 JSON 字符串 extension；v3 图片消息附带本地截图路径（多模态）。
        // 一次性回补最近 1 小时，把旧版本丢弃或未保存图片的消息重新按新游标扫一遍（已入队消息自动去重/补图）。
        const CONTENT_PARSER_VERSION: &str = "3";
        if store.get_meta("content_parser_version")?.as_deref() != Some(CONTENT_PARSER_VERSION) {
            if store.get_meta("cursor_ms")?.is_some() {
                let rewind = now_ms() - builtin::HISTORY_WINDOW_MS;
                store.set_meta("cursor_ms", &rewind.to_string())?;
                store.set_meta("source_fingerprint", "")?;
            }
            store.set_meta("content_parser_version", CONTENT_PARSER_VERSION)?;
        }

        // 时间线补齐升级：新建任务时把「我主动发起」的前序消息并入时间线；旧任务按触发消息回补。
        // 同样一次性回退游标回补最近 1 小时，让近期已有任务也能补齐发起前文（重复扫描自动去重）。
        const SELF_CONTEXT_VERSION: &str = "1";
        if store.get_meta("self_context_version")?.as_deref() != Some(SELF_CONTEXT_VERSION) {
            if store.get_meta("cursor_ms")?.is_some() {
                let rewind = now_ms() - builtin::HISTORY_WINDOW_MS;
                store.set_meta("cursor_ms", &rewind.to_string())?;
                store.set_meta("source_fingerprint", "")?;
            }
            store.set_meta("self_context_version", SELF_CONTEXT_VERSION)?;
        }

        let settings = store.get_settings()?;
        let minimize_to_tray = AtomicBool::new(settings.minimize_to_tray);
        let mut source: SourceStatus = store
            .get_meta("source_status")?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        source.cursor_ms = store
            .get_meta("cursor_ms")?
            .and_then(|s| s.parse::<i64>().ok());
        let resolved: Option<ResolvedAccount> = store
            .get_meta("resolved_account")?
            .and_then(|s| serde_json::from_str(&s).ok());

        let vault = SecretVault::new(data_dir)?;
        Ok(Self {
            data_dir: data_dir.to_path_buf(),
            snapshots_dir,
            app_version: app_version.to_string(),
            vault,
            minimize_to_tray,
            last_audit_prune_ms: AtomicI64::new(init_now),
            poll_lock: Mutex::new(()),
            detect_lock: Mutex::new(()),
            active_detection: Mutex::new(None),
            inner: Mutex::new(Inner {
                store,
                settings,
                source,
                resolved,
                has_deferred_batches: false,
                settled_msg_keys: HashSet::new(),
                settled_msg_order: VecDeque::new(),
            }),
        })
    }

    /// 进程退出前主动取消运行中任务并清理所有临时明文快照。
    pub fn shutdown(&self) {
        {
            let mut slot = self
                .active_detection
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(active) = slot.as_mut() {
                if active.reason.is_none() {
                    active.reason = Some(CANCEL_REASON_STOPPED);
                }
                active.cancel.store(true, Ordering::SeqCst);
                let mut steer = active
                    .steer_state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                steer.accepting = false;
            }
        }
        let _poll = self.poll_lock.try_lock();
        cleanup_snapshots_in_dir(&self.snapshots_dir, None);
        cleanup_snapshots_in_dir(&self.snapshots_dir.join("audit"), None);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn save_source(&self, inner: &mut Inner) -> Result<()> {
        inner.source.cursor_ms = inner
            .store
            .get_meta("cursor_ms")?
            .and_then(|s| s.parse::<i64>().ok());
        let text = serde_json::to_string(&inner.source)?;
        inner.store.set_meta("source_status", &text)?;
        Ok(())
    }

    fn same_path(a: &Path, b: &Path) -> bool {
        a.to_string_lossy()
            .trim_end_matches(['/', '\\'])
            .eq_ignore_ascii_case(b.to_string_lossy().trim_end_matches(['/', '\\']))
    }

    /// 在 `self.inner` 锁外完成目录扫描、日志解析与 PBKDF2 验密，仅在读写缓存时短持锁，避免阻塞 UI RPC。
    fn resolve_account_unlocked(&self, settings: &Settings) -> Result<ResolvedAccount> {
        let existing = { self.lock().resolved.clone() };

        let configured_dir = if settings.dingtalk_dir.is_empty() {
            None
        } else {
            Some(PathBuf::from(&settings.dingtalk_dir))
        };

        // 自动发现模式下每次重新扫描账号目录并比对最新活跃目录，避免切换钉钉账号后缓存永不失效
        let discovered_dir = if configured_dir.is_none() {
            account::discover_accounts()
                .first()
                .map(|a| PathBuf::from(&a.dir))
        } else {
            None
        };
        let target_dir = configured_dir.as_ref().or(discovered_dir.as_ref());

        if let Some(existing) = &existing {
            let same_dir = target_dir
                .map(|d| Self::same_path(d, &existing.dir))
                .unwrap_or(true);
            let uid_ok = settings.uid.is_empty() || settings.uid == existing.uid;
            let db = existing.dir.join("DBFiles").join("dingtalk.db");
            if same_dir && uid_ok && db.exists() && crypto::check_key(&existing.dir, &existing.uid)
            {
                return Ok(existing.clone());
            }
        }

        let dir = match configured_dir {
            Some(dir) => {
                if !dir.join("DBFiles").join("dingtalk.db").exists() {
                    return Err(CoreError::msg(format!(
                        "指定的钉钉数据目录无效（缺少 DBFiles/dingtalk.db）：{}",
                        dir.display()
                    )));
                }
                dir
            }
            None => discovered_dir.ok_or_else(|| {
                CoreError::msg(
                    "未找到本机钉钉账号目录（请先登录钉钉桌面端，或在设置中指定数据目录）",
                )
            })?,
        };

        let uid = account::resolve_uid(&dir, &settings.uid).ok_or_else(|| {
            CoreError::msg(
                "无法解析钉钉账号 UID 或密钥不匹配（请确认本机钉钉已登录，或在设置中手动填写 UID）",
            )
        })?;
        let version = if crypto::is_v2(&dir) { "v2" } else { "v3" };
        let resolved = ResolvedAccount {
            dir,
            version: version.to_string(),
            uid,
        };
        {
            let mut inner = self.lock();
            inner
                .store
                .set_meta("resolved_account", &serde_json::to_string(&resolved)?)?;
            inner.resolved = Some(resolved.clone());
        }
        Ok(resolved)
    }

    // ------------------------------------------------------------------ bootstrap / settings
    pub fn bootstrap(&self) -> Result<Bootstrap> {
        let mut inner = self.lock();
        let settings = inner.store.get_settings()?;
        inner.settings = settings.clone();
        let projects = inner.store.list_projects()?;
        let bindings = inner.store.list_bindings()?;
        let todos = inner.store.list_todos()?;
        let conversations = inner.store.list_conversations()?;
        let cursor_ms = inner
            .store
            .get_meta("cursor_ms")?
            .and_then(|s| s.parse::<i64>().ok());
        let mut source = inner.source.clone();
        source.cursor_ms = cursor_ms;
        let model_settings = inner.store.get_model_settings()?;
        let model = ModelInfo::new(&model_settings, self.vault.has(MODEL_API_KEY));
        Ok(Bootstrap {
            settings,
            projects,
            bindings,
            todos,
            conversations,
            source,
            model,
            cursor_ms,
            app_version: self.app_version.clone(),
        })
    }

    pub fn current_settings(&self) -> Settings {
        self.lock().store.get_settings().unwrap_or_default()
    }

    /// 无锁读取关闭窗口是否最小化到托盘，避免在 UI 主线程阻塞于后台轮询锁。
    pub fn minimize_to_tray(&self) -> bool {
        self.minimize_to_tray.load(Ordering::Relaxed)
    }

    pub fn save_settings(&self, settings: Settings) -> Result<Settings> {
        let mut inner = self.lock();
        let saved = inner.store.save_settings(&settings)?;
        inner.settings = saved.clone();
        self.minimize_to_tray
            .store(saved.minimize_to_tray, Ordering::Relaxed);
        Ok(saved)
    }

    // ------------------------------------------------------------------ built-in read-only model (Collate style)
    pub fn model_info(&self) -> ModelInfo {
        let settings = self.lock().store.get_model_settings().unwrap_or_default();
        ModelInfo::new(&settings, self.vault.has(MODEL_API_KEY))
    }

    pub fn save_model_settings(&self, input: ModelSaveInput) -> Result<ModelInfo> {
        let base_url = input.base_url.trim().to_string();
        let model = input.model.trim().to_string();
        if base_url.is_empty() {
            return Err(CoreError::msg("请填写模型 API 地址"));
        }
        if !base_url.starts_with("http://") && !base_url.starts_with("https://") {
            return Err(CoreError::msg("API 地址需要以 http:// 或 https:// 开头"));
        }
        if model.is_empty() {
            return Err(CoreError::msg("请填写模型名"));
        }
        let settings = ModelSettings {
            preset_id: input.preset_id.unwrap_or_else(|| "compatible".into()),
            base_url,
            model,
            thinking: input.thinking.unwrap_or_else(|| "default".into()),
            max_rounds: FIXED_MAX_ROUNDS,
            timeout_secs: input.timeout_secs.unwrap_or(120),
        }
        .sanitized();
        let saved = self.lock().store.save_model_settings(&settings)?;
        if input.clear_key {
            self.vault.delete(MODEL_API_KEY)?;
        }
        if let Some(key) = input.api_key.as_deref() {
            let key = key.trim();
            if !key.is_empty() {
                self.vault.set(MODEL_API_KEY, key)?;
            }
        }
        Ok(ModelInfo::new(&saved, self.vault.has(MODEL_API_KEY)))
    }

    pub fn probe_model(&self, input: ModelProbeInput) -> ModelProbe {
        let stored = self.lock().store.get_model_settings().unwrap_or_default();
        let saved_base_url = stored.base_url.clone();
        let input_url = input
            .base_url
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let mut settings = stored;
        if let Some(preset) = input.preset_id.filter(|s| !s.trim().is_empty()) {
            settings.preset_id = preset;
        }
        if let Some(url) = input_url.clone() {
            settings.base_url = url;
        }
        if let Some(model) = input
            .model
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            settings.model = model;
        }
        if let Some(timeout) = input.timeout_secs {
            settings.timeout_secs = timeout;
        }
        let settings = settings.sanitized();
        let allow_stored_key = input_url.is_none()
            || same_api_origin(&saved_base_url, &settings.base_url);
        let key = match input
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(k) => k.to_string(),
            None if allow_stored_key => self
                .vault
                .get(MODEL_API_KEY)
                .ok()
                .flatten()
                .unwrap_or_default(),
            None => String::new(),
        };
        builtin::probe_model(&settings, &key)
    }

    pub fn fetch_remote_models(&self, input: ModelProbeInput) -> Result<Vec<RemoteModelInfo>> {
        let stored = self.lock().store.get_model_settings().unwrap_or_default();
        let saved_base_url = stored.base_url.clone();
        let input_url = input
            .base_url
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let base_url = input_url.clone().unwrap_or_else(|| saved_base_url.clone());
        let allow_stored_key =
            input_url.is_none() || same_api_origin(&saved_base_url, &base_url);
        let key = match input
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(k) => k.to_string(),
            None if allow_stored_key => self
                .vault
                .get(MODEL_API_KEY)
                .ok()
                .flatten()
                .unwrap_or_default(),
            None => String::new(),
        };
        builtin::fetch_models(&base_url, &key)
    }

    pub fn reset_cursor(&self) -> Result<SourceStatus> {
        let _poll_guard = self
            .poll_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut inner = self.lock();
        let now = now_ms();
        inner.store.set_meta("cursor_ms", &now.to_string())?;
        inner.has_deferred_batches = false;
        self.save_source(&mut inner)?;
        Ok(inner.source.clone())
    }

    pub fn source_status(&self) -> SourceStatus {
        let mut inner = self.lock();
        inner.source.cursor_ms = inner
            .store
            .get_meta("cursor_ms")
            .ok()
            .flatten()
            .and_then(|s| s.parse::<i64>().ok());
        inner.source.clone()
    }

    // ------------------------------------------------------------------ source polling (Local SQLite)
    pub fn poll_source(&self, force: bool) -> Result<bool> {
        match self.poll_source_inner(force) {
            Ok(changed) => Ok(changed),
            Err(err) => {
                let mut inner = self.lock();
                let message = err.to_string();
                inner.source.ok = false;
                inner.source.error = Some(message.clone());
                inner.source.last_sync_error = Some(message);
                let _ = self.save_source(&mut inner);
                Err(err)
            }
        }
    }

    /// 判断当前是否具备开始监听/分析的条件：至少有一个项目资产，且 AI 引擎可用。
    /// 返回 None 表示就绪；Some(reason) 表示暂停监听的原因。
    fn listening_block_reason(&self, inner: &Inner) -> Option<String> {
        let has_projects = inner
            .store
            .list_projects()
            .map(|list| !list.is_empty())
            .unwrap_or(false);
        let model = inner.store.get_model_settings().unwrap_or_default();
        let base_url = model.base_url.trim();
        let is_local = crate::model::is_loopback_base_url(base_url);
        let ai_ready = !base_url.is_empty()
            && !model.model.trim().is_empty()
            && (is_local || self.vault.has(MODEL_API_KEY));
        match (has_projects, ai_ready) {
            (true, true) => None,
            (false, false) => Some(
                "尚未添加项目资产且未配置可用的 AI 引擎，已暂停监听钉钉消息（不读取聊天记录）"
                    .to_string(),
            ),
            (false, true) => Some(
                "尚未添加项目资产，已暂停监听钉钉消息（请先在「项目资产库」添加项目）".to_string(),
            ),
            (true, false) => Some(
                "尚未配置可用的 AI 引擎（API 地址、模型与 API Key），已暂停监听钉钉消息（不读取聊天记录）"
                    .to_string(),
            ),
        }
    }

    fn poll_source_inner(&self, force: bool) -> Result<bool> {
        let _poll_guard = match self.poll_lock.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                if !force {
                    return Ok(false);
                }
                self.poll_lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
            }
        };

        // 未添加项目或未配置 AI 引擎时：不读取钉钉快照、不建任务、不推进游标
        let resumed_from_pause = {
            let mut inner = self.lock();
            if let Some(reason) = self.listening_block_reason(&inner) {
                let changed = !inner.source.paused
                    || inner.source.pause_reason.as_deref() != Some(reason.as_str())
                    || inner.source.ok;
                inner.source.ok = false;
                inner.source.paused = true;
                inner.source.pause_reason = Some(reason);
                inner.source.error = None;
                self.save_source(&mut inner)?;
                return Ok(changed);
            }
            let was_paused = inner.source.paused || inner.source.pause_reason.is_some();
            if was_paused {
                inner.source.paused = false;
                inner.source.pause_reason = None;
                // 恢复监听立即落盘，避免指纹未变化提前返回时持久化状态仍停留在“已暂停”。
                self.save_source(&mut inner)?;
            }
            was_paused
        };

        // 阶段 1：短持锁读取配置；锁外解析账号与计算文件指纹，避免 IO/PBKDF2 阻塞 UI
        let settings = {
            let mut inner = self.lock();
            let settings = inner.store.get_settings()?;
            inner.settings = settings.clone();
            settings
        };
        let resolved = match self.resolve_account_unlocked(&settings) {
            Ok(r) => r,
            Err(err) => {
                let mut inner = self.lock();
                inner.source.configured = !settings.dingtalk_dir.is_empty();
                inner.source.ok = false;
                inner.source.error = Some(err.to_string());
                let _ = self.save_source(&mut inner);
                return Err(err);
            }
        };
        let db_path = resolved.dir.join("DBFiles").join("dingtalk.db");
        let fingerprint = format!("{}|{}", crypto::fingerprint_source(&db_path), resolved.uid);
        {
            let mut inner = self.lock();
            inner.source.configured = true;
            inner.source.dir = Some(resolved.dir.to_string_lossy().to_string());
            inner.source.version = Some(resolved.version.clone());
            inner.source.uid = Some(resolved.uid.clone());

            let stored = inner.store.get_meta("source_fingerprint")?;
            if !force
                && !resumed_from_pause
                && inner.source.ok
                && !inner.has_deferred_batches
                && stored.as_deref() == Some(fingerprint.as_str())
            {
                return Ok(false);
            }
        }

        // 阶段 2：无锁解密并打开本地钉钉只读快照，避免 IO 阻塞界面 RPC。
        // 先清理历史残留临时库；本轮快照由 GuardedSnapshot 托管，任何 `?` 提前返回或 panic
        // 都会保证 SQLite 连接先关闭再删除明文文件与边车文件。
        self.cleanup_snapshots(None);
        let info = build_snapshot(&resolved.dir, &resolved.uid, &self.snapshots_dir)?;
        let snapshot_guard = SnapshotGuard::new(info.path.clone());
        let my_uid = resolved.uid.parse::<i64>().unwrap_or(0);
        let allowed_image_roots = canonical_image_roots_for(&resolved.dir);
        let snapshot = GuardedSnapshot {
            snapshot: Snapshot::open_with_image_roots(
                &info.path,
                my_uid,
                allowed_image_roots_for(&resolved.dir),
            )?,
            _guard: snapshot_guard,
        };
        let conversations = snapshot.conversations_info();
        let (message_count, latest_message_at) = snapshot.stats();
        let self_names = snapshot.self_names();
        if !self_names.is_empty() {
            if let Ok(json) = serde_json::to_string(&self_names) {
                let _ = self.lock().store.set_meta("cached_self_names", &json);
            }
        }
        let mut new_count = 0usize;

        // 撤回消息联动：若仍处于 pending / detecting 的待办所有对方消息都已在钉钉里撤回，自动取消并归入已过滤（不触发 voided 冷却）
        {
            let active_targets: Vec<(String, Vec<(String, i64)>)> = {
                let inner = self.lock();
                inner
                    .store
                    .list_unfinished_todos()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|t| matches!(t.status.as_str(), "pending" | "detecting"))
                    .map(|t| {
                        let mut incoming: Vec<(String, i64)> = t
                            .messages
                            .iter()
                            .filter(|m| !m.is_mine)
                            .filter_map(|m| {
                                let (cid_part, mid_part) = m.msg_key.rsplit_once(':')?;
                                let mid = mid_part.parse::<i64>().ok()?;
                                Some((cid_part.to_string(), mid))
                            })
                            .collect();
                        if incoming.is_empty() {
                            incoming.push((t.cid.clone(), t.msg_id));
                        }
                        (t.id, incoming)
                    })
                    .collect()
            };
            if !active_targets.is_empty() {
                let pairs: Vec<(String, i64)> = active_targets
                    .iter()
                    .flat_map(|(_, msgs)| msgs.iter().cloned())
                    .collect();
                let recalled = snapshot.recalled_msg_keys(&pairs);
                if !recalled.is_empty() {
                    let inner = self.lock();
                    for (tid, incoming) in active_targets {
                        if incoming
                            .iter()
                            .all(|(cid, mid)| recalled.contains(&format!("{cid}:{mid}")))
                        {
                            if inner
                                .store
                                .ignore_todo_if_active(&tid, CANCEL_REASON_RECALLED)
                                .unwrap_or(false)
                            {
                                self.signal_cancel_with_reason(&tid, CANCEL_REASON_RECALLED);
                                new_count += 1;
                            }
                        }
                    }
                }
            }
        }

        // 启动/恢复监听时最多回补最近 1 小时：首次启动不再完全跳过历史，
        // 关闭较久也不再倒灌 1 小时之前的旧消息。
        let min_cursor = now_ms() - builtin::HISTORY_WINDOW_MS;
        let cursor_opt = {
            let inner = self.lock();
            inner
                .store
                .get_meta("cursor_ms")?
                .and_then(|s| s.parse::<i64>().ok())
        };
        let start_cursor = match cursor_opt {
            Some(cursor) if cursor >= min_cursor => cursor,
            _ => {
                let inner = self.lock();
                inner.store.set_meta("cursor_ms", &min_cursor.to_string())?;
                min_cursor
            }
        };

        let has_deferred;
        let truncated_batch;
        {
            let (projects, bindings, model_settings) = {
                let inner = self.lock();
                (
                    inner.store.list_projects()?,
                    inner.store.list_bindings()?,
                    inner.store.get_model_settings()?,
                )
            };
            let api_key = self.vault.get(MODEL_API_KEY)?.unwrap_or_default();
            let messages = snapshot.fetch_messages(start_cursor)?;
            // 达到单批上限说明还有积压：本轮不写源指纹，让下一轮继续从新游标补扫。
            truncated_batch = messages.len() >= MAX_MESSAGES_PER_SCAN;

            enum PollEvent {
                Mine(ParsedMessage),
                Batch(ingest::MessageBatch),
            }

            // 阶段 2.5：过滤已落库/已忽略消息（同步补图并收集待回补前文的任务），并按 (cid, sender_id) 在 15s 间隔且总跨度 <= 30s 内合批
            let mut events: Vec<PollEvent> = Vec::new();
            let mut open_batches: HashMap<(String, i64), usize> = HashMap::new();
            let mut max_settled_ms = start_cursor;
            let mut backfill_candidates: Vec<(String, usize)> = Vec::new();
            {
                let mut inner = self.lock();
                for (msg_idx, message) in messages.iter().enumerate() {
                    let msg_key = format!("{}:{}", message.cid, message.mid);
                    if inner.store.has_msg_key(&msg_key)? {
                        // 旧版本未保存图片的消息：重扫到时补齐，并让 reviewing/failed 任务自动用截图重新分析
                        if !message.images.is_empty()
                            && inner
                                .store
                                .backfill_message_images(&msg_key, &message.images)?
                        {
                            new_count += 1;
                        }
                        // 记录需要补齐「我主动发起」前文的旧任务，在释放 inner 锁后再查询快照，避免持锁 IO 阻塞界面
                        if !message.is_mine
                            && !message.is_system
                            && !message.sender_is_bot
                            && (!message.text.trim().is_empty() || !message.images.is_empty())
                        {
                            if let Some(task_id) = inner.store.todo_id_by_msg_key(&msg_key)? {
                                if !inner
                                    .store
                                    .has_self_message_before(&task_id, message.created_at)?
                                {
                                    backfill_candidates.push((task_id, msg_idx));
                                }
                            }
                        }
                        max_settled_ms = max_settled_ms.max(message.created_at);
                        continue;
                    }
                    if inner.settled_msg_keys.contains(&msg_key) {
                        max_settled_ms = max_settled_ms.max(message.created_at);
                        continue;
                    }
                    if message.is_mine {
                        open_batches.retain(|(c, _), _| c != &message.cid);
                        events.push(PollEvent::Mine(message.clone()));
                        continue;
                    }
                    if message.is_system
                        || message.sender_is_bot
                        || (message.text.trim().is_empty() && message.images.is_empty())
                    {
                        inner.mark_settled(msg_key);
                        max_settled_ms = max_settled_ms.max(message.created_at);
                        continue;
                    }
                    let batch_key = (message.cid.clone(), message.sender_id);
                    let can_coalesce = open_batches.get(&batch_key).copied().and_then(|idx| {
                        if let PollEvent::Batch(b) = &events[idx] {
                            let same_quote = b.quote_mid == message.quote_mid;
                            let same_quote_kind = b
                                .messages
                                .last()
                                .map(|m| m.content_type == 1200)
                                == Some(message.content_type == 1200);
                            let same_other_mention = b.mentions_others == message.mentions_others;
                            if same_quote
                                && same_quote_kind
                                && same_other_mention
                                && message.created_at.saturating_sub(b.last_time)
                                    <= ingest::COALESCE_GAP_MS
                                && message.created_at.saturating_sub(b.first_time)
                                    <= ingest::COALESCE_MAX_WAIT_MS
                            {
                                return Some(idx);
                            }
                        }
                        None
                    });
                    if let Some(idx) = can_coalesce {
                        if let PollEvent::Batch(b) = &mut events[idx] {
                            b.push(message.clone());
                        }
                    } else {
                        let idx = events.len();
                        open_batches.insert(batch_key, idx);
                        events.push(PollEvent::Batch(ingest::MessageBatch::from_single(
                            message.clone(),
                        )));
                    }
                }
            }

            // 在互斥锁外读取只读快照，再短持锁写回旧任务的「我主动发起」前文
            for (task_id, msg_idx) in backfill_candidates {
                let message = &messages[msg_idx];
                let prior = snapshot
                    .conversation_history(
                        &message.cid,
                        message.created_at - ingest::SELF_CONTEXT_WINDOW_MS,
                        message.created_at,
                        60,
                    )
                    .unwrap_or_default();
                let preceding =
                    preceding_for_store(ingest::preceding_self_messages(&prior, message));
                if !preceding.is_empty() {
                    let inner = self.lock();
                    let added = inner
                        .store
                        .backfill_preceding_messages(&task_id, &preceding)?;
                    if added > 0 {
                        new_count += added;
                    }
                }
            }

            let mut earliest_deferred_ms: Option<i64> = None;

            for event in events {
                match event {
                    PollEvent::Mine(message) => {
                        let msg_key = format!("{}:{}", message.cid, message.mid);
                        let conv_info = snapshot.conversation(&message.cid);
                        let is_single = conv_info
                            .map(|c| c.conv_type == "single")
                            .unwrap_or(false);
                        let conv_type_str = conv_info
                            .map(|c| c.conv_type.as_str())
                            .unwrap_or("single");
                        let conv_title_str = conv_info
                            .map(|c| c.title.as_str())
                            .unwrap_or("");

                        let mut supervisor_target: Option<Todo> = None;
                        {
                            let mut inner = self.lock();
                            if !message.is_system
                                && (!message.text.trim().is_empty() || !message.images.is_empty())
                            {
                                // 群聊优先按显式 quote_mid 定位被回复的任务，避免大群回复另一位同事时误刹车当前任务
                                let quoted_target = if let Some(qmid) = message.quote_mid {
                                    inner
                                        .store
                                        .find_todo_by_msg_id(&message.cid, qmid)?
                                        .filter(|t| {
                                            matches!(
                                                t.status.as_str(),
                                                "pending"
                                                    | "detecting"
                                                    | "reviewing"
                                                    | "failed"
                                                    | "stopped"
                                            )
                                        })
                                } else {
                                    None
                                };
                                let is_explicit_quote = quoted_target.is_some();
                                let active_opt = if quoted_target.is_some() {
                                    quoted_target
                                } else if !is_single && message.quote_mid.is_some() {
                                    // 群聊中显式引用了一条非任务消息：不要错挂到其他活跃任务上
                                    None
                                } else {
                                    inner.store.latest_unfinished_todo_in_conv(&message.cid)?
                                };
                                if let Some(active) = active_opt {
                                    let pre_append_active = active.clone();
                                    let last_msg_time = active
                                        .messages
                                        .last()
                                        .map(|m| m.msg_time)
                                        .unwrap_or(active.msg_time);
                                    let mentions_task_sender = !active.sender_name.is_empty()
                                        && message
                                            .text
                                            .contains(&format!("@{}", active.sender_name));
                                    let group_attach_ok = is_single
                                        || is_explicit_quote
                                        || mentions_task_sender
                                        || (!message.mentions_others
                                            && message
                                                .created_at
                                                .saturating_sub(last_msg_time)
                                                <= ingest::LIVE_TAKEOVER_WINDOW_MS);
                                    // 仅把任务创建之后的本人消息追加到时间线；更早的消息由新建任务时按发起前文统一补齐
                                    if message.created_at >= active.msg_time && group_attach_ok {
                                        if let Ok(updated) =
                                            inner.store.append_task_message_with_images(
                                                &active.id,
                                                &msg_key,
                                                message.sender_id,
                                                "我",
                                                true,
                                                &message.text,
                                                message.created_at,
                                                true,
                                                false,
                                                &message.images,
                                            )
                                        {
                                            // 人工接管刹车（单聊默认启用；群聊需明确引用或 @原发起人，防止大群误刹车）：
                                            // 1) 0ms 规则：pending + 零歧义确定性短答/已修复；或 15 分钟内我方实时乒乓 ≥2 条；
                                            // 2) 独立轻量 AI 裁判：pending/detecting 期间我方发出实质回复时，判断是否已一次性完整答复。
                                            let takeover_eligible =
                                                is_single || is_explicit_quote || mentions_task_sender;
                                            if takeover_eligible
                                                && matches!(
                                                    updated.status.as_str(),
                                                    "pending" | "detecting"
                                                )
                                            {
                                                let live_takeover = ingest::is_live_human_takeover(
                                                    &updated,
                                                    message.created_at,
                                                );
                                                let instant_answer = updated.status == "pending"
                                                    && ingest::is_human_instant_direct_answer(
                                                        &message.text,
                                                    );
                                                if instant_answer || live_takeover {
                                                    if inner
                                                        .store
                                                        .stop_todo_if_active(
                                                            &updated.id,
                                                            Some(CANCEL_REASON_HUMAN_TAKEOVER),
                                                        )
                                                        .unwrap_or(false)
                                                    {
                                                        self.signal_cancel_with_reason(
                                                            &updated.id,
                                                            CANCEL_REASON_HUMAN_TAKEOVER,
                                                        );
                                                    }
                                                } else if ingest::needs_mine_supervisor_check(
                                                    &message.text,
                                                ) {
                                                    // 传入追加前的任务快照，避免新消息同时出现在历史对话流与“刚刚收到的新消息”中
                                                    supervisor_target = Some(pre_append_active);
                                                }
                                            }
                                        }
                                        new_count += 1;
                                    }
                                }
                            }
                            inner.mark_settled(msg_key);
                        }

                        // 在锁外执行独立轻量 AI 裁判（<1s，无工具，关 thinking），判断我方是否已直接完成答复
                        if let Some(target_todo) = supervisor_target {
                            let reply_body = ingest::extract_reply_body(&message.text);
                            let sup_ctx = builtin::FollowupSupervisionContext {
                                conv_type: conv_type_str,
                                conv_title: conv_title_str,
                                active_todo: &target_todo,
                                new_sender_is_mine: true,
                                new_sender_name: "我",
                                new_text: &reply_body,
                                new_images: &message.images,
                            };
                            let sup = builtin::supervise_followup_with_trace(
                                &model_settings,
                                &api_key,
                                &sup_ctx,
                            );
                            let sup_json = if settings.audit_enabled {
                                serde_json::to_string(&sup.decision).unwrap_or_default()
                            } else {
                                String::new()
                            };
                            let inner = self.lock();
                            if let Some(ref usage) = sup.usage {
                                let _ = inner.store.add_todo_usage(
                                    &target_todo.id,
                                    usage,
                                    &model_settings.model,
                                );
                            }
                            let mut outcome_label = "append_silent";
                            if sup.decision.action == "stop_resolved" {
                                let stop_reason = if sup.decision.reason.trim().is_empty() {
                                    CANCEL_REASON_HUMAN_TAKEOVER.to_string()
                                } else {
                                    format!(
                                        "{}（{}）",
                                        CANCEL_REASON_HUMAN_TAKEOVER,
                                        sup.decision.reason.trim()
                                    )
                                };
                                if inner
                                    .store
                                    .stop_todo_if_active(&target_todo.id, Some(&stop_reason))
                                    .unwrap_or(false)
                                {
                                    self.signal_cancel_with_reason(
                                        &target_todo.id,
                                        CANCEL_REASON_HUMAN_TAKEOVER,
                                    );
                                    outcome_label = "stop_resolved";
                                    new_count += 1;
                                }
                            }
                            let mine_batch = ingest::MessageBatch::from_single(message.clone());
                            record_triage_audit(TriageAuditParams {
                                store: &inner.store,
                                audit_enabled: settings.audit_enabled,
                                batch: &mine_batch,
                                conv_type: conv_type_str,
                                conv_title: conv_title_str,
                                trigger: "mine",
                                is_outbound_reply: false,
                                stage: "ai_supervisor",
                                outcome: outcome_label,
                                matched_rule: if sup.fallback_used {
                                    "mine_supervisor_fallback"
                                } else if outcome_label == "stop_resolved" {
                                    "mine_supervisor_stop"
                                } else {
                                    "mine_supervisor_continue"
                                },
                                target_todo_id: Some(target_todo.id),
                                model: if !sup.fallback_used || sup.usage.is_some() {
                                    model_settings.model.as_str()
                                } else {
                                    ""
                                },
                                raw_response: &sup.raw_response,
                                decision_json: &sup_json,
                                duration_ms: sup.duration_ms,
                                usage: sup.usage,
                            });
                        }
                        max_settled_ms = max_settled_ms.max(message.created_at);
                    }
                    PollEvent::Batch(batch) => {
                        let Some(conv) = snapshot.conversation(&batch.cid) else {
                            let mut inner = self.lock();
                            for m in &batch.messages {
                                inner.mark_settled(format!("{}:{}", m.cid, m.mid));
                            }
                            max_settled_ms = max_settled_ms.max(batch.last_time);
                            continue;
                        };

                        // 入站静默期防抖：非强制同步时，等待对方停手 10s（最长等 30s）再合批分诊
                        let now = now_ms();
                        let in_quiet_window = !force
                            && now.saturating_sub(batch.last_time) < ingest::COALESCE_QUIET_MS
                            && now.saturating_sub(batch.first_time) < ingest::COALESCE_MAX_WAIT_MS;
                        if in_quiet_window {
                            earliest_deferred_ms = Some(match earliest_deferred_ms {
                                Some(prev) => prev.min(batch.first_time),
                                None => batch.first_time,
                            });
                            continue;
                        }

                        let settle_batch = |inner: &mut Inner, b: &ingest::MessageBatch| {
                            for m in &b.messages {
                                inner.mark_settled(format!("{}:{}", m.cid, m.mid));
                            }
                        };

                        // 阶段 2.8：纯规则快速通道（引用回复强绑定 / 门禁 / 单聊活跃任务轻量 AI 裁判）
                        struct SupervisionContextData {
                            target: Todo,
                            trigger: String,
                            fallback_cand: Option<ingest::IncomingCandidate>,
                            unfinished: Vec<Todo>,
                            recent_closed: Vec<Todo>,
                        }
                        struct TriageContextData {
                            cand: ingest::IncomingCandidate,
                            has_active: bool,
                            unfinished: Vec<Todo>,
                            recent_closed: Vec<Todo>,
                        }
                        enum FastPath {
                            Handled(bool),
                            NeedsSupervision(Box<SupervisionContextData>),
                            NeedsTriage(Box<TriageContextData>),
                        }

                        let fast = {
                            let mut inner = self.lock();
                            // 1) 钉钉原生引用强绑定（群聊需满足 @我 或原发起人，防止大群无关同事引用闲聊劫持任务）
                            let quote_fast: Option<FastPath> = if let Some(qmid) = batch.quote_mid {
                                if let Some(quoted_todo) =
                                    inner.store.find_todo_by_msg_id(&batch.cid, qmid)?
                                {
                                    let is_unfinished = matches!(
                                        quoted_todo.status.as_str(),
                                        "pending" | "detecting" | "reviewing" | "failed" | "stopped"
                                    );
                                    let group_quote_allowed = conv.conv_type == "single"
                                        || batch.mentions_me
                                        || batch.sender_id == quoted_todo.sender_id;
                                    if is_unfinished
                                        && settings.auto_merge_followups
                                        && group_quote_allowed
                                    {
                                        let is_ack =
                                            ingest::is_batch_short_non_actionable_ack(&batch);
                                        let paused_by_live_chat = matches!(
                                            quoted_todo.status.as_str(),
                                            "stopped" | "reviewing"
                                        ) && ingest::is_live_human_takeover(
                                            &quoted_todo,
                                            batch.last_time,
                                        );
                                        let has_projects = !quoted_todo.project_ids.is_empty()
                                            || !quoted_todo.project_path.trim().is_empty();
                                        if is_ack || paused_by_live_chat || !has_projects {
                                            let _ = Self::append_batch_silent(
                                                &inner.store,
                                                &quoted_todo.id,
                                                &batch,
                                            )?;
                                            record_triage_audit(TriageAuditParams {
                                                store: &inner.store,
                                                audit_enabled: settings.audit_enabled,
                                                batch: &batch,
                                                conv_type: &conv.conv_type,
                                                conv_title: &conv.title,
                                                trigger: "quote",
                                                is_outbound_reply: false,
                                                stage: "fast_path",
                                                outcome: "append_silent",
                                                matched_rule: if is_ack {
                                                    "quote_active_ack_silent"
                                                } else if !has_projects {
                                                    "quote_unassigned_silent"
                                                } else {
                                                    "quote_live_takeover_silent"
                                                },
                                                target_todo_id: Some(quoted_todo.id.clone()),
                                                model: "",
                                                raw_response: "",
                                                decision_json: "",
                                                duration_ms: 0,
                                                usage: None,
                                            });
                                            settle_batch(&mut inner, &batch);
                                            Some(FastPath::Handled(false))
                                        } else if matches!(
                                            quoted_todo.status.as_str(),
                                            "pending" | "detecting"
                                        ) {
                                            let rep = batch.as_representative();
                                            let fallback_cand = ingest::match_incoming(
                                                &rep,
                                                conv,
                                                &bindings,
                                                &projects,
                                                settings.fallback_all_projects,
                                                Some(&quoted_todo),
                                            );
                                            let unfinished = inner
                                                .store
                                                .list_unfinished_todos()
                                                .unwrap_or_default();
                                            let closed_since = now
                                                .saturating_sub(ingest::CLOSED_CONTEXT_WINDOW_MS);
                                            let recent_closed = inner
                                                .store
                                                .recent_closed_todos_in_conv(
                                                    &batch.cid,
                                                    closed_since,
                                                    2,
                                                )
                                                .unwrap_or_default();
                                            Some(FastPath::NeedsSupervision(Box::new(
                                                SupervisionContextData {
                                                    target: quoted_todo,
                                                    trigger: "quote".to_string(),
                                                    fallback_cand,
                                                    unfinished,
                                                    recent_closed,
                                                },
                                            )))
                                        } else {
                                            let changed = self.append_and_steer_or_requeue(
                                                &inner.store,
                                                &quoted_todo.id,
                                                &batch,
                                                true,
                                            )?;
                                            record_triage_audit(TriageAuditParams {
                                                store: &inner.store,
                                                audit_enabled: settings.audit_enabled,
                                                batch: &batch,
                                                conv_type: &conv.conv_type,
                                                conv_title: &conv.title,
                                                trigger: "quote",
                                                is_outbound_reply: false,
                                                stage: "fast_path",
                                                outcome: "append",
                                                matched_rule: "quote_active_todo",
                                                target_todo_id: Some(quoted_todo.id.clone()),
                                                model: "",
                                                raw_response: "",
                                                decision_json: "",
                                                duration_ms: 0,
                                                usage: None,
                                            });
                                            settle_batch(&mut inner, &batch);
                                            Some(FastPath::Handled(changed))
                                        }
                                    } else if quoted_todo.status == "done"
                                        && group_quote_allowed
                                        && ingest::is_batch_closing_remark(&batch)
                                    {
                                        Self::append_batch_to_closed_todo(
                                            &inner.store,
                                            &quoted_todo.id,
                                            &batch,
                                        )?;
                                        record_triage_audit(TriageAuditParams {
                                            store: &inner.store,
                                            audit_enabled: settings.audit_enabled,
                                            batch: &batch,
                                            conv_type: &conv.conv_type,
                                            conv_title: &conv.title,
                                            trigger: "quote",
                                            is_outbound_reply: false,
                                            stage: "fast_path",
                                            outcome: "append_closed",
                                            matched_rule: "quote_done_closing_remark",
                                            target_todo_id: Some(quoted_todo.id.clone()),
                                            model: "",
                                            raw_response: "",
                                            decision_json: "",
                                            duration_ms: 0,
                                            usage: None,
                                        });
                                        settle_batch(&mut inner, &batch);
                                        Some(FastPath::Handled(false))
                                    } else if quoted_todo.status == "voided"
                                        && ((conv.conv_type != "single" && !batch.mentions_me)
                                            || ingest::should_block_by_voided_cooldown(
                                                &batch,
                                                &conv.conv_type,
                                                &quoted_todo,
                                                &projects,
                                                now,
                                            ))
                                    {
                                        record_triage_audit(TriageAuditParams {
                                            store: &inner.store,
                                            audit_enabled: settings.audit_enabled,
                                            batch: &batch,
                                            conv_type: &conv.conv_type,
                                            conv_title: &conv.title,
                                            trigger: "quote",
                                            is_outbound_reply: false,
                                            stage: "fast_path",
                                            outcome: "skip",
                                            matched_rule: "quote_voided_no_mention",
                                            target_todo_id: Some(quoted_todo.id.clone()),
                                            model: "",
                                            raw_response: "",
                                            decision_json: "",
                                            duration_ms: 0,
                                            usage: None,
                                        });
                                        settle_batch(&mut inner, &batch);
                                        Some(FastPath::Handled(false))
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            };

                            if let Some(res) = quote_fast {
                                res
                            } else {
                                let active_in_conv = inner
                                    .store
                                    .latest_unfinished_todo_in_conv(&batch.cid)?;
                                let rep = batch.as_representative();
                                match ingest::match_incoming(
                                    &rep,
                                    conv,
                                    &bindings,
                                    &projects,
                                    settings.fallback_all_projects,
                                    active_in_conv.as_ref(),
                                ) {
                                    None => {
                                        if conv.conv_type == "single"
                                            || batch.mentions_me
                                            || batch.messages.iter().any(|m| m.mentions_all)
                                            || active_in_conv.is_some()
                                        {
                                            record_triage_audit(TriageAuditParams {
                                                store: &inner.store,
                                                audit_enabled: settings.audit_enabled,
                                                batch: &batch,
                                                conv_type: &conv.conv_type,
                                                conv_title: &conv.title,
                                                trigger: "none",
                                                is_outbound_reply: false,
                                                stage: "rule_filter",
                                                outcome: "skip",
                                                matched_rule: "not_matched_trigger",
                                                target_todo_id: None,
                                                model: "",
                                                raw_response: "",
                                                decision_json: "",
                                                duration_ms: 0,
                                                usage: None,
                                            });
                                        }
                                        settle_batch(&mut inner, &batch);
                                        FastPath::Handled(false)
                                    }
                                    Some(cand) => {
                                        // 单聊已有近期未完成任务（在延续窗口内）时，对方发来的纯确认/回执短句（逐条校验、无图）
                                        // 仅静默挂进时间线（不刷新 updated_at），绝不触发打断重跑或噪音分诊
                                        let active_in_ack_window =
                                            active_in_conv.as_ref().is_some_and(|a| {
                                                let last_t = a
                                                    .messages
                                                    .last()
                                                    .map(|m| m.msg_time)
                                                    .unwrap_or(a.msg_time);
                                                a.sender_id == batch.sender_id
                                                    && batch.first_time >= last_t
                                                    && batch.first_time - last_t
                                                        <= ingest::FOLLOWUP_WINDOW_MS
                                            });
                                        if matches!(cand.trigger.as_str(), "direct")
                                            && active_in_ack_window
                                            && ingest::is_batch_short_non_actionable_ack(&batch)
                                        {
                                            let active_id =
                                                active_in_conv.as_ref().unwrap().id.clone();
                                            let _ = Self::append_batch_silent(
                                                &inner.store,
                                                &active_id,
                                                &batch,
                                            )?;
                                            record_triage_audit(TriageAuditParams {
                                                store: &inner.store,
                                                audit_enabled: settings.audit_enabled,
                                                batch: &batch,
                                                conv_type: &conv.conv_type,
                                                conv_title: &conv.title,
                                                trigger: &cand.trigger,
                                                is_outbound_reply: false,
                                                stage: "rule_filter",
                                                outcome: "append_silent",
                                                matched_rule: "active_ack_silent",
                                                target_todo_id: Some(active_id),
                                                model: "",
                                                raw_response: "",
                                                decision_json: "",
                                                duration_ms: 0,
                                                usage: None,
                                            });
                                            settle_batch(&mut inner, &batch);
                                            FastPath::Handled(false)
                                        } else if matches!(cand.trigger.as_str(), "direct")
                                            && settings.auto_merge_followups
                                            && active_in_conv.as_ref().is_some_and(|a| {
                                                ingest::should_fast_merge_direct(
                                                    &batch, a, &projects,
                                                )
                                            })
                                        {
                                            // 交给独立轻量 AI 裁判决定：append_silent / append_steer / stop_resolved / new_task
                                            let target = active_in_conv.unwrap();
                                            let unfinished = inner
                                                .store
                                                .list_unfinished_todos()
                                                .unwrap_or_default();
                                            let closed_since = now
                                                .saturating_sub(ingest::CLOSED_CONTEXT_WINDOW_MS);
                                            let recent_closed = inner
                                                .store
                                                .recent_closed_todos_in_conv(
                                                    &batch.cid,
                                                    closed_since,
                                                    2,
                                                )
                                                .unwrap_or_default();
                                            FastPath::NeedsSupervision(Box::new(
                                                SupervisionContextData {
                                                    target,
                                                    trigger: cand.trigger.clone(),
                                                    fallback_cand: Some(cand),
                                                    unfinished,
                                                    recent_closed,
                                                },
                                            ))
                                        } else {
                                            let unfinished = inner
                                                .store
                                                .list_unfinished_todos()
                                                .unwrap_or_default();
                                            let closed_since = now
                                                .saturating_sub(ingest::CLOSED_CONTEXT_WINDOW_MS);
                                            let recent_closed = inner
                                                .store
                                                .recent_closed_todos_in_conv(
                                                    &batch.cid,
                                                    closed_since,
                                                    2,
                                                )
                                                .unwrap_or_default();
                                            FastPath::NeedsTriage(Box::new(TriageContextData {
                                                cand,
                                                has_active: active_in_conv.is_some(),
                                                unfinished,
                                                recent_closed,
                                            }))
                                        }
                                    }
                                }
                            }
                        };

                        let (cand, has_active, unfinished, recent_closed) = match fast {
                            FastPath::Handled(changed) => {
                                if changed {
                                    new_count += 1;
                                }
                                max_settled_ms = max_settled_ms.max(batch.last_time);
                                continue;
                            }
                            FastPath::NeedsSupervision(sup_data) => {
                                let SupervisionContextData {
                                    target,
                                    trigger,
                                    fallback_cand,
                                    unfinished,
                                    recent_closed,
                                } = *sup_data;
                                // 在锁外执行独立轻量 AI 后续裁判（<1s，无工具，关 thinking）
                                let reply_body = ingest::extract_batch_reply_body(&batch);
                                let sup_ctx = builtin::FollowupSupervisionContext {
                                    conv_type: &conv.conv_type,
                                    conv_title: &conv.title,
                                    active_todo: &target,
                                    new_sender_is_mine: false,
                                    new_sender_name: &batch.sender_name,
                                    new_text: &reply_body,
                                    new_images: &batch.images,
                                };
                                let sup = builtin::supervise_followup_with_trace(
                                    &model_settings,
                                    &api_key,
                                    &sup_ctx,
                                );
                                let sup_json = if settings.audit_enabled {
                                    serde_json::to_string(&sup.decision).unwrap_or_default()
                                } else {
                                    String::new()
                                };
                                let sup_model = if !sup.fallback_used || sup.usage.is_some() {
                                    model_settings.model.as_str()
                                } else {
                                    ""
                                };

                                if sup.decision.action == "new_task" {
                                    if let Some(cand) = fallback_cand {
                                        // 裁判认定彻底切换了无关新问题 → 不动原查询，交由常规新建分诊流程
                                        let inner = self.lock();
                                        record_triage_audit(TriageAuditParams {
                                            store: &inner.store,
                                            audit_enabled: settings.audit_enabled,
                                            batch: &batch,
                                            conv_type: &conv.conv_type,
                                            conv_title: &conv.title,
                                            trigger: &trigger,
                                            is_outbound_reply: false,
                                            stage: "ai_supervisor",
                                            outcome: "skip",
                                            matched_rule: "supervisor_new_task_reroute",
                                            target_todo_id: Some(target.id.clone()),
                                            model: sup_model,
                                            raw_response: &sup.raw_response,
                                            decision_json: &sup_json,
                                            duration_ms: sup.duration_ms,
                                            usage: sup.usage,
                                        });
                                        (cand, true, unfinished, recent_closed)
                                    } else {
                                        // 群聊未满足新开任务触发条件，绝不强行塞进原任务
                                        let mut inner = self.lock();
                                        record_triage_audit(TriageAuditParams {
                                            store: &inner.store,
                                            audit_enabled: settings.audit_enabled,
                                            batch: &batch,
                                            conv_type: &conv.conv_type,
                                            conv_title: &conv.title,
                                            trigger: &trigger,
                                            is_outbound_reply: false,
                                            stage: "ai_supervisor",
                                            outcome: "skip",
                                            matched_rule: "supervisor_new_task_no_trigger",
                                            target_todo_id: Some(target.id.clone()),
                                            model: sup_model,
                                            raw_response: &sup.raw_response,
                                            decision_json: &sup_json,
                                            duration_ms: sup.duration_ms,
                                            usage: sup.usage,
                                        });
                                        settle_batch(&mut inner, &batch);
                                        max_settled_ms = max_settled_ms.max(batch.last_time);
                                        continue;
                                    }
                                } else {
                                    let mut inner = self.lock();
                                    // 重新加锁后回查最新任务状态，避免裁判期间用户已完成/作废/忽略导致终态任务复活（TOCTOU）
                                    let latest_target = inner.store.get_todo(&target.id)?;
                                    let still_active = latest_target.as_ref().is_some_and(|t| {
                                        matches!(
                                            t.status.as_str(),
                                            "pending"
                                                | "detecting"
                                                | "reviewing"
                                                | "failed"
                                                | "stopped"
                                        )
                                    });
                                    if !still_active {
                                        record_triage_audit(TriageAuditParams {
                                            store: &inner.store,
                                            audit_enabled: settings.audit_enabled,
                                            batch: &batch,
                                            conv_type: &conv.conv_type,
                                            conv_title: &conv.title,
                                            trigger: &trigger,
                                            is_outbound_reply: false,
                                            stage: if sup.fallback_used {
                                                "fast_path"
                                            } else {
                                                "ai_supervisor"
                                            },
                                            outcome: "skip",
                                            matched_rule: "supervisor_target_closed_during_call",
                                            target_todo_id: Some(target.id),
                                            model: sup_model,
                                            raw_response: &sup.raw_response,
                                            decision_json: &sup_json,
                                            duration_ms: sup.duration_ms,
                                            usage: sup.usage,
                                        });
                                        settle_batch(&mut inner, &batch);
                                        max_settled_ms = max_settled_ms.max(batch.last_time);
                                        continue;
                                    }
                                    let fresh_target = latest_target.unwrap();
                                    if let Some(ref usage) = sup.usage {
                                        let _ = inner.store.add_todo_usage(
                                            &fresh_target.id,
                                            usage,
                                            &model_settings.model,
                                        );
                                    }
                                    let (outcome_label, matched_rule, changed) =
                                        match sup.decision.action.as_str() {
                                            "append_silent" => {
                                                let _ = Self::append_batch_silent(
                                                    &inner.store,
                                                    &fresh_target.id,
                                                    &batch,
                                                )?;
                                                (
                                                    "append_silent",
                                                    "supervisor_append_silent",
                                                    false,
                                                )
                                            }
                                            "stop_resolved" => {
                                                let _ = Self::append_batch_silent(
                                                    &inner.store,
                                                    &fresh_target.id,
                                                    &batch,
                                                )?;
                                                let stop_reason = if sup
                                                    .decision
                                                    .reason
                                                    .trim()
                                                    .is_empty()
                                                {
                                                    CANCEL_REASON_RESOLVED_BY_SENDER.to_string()
                                                } else {
                                                    format!(
                                                        "{}（{}）",
                                                        CANCEL_REASON_RESOLVED_BY_SENDER,
                                                        sup.decision.reason.trim()
                                                    )
                                                };
                                                let stopped = inner
                                                    .store
                                                    .stop_todo_if_active(
                                                        &fresh_target.id,
                                                        Some(&stop_reason),
                                                    )
                                                    .unwrap_or(false);
                                                if stopped {
                                                    self.signal_cancel_with_reason(
                                                        &fresh_target.id,
                                                        CANCEL_REASON_RESOLVED_BY_SENDER,
                                                    );
                                                }
                                                (
                                                    "stop_resolved",
                                                    "supervisor_stop_resolved",
                                                    stopped,
                                                )
                                            }
                                            // append_steer 或兜底默认热注入/重入队
                                            _ => {
                                                let paused_by_live_chat = matches!(
                                                    fresh_target.status.as_str(),
                                                    "stopped" | "reviewing"
                                                ) && ingest::is_live_human_takeover(
                                                    &fresh_target,
                                                    batch.last_time,
                                                );
                                                let has_projects = !fresh_target
                                                    .project_ids
                                                    .is_empty()
                                                    || !fresh_target.project_path.trim().is_empty();
                                                let allow_requeue =
                                                    !paused_by_live_chat && has_projects;
                                                let changed = self.append_and_steer_or_requeue(
                                                    &inner.store,
                                                    &fresh_target.id,
                                                    &batch,
                                                    allow_requeue,
                                                )?;
                                                (
                                                    if allow_requeue {
                                                        "append"
                                                    } else {
                                                        "append_silent"
                                                    },
                                                    if !allow_requeue {
                                                        "supervisor_silent_guard"
                                                    } else if sup.fallback_used {
                                                        "supervisor_fallback_steer"
                                                    } else {
                                                        "supervisor_append_steer"
                                                    },
                                                    changed,
                                                )
                                            }
                                        };
                                    record_triage_audit(TriageAuditParams {
                                        store: &inner.store,
                                        audit_enabled: settings.audit_enabled,
                                        batch: &batch,
                                        conv_type: &conv.conv_type,
                                        conv_title: &conv.title,
                                        trigger: &trigger,
                                        is_outbound_reply: false,
                                        stage: if sup.fallback_used {
                                            "fast_path"
                                        } else {
                                            "ai_supervisor"
                                        },
                                        outcome: outcome_label,
                                        matched_rule,
                                        target_todo_id: Some(fresh_target.id),
                                        model: sup_model,
                                        raw_response: &sup.raw_response,
                                        decision_json: &sup_json,
                                        duration_ms: sup.duration_ms,
                                        usage: sup.usage,
                                    });
                                    settle_batch(&mut inner, &batch);
                                    if changed {
                                        new_count += 1;
                                    }
                                    max_settled_ms = max_settled_ms.max(batch.last_time);
                                    continue;
                                }
                            }
                            FastPath::NeedsTriage(triage_data) => (
                                triage_data.cand,
                                triage_data.has_active,
                                triage_data.unfinished,
                                triage_data.recent_closed,
                            ),
                        };

                        // 阶段 2.9：从只读 Snapshot 拉取该会话近 60 分钟最多 40 条前置原始消息（零 AI 成本），
                        // 配合 SESSION_GAP_MS 断层切分，消除 15 分钟硬截断导致把上一轮尾声误判为本轮发起人的 Bug
                        const RECENT_LOOKBACK_LIMIT: usize = 40;
                        let recent_raw = snapshot
                            .recent_messages_in_conv(
                                &batch.cid,
                                batch.first_time.saturating_sub(1),
                                ingest::OUTBOUND_LOOKBACK_MS,
                                RECENT_LOOKBACK_LIMIT,
                            )
                            .unwrap_or_default();
                        let reached_limit = recent_raw.len() >= RECENT_LOOKBACK_LIMIT;
                        let is_outbound_reply = ingest::is_batch_outbound_initiated_reply(
                            &conv.conv_type,
                            &batch,
                            &self_names,
                            &recent_raw,
                            reached_limit,
                            has_active,
                        );

                        // 纯规则：单聊由我方主动发起，且对方回复仅为普通回答/进度同步 → 直接忽略
                        if is_outbound_reply
                            && conv.conv_type == "single"
                            && batch.images.is_empty()
                            && ingest::is_batch_likely_outbound_answer_only(&batch)
                        {
                            let mut inner = self.lock();
                            record_triage_audit(TriageAuditParams {
                                store: &inner.store,
                                audit_enabled: settings.audit_enabled,
                                batch: &batch,
                                conv_type: &conv.conv_type,
                                conv_title: &conv.title,
                                trigger: &cand.trigger,
                                is_outbound_reply: true,
                                stage: "rule_filter",
                                outcome: "skip",
                                matched_rule: "outbound_answer_only",
                                target_todo_id: None,
                                model: "",
                                raw_response: "",
                                decision_json: "",
                                duration_ms: 0,
                                usage: None,
                            });
                            settle_batch(&mut inner, &batch);
                            max_settled_ms = max_settled_ms.max(batch.last_time);
                            continue;
                        }

                        // 纯规则：终态冷却窗（分别检查最近的 done 收尾客套与最近的 voided 同人延续，避免交叉遮蔽）
                        if let Some(latest_done) =
                            recent_closed.iter().find(|t| t.status == "done")
                        {
                            let sender_ok = conv.conv_type == "single"
                                || batch.sender_id == latest_done.sender_id
                                || batch.mentions_me;
                            if sender_ok
                                && now >= latest_done.updated_at
                                && now - latest_done.updated_at <= ingest::DONE_COOLDOWN_MS
                                && batch.first_time >= latest_done.msg_time
                                && batch.first_time
                                    >= latest_done
                                        .updated_at
                                        .saturating_sub(ingest::CLOCK_SKEW_TOLERANCE_MS)
                                && ingest::is_batch_closing_remark(&batch)
                            {
                                let mut inner = self.lock();
                                let _ = Self::append_batch_to_closed_todo(
                                    &inner.store,
                                    &latest_done.id,
                                    &batch,
                                );
                                record_triage_audit(TriageAuditParams {
                                    store: &inner.store,
                                    audit_enabled: settings.audit_enabled,
                                    batch: &batch,
                                    conv_type: &conv.conv_type,
                                    conv_title: &conv.title,
                                    trigger: &cand.trigger,
                                    is_outbound_reply,
                                    stage: "rule_filter",
                                    outcome: "append_closed",
                                    matched_rule: "done_cooldown_closing_remark",
                                    target_todo_id: Some(latest_done.id.clone()),
                                    model: "",
                                    raw_response: "",
                                    decision_json: "",
                                    duration_ms: 0,
                                    usage: None,
                                });
                                settle_batch(&mut inner, &batch);
                                max_settled_ms = max_settled_ms.max(batch.last_time);
                                continue;
                            }
                        }
                        if let Some(latest_voided) =
                            recent_closed.iter().find(|t| t.status == "voided")
                        {
                            if ingest::should_block_by_voided_cooldown(
                                &batch,
                                &conv.conv_type,
                                latest_voided,
                                &projects,
                                now,
                            ) {
                                let mut inner = self.lock();
                                record_triage_audit(TriageAuditParams {
                                    store: &inner.store,
                                    audit_enabled: settings.audit_enabled,
                                    batch: &batch,
                                    conv_type: &conv.conv_type,
                                    conv_title: &conv.title,
                                    trigger: &cand.trigger,
                                    is_outbound_reply,
                                    stage: "rule_filter",
                                    outcome: "skip",
                                    matched_rule: "voided_cooldown",
                                    target_todo_id: Some(latest_voided.id.clone()),
                                    model: "",
                                    raw_response: "",
                                    decision_json: "",
                                    duration_ms: 0,
                                    usage: None,
                                });
                                settle_batch(&mut inner, &batch);
                                max_settled_ms = max_settled_ms.max(batch.last_time);
                                continue;
                            }
                        }

                        // 同会话最近 1 小时聊天记录（含对方与我的回复）：供分诊上下文与「我主动发起」前文补齐使用
                        let raw_history = snapshot
                            .conversation_history(
                                &batch.cid,
                                batch.first_time - builtin::HISTORY_WINDOW_MS,
                                batch.first_time,
                                60,
                            )
                            .unwrap_or_default();
                        let batch_mids: HashSet<i64> =
                            batch.messages.iter().map(|m| m.mid).collect();
                        let history: Vec<builtin::HistoryMessage> = raw_history
                            .iter()
                            .filter(|m| !batch_mids.contains(&m.mid))
                            .filter(|m| !m.is_system && !m.sender_is_bot && !m.text.trim().is_empty())
                            .map(|m| builtin::HistoryMessage {
                                sender_name: if m.is_mine {
                                    "我".to_string()
                                } else if m.sender_name.is_empty() {
                                    m.sender_id.to_string()
                                } else {
                                    m.sender_name.clone()
                                },
                                is_mine: m.is_mine,
                                text: m.text.clone(),
                                created_at: m.created_at,
                            })
                            .collect();
                        let preceding = preceding_for_store(ingest::preceding_self_messages(
                            &raw_history,
                            &batch.messages[0],
                        ));

                        let recent_chat_start = recent_raw.len().saturating_sub(5);
                        let recent_chat: Vec<builtin::RecentChatLine> = recent_raw
                            [recent_chat_start..]
                            .iter()
                            .filter(|m| m.created_at < batch.first_time)
                            .map(|m| builtin::RecentChatLine {
                                msg_time: m.created_at,
                                sender_name: if m.sender_name.is_empty() {
                                    m.sender_id.to_string()
                                } else {
                                    m.sender_name.clone()
                                },
                                is_mine: m.is_mine,
                                text: m.text.clone(),
                            })
                            .collect();

                        let triage_ctx = builtin::TriageContext {
                            cid: &batch.cid,
                            conv_type: &conv.conv_type,
                            conv_title: &conv.title,
                            sender_name: &batch.sender_name,
                            content: &batch.combined_text,
                            trigger: &cand.trigger,
                            now_ms: now,
                            history: &history,
                            images: &batch.images,
                            allowed_image_roots: Some(&allowed_image_roots),
                            bound_projects: &cand.bound_projects,
                            all_projects: &projects,
                            unfinished_todos: &unfinished,
                            recent_closed_todos: &recent_closed,
                            recent_chat: &recent_chat,
                            is_outbound_reply,
                            fallback_all: settings.fallback_all_projects,
                            auto_merge: settings.auto_merge_followups,
                            filter_chitchat: settings.filter_chitchat,
                        };

                        // 阶段 3：完全在互斥锁外执行远程分诊 HTTP 请求，绝不阻塞主线程和 UI
                        let triage_outcome = builtin::triage_message_with_trace(
                            &model_settings,
                            &api_key,
                            &triage_ctx,
                        );
                        let decision_json = if settings.audit_enabled {
                            serde_json::to_string(&triage_outcome.decision).unwrap_or_default()
                        } else {
                            String::new()
                        };

                        // 阶段 4：短持锁落库分诊结果
                        let triage_model = if triage_outcome.stage == "ai_triage"
                            || triage_outcome.usage.is_some()
                        {
                            model_settings.model.as_str()
                        } else {
                            ""
                        };
                        let applied = {
                            let mut inner = self.lock();
                            let res = self.apply_triage_decision(
                                &inner.store,
                                &cand.bound_projects,
                                &projects,
                                settings.fallback_all_projects,
                                &batch,
                                &conv.conv_type,
                                &conv.title,
                                &cand.trigger,
                                &cand.hint,
                                is_outbound_reply,
                                &recent_closed,
                                triage_outcome.decision,
                                &preceding,
                                triage_outcome.usage.as_ref(),
                                triage_model,
                            )?;
                            record_triage_audit(TriageAuditParams {
                                store: &inner.store,
                                audit_enabled: settings.audit_enabled,
                                batch: &batch,
                                conv_type: &conv.conv_type,
                                conv_title: &conv.title,
                                trigger: &cand.trigger,
                                is_outbound_reply,
                                stage: &triage_outcome.stage,
                                outcome: res.outcome,
                                matched_rule: &triage_outcome.matched_rule,
                                target_todo_id: res.target_todo_id,
                                model: triage_model,
                                raw_response: &triage_outcome.raw_response,
                                decision_json: &decision_json,
                                duration_ms: triage_outcome.duration_ms,
                                usage: triage_outcome.usage,
                            });
                            settle_batch(&mut inner, &batch);
                            res.changed
                        };
                        if applied {
                            new_count += 1;
                        }
                        max_settled_ms = max_settled_ms.max(batch.last_time);
                    }
                }
            }

            has_deferred = earliest_deferred_ms.is_some();
            {
                let mut inner = self.lock();
                let current_cursor = inner
                    .store
                    .get_meta("cursor_ms")?
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(start_cursor);
                match earliest_deferred_ms {
                    Some(deferred_ms) => {
                        inner.has_deferred_batches = true;
                        if deferred_ms > current_cursor {
                            inner
                                .store
                                .set_meta("cursor_ms", &deferred_ms.to_string())?;
                        }
                    }
                    None => {
                        inner.has_deferred_batches = false;
                        if max_settled_ms > current_cursor {
                            inner
                                .store
                                .set_meta("cursor_ms", &max_settled_ms.to_string())?;
                        }
                    }
                }
            }
        }

        // 阶段 5：短持锁更新会话列表、指纹和同步状态（存在延迟批次或截断积压时不落库新指纹，确保进程重启后仍能重新扫描）
        {
            let mut inner = self.lock();
            const AUDIT_PRUNE_INTERVAL_MS: i64 = 60 * 60 * 1000;
            let now_prune = now_ms();
            let last_prune = self.last_audit_prune_ms.load(Ordering::Relaxed);
            if now_prune.saturating_sub(last_prune) >= AUDIT_PRUNE_INTERVAL_MS {
                let _ = inner
                    .store
                    .prune_audit_logs(now_prune.saturating_sub(AUDIT_RETENTION_MS));
                self.last_audit_prune_ms.store(now_prune, Ordering::Relaxed);
            }
            inner.store.replace_conversations(&conversations)?;
            if !truncated_batch && !has_deferred {
                inner.store.set_meta("source_fingerprint", &fingerprint)?;
                inner.source.fingerprint = Some(fingerprint);
            }
            inner.source.last_sync_at = Some(now_ms());
            inner.source.conversation_count = conversations.len() as i64;
            inner.source.message_count = message_count;
            inner.source.latest_message_at = if latest_message_at > 0 {
                Some(latest_message_at)
            } else {
                None
            };
            inner.source.last_sync_error = None;
            inner.source.ok = true;
            inner.source.error = None;
            self.save_source(&mut inner)?;
        }

        drop(snapshot);
        Ok(new_count > 0)
    }

    /// 将合批消息写入任务时间线；当 `requeue_last` 为 true 且批次内至少有一条新消息成功写入时，
    /// 统一执行一次重入队（`status = 'pending'`、`status_version + 1`）并返回 `true`。
    #[cfg(test)]
    fn append_batch_to_todo(
        store: &AppStore,
        task_id: &str,
        batch: &ingest::MessageBatch,
        requeue_last: bool,
    ) -> Result<bool> {
        let mut any_inserted = false;
        for m in &batch.messages {
            let msg_key = format!("{}:{}", m.cid, m.mid);
            let sender_name = if m.sender_name.is_empty() {
                batch.sender_name.as_str()
            } else {
                m.sender_name.as_str()
            };
            if store.insert_task_message_with_images(
                task_id,
                &msg_key,
                m.sender_id,
                sender_name,
                false,
                &m.text,
                m.created_at,
                true,
                &m.images,
            )? {
                any_inserted = true;
            }
        }
        if any_inserted && requeue_last {
            return store.requeue_todo_for_followup(task_id);
        }
        Ok(false)
    }

    fn append_batch_to_closed_todo(
        store: &AppStore,
        task_id: &str,
        batch: &ingest::MessageBatch,
    ) -> Result<()> {
        for m in &batch.messages {
            let msg_key = format!("{}:{}", m.cid, m.mid);
            let sender_name = if m.sender_name.is_empty() {
                batch.sender_name.as_str()
            } else {
                m.sender_name.as_str()
            };
            store.append_closed_task_message_with_images(
                task_id,
                &msg_key,
                m.sender_id,
                sender_name,
                false,
                &m.text,
                m.created_at,
                &m.images,
            )?;
        }
        Ok(())
    }

    /// 静默将批次消息追加进任务时间线（不刷新 `updated_at`、不改状态、不重入队），返回是否实际写入新消息。
    fn append_batch_silent(
        store: &AppStore,
        task_id: &str,
        batch: &ingest::MessageBatch,
    ) -> Result<bool> {
        let mut any_inserted = false;
        for m in &batch.messages {
            let msg_key = format!("{}:{}", m.cid, m.mid);
            let sender_name = if m.sender_name.is_empty() {
                batch.sender_name.as_str()
            } else {
                m.sender_name.as_str()
            };
            if store.insert_task_message_silent_with_images(
                task_id,
                &msg_key,
                m.sender_id,
                sender_name,
                false,
                &m.text,
                m.created_at,
                true,
                &m.images,
            )? {
                any_inserted = true;
            }
        }
        Ok(any_inserted)
    }

    /// 尝试把新追问直接注入正在深度运行（已完成 ≥ 1 轮）的分析循环（OpenClaw `steer` 模式）。
    /// 严格校验任务仍处于 `detecting` 且未收到取消信号，仅推送本次新增的消息子集。
    fn try_steer_active_detection(
        &self,
        store: &AppStore,
        todo_id: &str,
        inserted_msgs: &[&crate::dingtalk::snapshot::ParsedMessage],
        fallback_sender: &str,
    ) -> bool {
        if inserted_msgs.is_empty() {
            return false;
        }
        let is_detecting = store
            .get_todo(todo_id)
            .ok()
            .flatten()
            .is_some_and(|t| t.status == "detecting");
        if !is_detecting {
            return false;
        }
        let slot = self
            .active_detection
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some(active) = slot.as_ref() else {
            return false;
        };
        if active.todo_id != todo_id
            || active.cancel.load(Ordering::SeqCst)
            || active.rounds_completed.load(Ordering::SeqCst) == 0
        {
            return false;
        }
        let mut steer = active
            .steer_state
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if !steer.accepting {
            return false;
        }
        for m in inserted_msgs {
            let sender_name = if m.sender_name.is_empty() {
                fallback_sender.to_string()
            } else {
                m.sender_name.clone()
            };
            steer.queue.push(builtin::SteerMessage {
                sender_name,
                msg_time: m.created_at,
                content: m.text.clone(),
                images: m.images.clone(),
            });
        }
        true
    }

    /// 写入追问消息并决定是「中途注入（steer）」、「重入队+取消旧运行」还是「仅静默追加时间线」。
    fn append_and_steer_or_requeue(
        &self,
        store: &AppStore,
        task_id: &str,
        batch: &ingest::MessageBatch,
        allow_requeue: bool,
    ) -> Result<bool> {
        if !allow_requeue {
            let _ = Self::append_batch_silent(store, task_id, batch)?;
            return Ok(false);
        }
        let mut inserted_msgs: Vec<&crate::dingtalk::snapshot::ParsedMessage> = Vec::new();
        for m in &batch.messages {
            let msg_key = format!("{}:{}", m.cid, m.mid);
            let sender_name = if m.sender_name.is_empty() {
                batch.sender_name.as_str()
            } else {
                m.sender_name.as_str()
            };
            if store.insert_task_message_with_images(
                task_id,
                &msg_key,
                m.sender_id,
                sender_name,
                false,
                &m.text,
                m.created_at,
                true,
                &m.images,
            )? {
                inserted_msgs.push(m);
            }
        }
        if inserted_msgs.is_empty() {
            return Ok(false);
        }
        if self.try_steer_active_detection(store, task_id, &inserted_msgs, &batch.sender_name) {
            return Ok(true);
        }
        let requeued = store.requeue_todo_for_followup(task_id)?;
        if requeued {
            self.signal_cancel_with_reason(task_id, CANCEL_REASON_FOLLOWUP);
        }
        Ok(requeued)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_triage_decision(
        &self,
        store: &AppStore,
        bound_projects: &[Project],
        all_projects: &[Project],
        fallback_all: bool,
        batch: &ingest::MessageBatch,
        conv_type: &str,
        conv_title: &str,
        trigger: &str,
        custom_prompt: &str,
        is_outbound_reply: bool,
        recent_closed: &[Todo],
        decision: builtin::TriageDecision,
        preceding: &[PrecedingMessage],
        triage_usage: Option<&TokenUsage>,
        triage_model: &str,
    ) -> Result<AppliedTriage> {
        let reply_body = ingest::extract_batch_reply_body(batch);
        if matches!(
            decision.action.as_str(),
            "append" | "append_silent" | "stop_resolved"
        ) {
            if let Some(target_id) = decision.target_task_id.as_deref() {
                if let Some(target) = store.get_todo(target_id)? {
                    let is_unfinished = matches!(
                        target.status.as_str(),
                        "pending" | "detecting" | "reviewing" | "failed" | "stopped"
                    );
                    let decision_project_ids =
                        resolve_project_refs(&decision.project_ids, all_projects);
                    if target.cid == batch.cid
                        && is_unfinished
                        && (decision.action != "append"
                            || append_project_compatible(
                                &target,
                                &reply_body,
                                &decision_project_ids,
                                all_projects,
                            ))
                    {
                        if let Some(usage) = triage_usage {
                            if let Err(err) = store.add_todo_usage(target_id, usage, triage_model) {
                                eprintln!(
                                    "[dingtalkmate] 写入追问分诊 Token 用量失败（todo={target_id}）：{err}"
                                );
                            }
                        }
                        if decision.action == "stop_resolved" {
                            let _ = Self::append_batch_silent(store, target_id, batch)?;
                            let stop_reason = if decision.routing_reason.trim().is_empty() {
                                CANCEL_REASON_RESOLVED_BY_SENDER.to_string()
                            } else {
                                format!(
                                    "{}（{}）",
                                    CANCEL_REASON_RESOLVED_BY_SENDER,
                                    decision.routing_reason.trim()
                                )
                            };
                            let stopped = store
                                .stop_todo_if_active(target_id, Some(&stop_reason))
                                .unwrap_or(false);
                            if stopped {
                                self.signal_cancel_with_reason(
                                    target_id,
                                    CANCEL_REASON_RESOLVED_BY_SENDER,
                                );
                            }
                            return Ok(AppliedTriage {
                                changed: stopped,
                                outcome: "stop_resolved",
                                target_todo_id: Some(target_id.to_string()),
                            });
                        }
                        if decision.action == "append_silent" {
                            let _ = Self::append_batch_silent(store, target_id, batch)?;
                            return Ok(AppliedTriage {
                                changed: false,
                                outcome: "append_silent",
                                target_todo_id: Some(target_id.to_string()),
                            });
                        }
                        // 纯确认短句、无关联项目或已进入人工实时乒乓暂停态的任务：仅静默记入时间线，不反复重启 AI
                        let is_ack = ingest::is_batch_short_non_actionable_ack(batch);
                        let paused_by_live_chat =
                            matches!(target.status.as_str(), "stopped" | "reviewing")
                                && ingest::is_live_human_takeover(&target, batch.last_time);
                        let has_projects = !target.project_ids.is_empty()
                            || !target.project_path.trim().is_empty();
                        let allow_requeue = !is_ack && !paused_by_live_chat && has_projects;
                        let changed = self.append_and_steer_or_requeue(
                            store,
                            target_id,
                            batch,
                            allow_requeue,
                        )?;
                        return Ok(AppliedTriage {
                            changed,
                            outcome: if allow_requeue {
                                "append"
                            } else {
                                "append_silent"
                            },
                            target_todo_id: Some(target_id.to_string()),
                        });
                    }
                }
            }
        }

        if decision.action == "ignore_closed" {
            let mut closed_id = None;
            if let Some(closed) = recent_closed.first().filter(|t| t.status == "done") {
                let _ = Self::append_batch_to_closed_todo(store, &closed.id, batch);
                closed_id = Some(closed.id.clone());
            }
            return Ok(AppliedTriage {
                changed: false,
                outcome: "ignore_closed",
                target_todo_id: closed_id,
            });
        }

        // 我方发起对话后的对方普通回复，直接静默忽略，不在「已过滤」列表产生噪音
        if decision.action == "ignore" && is_outbound_reply {
            return Ok(AppliedTriage {
                changed: false,
                outcome: "ignore",
                target_todo_id: None,
            });
        }

        // 群内未 @我 的后续讨论（trigger == "followup"）只允许归并，绝不允许反向新建任务
        if trigger == "followup" {
            return Ok(AppliedTriage {
                changed: false,
                outcome: "skip",
                target_todo_id: None,
            });
        }

        // 校验并归一化模型返回的 project_ids（未开启全量兜底时仅允许在绑定项目内解析，防止越权挂载其他项目）
        let alias_scope = if fallback_all {
            all_projects
        } else {
            bound_projects
        };
        let mut valid_project_ids = resolve_project_refs(&decision.project_ids, alias_scope);
        // 消息正文（剔除引用原文后）明确提到项目名/别名时优先采用
        let local_hits = match_projects_by_alias(&reply_body, alias_scope);
        if !local_hits.is_empty() {
            let overlaps_local = valid_project_ids.iter().any(|pid| local_hits.contains(pid));
            if valid_project_ids.is_empty() || !overlaps_local {
                valid_project_ids = local_hits;
            }
        }
        let explicit_unassigned = decision.routing_mode == "unassigned";
        // 当会话明确单绑定了 1 个项目、且全量兜底也没命中任何其他项目时，保留该单绑定项目，
        // 避免仅因模块别名未录入（如“二级仓库/仓库管理”）就把同事需求误判为 unassigned 停跑
        let preserve_single_bound =
            valid_project_ids.is_empty() && decision.action != "ignore" && bound_projects.len() == 1;
        if valid_project_ids.is_empty() && (!explicit_unassigned || preserve_single_bound) {
            for p in bound_projects {
                if !valid_project_ids.contains(&p.id) {
                    valid_project_ids.push(p.id.clone());
                }
            }
        }

        // 根据实际选中的项目计算路由模式，避免模型自报的 routingMode 与真实结果不一致
        let bound_ids: Vec<&str> = bound_projects.iter().map(|p| p.id.as_str()).collect();
        let (routing_mode, routing_reason) = if decision.action == "ignore" {
            let mode = if !bound_projects.is_empty() {
                "bound"
            } else {
                "fallback"
            };
            (mode.to_string(), decision.routing_reason.clone())
        } else if valid_project_ids.is_empty() {
            let reason = if decision.routing_reason.trim().is_empty() {
                "未匹配到合适的项目，请手动选择关联项目后点击「重新分析」".to_string()
            } else {
                decision.routing_reason.clone()
            };
            ("unassigned".to_string(), reason)
        } else {
            let all_bound = valid_project_ids
                .iter()
                .all(|pid| bound_ids.contains(&pid.as_str()));
            let mode = if all_bound { "bound" } else { "fallback" };
            let mut reason = decision.routing_reason.clone();
            if preserve_single_bound {
                if !reason.is_empty() {
                    reason.push('；');
                }
                if fallback_all && explicit_unassigned {
                    reason.push_str(&format!(
                        "全量项目库未命中其他项目，已回退保留本会话唯一绑定项目「{}」",
                        bound_projects[0].name
                    ));
                } else {
                    reason.push_str(&format!(
                        "已回退保留本会话唯一绑定项目「{}」",
                        bound_projects[0].name
                    ));
                }
            }
            (mode.to_string(), reason)
        };

        let primary_path = valid_project_ids
            .iter()
            .find_map(|pid| all_projects.iter().find(|p| &p.id == pid))
            .map(|p| p.path.clone())
            .unwrap_or_default();

        let first_msg = &batch.messages[0];
        let first_msg_key = format!("{}:{}", first_msg.cid, first_msg.mid);
        let new_todo = NewTodo {
            msg_key: first_msg_key,
            msg_id: first_msg.mid,
            cid: batch.cid.clone(),
            conv_type: conv_type.to_string(),
            conv_title: conv_title.to_string(),
            sender_id: batch.sender_id,
            sender_name: batch.sender_name.clone(),
            title: if decision.title.trim().is_empty() {
                batch.combined_text.chars().take(28).collect()
            } else {
                decision.title.trim().to_string()
            },
            intent: decision.intent.clone(),
            project_path: primary_path,
            project_ids: valid_project_ids,
            routing_mode,
            routing_reason,
            content: batch.combined_text.clone(),
            images: batch.images.clone(),
            msg_time: batch.first_time,
            trigger: trigger.to_string(),
            created_at: now_ms(),
            custom_prompt: custom_prompt.to_string(),
            context_summary: decision.context_summary.trim().to_string(),
            usage: triage_usage.cloned(),
            usage_model: if triage_usage.is_some() {
                triage_model.to_string()
            } else {
                String::new()
            },
        };

        let Some(inserted) = store.insert_todo_with_first_message(
            &new_todo,
            &first_msg.text,
            &first_msg.images,
        )? else {
            return Ok(AppliedTriage {
                changed: false,
                outcome: "skip",
                target_todo_id: None,
            });
        };
        // 仅在真正建单时回补「我主动发起」的前文，避免 ignore 任务独占前文 msg_key 导致后续真实任务丢失前文
        if decision.action != "ignore" && !preceding.is_empty() {
            store.backfill_preceding_messages(&inserted.id, preceding)?;
        }
        // 若合批包含多条原始消息，将后续消息的 msg_key 也写入 task_messages 以便去重与引用查找
        for m in batch.messages.iter().skip(1) {
            let key = format!("{}:{}", m.cid, m.mid);
            let _ = store.append_closed_task_message_with_images(
                &inserted.id,
                &key,
                m.sender_id,
                &batch.sender_name,
                false,
                &m.text,
                m.created_at,
                &m.images,
            );
        }
        let outcome = if decision.action == "ignore" {
            store.ignore_todo(&inserted.id, Some(&decision.routing_reason))?;
            "ignore"
        } else {
            if inserted.project_ids.is_empty() {
                // 没有匹配到任何项目：先置为 stopped，不空跑分析，等用户手动选择项目后重新分析
                store.stop_todo(&inserted.id)?;
            }
            "create"
        };
        Ok(AppliedTriage {
            changed: true,
            outcome,
            target_todo_id: Some(inserted.id),
        })
    }

    fn cleanup_snapshots(&self, keep: Option<&Path>) {
        cleanup_snapshots_in_dir(&self.snapshots_dir, keep);
    }

    // ------------------------------------------------------------------ projects
    pub fn list_projects(&self) -> Result<Vec<Project>> {
        self.lock().store.list_projects()
    }

    pub fn save_project(&self, input: ProjectInput) -> Result<Project> {
        self.lock().store.save_project(&input)
    }

    pub fn delete_project(&self, id: &str) -> Result<()> {
        self.lock().store.delete_project(id)
    }

    // ------------------------------------------------------------------ bindings (M:N)
    pub fn list_bindings(&self) -> Result<Vec<Binding>> {
        self.lock().store.list_bindings()
    }

    pub fn save_binding(&self, input: BindingInput) -> Result<Binding> {
        self.lock().store.save_binding(&input)
    }

    pub fn delete_binding(&self, id: &str) -> Result<()> {
        self.lock().store.delete_binding(id)
    }

    pub fn toggle_binding(&self, id: &str, enabled: bool) -> Result<Binding> {
        self.lock().store.set_binding_enabled(id, enabled)
    }

    // ------------------------------------------------------------------ todos
    pub fn list_todos(&self) -> Result<Vec<Todo>> {
        self.lock().store.list_todos()
    }

    pub fn complete_todo(&self, id: &str, reply: Option<String>) -> Result<Todo> {
        let inner = self.lock();
        if let Some(reply) = reply {
            inner.store.save_draft(id, &reply)?;
        }
        let todo = inner.store.complete_todo(id)?;
        self.signal_cancel(id);
        Ok(todo)
    }

    pub fn void_todo(&self, id: &str) -> Result<Todo> {
        let inner = self.lock();
        let todo = inner.store.void_todo(id)?;
        self.signal_cancel(id);
        Ok(todo)
    }

    pub fn recheck_todo(&self, id: &str) -> Result<Todo> {
        let inner = self.lock();
        let todo = inner.store.recheck_todo(id)?;
        self.signal_cancel(id);
        Ok(todo)
    }

    /// 还原已完成 / 已作废 / 已过滤任务到进行中队列。
    pub fn restore_todo(&self, id: &str) -> Result<Todo> {
        self.lock().store.restore_todo(id)
    }

    /// 手动停止分析：立即把 pending/detecting 任务置为 stopped，并通知正在运行的分析循环退出。
    pub fn stop_todo(&self, id: &str) -> Result<Todo> {
        let inner = self.lock();
        let todo = inner.store.stop_todo(id)?;
        if todo.status == "stopped" {
            self.signal_cancel(id);
        }
        Ok(todo)
    }

    /// 手动改派关联项目：校验项目存在后更新路由元数据。
    /// 未结束的任务会清空旧分析结果并置为 stopped，等待用户点击「重新分析」按新项目重新分析；
    /// 已完成/作废/已过滤任务仅更新项目信息，保留原有结果。
    pub fn set_todo_projects(&self, id: &str, project_ids: &[String]) -> Result<Todo> {
        let mut cleaned: Vec<String> = Vec::new();
        for pid in project_ids {
            let pid = pid.trim();
            if !pid.is_empty() && !cleaned.iter().any(|x| x == pid) {
                cleaned.push(pid.to_string());
            }
        }
        if cleaned.is_empty() {
            return Err(CoreError::msg("请至少选择一个关联项目"));
        }
        let inner = self.lock();
        let existing = inner
            .store
            .get_todo(id)?
            .ok_or_else(|| CoreError::msg("任务不存在"))?;
        let all_projects = inner.store.list_projects()?;
        let mut matched: Vec<Project> = Vec::new();
        for pid in &cleaned {
            let project = all_projects
                .iter()
                .find(|p| &p.id == pid)
                .ok_or_else(|| CoreError::msg("所选项目不存在或已被删除，请刷新后重试"))?;
            matched.push(project.clone());
        }
        let names: Vec<&str> = matched.iter().map(|p| p.name.as_str()).collect();
        let primary_path = matched.first().map(|p| p.path.clone()).unwrap_or_default();
        let reason = format!("已手动改派关联项目：{}", names.join("、"));
        let terminal = matches!(existing.status.as_str(), "done" | "voided" | "ignored");
        if terminal {
            inner
                .store
                .set_todo_projects(id, &cleaned, &primary_path, "manual", &reason)
        } else {
            let todo = inner.store.reassign_todo_projects(
                id,
                &cleaned,
                &primary_path,
                "manual",
                &reason,
            )?;
            self.signal_cancel(id);
            Ok(todo)
        }
    }

    /// 通知正在运行（若匹配）的分析任务立即退出。
    fn signal_cancel(&self, todo_id: &str) {
        self.signal_cancel_with_reason(todo_id, CANCEL_REASON_STOPPED);
    }

    fn signal_cancel_with_reason(&self, todo_id: &str, reason: &'static str) {
        let mut slot = self
            .active_detection
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(active) = slot.as_mut() {
            if active.todo_id == todo_id {
                if active.reason.is_none() {
                    active.reason = Some(reason);
                }
                active.cancel.store(true, Ordering::SeqCst);
                let mut steer = active
                    .steer_state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                steer.accepting = false;
            }
        }
    }

    pub fn ignore_todo(&self, id: &str) -> Result<Todo> {
        let inner = self.lock();
        let todo = inner.store.ignore_todo(id, None)?;
        self.signal_cancel(id);
        Ok(todo)
    }

    pub fn delete_todo(&self, id: &str) -> Result<()> {
        let inner = self.lock();
        inner.store.delete_todo(id)?;
        self.signal_cancel(id);
        Ok(())
    }

    pub fn save_draft(&self, id: &str, reply: &str) -> Result<Todo> {
        self.lock().store.save_draft(id, reply)
    }

    pub fn mark_copied(&self, id: &str) -> Result<Todo> {
        self.lock().store.mark_copied(id)
    }

    // ------------------------------------------------------------------ 复制答案时按提示沉淀关联
    /// 返回本次任务命中、有工具证据、且尚未加入当前会话/联系人关联的项目候选。
    /// 若目标会话的关联被人为禁用，则返回空（尊重用户的禁用选择）。
    pub fn todo_binding_candidates(&self, id: &str) -> Result<Vec<Project>> {
        let inner = self.lock();
        let todo = inner
            .store
            .get_todo(id)?
            .ok_or_else(|| CoreError::msg("任务不存在"))?;
        let all_projects = inner.store.list_projects()?;
        let my_uid = inner
            .resolved
            .as_ref()
            .map(|r| r.uid.as_str())
            .or(inner.source.uid.as_deref());
        Ok(binding_candidates_for(
            &inner.store,
            &todo,
            &all_projects,
            my_uid,
        ))
    }

    /// 将用户确认的项目加入对应群聊/联系人的关联（source = auto）。
    pub fn remember_todo_projects(
        &self,
        id: &str,
        project_ids: &[String],
    ) -> Result<Option<Binding>> {
        let inner = self.lock();
        let todo = inner
            .store
            .get_todo(id)?
            .ok_or_else(|| CoreError::msg("任务不存在"))?;
        let all_projects = inner.store.list_projects()?;
        let my_uid = inner
            .resolved
            .as_ref()
            .map(|r| r.uid.as_str())
            .or(inner.source.uid.as_deref());
        let candidates = binding_candidates_for(&inner.store, &todo, &all_projects, my_uid);
        let mut chosen: Vec<String> = Vec::new();
        for pid in project_ids {
            let pid = pid.trim();
            if !pid.is_empty()
                && candidates.iter().any(|p| p.id == pid)
                && !chosen.iter().any(|x| x == pid)
            {
                chosen.push(pid.to_string());
            }
        }
        if chosen.is_empty() {
            return Err(CoreError::msg("没有可添加的关联项目"));
        }
        let target = binding_target_for(&todo, my_uid);
        inner.store.add_auto_binding_projects(
            target.kind,
            &target.primary_id,
            &target.name,
            &target.match_ids,
            &chosen,
        )
    }

    // ------------------------------------------------------------------ detection worker (纯内置只读模型)
    pub fn run_one_detection(&self) -> Result<bool> {
        self.run_one_detection_with_hook(|| {})
    }

    /// 取出一条 pending 任务置为 detecting 并运行只读分析；
    /// `on_progress` 在落库 `detecting` 且释放服务锁之后触发，且每轮完成并累加 Token 用量后再次触发，
    /// 供宿主实时向前端推送「分析中」状态与累计 Token 用量。
    pub fn run_one_detection_with_hook<F>(&self, mut on_progress: F) -> Result<bool>
    where
        F: FnMut(),
    {
        let _detect_guard = self
            .detect_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (
            todo,
            status_version,
            settings,
            model_settings,
            target_projects,
            all_projects,
            allowed_image_roots,
            cancel,
            rounds_completed,
            steer_state,
        ) = {
            let inner = self.lock();
            // 未添加项目或未配置 AI 时，不消费 pending 队列（保留待配置完成后再分析）
            if self.listening_block_reason(&inner).is_some() {
                return Ok(false);
            }
            // 先读取配置与项目，再原子取出 pending，防止读取失败导致任务永久滞留在 detecting
            let settings = inner.store.get_settings()?;
            let model_settings = inner.store.get_model_settings()?;
            let all_projects = inner.store.list_projects()?;
            let Some(todo) = inner.store.take_next_pending()? else {
                return Ok(false);
            };
            let status_version = inner.store.todo_status_version(&todo.id)?;
            let mut matched: Vec<Project> = todo
                .project_ids
                .iter()
                .filter_map(|pid| all_projects.iter().find(|p| &p.id == pid).cloned())
                .collect();
            if matched.is_empty() && !todo.project_path.is_empty() {
                if let Some(p) = all_projects.iter().find(|p| p.path == todo.project_path) {
                    matched.push(p.clone());
                }
            }
            let allowed_image_roots = inner
                .resolved
                .as_ref()
                .map(|r| canonical_image_roots_for(&r.dir))
                .or_else(|| {
                    inner
                        .source
                        .dir
                        .as_deref()
                        .filter(|d| !d.is_empty())
                        .map(|d| canonical_image_roots_for(Path::new(d)))
                })
                .unwrap_or_default();
            let cancel = Arc::new(AtomicBool::new(false));
            let rounds_completed = Arc::new(AtomicU32::new(0));
            let steer_state = Arc::new(Mutex::new(builtin::SteerState::default()));
            {
                let mut slot = self
                    .active_detection
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                *slot = Some(ActiveDetection {
                    todo_id: todo.id.clone(),
                    cancel: cancel.clone(),
                    reason: None,
                    rounds_completed: rounds_completed.clone(),
                    steer_state: steer_state.clone(),
                });
            }
            (
                todo,
                status_version,
                settings,
                model_settings,
                matched,
                all_projects,
                allowed_image_roots,
                cancel,
                rounds_completed,
                steer_state,
            )
        };

        let mut active_guard = ActiveDetectionGuard {
            service: self,
            todo_id: todo.id.clone(),
            status_version,
            cancel: cancel.clone(),
            disarmed: false,
        };

        // 锁已释放且状态已写入 detecting，先通知前端点亮「分析中」状态，再进入阻塞 AI 请求
        on_progress();

        let started = std::time::Instant::now();
        let outcome = match self.vault.get(MODEL_API_KEY) {
            Ok(api_key) => {
                let api_key = api_key.unwrap_or_default();
                builtin::run_detection_with_steer_and_roots(
                    &model_settings,
                    &api_key,
                    &todo,
                    &target_projects,
                    &all_projects,
                    settings.fallback_all_projects,
                    &cancel,
                    Some(&rounds_completed),
                    Some(&steer_state),
                    Some(&allowed_image_roots),
                    |round_usage| {
                        let updated = {
                            let inner = self.lock();
                            match inner.store.add_todo_usage(
                                &todo.id,
                                round_usage,
                                &model_settings.model,
                            ) {
                                Ok(changed) => changed,
                                Err(err) => {
                                    eprintln!(
                                        "[dingtalkmate] 写入分析轮次 Token 用量失败（todo={}）：{err}",
                                        todo.id
                                    );
                                    false
                                }
                            }
                        };
                        if updated {
                            on_progress();
                        }
                    },
                )
            }
            Err(err) => DetectionOutcome {
                result: Err(err),
                rounds: 0,
                finish_reason: None,
                tool_trace: Vec::new(),
                expanded: false,
                raw_output: String::new(),
                usage: None,
            },
        };
        let duration_ms = started.elapsed().as_millis() as i64;
        let cancel_reason = active_guard.disarm_and_take_reason();
        let inner = self.lock();
        let audit_enabled = settings.audit_enabled;
        let project_ids: Vec<String> = target_projects.iter().map(|p| p.id.clone()).collect();
        let project_names: Vec<String> = target_projects.iter().map(|p| p.name.clone()).collect();
        match outcome.result {
            Ok(DetectionResult {
                report_md,
                reply_draft,
                sql_snippet,
                tool_trace,
                expanded,
                accessed_files,
            }) => {
                if audit_enabled {
                    let _ = inner.store.insert_detection_run(&DetectionRunEntry {
                        id: String::new(),
                        todo_id: todo.id.clone(),
                        run_seq: 0,
                        model: model_settings.model.clone(),
                        thinking: model_settings.thinking.clone(),
                        project_ids,
                        project_names,
                        allow_expand: settings.fallback_all_projects,
                        expanded,
                        rounds: outcome.rounds as i64,
                        finish_reason: outcome.finish_reason,
                        status: "ok".into(),
                        duration_ms,
                        usage: outcome.usage,
                        tool_trace: tool_trace.clone(),
                        raw_output: outcome.raw_output,
                        report_md: Some(report_md.clone()),
                        ai_reply_draft: Some(reply_draft.clone()),
                        sql_snippet: sql_snippet.clone(),
                        error: None,
                        created_at: now_ms(),
                    });
                }
                let applied = inner.store.finish_detection_if_active(
                    &todo.id,
                    status_version,
                    &report_md,
                    &reply_draft,
                    sql_snippet.as_deref(),
                    &tool_trace,
                    duration_ms,
                )?;
                if applied && expanded {
                    apply_escalation_update(
                        &inner.store,
                        &todo,
                        &accessed_files,
                        &report_md,
                        &all_projects,
                    );
                }
            }
            Err(err) if err.is_cancelled() => {
                if audit_enabled {
                    let _ = inner.store.insert_detection_run(&DetectionRunEntry {
                        id: String::new(),
                        todo_id: todo.id.clone(),
                        run_seq: 0,
                        model: model_settings.model.clone(),
                        thinking: model_settings.thinking.clone(),
                        project_ids,
                        project_names,
                        allow_expand: settings.fallback_all_projects,
                        expanded: outcome.expanded,
                        rounds: outcome.rounds as i64,
                        finish_reason: outcome.finish_reason,
                        status: "cancelled".into(),
                        duration_ms,
                        usage: outcome.usage,
                        tool_trace: outcome.tool_trace,
                        raw_output: outcome.raw_output,
                        report_md: None,
                        ai_reply_draft: None,
                        sql_snippet: None,
                        error: Some(cancel_reason.unwrap_or(CANCEL_REASON_STOPPED).into()),
                        created_at: now_ms(),
                    });
                }
                let _ = inner
                    .store
                    .stop_detection_if_active(&todo.id, status_version);
            }
            Err(err) => {
                let err_msg = err.to_string();
                if audit_enabled {
                    let _ = inner.store.insert_detection_run(&DetectionRunEntry {
                        id: String::new(),
                        todo_id: todo.id.clone(),
                        run_seq: 0,
                        model: model_settings.model.clone(),
                        thinking: model_settings.thinking.clone(),
                        project_ids,
                        project_names,
                        allow_expand: settings.fallback_all_projects,
                        expanded: outcome.expanded,
                        rounds: outcome.rounds as i64,
                        finish_reason: outcome.finish_reason,
                        status: "failed".into(),
                        duration_ms,
                        usage: outcome.usage,
                        tool_trace: outcome.tool_trace,
                        raw_output: outcome.raw_output,
                        report_md: None,
                        ai_reply_draft: None,
                        sql_snippet: None,
                        error: Some(err_msg.clone()),
                        created_at: now_ms(),
                    });
                }
                inner.store.fail_detection_if_active(
                    &todo.id,
                    status_version,
                    &err_msg,
                )?;
            }
        }
        Ok(true)
    }

    fn clear_active_detection(
        &self,
        todo_id: &str,
        cancel: &Arc<AtomicBool>,
    ) -> Option<&'static str> {
        let mut slot = self
            .active_detection
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let same = slot
            .as_ref()
            .map(|active| active.todo_id == todo_id && Arc::ptr_eq(&active.cancel, cancel))
            .unwrap_or(false);
        if same {
            if let Some(active) = slot.take() {
                let mut steer = active
                    .steer_state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                steer.accepting = false;
                return active.reason;
            }
        }
        None
    }

    pub fn list_conversations(&self) -> Result<Vec<ConversationInfo>> {
        self.lock().store.list_conversations()
    }

    // ------------------------------------------------------------------ 诊断审计与复盘导出

    pub fn audit_stats(&self) -> Result<AuditStats> {
        self.lock().store.audit_stats()
    }

    pub fn clear_audit_logs(&self) -> Result<()> {
        self.lock().store.clear_audit_logs()
    }

    fn open_audit_snapshot(&self) -> Result<GuardedSnapshot> {
        let settings = { self.lock().store.get_settings()? };
        let resolved = self.resolve_account_unlocked(&settings)?;
        let audit_dir = self.snapshots_dir.join("audit");
        ensure_private_dir(&audit_dir)?;
        let info = build_snapshot(&resolved.dir, &resolved.uid, &audit_dir)?;
        let guard = SnapshotGuard::new(info.path.clone());
        let my_uid = resolved.uid.parse::<i64>().unwrap_or(0);
        let snapshot = Snapshot::open_with_image_roots(
            &info.path,
            my_uid,
            allowed_image_roots_for(&resolved.dir),
        )?;
        Ok(GuardedSnapshot {
            snapshot,
            _guard: guard,
        })
    }

    fn cached_self_names(&self) -> Vec<String> {
        self.lock()
            .store
            .get_meta("cached_self_names")
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
            .unwrap_or_default()
    }

    /// 列出近 `days` 天（1..=30）内有消息或任务的活跃会话（供批量导出勾选）。
    pub fn list_audit_conversations(
        &self,
        days: u32,
        include_bots: bool,
    ) -> Result<Vec<AuditConversationSummary>> {
        let days = days.clamp(1, 30);
        let since_ms = now_ms().saturating_sub(i64::from(days) * 24 * 60 * 60 * 1000);
        let (projects, bindings, todo_counts, triage_counts, cached_convs) = {
            let inner = self.lock();
            (
                inner.store.list_projects()?,
                inner.store.list_bindings()?,
                inner.store.count_todos_by_cid(since_ms)?,
                inner.store.count_triage_logs_by_cid(since_ms)?,
                inner.store.list_conversations()?,
            )
        };

        let mut out: Vec<AuditConversationSummary> = Vec::new();
        let mut seen_cids: HashSet<String> = HashSet::new();

        if let Ok(snapshot) = self.open_audit_snapshot() {
            let active = snapshot.active_conversations_since(since_ms, include_bots)?;
            drop(snapshot);

            for item in active {
                let bound_project_names = bound_project_names_for_conv(
                    &item.cid,
                    &item.conv_type,
                    &item.other_uid,
                    &bindings,
                    &projects,
                );
                let todo_count = todo_counts.get(&item.cid).copied().unwrap_or(0);
                let triage_count = triage_counts.get(&item.cid).copied().unwrap_or(0);
                seen_cids.insert(item.cid.clone());
                out.push(AuditConversationSummary {
                    cid: item.cid,
                    conv_type: item.conv_type,
                    title: item.title,
                    other_uid: item.other_uid,
                    message_count: item.message_count,
                    my_message_count: item.my_message_count,
                    todo_count,
                    triage_count,
                    last_message_at: item.last_message_at,
                    bound_project_names,
                });
            }
        }

        // 兜底补充：若某些会话在应用库里有任务或分诊流水但未能从钉钉快照扫到，也一并展示
        let conv_by_cid: HashMap<&str, &ConversationInfo> =
            cached_convs.iter().map(|c| (c.cid.as_str(), c)).collect();
        let mut extra_cids: HashSet<String> = HashSet::new();
        for cid in todo_counts.keys().chain(triage_counts.keys()) {
            if !seen_cids.contains(cid) {
                extra_cids.insert(cid.clone());
            }
        }
        for cid in extra_cids {
            let cached = conv_by_cid.get(cid.as_str()).copied();
            let conv_type = cached
                .map(|c| c.conv_type.clone())
                .unwrap_or_else(|| {
                    if cid.contains(':') {
                        "single".to_string()
                    } else {
                        "group".to_string()
                    }
                });
            let title = cached
                .map(|c| c.title.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| cid.clone());
            let other_uid = cached.map(|c| c.other_uid.clone()).unwrap_or_default();
            let last_message_at = cached.map(|c| c.last_modify).unwrap_or(0);
            let bound_project_names = bound_project_names_for_conv(
                &cid,
                &conv_type,
                &other_uid,
                &bindings,
                &projects,
            );
            let todo_count = todo_counts.get(&cid).copied().unwrap_or(0);
            let triage_count = triage_counts.get(&cid).copied().unwrap_or(0);
            out.push(AuditConversationSummary {
                cid,
                conv_type,
                title,
                other_uid,
                message_count: 0,
                my_message_count: 0,
                todo_count,
                triage_count,
                last_message_at,
                bound_project_names,
            });
        }

        out.sort_by(|a, b| {
            b.last_message_at
                .cmp(&a.last_message_at)
                .then(b.todo_count.cmp(&a.todo_count))
                .then(a.title.cmp(&b.title))
        });
        Ok(out)
    }

    /// 批量导出选中会话近 N 天（1..=30）的完整交织复盘 Markdown。
    pub fn export_audit_markdown(&self, input: &AuditExportInput) -> Result<AuditExportResult> {
        let mut cids: Vec<String> = Vec::new();
        for cid in &input.cids {
            let c = cid.trim();
            if !c.is_empty() && !cids.iter().any(|x| x == c) {
                cids.push(c.to_string());
            }
        }
        if cids.is_empty() {
            return Err(CoreError::msg("请至少选择一个要导出的会话"));
        }
        let days = input.days.clamp(1, 30);
        let until_ms = now_ms();
        let since_ms = until_ms.saturating_sub(i64::from(days) * 24 * 60 * 60 * 1000);
        // 允许 5 分钟时钟偏差，避免钉钉服务端消息时间略超本机时钟时漏掉刚发出的回复
        let query_until_ms = until_ms.saturating_add(5 * 60 * 1000);

        let (settings, model_settings, projects, bindings, cached_convs, todos, triage_logs, runs) = {
            let inner = self.lock();
            let settings = inner.store.get_settings()?;
            let model_settings = inner.store.get_model_settings()?;
            let projects = inner.store.list_projects()?;
            let bindings = inner.store.list_bindings()?;
            let cached_convs = inner.store.list_conversations()?;
            let todos = inner.store.list_todos_for_cids_since(&cids, since_ms)?;
            let triage_logs = inner
                .store
                .list_triage_logs_for_cids(&cids, since_ms, query_until_ms)?;
            let todo_ids: Vec<String> = todos.iter().map(|t| t.id.clone()).collect();
            let runs = inner.store.list_detection_runs_for_todo_ids(&todo_ids)?;
            (
                settings,
                model_settings,
                projects,
                bindings,
                cached_convs,
                todos,
                triage_logs,
                runs,
            )
        };

        let mut snapshot_available = false;
        let mut raw_msgs_by_cid: HashMap<String, Vec<ParsedMessage>> = HashMap::new();
        let mut snap_meta_by_cid: HashMap<String, (String, String, String)> = HashMap::new();
        let mut self_names: Vec<String> = self.cached_self_names();
        let mut participant_alias_groups: Vec<Vec<String>> = Vec::new();
        if let Ok(snapshot) = self.open_audit_snapshot() {
            let fresh_self = snapshot.self_names();
            if !fresh_self.is_empty() {
                self_names = fresh_self;
            }
            let mut participant_uids: HashSet<i64> = HashSet::new();
            for cid in &cids {
                if let Some(conv) = snapshot.conversation(cid) {
                    if let Ok(uid) = conv.other_uid.parse::<i64>() {
                        participant_uids.insert(uid);
                    }
                    snap_meta_by_cid.insert(
                        cid.clone(),
                        (
                            conv.conv_type.clone(),
                            conv.title.clone(),
                            conv.other_uid.clone(),
                        ),
                    );
                }
            }
            for t in &todos {
                participant_uids.insert(t.sender_id);
                for tm in &t.messages {
                    participant_uids.insert(tm.sender_id);
                }
            }
            for l in &triage_logs {
                participant_uids.insert(l.sender_id);
            }
            if let Ok(map) = snapshot.messages_for_cids_in_range(&cids, since_ms, query_until_ms) {
                snapshot_available = true;
                for msgs in map.values() {
                    for m in msgs {
                        participant_uids.insert(m.sender_id);
                    }
                }
                raw_msgs_by_cid = map;
            }
            participant_alias_groups = snapshot.participant_alias_groups(&participant_uids);
            drop(snapshot);
        }

        let cached_by_cid: HashMap<&str, &ConversationInfo> =
            cached_convs.iter().map(|c| (c.cid.as_str(), c)).collect();
        let mut todos_by_cid: HashMap<String, Vec<Todo>> = HashMap::new();
        for t in todos {
            todos_by_cid.entry(t.cid.clone()).or_default().push(t);
        }
        let mut triages_by_cid: HashMap<String, Vec<TriageLogEntry>> = HashMap::new();
        for log in triage_logs {
            triages_by_cid.entry(log.cid.clone()).or_default().push(log);
        }
        let mut runs_by_todo: HashMap<String, Vec<DetectionRunEntry>> = HashMap::new();
        for r in runs {
            runs_by_todo.entry(r.todo_id.clone()).or_default().push(r);
        }

        let mut bundles: Vec<audit::AuditConversationBundle> = Vec::with_capacity(cids.len());
        for cid in &cids {
            let conv_todos = todos_by_cid.remove(cid).unwrap_or_default();
            let conv_triages = triages_by_cid.remove(cid).unwrap_or_default();
            let mut conv_runs: HashMap<String, Vec<DetectionRunEntry>> = HashMap::new();
            for t in &conv_todos {
                if let Some(r) = runs_by_todo.remove(&t.id) {
                    conv_runs.insert(t.id.clone(), r);
                }
            }

            let (conv_type, title, other_uid) =
                if let Some((ct, title, ouid)) = snap_meta_by_cid.get(cid) {
                    (ct.clone(), title.clone(), ouid.clone())
                } else if let Some(c) = cached_by_cid.get(cid.as_str()) {
                    (c.conv_type.clone(), c.title.clone(), c.other_uid.clone())
                } else if let Some(t) = conv_todos.first() {
                    (t.conv_type.clone(), t.conv_title.clone(), String::new())
                } else if let Some(l) = conv_triages.first() {
                    (l.conv_type.clone(), l.conv_title.clone(), String::new())
                } else {
                    (
                        if cid.contains(':') {
                            "single".to_string()
                        } else {
                            "group".to_string()
                        },
                        cid.clone(),
                        String::new(),
                    )
                };

            let (bound_project_names, bound_hint) = bound_info_for_conv(
                cid,
                &conv_type,
                &other_uid,
                &bindings,
                &projects,
            );

            let mut messages: Vec<ParsedMessage> = raw_msgs_by_cid
                .remove(cid)
                .unwrap_or_default()
                .into_iter()
                .filter(|m| !m.is_system)
                .filter(|m| input.include_bots || !m.sender_is_bot)
                .filter(|m| !m.text.trim().is_empty() || !m.images.is_empty())
                .collect();

            if !snapshot_available && messages.is_empty() {
                messages = fallback_messages_from_todos(&conv_todos);
            }

            bundles.push(audit::AuditConversationBundle {
                cid: cid.clone(),
                conv_type,
                title,
                other_uid,
                bound_project_names,
                bound_hint,
                messages,
                todos: conv_todos,
                triage_logs: conv_triages,
                detection_runs: conv_runs,
            });
        }

        let result = audit::render_audit_markdown(
            &bundles,
            &audit::RenderAuditOptions {
                title: "DingTalkMate 聊天与 AI 审计复盘导出",
                days: Some(days),
                since_ms,
                until_ms,
                redact: input.redact,
                redact_projects: input.redact_projects,
                include_bots: input.include_bots,
                compact: input.compact,
                snapshot_available,
                focus_todo_id: None,
                self_names: &self_names,
                participant_alias_groups: &participant_alias_groups,
                settings: &settings,
                model_settings: &model_settings,
                all_projects: &projects,
            },
        );
        Ok(result)
    }

    /// 导出单个任务的完整复盘 Markdown（自动拉取该会话触发前 30 分钟 ~ 完结后 2 小时的原始聊天流，含你的后续钉钉回复）。
    pub fn export_todo_audit_markdown(
        &self,
        input: &AuditTodoExportInput,
    ) -> Result<AuditExportResult> {
        let (settings, model_settings, projects, bindings, todo, cached_convs, runs) = {
            let inner = self.lock();
            let todo = inner
                .store
                .get_todo(&input.todo_id)?
                .ok_or_else(|| CoreError::msg("任务不存在"))?;
            let settings = inner.store.get_settings()?;
            let model_settings = inner.store.get_model_settings()?;
            let projects = inner.store.list_projects()?;
            let bindings = inner.store.list_bindings()?;
            let cached_convs = inner.store.list_conversations()?;
            let runs = inner
                .store
                .list_detection_runs_for_todo_ids(std::slice::from_ref(&todo.id))?;
            (
                settings,
                model_settings,
                projects,
                bindings,
                todo,
                cached_convs,
                runs,
            )
        };

        let first_ts = todo
            .messages
            .iter()
            .map(|m| m.msg_time)
            .min()
            .unwrap_or(todo.msg_time)
            .min(todo.msg_time);
        // 避免导出前保存草稿刷新 updated_at 把旧任务的时间窗意外拉宽到今天
        let last_run_ts = runs.iter().map(|r| r.created_at).max().unwrap_or(0);
        let last_ts = todo
            .messages
            .iter()
            .map(|m| m.msg_time)
            .max()
            .unwrap_or(todo.msg_time)
            .max(todo.msg_time)
            .max(todo.completed_at.unwrap_or(0))
            .max(todo.copied_at.unwrap_or(0))
            .max(last_run_ts);

        const BEFORE_MS: i64 = 30 * 60 * 1000;
        const AFTER_MS: i64 = 2 * 60 * 60 * 1000;
        let now = now_ms();
        let since_ms = first_ts.saturating_sub(BEFORE_MS);
        let until_ms = last_ts.saturating_add(AFTER_MS).min(now);
        let query_until_ms = until_ms.saturating_add(5 * 60 * 1000);

        let triage_logs = {
            let inner = self.lock();
            let mut logs = inner.store.list_triage_logs_for_cids(
                std::slice::from_ref(&todo.cid),
                since_ms,
                query_until_ms,
            )?;
            let todo_logs = inner.store.list_triage_logs_for_todo(&todo.id)?;
            let existing_ids: HashSet<String> = logs.iter().map(|l| l.id.clone()).collect();
            for l in todo_logs {
                if !existing_ids.contains(&l.id) {
                    logs.push(l);
                }
            }
            logs.sort_by(|a, b| {
                a.first_msg_time
                    .cmp(&b.first_msg_time)
                    .then(a.created_at.cmp(&b.created_at))
            });
            logs
        };

        let mut snapshot_available = false;
        let mut messages: Vec<ParsedMessage> = Vec::new();
        let mut self_names: Vec<String> = self.cached_self_names();
        let mut participant_alias_groups: Vec<Vec<String>> = Vec::new();
        let mut other_uid = cached_convs
            .iter()
            .find(|c| c.cid == todo.cid)
            .map(|c| c.other_uid.clone())
            .unwrap_or_default();

        if let Ok(snapshot) = self.open_audit_snapshot() {
            let fresh_self = snapshot.self_names();
            if !fresh_self.is_empty() {
                self_names = fresh_self;
            }
            let mut participant_uids: HashSet<i64> = HashSet::new();
            participant_uids.insert(todo.sender_id);
            for tm in &todo.messages {
                participant_uids.insert(tm.sender_id);
            }
            for l in &triage_logs {
                participant_uids.insert(l.sender_id);
            }
            if let Some(conv) = snapshot.conversation(&todo.cid) {
                if other_uid.is_empty() {
                    other_uid = conv.other_uid.clone();
                }
                if let Ok(uid) = conv.other_uid.parse::<i64>() {
                    participant_uids.insert(uid);
                }
            }
            if let Ok(rows) = snapshot.conversation_history(&todo.cid, since_ms, query_until_ms, 0)
            {
                snapshot_available = true;
                for m in &rows {
                    participant_uids.insert(m.sender_id);
                }
                messages = rows
                    .into_iter()
                    .filter(|m| !m.is_system && !m.sender_is_bot)
                    .filter(|m| !m.text.trim().is_empty() || !m.images.is_empty())
                    .collect();
            }
            participant_alias_groups = snapshot.participant_alias_groups(&participant_uids);
            drop(snapshot);
        }

        if !snapshot_available && messages.is_empty() {
            messages = fallback_messages_from_todos(std::slice::from_ref(&todo));
        }

        let (bound_project_names, bound_hint) = bound_info_for_conv(
            &todo.cid,
            &todo.conv_type,
            &other_uid,
            &bindings,
            &projects,
        );

        let mut runs_map: HashMap<String, Vec<DetectionRunEntry>> = HashMap::new();
        if !runs.is_empty() {
            runs_map.insert(todo.id.clone(), runs);
        }

        let todo_id_copy = todo.id.clone();
        let bundle = audit::AuditConversationBundle {
            cid: todo.cid.clone(),
            conv_type: todo.conv_type.clone(),
            title: todo.conv_title.clone(),
            other_uid,
            bound_project_names,
            bound_hint,
            messages,
            todos: vec![todo],
            triage_logs,
            detection_runs: runs_map,
        };

        let result = audit::render_audit_markdown(
            &[bundle],
            &audit::RenderAuditOptions {
                title: "DingTalkMate 单任务复盘导出",
                days: None,
                since_ms,
                until_ms,
                redact: input.redact,
                redact_projects: input.redact_projects,
                include_bots: false,
                compact: false,
                snapshot_available,
                focus_todo_id: Some(&todo_id_copy),
                self_names: &self_names,
                participant_alias_groups: &participant_alias_groups,
                settings: &settings,
                model_settings: &model_settings,
                all_projects: &projects,
            },
        );
        Ok(result)
    }
}

fn bound_project_names_for_conv(
    cid: &str,
    conv_type: &str,
    other_uid: &str,
    bindings: &[Binding],
    projects: &[Project],
) -> Vec<String> {
    bound_info_for_conv(cid, conv_type, other_uid, bindings, projects).0
}

fn bound_info_for_conv(
    cid: &str,
    conv_type: &str,
    other_uid: &str,
    bindings: &[Binding],
    projects: &[Project],
) -> (Vec<String>, String) {
    let kind = if conv_type == "single" {
        "direct"
    } else {
        "group"
    };
    let mut names: Vec<String> = Vec::new();
    let mut hints: Vec<String> = Vec::new();
    for b in bindings.iter().filter(|b| b.enabled && b.kind == kind) {
        let matched = if kind == "direct" {
            b.target_id == cid || (!other_uid.is_empty() && b.target_id == other_uid)
        } else {
            b.target_id == cid
        };
        if !matched {
            continue;
        }
        for pid in &b.project_ids {
            if let Some(p) = projects.iter().find(|p| &p.id == pid) {
                if !names.contains(&p.name) {
                    names.push(p.name.clone());
                }
            }
        }
        if !b.hint.trim().is_empty() && !hints.iter().any(|h| h == b.hint.trim()) {
            hints.push(b.hint.trim().to_string());
        }
    }
    (names, hints.join("；"))
}

fn fallback_messages_from_todos(todos: &[Todo]) -> Vec<ParsedMessage> {
    let mut out: Vec<ParsedMessage> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for t in todos {
        for tm in &t.messages {
            if !seen.insert(tm.msg_key.clone()) {
                continue;
            }
            let mid = tm
                .msg_key
                .rsplit_once(':')
                .and_then(|(_, m)| m.parse::<i64>().ok())
                .unwrap_or(0);
            out.push(ParsedMessage {
                mid,
                cid: t.cid.clone(),
                sender_id: tm.sender_id,
                sender_name: tm.sender_name.clone(),
                sender_is_bot: false,
                created_at: tm.msg_time,
                content_type: 1,
                text: tm.content.clone(),
                images: tm.images.clone(),
                mentions_me: !tm.is_mine && tm.msg_key == t.msg_key && t.trigger == "mention",
                mentions_all: !tm.is_mine && tm.msg_key == t.msg_key && t.trigger == "mention_all",
                mentions_others: false,
                is_mine: tm.is_mine,
                is_system: false,
                creator_type: 1,
                quote_mid: None,
            });
        }
    }
    out.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.mid.cmp(&b.mid)));
    out
}

/// 把模型返回的项目 ID / 名称 / 别名归一化为项目库中真实存在的项目 ID。
fn resolve_project_refs(refs: &[String], all_projects: &[Project]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for raw in refs {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let matched = all_projects.iter().find(|p| p.id == trimmed).or_else(|| {
            all_projects.iter().find(|p| {
                p.name.eq_ignore_ascii_case(trimmed)
                    || p.aliases.iter().any(|a| a.eq_ignore_ascii_case(trimmed))
            })
        });
        if let Some(p) = matched {
            if !ids.contains(&p.id) {
                ids.push(p.id.clone());
            }
        }
    }
    ids
}

/// 按项目名/别名在消息文本中做本地命中（纯 ASCII 关键词要求词边界匹配，避免短缩写误命中普通单词）。
fn match_projects_by_alias(content: &str, projects: &[Project]) -> Vec<String> {
    projects
        .iter()
        .filter(|p| {
            ingest::matches_project_keyword(content, &p.name)
                || p.aliases
                    .iter()
                    .any(|a| ingest::matches_project_keyword(content, a))
        })
        .map(|p| p.id.clone())
        .collect()
}

/// append 的项目一致性校验：新消息若明确指向其他项目，或模型给出的项目与目标任务无交集，则不允许归并。
fn append_project_compatible(
    target: &Todo,
    content: &str,
    decision_project_ids: &[String],
    all_projects: &[Project],
) -> bool {
    let local_hits = match_projects_by_alias(content, all_projects);
    if !local_hits.is_empty() && !local_hits.iter().any(|id| target.project_ids.contains(id)) {
        return false;
    }
    if !decision_project_ids.is_empty()
        && !decision_project_ids
            .iter()
            .any(|id| target.project_ids.contains(id))
    {
        return false;
    }
    true
}

struct BindingTarget {
    kind: &'static str,
    primary_id: String,
    name: String,
    match_ids: Vec<String>,
}

/// 计算任务对应的会话/联系人关联目标（与 ingest 的匹配口径保持一致）。
fn binding_target_for(todo: &Todo, my_uid: Option<&str>) -> BindingTarget {
    if todo.conv_type == "single" {
        let sender = todo.sender_id.to_string();
        let mut match_ids = vec![todo.cid.clone()];
        if todo.sender_id > 0 {
            match_ids.push(sender.clone());
        } else if let Some((a, b)) = todo.cid.split_once(':') {
            let a = a.trim();
            let b = b.trim();
            let other = match my_uid.map(str::trim).filter(|u| !u.is_empty()) {
                Some(me) if b == me => a,
                Some(me) if a == me => b,
                _ => b,
            };
            if !other.is_empty() && !match_ids.iter().any(|x| x == other) {
                match_ids.push(other.to_string());
            }
        }
        let primary_id = if todo.sender_id > 0 {
            sender
        } else {
            match_ids
                .get(1)
                .cloned()
                .unwrap_or_else(|| todo.cid.clone())
        };
        let name = if todo.sender_name.trim().is_empty() {
            todo.conv_title.clone()
        } else {
            todo.sender_name.clone()
        };
        BindingTarget {
            kind: "direct",
            primary_id,
            name,
            match_ids,
        }
    } else {
        BindingTarget {
            kind: "group",
            primary_id: todo.cid.clone(),
            name: todo.conv_title.clone(),
            match_ids: vec![todo.cid.clone()],
        }
    }
}

/// 收集工具轨迹中真正产出结果（非失败）的项目 ID。
fn trace_project_ids(trace: &[ToolTraceEntry], projects: &[Project]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for entry in trace {
        if entry.tool == "expand_projects" {
            continue;
        }
        let summary = entry.result_summary.as_str();
        if summary.starts_with("工具执行失败")
            || summary.starts_with("工具参数不是合法 JSON")
            || summary.starts_with("未找到名为")
            || summary.starts_with("未找到匹配")
            || summary.starts_with("[去重跳过]")
        {
            continue;
        }
        if let Some(p) = projects.iter().find(|p| p.name == entry.project) {
            if !ids.contains(&p.id) {
                ids.push(p.id.clone());
            }
        }
    }
    ids
}

/// 计算「复制答案时可提示加入关联」的项目：任务命中 ∩ 有工具证据 − 当前已关联。
fn binding_candidates_for(
    store: &AppStore,
    todo: &Todo,
    all_projects: &[Project],
    my_uid: Option<&str>,
) -> Vec<Project> {
    let evidence = trace_project_ids(&todo.tool_trace, all_projects);
    let mut candidates: Vec<Project> = todo
        .project_ids
        .iter()
        .filter(|pid| evidence.contains(pid))
        .filter_map(|pid| all_projects.iter().find(|p| &p.id == pid).cloned())
        .collect();
    if candidates.is_empty() {
        return candidates;
    }
    let target = binding_target_for(todo, my_uid);
    let Ok(bindings) = store.list_bindings() else {
        return Vec::new();
    };
    // list_bindings 按 updated_at 倒序，取最近一条匹配关联（与 ingest 匹配口径一致）
    if let Some(binding) = bindings.iter().find(|b| {
        b.kind == target.kind
            && (b.target_id == target.primary_id
                || target.match_ids.iter().any(|m| m == &b.target_id))
    }) {
        if !binding.enabled {
            return Vec::new();
        }
        candidates.retain(|p| !binding.project_ids.contains(&p.id));
    }
    candidates
}

fn is_generic_escalation_filename(fname_lower: &str) -> bool {
    matches!(
        fname_lower,
        "pom.xml"
            | "package.json"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "cargo.toml"
            | "cargo.lock"
            | "tsconfig.json"
            | "readme.md"
            | "agents.md"
            | "claude.md"
            | "index.ts"
            | "index.js"
            | "main.ts"
            | "main.js"
            | "main.rs"
            | "application.yml"
            | "application.yaml"
            | "application.properties"
    )
}

fn report_cites_project_positively(report_md: &str, project_name: &str) -> bool {
    let needle = project_name.trim();
    if needle.is_empty() {
        return false;
    }
    const NEGATIVES: &[&str] = &[
        "未发现", "未找到", "无关", "排除", "不含", "不存在", "没有相关", "未命中", "不包含",
    ];
    report_md.lines().any(|line| {
        let lower = line.to_lowercase();
        ingest::matches_project_keyword(line, needle)
            && !NEGATIVES.iter().any(|neg| lower.contains(neg))
    })
}

/// 分析过程中升级到全量项目库后，仅把**基于未截断工具命中路径产出实质代码依据且在最终报告中被引用的**新项目并入任务路由，
/// 过滤 `pom.xml`/`package.json` 等通用文件名与否定排查语句，避免无关同框架项目污染任务关联。
fn apply_escalation_update(
    store: &AppStore,
    todo: &Todo,
    accessed_files: &[(String, String)],
    report_md: &str,
    all_projects: &[Project],
) {
    let report_lower = report_md.to_lowercase();
    let mut non_generic_by_proj: HashMap<&str, Vec<String>> = HashMap::new();
    for (proj_name, rel_path) in accessed_files {
        let fname = rel_path
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(rel_path)
            .trim()
            .to_lowercase();
        if fname.len() < 5 || !fname.contains('.') || is_generic_escalation_filename(&fname) {
            continue;
        }
        non_generic_by_proj
            .entry(proj_name.as_str())
            .or_default()
            .push(fname);
    }

    let mut cited_ids: Vec<String> = Vec::new();
    for (proj_name, files) in non_generic_by_proj {
        let Some(p) = all_projects.iter().find(|p| p.name == proj_name) else {
            continue;
        };
        if todo.project_ids.contains(&p.id) || cited_ids.contains(&p.id) {
            continue;
        }
        let file_cited = files.iter().any(|fname| report_lower.contains(fname));
        let positive_name_cited = report_cites_project_positively(report_md, &p.name);
        if file_cited || positive_name_cited {
            cited_ids.push(p.id.clone());
        }
    }
    let mut merged = todo.project_ids.clone();
    let mut added_names: Vec<String> = Vec::new();
    for pid in cited_ids {
        if !merged.contains(&pid) {
            if let Some(p) = all_projects.iter().find(|p| p.id == pid) {
                merged.push(pid.clone());
                added_names.push(p.name.clone());
            }
        }
    }
    if added_names.is_empty() {
        return;
    }
    let primary_path = if todo.project_path.trim().is_empty() {
        merged
            .first()
            .and_then(|pid| all_projects.iter().find(|p| &p.id == pid))
            .map(|p| p.path.clone())
            .unwrap_or_default()
    } else {
        todo.project_path.clone()
    };
    let mode = if todo.routing_mode == "manual" {
        "manual"
    } else {
        "fallback"
    };
    let mut reason = todo.routing_reason.trim().to_string();
    if !reason.is_empty() {
        reason.push('；');
    }
    reason.push_str(&format!(
        "分析时在当前项目未找到相关资料，已自动扩展全量项目库并命中：{}",
        added_names.join("、")
    ));
    let _ = store.set_todo_projects(&todo.id, &merged, &primary_path, mode, &reason);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(id: &str, name: &str, aliases: &[&str]) -> Project {
        Project {
            id: id.into(),
            name: name.into(),
            aliases: aliases.iter().map(|a| a.to_string()).collect(),
            path: format!("D:/repo/{id}"),
            notes: String::new(),
            created_at: 0,
            updated_at: 0,
        }
    }

    fn todo_with_projects(project_ids: Vec<String>) -> Todo {
        Todo {
            id: "t1".into(),
            msg_key: "cid:1".into(),
            msg_id: 1,
            cid: "cid".into(),
            conv_type: "group".into(),
            conv_title: "研发群".into(),
            sender_id: 42,
            sender_name: "张三".into(),
            title: "订单问题".into(),
            intent: "bug".into(),
            project_path: "D:/repo/p1".into(),
            project_ids,
            routing_mode: "bound".into(),
            images: Vec::new(),
            routing_reason: String::new(),
            content: "订单报错".into(),
            msg_time: 1,
            trigger: "mention".into(),
            status: "reviewing".into(),
            error: None,
            report_md: None,
            reply_draft: None,
            sql_snippet: None,
            tool_trace: Vec::new(),
            messages: Vec::new(),
            duration_ms: None,
            usage: None,
            usage_model: String::new(),
            created_at: 1,
            updated_at: 1,
            copied_at: None,
            completed_at: None,
            custom_prompt: String::new(),
            context_summary: String::new(),
        }
    }

    #[test]
    fn append_is_rejected_when_message_points_to_another_project() {
        let projects = vec![
            project("p1", "华东订单履约系统", &["华东订单"]),
            project("p2", "华南仓储调度系统", &["仓储调度"]),
        ];
        let target = todo_with_projects(vec!["p1".into()]);

        // 追问同一项目 → 允许归并
        assert!(append_project_compatible(
            &target,
            "华东订单的那个字段还是不对",
            &["p1".into()],
            &projects
        ));
        // 明确提到另一个项目 → 即使 AI 判 append 也必须拆成新任务
        assert!(!append_project_compatible(
            &target,
            "另外仓储调度的月结报表也帮我看下",
            &["p1".into()],
            &projects
        ));
        // 模型给出的项目与目标任务无交集 → 拒绝归并
        assert!(!append_project_compatible(
            &target,
            "帮我看下另一个报表",
            &["p2".into()],
            &projects
        ));
        // 模型未给项目、消息也未提项目名 → 信任 AI 的归并判断
        assert!(append_project_compatible(
            &target,
            "还是不行，再帮我看看",
            &[],
            &projects
        ));
    }

    #[test]
    fn project_refs_resolve_ids_names_and_aliases() {
        let projects = vec![
            project("p1", "华东订单履约系统", &["华东订单"]),
            project("p2", "华南仓储调度系统", &["仓储调度"]),
        ];
        assert_eq!(
            resolve_project_refs(
                &[
                    "p2".into(),
                    "华东订单履约系统".into(),
                    "华东订单".into(),
                    "unknown".into()
                ],
                &projects
            ),
            vec!["p2".to_string(), "p1".to_string()]
        );
        assert_eq!(
            match_projects_by_alias("仓储调度那边报错了", &projects),
            vec!["p2".to_string()]
        );
    }

    #[test]
    fn service_new_cleans_stale_plaintext_snapshots_even_before_poll() {
        let dir = tempfile::tempdir().unwrap();
        let snap_dir = dir.path().join("snapshots");
        fs::create_dir_all(&snap_dir).unwrap();
        let stale_db = snap_dir.join("dingtalk_stale.db");
        let stale_wal = snap_dir.join("dingtalk_stale.db-wal");
        let unrelated = snap_dir.join("keep.txt");
        fs::write(&stale_db, b"plaintext").unwrap();
        fs::write(&stale_wal, b"wal").unwrap();
        fs::write(&unrelated, b"ok").unwrap();

        let _svc = Service::new(dir.path(), "0.3.0").unwrap();
        assert!(!stale_db.exists());
        assert!(!stale_wal.exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn append_batch_to_todo_only_requeues_when_new_message_inserted() {
        let dir = tempfile::tempdir().unwrap();
        let svc = Service::new(dir.path(), "0.3.0").unwrap();
        let inner = svc.lock();
        let created = inner
            .store
            .insert_todo_if_new(&NewTodo {
                msg_key: "cid:1".into(),
                msg_id: 1,
                cid: "cid".into(),
                conv_type: "single".into(),
                conv_title: "张三".into(),
                sender_id: 42,
                sender_name: "张三".into(),
                title: "订单接口报错".into(),
                intent: "bug".into(),
                project_path: "D:/repo/p1".into(),
                project_ids: vec!["p1".into()],
                routing_mode: "bound".into(),
                routing_reason: String::new(),
                content: "下单接口报 500".into(),
                images: Vec::new(),
                msg_time: 1_000,
                trigger: "direct".into(),
                created_at: 1_000,
                custom_prompt: String::new(),
                context_summary: String::new(),
                usage: None,
                usage_model: String::new(),
            })
            .unwrap()
            .unwrap();
        let detecting = inner.store.take_next_pending().unwrap().unwrap();
        assert_eq!(detecting.id, created.id);
        assert_eq!(detecting.status, "detecting");
        let v0 = inner.store.todo_status_version(&created.id).unwrap();

        let make_msg = |mid: i64, text: &str| ParsedMessage {
            mid,
            cid: "cid".into(),
            sender_id: 42,
            sender_name: "张三".into(),
            sender_is_bot: false,
            created_at: 1_000 + mid * 1_000,
            content_type: 1,
            text: text.into(),
            images: Vec::new(),
            mentions_me: false,
            mentions_all: false,
            mentions_others: false,
            is_mine: false,
            is_system: false,
            creator_type: 0,
            quote_mid: None,
        };

        // 1) 全重复批次：既不应重入队，也不应递增 status_version（外层据此跳过 signal_cancel）
        let dup_batch = ingest::MessageBatch::from_single(make_msg(1, "下单接口报 500"));
        let requeued_dup =
            Service::append_batch_to_todo(&inner.store, &created.id, &dup_batch, true).unwrap();
        assert!(!requeued_dup);
        let after_dup = inner.store.get_todo(&created.id).unwrap().unwrap();
        assert_eq!(after_dup.status, "detecting");
        assert_eq!(inner.store.todo_status_version(&created.id).unwrap(), v0);

        // 2) 混合批次（前条新消息、末条重复消息）：只要有任意一条新写入仍应触发一次重入队
        let mut mixed_batch = ingest::MessageBatch::from_single(make_msg(2, "补充堆栈信息"));
        mixed_batch.messages.push(make_msg(1, "下单接口报 500"));
        let requeued_mixed =
            Service::append_batch_to_todo(&inner.store, &created.id, &mixed_batch, true).unwrap();
        assert!(requeued_mixed);
        let after_mixed = inner.store.get_todo(&created.id).unwrap().unwrap();
        assert_eq!(after_mixed.status, "pending");
        assert_eq!(after_mixed.messages.len(), 2);
        assert_eq!(
            inner.store.todo_status_version(&created.id).unwrap(),
            v0 + 1
        );
    }

    #[test]
    fn same_api_origin_blocks_cross_origin_key_leak() {
        assert!(same_api_origin(
            "https://api.deepseek.com",
            "https://API.DEEPSEEK.COM:443/v1"
        ));
        assert!(!same_api_origin(
            "https://api.deepseek.com",
            "http://127.0.0.1:11434/v1"
        ));
        assert!(!same_api_origin(
            "https://api.deepseek.com",
            "https://evil.example.com/v1"
        ));
        assert!(!same_api_origin(
            "https://api.deepseek.com",
            "http://api.deepseek.com/v1"
        ));
    }

    #[test]
    fn record_triage_audit_preserves_model_and_decision_json_fields() {
        let dir = tempfile::tempdir().unwrap();
        let svc = Service::new(dir.path(), "0.3.0").unwrap();
        let inner = svc.lock();
        let batch = ingest::MessageBatch::from_single(ParsedMessage {
            mid: 99,
            cid: "c1".into(),
            sender_id: 10,
            sender_name: "张三".into(),
            sender_is_bot: false,
            created_at: 2_000,
            content_type: 1,
            text: "已修复".into(),
            images: vec![],
            mentions_me: false,
            mentions_all: false,
            mentions_others: false,
            is_mine: false,
            is_system: false,
            creator_type: 1,
            quote_mid: None,
        });
        record_triage_audit(TriageAuditParams {
            store: &inner.store,
            audit_enabled: true,
            batch: &batch,
            conv_type: "single",
            conv_title: "张三",
            trigger: "direct",
            is_outbound_reply: false,
            stage: "ai_supervisor",
            outcome: "stop_resolved",
            matched_rule: "supervisor_stop_resolved",
            target_todo_id: None,
            model: "deepseek-flash",
            raw_response: "{\"action\":\"stop_resolved\",\"reason\":\"张三已解决\"}",
            decision_json: "{\"action\":\"stop_resolved\",\"reason\":\"张三已解决\"}",
            duration_ms: 120,
            usage: None,
        });
        let logs = inner
            .store
            .list_triage_logs_for_cids(&["c1".into()], 0, 10_000)
            .unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].model, "deepseek-flash");
        assert!(logs[0].decision_json.contains("stop_resolved"));
    }

    #[test]
    fn apply_triage_decision_rejects_unapproved_project_when_fallback_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let svc = Service::new(dir.path(), "0.3.0").unwrap();
        let inner = svc.lock();
        let bound_proj = project("p_bound", "绑定项目", &["bound"]);
        let secret_proj = project("p_secret", "未授权机密项目", &["secret"]);
        let all_projects = vec![bound_proj.clone(), secret_proj.clone()];
        let batch = ingest::MessageBatch::from_single(ParsedMessage {
            mid: 55,
            cid: "c_priv".into(),
            sender_id: 42,
            sender_name: "李四".into(),
            sender_is_bot: false,
            created_at: 5_000,
            content_type: 1,
            text: "帮我查一下接口报错".into(),
            images: vec![],
            mentions_me: false,
            mentions_all: false,
            mentions_others: false,
            is_mine: false,
            is_system: false,
            creator_type: 1,
            quote_mid: None,
        });
        // 模型被注入或幻觉返回了未绑定的 p_secret；当 fallback_all=false 时绝不能挂载 p_secret
        let decision = builtin::TriageDecision {
            action: "create".into(),
            target_task_id: None,
            intent: "bug".into(),
            title: "接口报错".into(),
            project_ids: vec!["p_secret".into()],
            need_fallback: false,
            context_summary: String::new(),
            routing_mode: "fallback".into(),
            routing_reason: "模型尝试跨项目".into(),
        };
        let applied = svc
            .apply_triage_decision(
                &inner.store,
                std::slice::from_ref(&bound_proj),
                &all_projects,
                false,
                &batch,
                "single",
                "李四",
                "direct",
                "",
                false,
                &[],
                decision,
                &[],
                None,
                "deepseek-flash",
            )
            .unwrap();
        assert!(applied.changed);
        let todo = inner
            .store
            .get_todo(applied.target_todo_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert!(
            !todo.project_ids.contains(&"p_secret".to_string()),
            "禁用全量兜底时不得挂载未授权项目：{:?}",
            todo.project_ids
        );
        assert_eq!(todo.project_ids, vec!["p_bound".to_string()]);
    }
}
