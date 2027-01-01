//! 面向 RPC 与多数据源的用例编排：数据源调度中心 (`SourceHub`)、项目库、多对多关联、
//! 平台无关摄取管线 (`pipeline`) 与解耦的只读推理引擎 (`ReasoningEngine`)。

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use zeroize::Zeroizing;

use crate::{
    audit,
    builtin::{self, DetectionOutcome, DetectionResult},
    chat::{
        ChatMessage, ChatSource, DEFAULT_DINGTALK_SOURCE_ID, Mentions, MsgRef, SourceHub,
        cursor_floor_meta_key, cursor_meta_key, fingerprint_meta_key, self_names_meta_key,
        status_meta_key,
    },
    clock::{Clock, SystemClock},
    error::{CoreError, Result},
    inference::{BuiltinEngine, InvestigateContext, InvestigateHooks, ReasoningEngine, media},
    ingest,
    model::{
        AUDIT_RETENTION_MS, AuditConversationSummary, AuditExportInput, AuditExportResult,
        AuditStats, AuditTodoExportInput, Binding, BindingInput, Bootstrap, ConversationInfo,
        DEFAULT_MODEL_PROVIDER_ID, DetectionRunEntry, FIXED_MAX_ROUNDS, ModelAllocation,
        ModelAllocationInput, ModelConfig, ModelConfigInfo, ModelInfo, ModelProbe,
        ModelProbeInput, ModelProvider, ModelProviderInfo, ModelProviderSaveInput, ModelSaveInput,
        ModelSettings, ModelSlotRef, Project, ProjectInput, RemoteModelInfo, Settings,
        SourceStatus, Todo, TodoImageData, TokenUsage, ToolTraceEntry, TriageLogEntry,
    },
    pipeline::{self, CANCEL_REASON_STOPPED, PipelineCtx, PipelineHost, SettledCache},
    secrets::{MODEL_API_KEY, SecretVault, provider_api_key_name},
    store::{AppStore, INBOX_DEFAULT_RETENTION_MS, SETTLED_DEFAULT_RETENTION_MS},
};

#[cfg(feature = "source-dingtalk")]
use crate::{
    chat::resolved_meta_key,
    sources::dingtalk::{DingTalkSource, ResolvedAccount},
};

/// 拒绝 Windows UNC 路径（含混合斜杠 `\/` 与 `/\`）、设备命名空间（`\\.\`、`\\?\UNC\`、`\\?\GLOBALROOT`、`\\?\Volume{`）及 NUL 字节，
/// 防止触发外部 SMB / Net-NTLM 凭据泄露或绕过目录边界校验。
pub fn reject_unc_or_device_path(raw: &str) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.contains('\0') {
        return Err(CoreError::msg("路径包含非法空字符"));
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2
        && matches!(bytes[0], b'/' | b'\\')
        && matches!(bytes[1], b'/' | b'\\')
    {
        return Err(CoreError::msg(
            "安全策略拒绝：不支持网络共享（UNC）或设备命名空间路径",
        ));
    }
    let normalized = trimmed.replace('/', "\\").to_ascii_lowercase();
    if normalized.starts_with(r"\\?\")
        || normalized.starts_with(r"\\.\")
        || normalized.contains(r"\unc\")
        || normalized.starts_with(r"\??\")
    {
        return Err(CoreError::msg(
            "安全策略拒绝：不支持网络共享（UNC）或设备命名空间路径",
        ));
    }
    Ok(())
}

/// 严格校验模型 API Base URL：必须是合法 `http`/`https` URL，带有效主机名，不含凭据、查询参数或片段。
fn validate_api_base_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::msg("请填写模型 API 地址"));
    }
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| CoreError::msg("模型 API 地址格式无效，请填写完整的 http:// 或 https:// 地址"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(CoreError::msg("API 地址需要以 http:// 或 https:// 开头"));
    }
    if parsed.host_str().is_none() {
        return Err(CoreError::msg("模型 API 地址缺少有效主机名"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CoreError::msg("模型 API 地址不允许包含用户名或密码"));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(CoreError::msg("模型 API 地址不允许包含查询参数或锚点"));
    }
    Ok(crate::model::normalize_base_url(trimmed))
}

fn fail_closed_model_settings() -> ModelSettings {
    ModelSettings {
        preset_id: "compatible".into(),
        base_url: String::new(),
        model: String::new(),
        thinking: "default".into(),
        max_rounds: FIXED_MAX_ROUNDS,
        timeout_secs: 120,
    }
}

/// 比较两个 API Base URL 是否属于同一来源（协议 + 主机 + 有效端口一致，且禁止凭据跨越不同来源）。
fn same_api_origin(saved_url: &str, target_url: &str) -> bool {
    let Ok(saved) = url::Url::parse(saved_url.trim()) else {
        return false;
    };
    let Ok(target) = url::Url::parse(target_url.trim()) else {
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

struct Inner {
    store: AppStore,
    settings: Settings,
    source_statuses: HashMap<String, SourceStatus>,
    deferred_sources: HashSet<String>,
    /// 存在未落盘图片待重试的数据源：`source_id -> (记录时快照指纹, 允许重试的最早时间戳)`
    unready_image_retry: HashMap<String, (String, i64)>,
    settled: SettledCache,
}

impl Inner {
    fn status_for(&mut self, source_id: &str, platform: &str) -> &mut SourceStatus {
        self.source_statuses
            .entry(source_id.to_string())
            .or_insert_with(|| {
                let mut st: SourceStatus = self
                    .store
                    .get_meta(&status_meta_key(source_id))
                    .ok()
                    .flatten()
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_else(|| SourceStatus {
                        source_id: source_id.to_string(),
                        platform: platform.to_string(),
                        ..SourceStatus::default()
                    });
                st.source_id = source_id.to_string();
                st.platform = platform.to_string();
                st.cursor_ms = self
                    .store
                    .get_meta(&cursor_meta_key(source_id))
                    .ok()
                    .flatten()
                    .and_then(|s| s.parse::<i64>().ok());
                st
            })
    }

    fn save_source_status(&mut self, source_id: &str, platform: &str) -> Result<()> {
        let cursor = self
            .store
            .get_meta(&cursor_meta_key(source_id))?
            .and_then(|s| s.parse::<i64>().ok());
        let text = {
            let st = self.status_for(source_id, platform);
            st.cursor_ms = cursor;
            serde_json::to_string(st)?
        };
        self.store.set_meta(&status_meta_key(source_id), &text)?;
        Ok(())
    }
}

/// 当前正在进行的分析任务及其停止信号与运行中追问注入通道（OpenClaw `steer` 模式）。
struct ActiveDetection {
    todo_id: String,
    cancel: Arc<AtomicBool>,
    reason: Option<String>,
    rounds_completed: Arc<AtomicU32>,
    steer_state: Arc<Mutex<builtin::SteerState>>,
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
    /// 释放活跃槽位并取回取消原因，但保持守卫武装直到最终数据库落盘成功后再 `disarm()`，
    /// 避免 SQLite 瞬时报错导致任务永久卡在 `detecting`。
    fn take_cancel_reason(&self) -> Option<String> {
        self.service
            .clear_active_detection(&self.todo_id, &self.cancel)
    }

    fn disarm(&mut self) {
        self.disarmed = true;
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

pub struct Service {
    data_dir: PathBuf,
    db_path: PathBuf,
    app_version: String,
    vault: SecretVault,
    clock: Arc<dyn Clock>,
    engine: Arc<dyn ReasoningEngine>,
    hub: Arc<SourceHub>,
    #[cfg(feature = "source-dingtalk")]
    default_dingtalk: Option<Arc<DingTalkSource>>,
    minimize_to_tray: AtomicBool,
    shutting_down: Arc<AtomicBool>,
    shutdown_done: AtomicBool,
    last_prune_ms: AtomicI64,
    model_config_lock: Mutex<()>,
    poll_lock: Mutex<()>,
    detect_lock: Mutex<()>,
    active_detection: Mutex<Option<ActiveDetection>>,
    inner: Mutex<Inner>,
}

impl Service {
    pub fn new(data_dir: &Path, app_version: &str) -> Result<Self> {
        Self::with_clock_and_engine(
            data_dir,
            app_version,
            Arc::new(SystemClock),
            Arc::new(BuiltinEngine::openai_compat()),
        )
    }

    pub fn with_clock_and_engine(
        data_dir: &Path,
        app_version: &str,
        clock: Arc<dyn Clock>,
        engine: Arc<dyn ReasoningEngine>,
    ) -> Result<Self> {
        let hub = Arc::new(SourceHub::default());
        Self::init(data_dir, app_version, clock, engine, hub, true)
    }

    /// 完整依赖注入构造方法：支持外部注入任意 `Clock`、`ReasoningEngine` 与自定义 `SourceHub`（多源/测试/模拟器）。
    pub fn with_deps(
        data_dir: &Path,
        app_version: &str,
        clock: Arc<dyn Clock>,
        engine: Arc<dyn ReasoningEngine>,
        hub: Arc<SourceHub>,
    ) -> Result<Self> {
        Self::init(data_dir, app_version, clock, engine, hub, false)
    }

    fn init(
        data_dir: &Path,
        app_version: &str,
        clock: Arc<dyn Clock>,
        engine: Arc<dyn ReasoningEngine>,
        hub: Arc<SourceHub>,
        register_default_sources: bool,
    ) -> Result<Self> {
        fs::create_dir_all(data_dir)?;
        let db_path = data_dir.join("dingtalkmate.db");
        let store = AppStore::open_with_clock(&db_path, clock.clone())?;
        let init_now = clock.now_ms();
        let settings = store.get_settings()?;

        // 启动时自动清理超过保留期的审计日志与推送源临时消息缓存
        let _ = store.prune_audit_logs(init_now.saturating_sub(AUDIT_RETENTION_MS));
        let inbox_ttl = if settings.audit_enabled {
            AUDIT_RETENTION_MS
        } else {
            INBOX_DEFAULT_RETENTION_MS
        };
        let _ = store.prune_all_inbox_messages(init_now.saturating_sub(inbox_ttl));
        let _ = store.prune_settled_messages(init_now.saturating_sub(SETTLED_DEFAULT_RETENTION_MS));
        let _ = store.reset_stale_detecting_todos();

        #[cfg(feature = "source-dingtalk")]
        let default_dingtalk = if register_default_sources {
            let persisted_resolved: Option<ResolvedAccount> = store
                .get_meta(&resolved_meta_key(DEFAULT_DINGTALK_SOURCE_ID))?
                .and_then(|s| serde_json::from_str(&s).ok());
            let dt = Arc::new(DingTalkSource::default_main(
                data_dir.join("snapshots"),
                settings.dingtalk_dir.clone(),
                settings.uid.clone(),
                persisted_resolved,
            )?);
            hub.register(dt.clone());
            Some(dt)
        } else {
            None
        };
        #[cfg(not(feature = "source-dingtalk"))]
        let _ = register_default_sources;

        let minimize_to_tray = AtomicBool::new(settings.minimize_to_tray);
        let mut source_statuses: HashMap<String, SourceStatus> = HashMap::new();
        for src in hub.all() {
            let sid = src.id();
            let mut st: SourceStatus = store
                .get_meta(&status_meta_key(sid))?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_else(|| SourceStatus {
                    source_id: sid.to_string(),
                    platform: src.platform().to_string(),
                    ..SourceStatus::default()
                });
            st.source_id = sid.to_string();
            st.platform = src.platform().to_string();
            st.cursor_ms = store
                .get_meta(&cursor_meta_key(sid))?
                .and_then(|s| s.parse::<i64>().ok());
            source_statuses.insert(sid.to_string(), st);
        }

        let vault = SecretVault::new(data_dir)?;
        Ok(Self {
            data_dir: data_dir.to_path_buf(),
            db_path,
            app_version: app_version.to_string(),
            vault,
            clock,
            engine,
            hub,
            #[cfg(feature = "source-dingtalk")]
            default_dingtalk,
            minimize_to_tray,
            shutting_down: Arc::new(AtomicBool::new(false)),
            shutdown_done: AtomicBool::new(false),
            last_prune_ms: AtomicI64::new(init_now),
            model_config_lock: Mutex::new(()),
            poll_lock: Mutex::new(()),
            detect_lock: Mutex::new(()),
            active_detection: Mutex::new(None),
            inner: Mutex::new(Inner {
                store,
                settings,
                source_statuses,
                deferred_sources: HashSet::new(),
                unready_image_retry: HashMap::new(),
                settled: SettledCache::default(),
            }),
        })
    }

    pub fn hub(&self) -> &Arc<SourceHub> {
        &self.hub
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    pub fn shutdown_flag(&self) -> Arc<AtomicBool> {
        self.shutting_down.clone()
    }

    /// 进程退出前广播停机信号、取消在跑任务并在有界超时内等待在途轮询/快照释放，随后清理全部临时明文快照。
    /// 幂等：重复调用（如托盘退出与窗口退出事件并触发）仅执行一次。
    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        if self.shutdown_done.swap(true, Ordering::SeqCst) {
            return;
        }
        {
            let mut slot = self
                .active_detection
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(active) = slot.as_mut() {
                if active.reason.is_none() {
                    active.reason = Some(CANCEL_REASON_STOPPED.to_string());
                }
                active.cancel.store(true, Ordering::SeqCst);
                let mut steer = active
                    .steer_state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                steer.accepting = false;
            }
        }
        // 在有界超时（最多 5s）内等待在途 poll_source / build_snapshot 释放 poll_lock 并 Drop SnapshotGuard，
        // 避免与在途快照落盘竞态或在 Windows 上因句柄占用导致明文快照残留。
        let deadline = Instant::now() + Duration::from_secs(5);
        let _poll_guard = loop {
            match self.poll_lock.try_lock() {
                Ok(g) => break Some(g),
                Err(std::sync::TryLockError::Poisoned(p)) => break Some(p.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        };
        self.hub.cleanup_all();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn primary_source_identity(&self) -> (String, String) {
        if let Some(src) = self.hub.primary() {
            (src.id().to_string(), src.platform().to_string())
        } else {
            (DEFAULT_DINGTALK_SOURCE_ID.to_string(), "dingtalk".to_string())
        }
    }

    fn primary_platform_label(&self) -> String {
        self.hub
            .primary()
            .map(|s| s.platform_label().to_string())
            .unwrap_or_else(|| "消息".to_string())
    }

    #[cfg(feature = "source-dingtalk")]
    fn enrich_dingtalk_status(
        &self,
        st: &mut SourceStatus,
        resolved: Option<&crate::sources::dingtalk::ResolvedAccount>,
    ) {
        if st.source_id != DEFAULT_DINGTALK_SOURCE_ID {
            return;
        }
        if let Some(acc) = resolved {
            st.configured = true;
            st.dir = Some(acc.dir.to_string_lossy().to_string());
            st.version = Some(acc.version.clone());
            st.uid = Some(acc.uid.clone());
        } else if !st.ok {
            st.configured = false;
            st.dir = None;
            st.version = None;
            st.uid = None;
        }
    }

    // ------------------------------------------------------------------ bootstrap / settings
    pub fn bootstrap(&self) -> Result<Bootstrap> {
        // 先在锁外探测多服务商凭据库与本机钉钉账号（仅轻量扫描活跃日志尾与首页 16 字节），避免持锁阻塞并发 RPC
        let (model, model_config) = self.snapshot_model_views();
        #[cfg(feature = "source-dingtalk")]
        let dingtalk_account = self
            .default_dingtalk
            .as_ref()
            .and_then(|dt| dt.inspect_account_light());
        let mut inner = self.lock();
        #[cfg(feature = "source-dingtalk")]
        if let Some(ref acc) = dingtalk_account {
            if let Ok(json) = serde_json::to_string(acc) {
                let key = resolved_meta_key(DEFAULT_DINGTALK_SOURCE_ID);
                if inner.store.get_meta(&key).ok().flatten().as_deref() != Some(json.as_str()) {
                    let _ = inner.store.set_meta(&key, &json);
                }
            }
        }
        let settings = inner.store.get_settings()?;
        inner.settings = settings.clone();
        let projects = inner.store.list_projects()?;
        let bindings = inner.store.list_bindings()?;
        let todos = inner.store.list_todos()?;
        let conversations = inner.store.list_conversations()?;

        let registered = self.hub.all();
        let mut sources: Vec<SourceStatus> = Vec::with_capacity(registered.len());
        for src in &registered {
            let sid = src.id();
            let cursor = inner
                .store
                .get_meta(&cursor_meta_key(sid))?
                .and_then(|s| s.parse::<i64>().ok());
            let st = inner.status_for(sid, src.platform());
            st.cursor_ms = cursor;
            #[cfg(feature = "source-dingtalk")]
            self.enrich_dingtalk_status(st, dingtalk_account.as_ref());
            sources.push(st.clone());
        }

        let (primary_id, primary_platform) = self.primary_source_identity();
        let source = if let Some(found) = sources.iter().find(|s| s.source_id == primary_id) {
            found.clone()
        } else {
            let cursor = inner
                .store
                .get_meta(&cursor_meta_key(&primary_id))?
                .and_then(|s| s.parse::<i64>().ok());
            let st = inner.status_for(&primary_id, &primary_platform);
            st.cursor_ms = cursor;
            st.clone()
        };
        let cursor_ms = source.cursor_ms;
        Ok(Bootstrap {
            settings,
            projects,
            bindings,
            todos,
            conversations,
            source,
            sources,
            model,
            model_config: Some(model_config),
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

    pub fn save_settings(&self, mut settings: Settings) -> Result<Settings> {
        reject_unc_or_device_path(&settings.dingtalk_dir)?;
        for src in &settings.sources {
            if src.id == DEFAULT_DINGTALK_SOURCE_ID {
                reject_unc_or_device_path(&src.option_str("dir"))?;
            }
        }
        let mut inner = self.lock();
        let prev = inner.store.get_settings()?;

        // 若旧客户端或最小入参省略了 `sources`，保留此前已持久化的非默认数据源（如 wechat:*）
        if settings.sources.is_empty() {
            settings.sources.push(crate::chat::SourceConfig::default_dingtalk(
                &settings.dingtalk_dir,
                &settings.uid,
                settings.poll_interval_secs,
            ));
            for old_src in &prev.sources {
                if old_src.id != DEFAULT_DINGTALK_SOURCE_ID {
                    settings.sources.push(old_src.clone());
                }
            }
        } else if let Some(dt) = settings
            .sources
            .iter_mut()
            .find(|s| s.id == DEFAULT_DINGTALK_SOURCE_ID)
        {
            // 按与旧值的变更差异做双向合并：既允许旧前端清空 dingtalkDir/uid，也支持直接修改 sources[dingtalk:main]
            let new_top_dir = settings.dingtalk_dir.trim().to_string();
            let new_top_uid = settings.uid.trim().to_string();
            let opt_dir = dt.option_str("dir");
            let opt_uid = dt.option_str("uid");
            let final_dir = if new_top_dir != prev.dingtalk_dir {
                new_top_dir
            } else if opt_dir != prev.dingtalk_dir {
                opt_dir
            } else {
                new_top_dir
            };
            let final_uid = if new_top_uid != prev.uid {
                new_top_uid
            } else if opt_uid != prev.uid {
                opt_uid
            } else {
                new_top_uid
            };
            let final_poll = if settings.poll_interval_secs != prev.poll_interval_secs {
                settings.poll_interval_secs
            } else if dt.poll_interval_secs != prev.poll_interval_secs {
                dt.poll_interval_secs
            } else {
                settings.poll_interval_secs
            };
            settings.dingtalk_dir = final_dir.clone();
            settings.uid = final_uid.clone();
            settings.poll_interval_secs = final_poll;
            dt.poll_interval_secs = final_poll;
            if !dt.options.is_object() {
                dt.options = serde_json::json!({});
            }
            if let Some(obj) = dt.options.as_object_mut() {
                obj.insert("dir".into(), serde_json::Value::String(final_dir));
                obj.insert("uid".into(), serde_json::Value::String(final_uid));
            }
        }

        let saved = inner.store.save_settings(&settings)?;
        inner.settings = saved.clone();
        self.minimize_to_tray
            .store(saved.minimize_to_tray, Ordering::Relaxed);
        // 关闭诊断审计时立即将推送源缓存收缩到默认 2 小时 TTL，不滞留 30 天记录
        if !saved.audit_enabled {
            let cutoff = self
                .clock
                .now_ms()
                .saturating_sub(INBOX_DEFAULT_RETENTION_MS);
            let _ = inner.store.prune_all_inbox_messages(cutoff);
        }
        #[cfg(feature = "source-dingtalk")]
        if let Some(ref dt) = self.default_dingtalk {
            dt.update_config(saved.dingtalk_dir.clone(), saved.uid.clone());
        }
        Ok(saved)
    }

    // ------------------------------------------------------------------ built-in read-only model & multi-provider pool
    fn read_provider_key_for_settings(
        &self,
        provider_id: &str,
        settings: &ModelSettings,
    ) -> Result<Zeroizing<String>> {
        let key_name = provider_api_key_name(provider_id);
        if crate::model::is_loopback_base_url(&settings.base_url) {
            Ok(self
                .vault
                .get_zeroizing(&key_name)
                .ok()
                .flatten()
                .unwrap_or_else(|| Zeroizing::new(String::new())))
        } else {
            Ok(self
                .vault
                .get_zeroizing(&key_name)?
                .unwrap_or_else(|| Zeroizing::new(String::new())))
        }
    }

    fn build_model_config_info_locked(&self, cfg: &ModelConfig) -> (ModelInfo, ModelConfigInfo) {
        let mut provider_infos = Vec::with_capacity(cfg.providers.len());
        let mut key_map: HashMap<&str, bool> = HashMap::new();
        for p in &cfg.providers {
            let key_name = provider_api_key_name(&p.id);
            let has_key = !p.base_url.is_empty() && self.vault.has(&key_name);
            key_map.insert(p.id.as_str(), has_key);
            provider_infos.push(ModelProviderInfo::new(p, has_key));
        }

        let slot_ready = |slot: Option<&ModelSlotRef>| -> bool {
            let Some(s) = slot else {
                return false;
            };
            let Some((prov, ms)) = cfg.resolve_slot(s) else {
                return false;
            };
            let has_key = key_map.get(prov.id.as_str()).copied().unwrap_or(false);
            self.engine.is_ready(&ms, has_key)
        };

        let triage_ready = slot_ready(cfg.effective_triage_slot());
        let analyze_enabled = cfg.is_analyze_enabled();
        let analyze_ready = analyze_enabled && slot_ready(cfg.effective_analyze_slot());

        // 兼容旧字段 `Bootstrap.model`：优先映射当前任务分析槽位，其次任务识别槽位，最后首个服务商
        let primary_slot = cfg
            .effective_analyze_slot()
            .or_else(|| cfg.effective_triage_slot());
        let legacy_info = if let Some((prov, ms)) = primary_slot.and_then(|s| cfg.resolve_slot(s)) {
            let has_key = key_map.get(prov.id.as_str()).copied().unwrap_or(false);
            ModelInfo::new(&ms, has_key)
        } else if let Some(first) = cfg.providers.first() {
            let ms = first.to_model_settings(first.models.first().map(String::as_str).unwrap_or(""));
            let has_key = key_map.get(first.id.as_str()).copied().unwrap_or(false);
            ModelInfo::new(&ms, has_key)
        } else {
            ModelInfo::new(&fail_closed_model_settings(), false)
        };

        let config_info = ModelConfigInfo {
            providers: provider_infos,
            allocation: cfg.allocation.clone(),
            triage_ready,
            analyze_enabled,
            analyze_ready,
        };
        (legacy_info, config_info)
    }

    fn snapshot_model_views(&self) -> (ModelInfo, ModelConfigInfo) {
        let _cfg_guard = self
            .model_config_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let cfg = match self.lock().store.get_model_config() {
            Ok(c) => c,
            Err(_) => {
                let fail = fail_closed_model_settings();
                return (
                    ModelInfo::new(&fail, false),
                    ModelConfigInfo {
                        providers: Vec::new(),
                        allocation: ModelAllocation::default(),
                        triage_ready: false,
                        analyze_enabled: false,
                        analyze_ready: false,
                    },
                );
            }
        };
        self.build_model_config_info_locked(&cfg)
    }

    pub fn model_config_info(&self) -> ModelConfigInfo {
        self.snapshot_model_views().1
    }

    fn triage_readiness_snapshot(&self) -> (bool, bool) {
        let (_, info) = self.snapshot_model_views();
        (info.triage_ready, info.analyze_enabled)
    }

    /// 原子读取「任务识别」阶段生效的 `(ModelSettings, api_key, analyze_enabled)` 快照。
    fn snapshot_triage_model_and_key(&self) -> Result<(ModelSettings, Zeroizing<String>, bool)> {
        let _cfg_guard = self
            .model_config_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let cfg = self.lock().store.get_model_config()?;
        let analyze_enabled = cfg.is_analyze_enabled();
        let Some(slot) = cfg.effective_triage_slot() else {
            return Err(CoreError::msg("尚未分配可用的任务识别模型"));
        };
        let Some((prov, ms)) = cfg.resolve_slot(slot) else {
            return Err(CoreError::msg("任务识别所选服务商或模型不存在"));
        };
        let api_key = self.read_provider_key_for_settings(&prov.id, &ms)?;
        Ok((ms, api_key, analyze_enabled))
    }

    /// 原子读取「任务分析」阶段生效的 `(ModelSettings, api_key)` 快照；
    /// 当用户关闭任务分析（暂不启用）时返回 `Ok(None)`。
    fn snapshot_analyze_model_and_key(&self) -> Result<Option<(ModelSettings, Zeroizing<String>)>> {
        let _cfg_guard = self
            .model_config_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let cfg = self.lock().store.get_model_config()?;
        if !cfg.is_analyze_enabled() {
            return Ok(None);
        }
        let Some(slot) = cfg.effective_analyze_slot() else {
            return Ok(None);
        };
        let Some((prov, ms)) = cfg.resolve_slot(slot) else {
            return Ok(None);
        };
        let api_key = self.read_provider_key_for_settings(&prov.id, &ms)?;
        Ok(Some((ms, api_key)))
    }

    fn sync_legacy_model_row(&self, cfg: &ModelConfig) {
        let primary = cfg
            .effective_analyze_slot()
            .or_else(|| cfg.effective_triage_slot())
            .and_then(|s| cfg.resolve_slot(s))
            .map(|(_, ms)| ms);
        if let Some(ms) = primary {
            let _ = self.lock().store.save_model_settings(&ms);
        }
    }

    /// Fail-Closed 变体：供 `probe_model` / `fetch_remote_models` 使用；
    /// 若指定 `provider_id`，精确读取对应服务商的已存 URL 与加密 Key；
    /// 若省略 `provider_id`，则从 `model_config` 解析当前主槽位所属服务商及其专属 Key，杜绝把 `MODEL_API_KEY` 错配给非默认服务商。
    fn snapshot_model_config_and_key_for_probe(
        &self,
        provider_id: Option<&str>,
    ) -> (ModelSettings, Zeroizing<String>) {
        let _cfg_guard = self
            .model_config_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let cfg = match self.lock().store.get_model_config() {
            Ok(c) => c,
            Err(_) => return (fail_closed_model_settings(), Zeroizing::new(String::new())),
        };
        let resolved: Option<(&ModelProvider, ModelSettings)> =
            if let Some(pid) = provider_id.map(str::trim).filter(|s| !s.is_empty()) {
                cfg.providers.iter().find(|p| p.id == pid).map(|prov| {
                    let ms = prov
                        .to_model_settings(prov.models.first().map(String::as_str).unwrap_or(""));
                    (prov, ms)
                })
            } else {
                cfg.effective_analyze_slot()
                    .or_else(|| cfg.effective_triage_slot())
                    .and_then(|s| cfg.resolve_slot(s))
                    .or_else(|| {
                        cfg.providers.first().map(|prov| {
                            let ms = prov.to_model_settings(
                                prov.models.first().map(String::as_str).unwrap_or(""),
                            );
                            (prov, ms)
                        })
                    })
            };
        let Some((prov, ms)) = resolved else {
            return (fail_closed_model_settings(), Zeroizing::new(String::new()));
        };
        let key_name = provider_api_key_name(&prov.id);
        let key = if ms.base_url.is_empty() {
            Zeroizing::new(String::new())
        } else {
            self.vault
                .get_zeroizing(&key_name)
                .ok()
                .flatten()
                .unwrap_or_else(|| Zeroizing::new(String::new()))
        };
        (ms, key)
    }

    pub fn model_info(&self) -> ModelInfo {
        self.snapshot_model_views().0
    }

    pub fn save_model_provider(&self, input: ModelProviderSaveInput) -> Result<ModelConfigInfo> {
        let base_url = validate_api_base_url(&input.base_url)?;
        let mut clean_models: Vec<String> = Vec::new();
        for m in input.models {
            let t = m.trim();
            if !t.is_empty() && !clean_models.iter().any(|x| x == t) {
                clean_models.push(t.to_string());
            }
        }
        if clean_models.is_empty() {
            return Err(CoreError::msg("请至少保留或添加一个可用模型"));
        }

        let _cfg_guard = self
            .model_config_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut cfg = self
            .lock()
            .store
            .get_model_config()
            .unwrap_or_else(|_| ModelConfig {
                providers: Vec::new(),
                allocation: ModelAllocation::default(),
            });
        let requested_id = input
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let provider_id = requested_id.clone().unwrap_or_else(|| {
            format!(
                "prov_{}",
                uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
            )
        });
        let prev_provider = cfg
            .providers
            .iter()
            .find(|p| p.id == provider_id)
            .cloned();
        let prev_base_url = prev_provider
            .as_ref()
            .map(|p| p.base_url.as_str())
            .unwrap_or("");
        let preset_id = input
            .preset_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("compatible")
            .to_string();
        let provider = ModelProvider {
            id: provider_id.clone(),
            name: input.name.unwrap_or_default(),
            preset_id,
            base_url,
            models: clean_models,
            thinking: input.thinking.unwrap_or_else(|| "default".into()),
            timeout_secs: input.timeout_secs.unwrap_or(120),
        }
        .sanitized();

        let key_name = provider_api_key_name(&provider.id);
        let origin_changed = !same_api_origin(prev_base_url, &provider.base_url);
        let new_key = input
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let must_clear_old_key = input.clear_key || (origin_changed && new_key.is_none());
        let old_key_backup = if must_clear_old_key || new_key.is_some() {
            self.vault.get_zeroizing(&key_name).ok().flatten()
        } else {
            None
        };

        let was_triage_ready = self.build_model_config_info_locked(&cfg).1.triage_ready;

        if must_clear_old_key || (origin_changed && new_key.is_some()) {
            self.vault.delete(&key_name)?;
        }

        let prev_cfg = cfg.clone();
        if let Some(slot) = cfg.providers.iter_mut().find(|p| p.id == provider.id) {
            *slot = provider.clone();
        } else {
            cfg.providers.push(provider.clone());
        }
        // 新装或当前任务识别槽位尚未就绪时，只要本次保存的服务商已立即可用（已填 Key 或本机回环），
        // 自动将其设为默认分配（优先保留用户在该服务商下已选的模型，且绝不覆盖已定制的拆分槽位）
        if !was_triage_ready {
            let active_slot = if cfg.allocation.advanced_split {
                cfg.allocation.triage.as_ref()
            } else {
                cfg.allocation.unified.as_ref()
            };
            let chosen_model = active_slot
                .filter(|s| s.provider_id == provider.id)
                .map(|s| s.model.as_str())
                .filter(|m| provider.models.iter().any(|x| x == m))
                .or_else(|| provider.models.first().map(String::as_str));
            if let Some(model_id) = chosen_model {
                let candidate_ms = provider.to_model_settings(model_id);
                let has_effective_key =
                    new_key.is_some() || (!must_clear_old_key && self.vault.has(&key_name));
                if self.engine.is_ready(&candidate_ms, has_effective_key) {
                    let slot = ModelSlotRef {
                        provider_id: provider.id.clone(),
                        model: model_id.to_string(),
                    };
                    if cfg.allocation.advanced_split {
                        if cfg.allocation.triage.is_none() {
                            cfg.allocation.triage = Some(slot);
                        }
                    } else {
                        let prev_unified = cfg.allocation.unified.clone();
                        let triage_was_default =
                            cfg.allocation.triage.is_none() || cfg.allocation.triage == prev_unified;
                        let analyze_was_default = cfg.allocation.analyze.is_none()
                            || cfg.allocation.analyze == prev_unified;
                        cfg.allocation.unified = Some(slot.clone());
                        if triage_was_default {
                            cfg.allocation.triage = Some(slot.clone());
                        }
                        if analyze_was_default {
                            cfg.allocation.analyze = Some(slot);
                        }
                    }
                }
            }
        }
        let saved_cfg = match self.lock().store.save_model_config(&cfg) {
            Ok(s) => s,
            Err(err) => {
                if let Some(ref backup) = old_key_backup {
                    let _ = self.vault.set(&key_name, backup.as_str());
                }
                return Err(err);
            }
        };

        if let Some(key) = new_key {
            if let Err(err) = self.vault.set(&key_name, key) {
                let db_rolled_back = !prev_cfg.providers.is_empty()
                    && self.lock().store.save_model_config(&prev_cfg).is_ok();
                // 跨源切换且数据库未能回滚到旧 URL 时，绝不把旧源 API Key 写回 Vault，杜绝 (新 URL, 旧 Key)
                if !origin_changed || db_rolled_back {
                    if let Some(ref backup) = old_key_backup {
                        let _ = self.vault.set(&key_name, backup.as_str());
                    }
                }
                return Err(err);
            }
        }
        for m in &provider.models {
            crate::inference::provider::clear_compat_caches_for(&provider.base_url, m);
        }
        self.sync_legacy_model_row(&saved_cfg);
        Ok(self.build_model_config_info_locked(&saved_cfg).1)
    }

    pub fn delete_model_provider(&self, id: &str) -> Result<ModelConfigInfo> {
        let target_id = id.trim();
        if target_id.is_empty() {
            return Err(CoreError::msg("服务商 ID 不能为空"));
        }
        let _cfg_guard = self
            .model_config_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev_cfg = self.lock().store.get_model_config()?;
        let mut cfg = prev_cfg.clone();
        if cfg.providers.len() <= 1 {
            return Err(CoreError::msg("至少需保留 1 个模型服务商配置"));
        }
        let analyze_pointed_to_deleted = cfg
            .allocation
            .analyze
            .as_ref()
            .is_some_and(|s| s.provider_id == target_id);
        let before_len = cfg.providers.len();
        cfg.providers.retain(|p| p.id != target_id);
        if cfg.providers.len() == before_len {
            return Err(CoreError::msg("要删除的模型服务商不存在"));
        }
        let mut next_cfg = cfg.sanitized();
        // 统一模式下删除了旧分析槽引用过的服务商时，同步回填分析槽到统一槽，避免日后开启高级设置时意外变“暂不启用”
        if !next_cfg.allocation.advanced_split && analyze_pointed_to_deleted {
            next_cfg.allocation.analyze = next_cfg.allocation.unified.clone();
        }
        let saved_cfg = self.lock().store.save_model_config(&next_cfg)?;
        if let Err(err) = self.vault.delete(&provider_api_key_name(target_id)) {
            let _ = self.lock().store.save_model_config(&prev_cfg);
            return Err(err);
        }
        self.sync_legacy_model_row(&saved_cfg);
        Ok(self.build_model_config_info_locked(&saved_cfg).1)
    }

    pub fn save_model_allocation(&self, input: ModelAllocationInput) -> Result<ModelConfigInfo> {
        let _cfg_guard = self
            .model_config_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut cfg = self.lock().store.get_model_config()?;

        let validate = |slot: Option<ModelSlotRef>, label: &str| -> Result<Option<ModelSlotRef>> {
            let Some(s) = slot.and_then(ModelSlotRef::sanitized) else {
                return Ok(None);
            };
            let Some(prov) = cfg.providers.iter().find(|p| p.id == s.provider_id) else {
                return Err(CoreError::msg(format!("{label}所选服务商不存在")));
            };
            if !prov.models.iter().any(|m| m == &s.model) {
                return Err(CoreError::msg(format!("{label}所选模型不在该服务商的可用列表中")));
            }
            Ok(Some(s))
        };

        let unified = validate(input.unified, "统一模型")?;
        let triage = validate(input.triage, "任务识别模型")?;
        let analyze = match input.analyze {
            None => cfg.allocation.analyze.clone(),
            Some(None) => None,
            Some(Some(slot)) => validate(Some(slot), "任务分析模型")?,
        };

        if input.advanced_split && triage.is_none() {
            return Err(CoreError::msg("请为「任务识别」选择一个可用模型"));
        }
        if !input.advanced_split && unified.is_none() {
            return Err(CoreError::msg("请为「任务识别 + 任务分析」选择一个可用模型"));
        }

        cfg.allocation = ModelAllocation {
            advanced_split: input.advanced_split,
            unified: unified.or_else(|| cfg.allocation.unified.clone()),
            triage: triage.or_else(|| cfg.allocation.triage.clone()),
            analyze,
        };
        let saved_cfg = self.lock().store.save_model_config(&cfg)?;
        self.sync_legacy_model_row(&saved_cfg);
        Ok(self.build_model_config_info_locked(&saved_cfg).1)
    }

    pub fn save_model_settings(&self, input: ModelSaveInput) -> Result<ModelInfo> {
        let base_url = validate_api_base_url(&input.base_url)?;
        let model = input.model.trim().to_string();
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

        // 使用独立 model_config_lock 串行化配置与凭据更新，严格校验跨源切换并杜绝 (新 URL, 旧 Key) 撕裂态
        let _cfg_guard = self
            .model_config_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (legacy_res, cfg_res) = {
            let inner = self.lock();
            (inner.store.get_model_settings(), inner.store.get_model_config())
        };
        let prev = legacy_res
            .as_ref()
            .cloned()
            .unwrap_or_else(|_| fail_closed_model_settings());
        // 严禁拿非 default 服务商同步到 settings['model'] 的 URL 对比 MODEL_API_KEY：
        // 必须对照 model_config 中 default 服务商的真实 base_url，且任一配置损坏时一律 Fail-Closed 视为跨源清空旧 Key。
        let prev_default_base_url = match (&legacy_res, &cfg_res) {
            (Ok(_), Ok(cfg)) => cfg
                .providers
                .iter()
                .find(|p| p.id == DEFAULT_MODEL_PROVIDER_ID)
                .map(|p| p.base_url.as_str())
                .unwrap_or(""),
            _ => "",
        };
        let origin_changed = !same_api_origin(prev_default_base_url, &settings.base_url);
        let new_key = input
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        // 跨源切换且未提供新 Key 时，强制清除旧源 API Key，防止将 DeepSeek/OpenAI 等旧 Key 发给新主机或明文 Ollama
        let must_clear_old_key = input.clear_key || (origin_changed && new_key.is_none());
        let old_key_backup = if must_clear_old_key || new_key.is_some() {
            self.vault.get_zeroizing(MODEL_API_KEY).ok().flatten()
        } else {
            None
        };

        if must_clear_old_key {
            self.vault.delete(MODEL_API_KEY)?;
        } else if origin_changed && new_key.is_some() {
            // 跨源同时换新 Key：先删旧 Key 再落新 URL 再写新 Key，中途失败回滚旧状态，确保绝不会出现 (新 URL, 旧 Key)
            self.vault.delete(MODEL_API_KEY)?;
        }

        let saved = match self.lock().store.save_model_settings(&settings) {
            Ok(s) => s,
            Err(err) => {
                if let Some(ref backup) = old_key_backup {
                    let _ = self.vault.set(MODEL_API_KEY, backup.as_str());
                }
                return Err(err);
            }
        };

        if let Some(key) = new_key {
            if let Err(err) = self.vault.set(MODEL_API_KEY, key) {
                let db_rolled_back = !prev.base_url.is_empty()
                    && self.lock().store.save_model_settings(&prev).is_ok();
                if !origin_changed || db_rolled_back {
                    if let Some(ref backup) = old_key_backup {
                        let _ = self.vault.set(MODEL_API_KEY, backup.as_str());
                    }
                }
                return Err(err);
            }
        }
        // 同步更新多服务商配置池中的默认服务商条目，保证旧 RPC 与新模型分配完全一致
        let mut cfg = self
            .lock()
            .store
            .get_model_config()
            .unwrap_or_else(|_| ModelConfig::from_legacy(&saved));
        let default_provider = ModelProvider::from_legacy(&saved);
        if let Some(existing) = cfg
            .providers
            .iter_mut()
            .find(|p| p.id == DEFAULT_MODEL_PROVIDER_ID)
        {
            existing.name = default_provider.name;
            existing.preset_id = default_provider.preset_id;
            existing.base_url = default_provider.base_url;
            existing.thinking = default_provider.thinking;
            existing.timeout_secs = default_provider.timeout_secs;
            if !saved.model.is_empty() && !existing.models.iter().any(|m| m == &saved.model) {
                existing.models.insert(0, saved.model.clone());
            }
        } else {
            cfg.providers.insert(0, default_provider);
        }
        let slot = ModelSlotRef {
            provider_id: DEFAULT_MODEL_PROVIDER_ID.to_string(),
            model: saved.model.clone(),
        };
        if !cfg.allocation.advanced_split {
            cfg.allocation.unified = Some(slot.clone());
            cfg.allocation.triage = Some(slot.clone());
            cfg.allocation.analyze = Some(slot);
        }
        let _ = self.lock().store.save_model_config(&cfg);
        crate::inference::provider::clear_compat_caches_for(&saved.base_url, &saved.model);
        let has_key = self.vault.has(MODEL_API_KEY);
        Ok(ModelInfo::new(&saved, has_key))
    }

    pub fn probe_model(&self, input: ModelProbeInput) -> ModelProbe {
        let (stored, stored_key) =
            self.snapshot_model_config_and_key_for_probe(input.provider_id.as_deref());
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
            match validate_api_base_url(&url) {
                Ok(valid) => settings.base_url = valid,
                Err(e) => {
                    return ModelProbe {
                        ok: false,
                        message: e.to_string(),
                        latency_ms: None,
                    };
                }
            }
        } else if !settings.base_url.is_empty() {
            if let Err(e) = validate_api_base_url(&settings.base_url) {
                return ModelProbe {
                    ok: false,
                    message: e.to_string(),
                    latency_ms: None,
                };
            }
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
        crate::inference::provider::clear_compat_caches_for(&settings.base_url, &settings.model);
        let allow_stored_key = !input.ignore_stored_key
            && (input_url.is_none() || same_api_origin(&saved_base_url, &settings.base_url));
        let key: Zeroizing<String> = match input
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(k) => Zeroizing::new(k.to_string()),
            None if allow_stored_key => stored_key,
            None => Zeroizing::new(String::new()),
        };
        self.engine.probe(&settings, key.as_str())
    }

    pub fn fetch_remote_models(&self, input: ModelProbeInput) -> Result<Vec<RemoteModelInfo>> {
        let (stored, stored_key) =
            self.snapshot_model_config_and_key_for_probe(input.provider_id.as_deref());
        let saved_base_url = stored.base_url.clone();
        let input_url = input
            .base_url
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let raw_base = input_url.clone().unwrap_or_else(|| saved_base_url.clone());
        let base_url = validate_api_base_url(&raw_base)?;
        let allow_stored_key = !input.ignore_stored_key
            && (input_url.is_none() || same_api_origin(&saved_base_url, &base_url));
        let key: Zeroizing<String> = match input
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(k) => Zeroizing::new(k.to_string()),
            None if allow_stored_key => stored_key,
            None => Zeroizing::new(String::new()),
        };
        self.engine.fetch_models(&base_url, key.as_str())
    }

    pub fn reset_cursor(&self) -> Result<SourceStatus> {
        let _poll_guard = self
            .poll_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = self.clock.now_ms();
        let registered = self.hub.all();
        let mut inner = self.lock();
        if registered.is_empty() {
            let (pid, pplat) = self.primary_source_identity();
            inner
                .store
                .set_meta(&cursor_meta_key(&pid), &now.to_string())?;
            inner
                .store
                .set_meta(&cursor_floor_meta_key(&pid), &now.to_string())?;
            inner.deferred_sources.remove(&pid);
            inner.save_source_status(&pid, &pplat)?;
            return Ok(inner.status_for(&pid, &pplat).clone());
        }
        for src in &registered {
            let sid = src.id();
            inner
                .store
                .set_meta(&cursor_meta_key(sid), &now.to_string())?;
            inner
                .store
                .set_meta(&cursor_floor_meta_key(sid), &now.to_string())?;
            inner.deferred_sources.remove(sid);
            inner.save_source_status(sid, src.platform())?;
        }
        let (pid, pplat) = self.primary_source_identity();
        Ok(inner.status_for(&pid, &pplat).clone())
    }

    pub fn reset_source_cursor(&self, source_id: &str) -> Result<SourceStatus> {
        let _poll_guard = self
            .poll_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let platform = self
            .hub
            .get(source_id)
            .map(|s| s.platform().to_string())
            .unwrap_or_else(|| "unknown".to_string());
        let now = self.clock.now_ms();
        let mut inner = self.lock();
        inner
            .store
            .set_meta(&cursor_meta_key(source_id), &now.to_string())?;
        inner
            .store
            .set_meta(&cursor_floor_meta_key(source_id), &now.to_string())?;
        inner.deferred_sources.remove(source_id);
        inner.save_source_status(source_id, &platform)?;
        Ok(inner.status_for(source_id, &platform).clone())
    }

    pub fn source_status(&self) -> SourceStatus {
        let (pid, pplat) = self.primary_source_identity();
        #[cfg(feature = "source-dingtalk")]
        let dingtalk_account = self
            .default_dingtalk
            .as_ref()
            .and_then(|dt| dt.inspect_account_light());
        let mut inner = self.lock();
        let cursor = inner
            .store
            .get_meta(&cursor_meta_key(&pid))
            .ok()
            .flatten()
            .and_then(|s| s.parse::<i64>().ok());
        let st = inner.status_for(&pid, &pplat);
        st.cursor_ms = cursor;
        #[cfg(feature = "source-dingtalk")]
        self.enrich_dingtalk_status(st, dingtalk_account.as_ref());
        st.clone()
    }

    pub fn all_source_statuses(&self) -> Vec<SourceStatus> {
        let registered = self.hub.all();
        #[cfg(feature = "source-dingtalk")]
        let dingtalk_account = self
            .default_dingtalk
            .as_ref()
            .and_then(|dt| dt.inspect_account_light());
        let mut inner = self.lock();
        let mut out = Vec::with_capacity(registered.len());
        for src in &registered {
            let sid = src.id();
            let cursor = inner
                .store
                .get_meta(&cursor_meta_key(sid))
                .ok()
                .flatten()
                .and_then(|s| s.parse::<i64>().ok());
            let st = inner.status_for(sid, src.platform());
            st.cursor_ms = cursor;
            #[cfg(feature = "source-dingtalk")]
            self.enrich_dingtalk_status(st, dingtalk_account.as_ref());
            out.push(st.clone());
        }
        out
    }

    // ------------------------------------------------------------------ multi-source polling
    /// 判断当前是否具备开始监听消息的条件：仅要求「任务识别」模型就绪（不再要求先添加本地项目）。
    fn listening_block_reason(&self, triage_ready: bool) -> Option<String> {
        if triage_ready {
            return None;
        }
        let label = self.primary_platform_label();
        Some(format!(
            "尚未配置可用的任务识别模型（API 地址、模型与 API Key），已暂停监听{label}消息（不读取聊天记录）"
        ))
    }

    pub fn poll_source(&self, force: bool) -> Result<bool> {
        if self.is_shutting_down() {
            return Ok(false);
        }
        let poll_guard = match self.poll_lock.try_lock() {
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
        let (changed, _) = self.poll_source_locked(force, &poll_guard)?;
        Ok(changed)
    }

    fn poll_source_locked(
        &self,
        force: bool,
        _poll_guard: &std::sync::MutexGuard<'_, ()>,
    ) -> Result<(bool, bool)> {
        if self.is_shutting_down() {
            return Ok((false, false));
        }

        let sources = self.hub.all();

        // 定期清理过期审计日志、已结算去重记录与推送源临时消息缓存（即使处于暂停监听状态也按时执行）
        {
            const PRUNE_INTERVAL_MS: i64 = 60 * 60 * 1000;
            let now_prune = self.clock.now_ms();
            let last_prune = self.last_prune_ms.load(Ordering::Relaxed);
            if now_prune.saturating_sub(last_prune) >= PRUNE_INTERVAL_MS {
                let inner = self.lock();
                let audit_enabled = inner
                    .store
                    .get_settings()
                    .map(|s| s.audit_enabled)
                    .unwrap_or(inner.settings.audit_enabled);
                let _ = inner
                    .store
                    .prune_audit_logs(now_prune.saturating_sub(AUDIT_RETENTION_MS));
                let inbox_ttl = if audit_enabled {
                    AUDIT_RETENTION_MS
                } else {
                    INBOX_DEFAULT_RETENTION_MS
                };
                let _ = inner
                    .store
                    .prune_all_inbox_messages(now_prune.saturating_sub(inbox_ttl));
                let _ = inner
                    .store
                    .prune_settled_messages(now_prune.saturating_sub(SETTLED_DEFAULT_RETENTION_MS));
                self.last_prune_ms.store(now_prune, Ordering::Relaxed);
            }
        }

        // 先在锁外检查多服务商任务识别槽位与凭据库，避免持锁进行磁盘/DPAPI I/O
        let (triage_ready, _) = self.triage_readiness_snapshot();
        // 未配置可用「任务识别」模型时：不读取任何数据源、不建任务、不推进游标（不依赖是否已添加项目）
        let resumed_sources: HashSet<String> = {
            let mut inner = self.lock();
            if let Some(reason) = self.listening_block_reason(triage_ready) {
                let mut any_changed = false;
                if sources.is_empty() {
                    let (pid, pplat) = self.primary_source_identity();
                    let st = inner.status_for(&pid, &pplat);
                    let changed = !st.paused
                        || st.pause_reason.as_deref() != Some(reason.as_str())
                        || st.ok;
                    st.ok = false;
                    st.paused = true;
                    st.pause_reason = Some(reason);
                    st.error = None;
                    inner.save_source_status(&pid, &pplat)?;
                    any_changed |= changed;
                } else {
                    for src in &sources {
                        let st = inner.status_for(src.id(), src.platform());
                        let changed = !st.paused
                            || st.pause_reason.as_deref() != Some(reason.as_str())
                            || st.ok;
                        st.ok = false;
                        st.paused = true;
                        st.pause_reason = Some(reason.clone());
                        st.error = None;
                        inner.save_source_status(src.id(), src.platform())?;
                        any_changed |= changed;
                    }
                }
                return Ok((any_changed, true));
            }

            let mut resumed = HashSet::new();
            for src in &sources {
                let st = inner.status_for(src.id(), src.platform());
                let was_paused = st.paused || st.pause_reason.is_some();
                if was_paused {
                    st.paused = false;
                    st.pause_reason = None;
                    inner.save_source_status(src.id(), src.platform())?;
                    resumed.insert(src.id().to_string());
                }
            }
            resumed
        };

        if sources.is_empty() {
            return Ok((!resumed_sources.is_empty(), false));
        }

        let settings = {
            let mut inner = self.lock();
            let settings = inner.store.get_settings()?;
            inner.settings = settings.clone();
            settings
        };
        let (model_settings, api_key, analyze_enabled) = self.snapshot_triage_model_and_key()?;

        let mut any_changed = !resumed_sources.is_empty();
        let mut succeeded_count = 0usize;
        let mut first_err: Option<CoreError> = None;

        for src in sources {
            if self.is_shutting_down() {
                break;
            }
            let explicitly_disabled = settings
                .sources
                .iter()
                .find(|c| c.id == src.id())
                .is_some_and(|c| !c.enabled);
            if explicitly_disabled {
                continue;
            }
            let resumed = resumed_sources.contains(src.id());
            match self.poll_single_source(
                src.as_ref(),
                &settings,
                &model_settings,
                api_key.as_str(),
                analyze_enabled,
                force,
                resumed,
            ) {
                Ok(changed) => {
                    succeeded_count += 1;
                    any_changed |= changed;
                }
                Err(err) => {
                    let message = err.to_string();
                    let mut inner = self.lock();
                    let st = inner.status_for(src.id(), src.platform());
                    let status_changed = st.ok || st.error.as_deref() != Some(message.as_str());
                    st.ok = false;
                    st.error = Some(message.clone());
                    st.last_sync_error = Some(message);
                    let _ = inner.save_source_status(src.id(), src.platform());
                    if status_changed {
                        any_changed = true;
                    }
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }

        if succeeded_count == 0 {
            if let Some(err) = first_err {
                return Err(err);
            }
        }
        Ok((any_changed, false))
    }

    /// 仅拉取各启用数据源的会话目录（群聊与联系人），不读取聊天消息正文、不推进游标、不建任务、不解除暂停监听态。
    /// 供未配置模型或未添加项目时手动「同步钉钉」与「会话关联」提前选群使用。
    pub fn sync_conversations_only(&self) -> Result<usize> {
        if self.is_shutting_down() {
            return Ok(0);
        }
        let poll_guard = self
            .poll_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.sync_conversations_only_locked(&poll_guard)
    }

    fn sync_conversations_only_locked(
        &self,
        _poll_guard: &std::sync::MutexGuard<'_, ()>,
    ) -> Result<usize> {
        if self.is_shutting_down() {
            return Ok(0);
        }

        let sources = self.hub.all();
        if sources.is_empty() {
            return Ok(0);
        }
        let settings = self.lock().store.get_settings()?;

        let mut total = 0usize;
        let mut succeeded_count = 0usize;
        let mut first_err: Option<CoreError> = None;

        for src in sources {
            if self.is_shutting_down() {
                break;
            }
            let explicitly_disabled = settings
                .sources
                .iter()
                .find(|c| c.id == src.id())
                .is_some_and(|c| !c.enabled);
            if explicitly_disabled {
                continue;
            }
            match src.list_conversations_only() {
                Ok((meta, raw_convs)) => {
                    #[cfg(feature = "source-dingtalk")]
                    if let Some(ref dt) = self.default_dingtalk {
                        if dt.id() == src.id() {
                            if let Some(resolved) = dt.current_resolved() {
                                if let Ok(json) = serde_json::to_string(&resolved) {
                                    let _ = self
                                        .lock()
                                        .store
                                        .set_meta(&resolved_meta_key(src.id()), &json);
                                }
                            }
                        }
                    }
                    let conversations: Vec<ConversationInfo> = raw_convs
                        .into_iter()
                        .map(|c| c.to_conversation_info())
                        .collect();
                    let count = conversations.len();
                    let now_ms = self.clock.now_ms();
                    let mut inner = self.lock();
                    inner
                        .store
                        .replace_conversations_for_source(src.id(), &conversations)?;
                    let st = inner.status_for(src.id(), src.platform());
                    st.configured = meta.configured;
                    st.dir = meta.dir;
                    st.version = meta.version;
                    st.uid = meta.uid;
                    st.conversation_count = count as i64;
                    st.last_sync_at = Some(now_ms);
                    st.last_sync_error = None;
                    st.error = None;
                    inner.save_source_status(src.id(), src.platform())?;
                    total += count;
                    succeeded_count += 1;
                }
                Err(err) => {
                    let message = err.to_string();
                    let mut inner = self.lock();
                    let st = inner.status_for(src.id(), src.platform());
                    st.last_sync_error = Some(message);
                    let _ = inner.save_source_status(src.id(), src.platform());
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }

        if succeeded_count == 0 {
            if let Some(err) = first_err {
                return Err(err);
            }
        }
        Ok(total)
    }

    /// 显式手动同步（单次 `poll_lock` 临界区内判定并分发）：
    /// 若已就绪则执行全量只读轮询；若因未配项目或未配模型处于暂停态，则仅拉取会话目录供会话关联选群。
    pub fn refresh_source_manual(&self) -> Result<SourceStatus> {
        if self.is_shutting_down() {
            return Ok(self.source_status());
        }
        {
            let poll_guard = self
                .poll_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let (_, is_paused) = self.poll_source_locked(true, &poll_guard)?;
            if is_paused {
                self.sync_conversations_only_locked(&poll_guard)?;
            }
        }
        Ok(self.source_status())
    }

    #[allow(clippy::too_many_arguments)]
    fn poll_single_source(
        &self,
        source: &dyn ChatSource,
        settings: &Settings,
        model_settings: &ModelSettings,
        api_key: &str,
        analyze_enabled: bool,
        force: bool,
        resumed_from_pause: bool,
    ) -> Result<bool> {
        let source_id = source.id();
        let platform = source.platform();
        let fp_key = fingerprint_meta_key(source_id);

        // 阶段 1：锁外检查数据源元信息与变化指纹
        let (meta, fingerprint_opt) = source.inspect_fingerprint()?;

        #[cfg(feature = "source-dingtalk")]
        if let Some(ref dt) = self.default_dingtalk {
            if dt.id() == source_id {
                if let Some(resolved) = dt.current_resolved() {
                    if let Ok(json) = serde_json::to_string(&resolved) {
                        let _ = self
                            .lock()
                            .store
                            .set_meta(&resolved_meta_key(source_id), &json);
                    }
                }
            }
        }

        {
            let mut inner = self.lock();
            let stored_fp = inner.store.get_meta(&fp_key)?;
            let has_deferred = inner.deferred_sources.contains(source_id);
            let now_check = self.clock.now_ms();
            let unready_throttled = inner.unready_image_retry.get(source_id).is_some_and(
                |(recorded_fp, retry_after)| {
                    fingerprint_opt.as_deref() == Some(recorded_fp.as_str())
                        && now_check < *retry_after
                },
            );
            let st = inner.status_for(source_id, platform);
            st.configured = meta.configured;
            st.dir = meta.dir;
            st.version = meta.version;
            st.uid = meta.uid;

            if !force
                && !resumed_from_pause
                && st.ok
                && !has_deferred
                && fingerprint_opt.is_some()
                && (stored_fp.as_deref() == fingerprint_opt.as_deref() || unready_throttled)
            {
                return Ok(false);
            }
        }

        // 阶段 2：锁外打开只读会话并运行平台无关摄取管线
        let session = source.open()?;
        let conversations: Vec<ConversationInfo> = session
            .conversations()?
            .into_iter()
            .map(|c| c.to_conversation_info())
            .collect();
        let stats = session.stats()?;
        let me = session.me();
        let allowed_image_roots = session.allowed_image_roots();
        if !me.names.is_empty() {
            if let Ok(json) = serde_json::to_string(&me.names) {
                let _ = self
                    .lock()
                    .store
                    .set_meta(&self_names_meta_key(source_id), &json);
            }
        }

        let ctx = PipelineCtx {
            source_id,
            platform_label: source.platform_label(),
            caps: source.capabilities(),
            session: session.as_ref(),
            clock: self.clock.as_ref(),
            engine: self.engine.as_ref(),
            settings,
            model_settings,
            api_key,
            analyze_enabled,
            self_names: &me.names,
            allowed_image_roots: &allowed_image_roots,
            force,
            cancel: Some(self.shutting_down.as_ref()),
        };
        let outcome = pipeline::run_source_poll(self, &ctx)?;
        drop(session);

        // 阶段 3：短持锁更新该数据源的会话列表、指纹与同步状态
        {
            let now_ms = self.clock.now_ms();
            let mut inner = self.lock();
            if outcome.has_deferred {
                inner.deferred_sources.insert(source_id.to_string());
            } else {
                inner.deferred_sources.remove(source_id);
            }
            inner
                .store
                .replace_conversations_for_source(source_id, &conversations)?;
            let can_persist_fp = !outcome.truncated_batch
                && !outcome.has_deferred
                && !outcome.has_unready_images;
            if can_persist_fp {
                inner.unready_image_retry.remove(source_id);
                if let Some(ref fp) = fingerprint_opt {
                    inner.store.set_meta(&fp_key, fp)?;
                }
            } else if outcome.has_unready_images {
                if let Some(ref fp) = fingerprint_opt {
                    inner.unready_image_retry.insert(
                        source_id.to_string(),
                        (
                            fp.clone(),
                            now_ms.saturating_add(pipeline::IMAGE_UPGRADE_MIN_INTERVAL_MS),
                        ),
                    );
                }
            }
            let st = inner.status_for(source_id, platform);
            if can_persist_fp {
                st.fingerprint = fingerprint_opt;
            }
            st.last_sync_at = Some(now_ms);
            st.conversation_count = conversations.len() as i64;
            st.message_count = stats.message_count;
            st.latest_message_at = if stats.latest_message_at > 0 {
                Some(stats.latest_message_at)
            } else {
                None
            };
            st.last_sync_error = None;
            st.ok = true;
            st.error = None;
            inner.save_source_status(source_id, platform)?;
        }

        Ok(outcome.new_count > 0)
    }

    // ------------------------------------------------------------------ projects
    pub fn list_projects(&self) -> Result<Vec<Project>> {
        self.lock().store.list_projects()
    }

    fn validate_project_path(&self, raw: &str) -> Result<()> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(CoreError::msg("请填写项目本地目录"));
        }
        reject_unc_or_device_path(trimmed)?;
        let candidate = Path::new(trimmed);
        // 拒绝系统根目录（如 `/` 或 `C:\`），防止挂载全盘绕过目录边界
        if candidate.parent().is_none()
            || matches!(trimmed, "/" | "\\" | "." | "..")
            || (trimmed.len() <= 3
                && trimmed.as_bytes().get(1) == Some(&b':')
                && trimmed
                    .as_bytes()
                    .get(2)
                    .is_none_or(|b| matches!(b, b'/' | b'\\')))
        {
            return Err(CoreError::msg(
                "安全策略拒绝：不能将磁盘根目录作为项目目录",
            ));
        }
        let canon_data = fs::canonicalize(&self.data_dir).unwrap_or_else(|_| self.data_dir.clone());
        let resolved = fs::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
        if resolved.parent().is_none() {
            return Err(CoreError::msg(
                "安全策略拒绝：不能将磁盘根目录作为项目目录",
            ));
        }
        if resolved.starts_with(&canon_data) || canon_data.starts_with(&resolved) {
            return Err(CoreError::msg(
                "安全策略拒绝：项目目录不能与应用数据目录重叠（防止 AI 读取凭据或明文快照）",
            ));
        }
        Ok(())
    }

    pub fn save_project(&self, input: ProjectInput) -> Result<Project> {
        // 先在锁外完成路径安全校验与 canonicalize，绝不持锁阻塞 I/O
        self.validate_project_path(&input.path)?;
        self.lock().store.save_project(&input)
    }

    pub fn delete_project(&self, id: &str) -> Result<()> {
        let to_cancel = self.lock().store.delete_project_and_revoke_todos(id)?;
        for todo_id in to_cancel {
            self.signal_cancel(&todo_id);
        }
        Ok(())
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
        let info = self.model_config_info();
        if !info.analyze_enabled {
            return Err(CoreError::msg(
                "当前未启用「任务分析」模型，请先在「AI 引擎与设置 → 模型服务」中选择任务分析模型",
            ));
        }
        if !info.analyze_ready {
            return Err(CoreError::msg(
                "当前「任务分析」模型尚未配置完成（API 地址、模型与 API Key）",
            ));
        }
        let inner = self.lock();
        let todo = inner.store.recheck_todo(id)?;
        self.signal_cancel(id);
        Ok(todo)
    }

    /// 还原已完成 / 已作废 / 已过滤任务到进行中队列。
    pub fn restore_todo(&self, id: &str) -> Result<Todo> {
        let (_, analyze_enabled) = self.triage_readiness_snapshot();
        self.lock()
            .store
            .restore_todo_with_analyze(id, analyze_enabled)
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

    /// 手动改派关联项目：允许选择 1+ 个有效项目，或清空（`[]`）切回无项目分析。
    pub fn set_todo_projects(&self, id: &str, project_ids: &[String]) -> Result<Todo> {
        let mut cleaned: Vec<String> = Vec::new();
        for pid in project_ids {
            let pid = pid.trim();
            if !pid.is_empty() && !cleaned.iter().any(|x| x == pid) {
                cleaned.push(pid.to_string());
            }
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
        let (primary_path, routing_mode, reason) = if matched.is_empty() {
            (
                String::new(),
                "unassigned",
                "已清空关联项目，将基于对话上下文进行分析".to_string(),
            )
        } else {
            let names: Vec<&str> = matched.iter().map(|p| p.name.as_str()).collect();
            let path = matched.first().map(|p| p.path.clone()).unwrap_or_default();
            (path, "manual", format!("已手动改派关联项目：{}", names.join("、")))
        };
        let keep_status = matches!(
            existing.status.as_str(),
            "done" | "voided" | "ignored" | "captured"
        );
        if keep_status {
            inner
                .store
                .set_todo_projects(id, &cleaned, &primary_path, routing_mode, &reason)
        } else {
            let todo = inner.store.reassign_todo_projects(
                id,
                &cleaned,
                &primary_path,
                routing_mode,
                &reason,
            )?;
            self.signal_cancel(id);
            Ok(todo)
        }
    }

    fn signal_cancel(&self, todo_id: &str) {
        self.signal_cancel_with_reason_owned(todo_id, CANCEL_REASON_STOPPED.to_string());
    }

    fn signal_cancel_with_reason_owned(&self, todo_id: &str, reason: String) {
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

    fn resolve_allowed_image_roots(&self, source_id: &str) -> Vec<PathBuf> {
        let roots = self.hub.allowed_image_roots(source_id);
        #[cfg(feature = "source-dingtalk")]
        if roots.is_empty() {
            if let Some(ref dt) = self.default_dingtalk {
                if dt.id() == source_id {
                    if let Ok(resolved) = dt.resolve_account() {
                        return crate::sources::dingtalk::canonical_image_roots_for(&resolved.dir);
                    }
                }
            }
        }
        roots
    }

    /// 安全读取指定任务时间线里的本地图片（Fail-Closed：校验图片归属该任务 + 数据源目录白名单 + 魔数嗅探）。
    pub fn read_todo_image(&self, todo_id: &str, path: &str) -> Result<TodoImageData> {
        let requested = path.trim();
        if requested.is_empty() {
            return Err(CoreError::msg("图片路径不能为空"));
        }
        let todo = {
            let inner = self.lock();
            inner
                .store
                .get_todo(todo_id)?
                .ok_or_else(|| CoreError::msg("任务不存在"))?
        };
        let belongs_to_todo = todo
            .images
            .iter()
            .chain(todo.messages.iter().flat_map(|m| m.images.iter()))
            .any(|p| p.trim() == requested);
        if !belongs_to_todo {
            return Err(CoreError::msg("该图片不属于当前任务"));
        }
        let allowed_roots = self.resolve_allowed_image_roots(&todo.source);
        let (data_url, mime, bytes) =
            media::read_local_image_data_url(requested, &allowed_roots).map_err(CoreError::msg)?;
        Ok(TodoImageData {
            data_url,
            mime: mime.to_string(),
            bytes,
        })
    }

    // ------------------------------------------------------------------ 复制答案时按提示沉淀关联
    pub fn todo_binding_candidates(&self, id: &str) -> Result<Vec<Project>> {
        let inner = self.lock();
        let todo = inner
            .store
            .get_todo(id)?
            .ok_or_else(|| CoreError::msg("任务不存在"))?;
        let all_projects = inner.store.list_projects()?;
        let my_uid = inner
            .source_statuses
            .get(&todo.source)
            .and_then(|s| s.uid.as_deref());
        Ok(binding_candidates_for(
            &inner.store,
            &todo,
            &all_projects,
            my_uid,
        ))
    }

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
            .source_statuses
            .get(&todo.source)
            .and_then(|s| s.uid.as_deref());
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
            &todo.source,
            target.kind,
            &target.primary_id,
            &target.name,
            &target.match_ids,
            &chosen,
        )
    }

    // ------------------------------------------------------------------ detection worker
    pub fn run_one_detection(&self) -> Result<bool> {
        self.run_one_detection_with_hook(|| {})
    }

    pub fn run_one_detection_with_hook<F>(&self, mut on_progress: F) -> Result<bool>
    where
        F: FnMut(),
    {
        if self.is_shutting_down() {
            return Ok(false);
        }
        let _detect_guard = self
            .detect_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.is_shutting_down() {
            return Ok(false);
        }
        // 锁外独立校验「任务分析」模型是否已启用且就绪（与是否添加项目解耦）
        let analyze_info = self.model_config_info();
        if !analyze_info.analyze_enabled || !analyze_info.analyze_ready {
            return Ok(false);
        }
        let (
            todo,
            status_version,
            settings,
            target_projects,
            all_projects,
            platform_label,
            cancel,
            rounds_completed,
            steer_state,
        ) = {
            let inner = self.lock();
            let settings = inner.store.get_settings()?;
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
            // 安全防线（H4）：若任务明确绑定了历史项目/目录或因项目被删除被标记为 revoked，绝不静默分析或扩库，立即停止；
            // 若任务本身未绑定任何项目（project_ids 与 project_path 均为空且非 revoked），允许进入 Stage 2 纯上下文或按需选项目分析。
            let had_explicit_project_ref = !todo.project_ids.is_empty()
                || !todo.project_path.trim().is_empty()
                || todo.routing_mode == "revoked";
            if had_explicit_project_ref && matched.is_empty() {
                let _ = inner.store.stop_detection_if_active(&todo.id, status_version);
                return Ok(true);
            }
            let platform_label = self.hub.platform_label(&todo.source);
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
                matched,
                all_projects,
                platform_label,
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

        // 锁外解析图片白名单目录（含自动发现模式下钉钉账号兜底），避免启动初期或改配置后静默丢弃截图
        let allowed_image_roots = self.resolve_allowed_image_roots(&todo.source);

        on_progress();

        let started = std::time::Instant::now();
        // 在 `model_config_lock` 临界区内原子读取任务分析模型的 `(model_settings, api_key)` 快照
        let (model_settings, api_key_res) = match self.snapshot_analyze_model_and_key() {
            Ok(Some((ms, key))) => (ms, Ok(key)),
            Ok(None) => (
                fail_closed_model_settings(),
                Err(CoreError::msg("任务分析模型已停用，已中止本次分析")),
            ),
            Err(err) => (fail_closed_model_settings(), Err(err)),
        };
        let outcome = match api_key_res {
            Ok(api_key) => {
                let inv_ctx = InvestigateContext {
                    platform_label: &platform_label,
                    todo: &todo,
                    projects: &target_projects,
                    all_projects: &all_projects,
                    allow_expand: settings.fallback_all_projects,
                    allowed_image_roots: &allowed_image_roots,
                };
                let mut usage_cb = |round_usage: &TokenUsage| {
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
                };
                let mut inv_hooks = InvestigateHooks {
                    cancel: &cancel,
                    rounds_completed: Some(&rounds_completed),
                    steer_state: Some(&steer_state),
                    on_round_usage: &mut usage_cb,
                };
                self.engine
                    .investigate(&model_settings, api_key.as_str(), &inv_ctx, &mut inv_hooks)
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
        let cancel_reason = active_guard.take_cancel_reason();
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
                // 先原子落库并校验是否被并发操作取代，再记录真实状态的审计快照，最后解除守卫
                let applied = inner.store.finish_detection_if_active(
                    &todo.id,
                    status_version,
                    &report_md,
                    &reply_draft,
                    sql_snippet.as_deref(),
                    &tool_trace,
                    duration_ms,
                )?;
                active_guard.disarm();
                if audit_enabled {
                    let (run_status, run_err) = if applied {
                        ("ok".to_string(), None)
                    } else {
                        (
                            "cancelled".to_string(),
                            Some(
                                cancel_reason
                                    .unwrap_or_else(|| "结果已被并发状态变更取代".to_string()),
                            ),
                        )
                    };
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
                        status: run_status,
                        duration_ms,
                        usage: outcome.usage,
                        tool_trace: tool_trace.clone(),
                        raw_output: outcome.raw_output,
                        report_md: Some(report_md.clone()),
                        ai_reply_draft: Some(reply_draft.clone()),
                        sql_snippet: sql_snippet.clone(),
                        error: run_err,
                        created_at: self.clock.now_ms(),
                    });
                }
                if applied && expanded {
                    // 重新读取最新项目列表，防止 Stage 2 运行期间已被删除的项目经旧快照回写到 todos（H4 TOCTOU）
                    let fresh_projects = inner.store.list_projects().unwrap_or_default();
                    apply_escalation_update(
                        &inner.store,
                        &todo,
                        &accessed_files,
                        &report_md,
                        &fresh_projects,
                    );
                }
            }
            Err(err) if err.is_cancelled() => {
                let _ = inner
                    .store
                    .stop_detection_if_active(&todo.id, status_version);
                active_guard.disarm();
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
                        error: Some(
                            cancel_reason.unwrap_or_else(|| CANCEL_REASON_STOPPED.to_string()),
                        ),
                        created_at: self.clock.now_ms(),
                    });
                }
            }
            Err(err) => {
                let err_msg = err.to_string();
                inner
                    .store
                    .fail_detection_if_active(&todo.id, status_version, &err_msg)?;
                active_guard.disarm();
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
                        created_at: self.clock.now_ms(),
                    });
                }
            }
        }
        Ok(true)
    }

    fn clear_active_detection(
        &self,
        todo_id: &str,
        cancel: &Arc<AtomicBool>,
    ) -> Option<String> {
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

    // ------------------------------------------------------------------ 诊断审计与复盘导出（完全基于 SourceHub / SourceSession）

    pub fn audit_stats(&self) -> Result<AuditStats> {
        self.lock().store.audit_stats()
    }

    pub fn clear_audit_logs(&self) -> Result<()> {
        let inner = self.lock();
        inner.store.clear_audit_logs()?;
        // 清空审计日志时同步将推送源缓存收缩回默认 2 小时窗口，避免历史消息滞留
        let cutoff = self
            .clock
            .now_ms()
            .saturating_sub(INBOX_DEFAULT_RETENTION_MS);
        let _ = inner.store.prune_all_inbox_messages(cutoff);
        Ok(())
    }

    fn cached_self_names(&self, source_id: &str) -> Vec<String> {
        self.lock()
            .store
            .get_meta(&self_names_meta_key(source_id))
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
            .unwrap_or_default()
    }

    /// 列出近 `days` 天（1..=30）内有消息或任务的活跃会话（跨全部已注册数据源，供批量导出勾选）。
    pub fn list_audit_conversations(
        &self,
        days: u32,
        include_bots: bool,
    ) -> Result<Vec<AuditConversationSummary>> {
        let days = days.clamp(1, 30);
        let since_ms = self
            .clock
            .now_ms()
            .saturating_sub(i64::from(days) * 24 * 60 * 60 * 1000);
        let (projects, bindings, todo_counts, triage_counts, cached_convs) = {
            let inner = self.lock();
            (
                inner.store.list_projects()?,
                inner.store.list_bindings()?,
                inner.store.count_todos_by_source_cid(since_ms)?,
                inner.store.count_triage_logs_by_source_cid(since_ms)?,
                inner.store.list_conversations()?,
            )
        };

        let mut out: Vec<AuditConversationSummary> = Vec::new();
        let mut seen_keys: HashSet<(String, String)> = HashSet::new();
        let mut excluded_bot_keys: HashSet<(String, String)> = HashSet::new();

        for src in self.hub.all() {
            if let Ok(session) = src.open_for_audit() {
                if !include_bots {
                    // 记录被排除的机器人会话，防止下方回补循环重新把机器人会话带回列表
                    if let Ok(all_active) = session.active_conversations_since(since_ms, true) {
                        for item in all_active {
                            if let Ok(Some(conv)) = session.conversation(&item.conv_id) {
                                if conv.is_bot {
                                    excluded_bot_keys.insert((item.source, item.conv_id));
                                }
                            }
                        }
                    }
                }
                if let Ok(active) = session.active_conversations_since(since_ms, include_bots) {
                    drop(session);
                    for item in active {
                        let conv_type = item.kind.as_str().to_string();
                        let bound_project_names = bound_project_names_for_conv(
                            &item.source,
                            &item.conv_id,
                            &conv_type,
                            &item.peer_id,
                            &bindings,
                            &projects,
                        );
                        let key = (item.source.clone(), item.conv_id.clone());
                        let todo_count = todo_counts.get(&key).copied().unwrap_or(0);
                        let triage_count = triage_counts.get(&key).copied().unwrap_or(0);
                        seen_keys.insert(key);
                        out.push(AuditConversationSummary {
                            source: item.source,
                            cid: item.conv_id,
                            conv_type,
                            title: item.title,
                            other_uid: item.peer_id,
                            message_count: item.message_count,
                            my_message_count: item.my_message_count,
                            todo_count,
                            triage_count,
                            last_message_at: item.last_message_at,
                            bound_project_names,
                        });
                    }
                }
            }
        }

        // 兜底补充：若某些会话在应用库里有任务或分诊流水但未能从活动会话扫到，也一并展示（排除已屏蔽的机器人会话）
        let conv_by_key: HashMap<(&str, &str), &ConversationInfo> = cached_convs
            .iter()
            .map(|c| ((c.source.as_str(), c.cid.as_str()), c))
            .collect();
        let mut extra_keys: HashSet<(String, String)> = HashSet::new();
        for key in todo_counts.keys().chain(triage_counts.keys()) {
            if !seen_keys.contains(key) && !excluded_bot_keys.contains(key) {
                extra_keys.insert(key.clone());
            }
        }
        for (source, cid) in extra_keys {
            let cached = conv_by_key.get(&(source.as_str(), cid.as_str())).copied();
            let conv_type = cached.map(|c| c.conv_type.clone()).unwrap_or_else(|| {
                if source == DEFAULT_DINGTALK_SOURCE_ID && cid.contains(':') {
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
                &source,
                &cid,
                &conv_type,
                &other_uid,
                &bindings,
                &projects,
            );
            let key = (source.clone(), cid.clone());
            let todo_count = todo_counts.get(&key).copied().unwrap_or(0);
            let triage_count = triage_counts.get(&key).copied().unwrap_or(0);
            out.push(AuditConversationSummary {
                source,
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
        let mut explicit_targets: Vec<(String, String)> = Vec::new();
        for t in &input.targets {
            let s = t.source.trim();
            let c = t.cid.trim();
            if !s.is_empty() && !c.is_empty() {
                let key = (s.to_string(), c.to_string());
                if !explicit_targets.contains(&key) {
                    explicit_targets.push(key);
                }
            }
        }
        let mut cids: Vec<String> = Vec::new();
        if explicit_targets.is_empty() {
            for cid in &input.cids {
                let c = cid.trim();
                if !c.is_empty() && !cids.iter().any(|x| x == c) {
                    cids.push(c.to_string());
                }
            }
        } else {
            for (_, c) in &explicit_targets {
                if !cids.iter().any(|x| x == c) {
                    cids.push(c.clone());
                }
            }
        }
        if explicit_targets.is_empty() && cids.is_empty() {
            return Err(CoreError::msg("请至少选择一个要导出的会话"));
        }
        const MAX_EXPORT_CONVS: usize = 100;
        if explicit_targets.len() > MAX_EXPORT_CONVS || cids.len() > MAX_EXPORT_CONVS {
            return Err(CoreError::msg(format!(
                "单次最多导出 {MAX_EXPORT_CONVS} 个会话，请减少勾选数量或分批导出"
            )));
        }
        let days = input.days.clamp(1, 30);
        let until_ms = self.clock.now_ms();
        let since_ms = until_ms.saturating_sub(i64::from(days) * 24 * 60 * 60 * 1000);
        // 允许 5 分钟时钟偏差，避免服务端消息时间略超本机时钟时漏掉刚发出的回复
        let query_until_ms = until_ms.saturating_add(5 * 60 * 1000);

        let (
            settings,
            model_settings,
            model_config,
            projects,
            bindings,
            cached_convs,
            todos,
            triage_logs,
            runs,
        ) = {
            let inner = self.lock();
            let settings = inner.store.get_settings()?;
            let model_config = inner.store.get_model_config().ok();
            let model_settings = model_config
                .as_ref()
                .and_then(|cfg| {
                    cfg.effective_analyze_slot()
                        .or_else(|| cfg.effective_triage_slot())
                        .and_then(|s| cfg.resolve_slot(s))
                        .map(|(_, ms)| ms)
                })
                .unwrap_or_else(|| {
                    inner
                        .store
                        .get_model_settings()
                        .unwrap_or_else(|_| fail_closed_model_settings())
                });
            let projects = inner.store.list_projects()?;
            let bindings = inner.store.list_bindings()?;
            let cached_convs = inner.store.list_conversations()?;
            let (todos, triage_logs) = if !explicit_targets.is_empty() {
                let mut by_src: HashMap<&str, Vec<String>> = HashMap::new();
                for (s, c) in &explicit_targets {
                    by_src.entry(s.as_str()).or_default().push(c.clone());
                }
                let mut todos = Vec::new();
                let mut logs = Vec::new();
                for (s, scids) in by_src {
                    todos.extend(
                        inner
                            .store
                            .list_todos_for_source_cids_since(s, &scids, since_ms)?,
                    );
                    logs.extend(inner.store.list_triage_logs_for_source_cids(
                        s,
                        &scids,
                        since_ms,
                        query_until_ms,
                    )?);
                }
                todos.sort_by(|a, b| a.msg_time.cmp(&b.msg_time).then(a.created_at.cmp(&b.created_at)));
                logs.sort_by(|a, b| {
                    a.first_msg_time
                        .cmp(&b.first_msg_time)
                        .then(a.created_at.cmp(&b.created_at))
                });
                (todos, logs)
            } else {
                (
                    inner.store.list_todos_for_cids_since(&cids, since_ms)?,
                    inner
                        .store
                        .list_triage_logs_for_cids(&cids, since_ms, query_until_ms)?,
                )
            };
            let todo_ids: Vec<String> = todos.iter().map(|t| t.id.clone()).collect();
            let runs = inner.store.list_detection_runs_for_todo_ids(&todo_ids)?;
            (
                settings,
                model_settings,
                model_config,
                projects,
                bindings,
                cached_convs,
                todos,
                triage_logs,
                runs,
            )
        };

        let mut available_sources: HashSet<String> = HashSet::new();
        let mut raw_msgs_by_key: HashMap<(String, String), Vec<ChatMessage>> = HashMap::new();
        let mut snap_meta_by_key: HashMap<(String, String), (String, String, String)> =
            HashMap::new();
        let mut self_names: Vec<String> = Vec::new();
        let mut participant_alias_groups: Vec<Vec<String>> = Vec::new();

        for src in self.hub.all() {
            let sid = src.id().to_string();
            let src_cids: Vec<String> = if !explicit_targets.is_empty() {
                explicit_targets
                    .iter()
                    .filter(|(s, _)| s == &sid)
                    .map(|(_, c)| c.clone())
                    .collect()
            } else {
                cids.clone()
            };
            if src_cids.is_empty() {
                continue;
            }
            for name in self.cached_self_names(&sid) {
                if !self_names.contains(&name) {
                    self_names.push(name);
                }
            }
            if let Ok(session) = src.open_for_audit() {
                for name in session.me().names {
                    if !self_names.contains(&name) {
                        self_names.push(name);
                    }
                }
                let mut participant_ids: HashSet<String> = HashSet::new();
                for cid in &src_cids {
                    if let Ok(Some(conv)) = session.conversation(cid) {
                        if !conv.peer_id.is_empty() {
                            participant_ids.insert(conv.peer_id.clone());
                        }
                        snap_meta_by_key.insert(
                            (sid.clone(), cid.clone()),
                            (
                                conv.kind.as_str().to_string(),
                                conv.title.clone(),
                                conv.peer_id.clone(),
                            ),
                        );
                    }
                }
                for t in todos.iter().filter(|t| t.source == sid) {
                    participant_ids.insert(t.sender_id.clone());
                    for tm in &t.messages {
                        participant_ids.insert(tm.sender_id.clone());
                    }
                }
                for l in triage_logs.iter().filter(|l| l.source == sid) {
                    participant_ids.insert(l.sender_id.clone());
                }
                if let Ok(map) =
                    session.messages_for_convs_in_range(&src_cids, since_ms, query_until_ms)
                {
                    available_sources.insert(sid.clone());
                    for (cid, msgs) in map {
                        for m in &msgs {
                            participant_ids.insert(m.sender_id.clone());
                        }
                        if !msgs.is_empty()
                            || snap_meta_by_key.contains_key(&(sid.clone(), cid.clone()))
                        {
                            raw_msgs_by_key.insert((sid.clone(), cid), msgs);
                        }
                    }
                }
                if src.capabilities().participant_aliases {
                    participant_alias_groups.extend(session.participant_aliases(&participant_ids));
                }
                drop(session);
            }
        }

        let cached_by_key: HashMap<(&str, &str), &ConversationInfo> = cached_convs
            .iter()
            .map(|c| ((c.source.as_str(), c.cid.as_str()), c))
            .collect();
        let mut todos_by_key: HashMap<(String, String), Vec<Todo>> = HashMap::new();
        for t in todos {
            todos_by_key
                .entry((t.source.clone(), t.cid.clone()))
                .or_default()
                .push(t);
        }
        let mut triages_by_key: HashMap<(String, String), Vec<TriageLogEntry>> = HashMap::new();
        for log in triage_logs {
            triages_by_key
                .entry((log.source.clone(), log.cid.clone()))
                .or_default()
                .push(log);
        }
        let mut runs_by_todo: HashMap<String, Vec<DetectionRunEntry>> = HashMap::new();
        for r in runs {
            runs_by_todo.entry(r.todo_id.clone()).or_default().push(r);
        }

        let (primary_source_id, _) = self.primary_source_identity();
        let target_keys: Vec<(String, String)> = if !explicit_targets.is_empty() {
            explicit_targets
        } else {
            let mut keys: Vec<(String, String)> = Vec::new();
            for cid in &cids {
                let mut matched_sources: Vec<String> = Vec::new();
                for src in self.hub.all() {
                    let sid = src.id().to_string();
                    let key = (sid.clone(), cid.clone());
                    if snap_meta_by_key.contains_key(&key)
                        || raw_msgs_by_key.contains_key(&key)
                        || todos_by_key.contains_key(&key)
                        || triages_by_key.contains_key(&key)
                        || cached_by_key.contains_key(&(sid.as_str(), cid.as_str()))
                    {
                        if !matched_sources.contains(&sid) {
                            matched_sources.push(sid);
                        }
                    }
                }
                for (s, _) in todos_by_key
                    .keys()
                    .chain(triages_by_key.keys())
                    .filter(|(_, c)| c == cid)
                {
                    if !matched_sources.contains(s) {
                        matched_sources.push(s.clone());
                    }
                }
                if matched_sources.is_empty() {
                    matched_sources.push(primary_source_id.clone());
                }
                for s in matched_sources {
                    keys.push((s, cid.clone()));
                }
            }
            keys
        };

        let mut bundles: Vec<audit::AuditConversationBundle> =
            Vec::with_capacity(target_keys.len());
        for (source, cid) in target_keys {
            let key = (source.clone(), cid.clone());
            let conv_todos = todos_by_key.remove(&key).unwrap_or_default();
            let conv_triages = triages_by_key.remove(&key).unwrap_or_default();
            let mut conv_runs: HashMap<String, Vec<DetectionRunEntry>> = HashMap::new();
            for t in &conv_todos {
                if let Some(r) = runs_by_todo.remove(&t.id) {
                    conv_runs.insert(t.id.clone(), r);
                }
            }

            let (conv_type, title, other_uid) =
                if let Some((ct, title, ouid)) = snap_meta_by_key.get(&key) {
                    (ct.clone(), title.clone(), ouid.clone())
                } else if let Some(c) = cached_by_key.get(&(source.as_str(), cid.as_str())) {
                    (c.conv_type.clone(), c.title.clone(), c.other_uid.clone())
                } else if let Some(t) = conv_todos.first() {
                    (t.conv_type.clone(), t.conv_title.clone(), String::new())
                } else if let Some(l) = conv_triages.first() {
                    (l.conv_type.clone(), l.conv_title.clone(), String::new())
                } else {
                    (
                        if source == DEFAULT_DINGTALK_SOURCE_ID && cid.contains(':') {
                            "single".to_string()
                        } else {
                            "group".to_string()
                        },
                        cid.clone(),
                        String::new(),
                    )
                };

            let (bound_project_names, bound_hint) = bound_info_for_conv(
                &source,
                &cid,
                &conv_type,
                &other_uid,
                &bindings,
                &projects,
            );

            let src_snapshot_ok = available_sources.contains(&source);
            let mut messages: Vec<ChatMessage> = raw_msgs_by_key
                .remove(&key)
                .unwrap_or_default()
                .into_iter()
                .filter(|m| !m.is_system)
                .filter(|m| input.include_bots || !m.sender_is_bot)
                .filter(|m| !m.text.trim().is_empty() || !m.images.is_empty())
                .collect();

            if !src_snapshot_ok && messages.is_empty() {
                messages = fallback_messages_from_todos(&conv_todos);
            }

            let platform_label = self.hub.platform_label(&source);
            bundles.push(audit::AuditConversationBundle {
                source,
                platform_label,
                snapshot_available: src_snapshot_ok,
                cid,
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

        let any_snapshot_available = bundles.iter().any(|b| b.snapshot_available);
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
                snapshot_available: any_snapshot_available,
                focus_todo_id: None,
                self_names: &self_names,
                participant_alias_groups: &participant_alias_groups,
                settings: &settings,
                model_settings: &model_settings,
                model_config: model_config.as_ref(),
                all_projects: &projects,
            },
        );
        Ok(result)
    }

    /// 导出单个任务的完整复盘 Markdown（通过所属数据源的 `SourceSession` 拉取前后聊天流）。
    pub fn export_todo_audit_markdown(
        &self,
        input: &AuditTodoExportInput,
    ) -> Result<AuditExportResult> {
        let (settings, model_settings, model_config, projects, bindings, todo, cached_convs, runs) = {
            let inner = self.lock();
            let todo = inner
                .store
                .get_todo(&input.todo_id)?
                .ok_or_else(|| CoreError::msg("任务不存在"))?;
            let settings = inner.store.get_settings()?;
            let model_config = inner.store.get_model_config().ok();
            let model_settings = model_config
                .as_ref()
                .and_then(|cfg| {
                    cfg.effective_analyze_slot()
                        .or_else(|| cfg.effective_triage_slot())
                        .and_then(|s| cfg.resolve_slot(s))
                        .map(|(_, ms)| ms)
                })
                .unwrap_or_else(|| {
                    inner
                        .store
                        .get_model_settings()
                        .unwrap_or_else(|_| fail_closed_model_settings())
                });
            let projects = inner.store.list_projects()?;
            let bindings = inner.store.list_bindings()?;
            let cached_convs = inner.store.list_conversations()?;
            let runs = inner
                .store
                .list_detection_runs_for_todo_ids(std::slice::from_ref(&todo.id))?;
            (
                settings,
                model_settings,
                model_config,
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
        let last_msg_ts = todo
            .messages
            .iter()
            .map(|m| m.msg_time)
            .max()
            .unwrap_or(todo.msg_time)
            .max(todo.msg_time);
        const BEFORE_MS: i64 = 30 * 60 * 1000;
        const AFTER_MS: i64 = 2 * 60 * 60 * 1000;
        // 单任务导出时间窗封顶：最多向消息活动结束之后延伸 24 小时，
        // 避免数月前的旧任务今日复制/完成时把整个群数个月聊天记录全量导出导致隐私越界与 OOM。
        const MAX_POST_ACTIVITY_SPAN_MS: i64 = 24 * 60 * 60 * 1000;
        const MAX_SINGLE_TODO_HISTORY_MESSAGES: usize = 2_000;
        let max_allowed_last_ts = last_msg_ts.saturating_add(MAX_POST_ACTIVITY_SPAN_MS);
        let last_run_ts = runs.iter().map(|r| r.created_at).max().unwrap_or(0);
        let last_ts = last_msg_ts
            .max(todo.completed_at.unwrap_or(0).min(max_allowed_last_ts))
            .max(todo.copied_at.unwrap_or(0).min(max_allowed_last_ts))
            .max(last_run_ts.min(max_allowed_last_ts));

        let now = self.clock.now_ms();
        let since_ms = first_ts.saturating_sub(BEFORE_MS);
        let until_ms = last_ts.saturating_add(AFTER_MS).min(now).max(since_ms);
        let query_until_ms = until_ms.saturating_add(5 * 60 * 1000);

        let triage_logs = {
            let inner = self.lock();
            let mut logs = inner.store.list_triage_logs_for_source_cids(
                &todo.source,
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
        let mut messages: Vec<ChatMessage> = Vec::new();
        let mut self_names: Vec<String> = self.cached_self_names(&todo.source);
        let mut participant_alias_groups: Vec<Vec<String>> = Vec::new();
        let mut other_uid = cached_convs
            .iter()
            .find(|c| c.source == todo.source && c.cid == todo.cid)
            .map(|c| c.other_uid.clone())
            .unwrap_or_default();

        let _ = self.hub.with_audit_session(&todo.source, |session| {
            let fresh_self = session.me().names;
            if !fresh_self.is_empty() {
                self_names = fresh_self;
            }
            let mut participant_ids: HashSet<String> = HashSet::new();
            participant_ids.insert(todo.sender_id.clone());
            for tm in &todo.messages {
                participant_ids.insert(tm.sender_id.clone());
            }
            for l in &triage_logs {
                participant_ids.insert(l.sender_id.clone());
            }
            if let Ok(Some(conv)) = session.conversation(&todo.cid) {
                if other_uid.is_empty() {
                    other_uid = conv.peer_id.clone();
                }
                if !conv.peer_id.is_empty() {
                    participant_ids.insert(conv.peer_id);
                }
            }
            if let Ok(rows) = session.history(
                &todo.cid,
                since_ms,
                query_until_ms,
                MAX_SINGLE_TODO_HISTORY_MESSAGES,
            ) {
                snapshot_available = true;
                for m in &rows {
                    participant_ids.insert(m.sender_id.clone());
                }
                messages = rows
                    .into_iter()
                    .filter(|m| !m.is_system && !m.sender_is_bot)
                    .filter(|m| !m.text.trim().is_empty() || !m.images.is_empty())
                    .collect();
            }
            participant_alias_groups = session.participant_aliases(&participant_ids);
            Ok(())
        });

        if !snapshot_available && messages.is_empty() {
            messages = fallback_messages_from_todos(std::slice::from_ref(&todo));
        }

        let (bound_project_names, bound_hint) = bound_info_for_conv(
            &todo.source,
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
        let platform_label = self.hub.platform_label(&todo.source);
        let bundle = audit::AuditConversationBundle {
            source: todo.source.clone(),
            platform_label,
            snapshot_available,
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
                model_config: model_config.as_ref(),
                all_projects: &projects,
            },
        );
        Ok(result)
    }
}

impl PipelineHost for Service {
    fn with_store<R>(&self, f: impl FnOnce(&AppStore) -> Result<R>) -> Result<R> {
        let inner = self.lock();
        f(&inner.store)
    }

    fn with_store_and_settled<R>(
        &self,
        f: impl FnOnce(&AppStore, &mut SettledCache) -> Result<R>,
    ) -> Result<R> {
        let mut guard = self.lock();
        let inner = &mut *guard;
        f(&inner.store, &mut inner.settled)
    }

    fn signal_cancel_with_reason(&self, todo_id: &str, reason: String) {
        self.signal_cancel_with_reason_owned(todo_id, reason);
    }

    fn try_steer_active_detection(
        &self,
        store: &AppStore,
        todo_id: &str,
        inserted_msgs: &[&ChatMessage],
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
}

fn bound_project_names_for_conv(
    source: &str,
    cid: &str,
    conv_type: &str,
    other_uid: &str,
    bindings: &[Binding],
    projects: &[Project],
) -> Vec<String> {
    bound_info_for_conv(source, cid, conv_type, other_uid, bindings, projects).0
}

fn bound_info_for_conv(
    source: &str,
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
    for b in bindings
        .iter()
        .filter(|b| b.enabled && b.source == source && b.kind == kind)
    {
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

fn fallback_messages_from_todos(todos: &[Todo]) -> Vec<ChatMessage> {
    let mut out: Vec<ChatMessage> = Vec::new();
    let mut seen: HashSet<MsgRef> = HashSet::new();
    for t in todos {
        for tm in &t.messages {
            let cid = if tm.cid.is_empty() {
                t.cid.as_str()
            } else {
                tm.cid.as_str()
            };
            let msg_id = if tm.msg_id.is_empty() {
                tm.msg_key.as_str()
            } else {
                tm.msg_id.as_str()
            };
            let msg_ref = MsgRef::new(&tm.source, cid, msg_id);
            if !seen.insert(msg_ref.clone()) {
                continue;
            }
            out.push(ChatMessage {
                msg_ref,
                sender_id: tm.sender_id.clone(),
                sender_name: tm.sender_name.clone(),
                sender_is_bot: false,
                created_at: tm.msg_time,
                text: tm.content.clone(),
                reply_body: tm.effective_reply_body().to_string(),
                quote: None,
                images: tm.images.clone(),
                mentions: Mentions {
                    me: !tm.is_mine && tm.msg_key == t.msg_key && t.trigger == "mention",
                    all: !tm.is_mine && tm.msg_key == t.msg_key && t.trigger == "mention_all",
                    others: false,
                },
                is_mine: tm.is_mine,
                is_system: false,
                merge_bucket: 0,
            });
        }
    }
    out.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then(a.msg_id().cmp(b.msg_id()))
    });
    out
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
        let sender = todo.sender_id.trim().to_string();
        let has_sender = !sender.is_empty() && sender != "0";
        let mut match_ids = vec![todo.cid.clone()];
        if has_sender {
            if !match_ids.iter().any(|x| x == &sender) {
                match_ids.push(sender.clone());
            }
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
        let primary_id = if has_sender {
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
    if let Some(binding) = bindings.iter().find(|b| {
        b.source == todo.source
            && b.kind == target.kind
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
    if todo.project_ids.is_empty() {
        reason.push_str(&format!(
            "任务分析时按需查阅全量项目库并命中：{}",
            added_names.join("、")
        ));
    } else {
        reason.push_str(&format!(
            "分析时在当前项目未找到相关资料，已自动扩展全量项目库并命中：{}",
            added_names.join("、")
        ));
    }
    let _ = store.set_todo_projects(&todo.id, &merged, &primary_path, mode, &reason);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::NewTodo,
        pipeline::{
            TriageAuditParams, append_project_compatible, match_projects_by_alias,
            record_triage_audit_at, resolve_project_refs, triage,
        },
    };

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
            source: DEFAULT_DINGTALK_SOURCE_ID.into(),
            msg_key: "cid:1".into(),
            msg_id: "1".into(),
            cid: "cid".into(),
            conv_type: "group".into(),
            conv_title: "研发群".into(),
            sender_id: "42".into(),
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
            recent_context: String::new(),
        }
    }

    fn sample_chat_msg(cid: &str, mid: &str, sender_id: &str, sender_name: &str, text: &str, created_at: i64) -> ChatMessage {
        ChatMessage {
            msg_ref: MsgRef::new(DEFAULT_DINGTALK_SOURCE_ID, cid, mid),
            sender_id: sender_id.into(),
            sender_name: sender_name.into(),
            sender_is_bot: false,
            created_at,
            text: text.into(),
            reply_body: text.into(),
            quote: None,
            images: Vec::new(),
            mentions: Mentions::default(),
            is_mine: false,
            is_system: false,
            merge_bucket: 0,
        }
    }

    #[test]
    fn append_is_rejected_when_message_points_to_another_project() {
        let projects = vec![
            project("p1", "华东订单履约系统", &["华东订单"]),
            project("p2", "华南仓储调度系统", &["仓储调度"]),
        ];
        let target = todo_with_projects(vec!["p1".into()]);

        assert!(append_project_compatible(
            &target,
            "华东订单的那个字段还是不对",
            &["p1".into()],
            &projects
        ));
        assert!(!append_project_compatible(
            &target,
            "另外仓储调度的月结报表也帮我看下",
            &["p1".into()],
            &projects
        ));
        assert!(!append_project_compatible(
            &target,
            "帮我看下另一个报表",
            &["p2".into()],
            &projects
        ));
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

    #[cfg(feature = "source-dingtalk")]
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
                source: DEFAULT_DINGTALK_SOURCE_ID.into(),
                msg_key: "cid:1".into(),
                msg_id: "1".into(),
                cid: "cid".into(),
                conv_type: "single".into(),
                conv_title: "张三".into(),
                sender_id: "42".into(),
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
                recent_context: String::new(),
                usage: None,
                usage_model: String::new(),
            })
            .unwrap()
            .unwrap();
        let detecting = inner.store.take_next_pending().unwrap().unwrap();
        assert_eq!(detecting.id, created.id);
        assert_eq!(detecting.status, "detecting");
        let v0 = inner.store.todo_status_version(&created.id).unwrap();

        let dup_batch = ingest::MessageBatch::from_single(sample_chat_msg(
            "cid",
            "1",
            "42",
            "张三",
            "下单接口报 500",
            2_000,
        ));
        let requeued_dup =
            triage::append_and_steer_or_requeue(&svc, &inner.store, &created.id, &dup_batch, true)
                .unwrap();
        assert!(!requeued_dup);
        let after_dup = inner.store.get_todo(&created.id).unwrap().unwrap();
        assert_eq!(after_dup.status, "detecting");
        assert_eq!(inner.store.todo_status_version(&created.id).unwrap(), v0);

        let mut mixed_batch = ingest::MessageBatch::from_single(sample_chat_msg(
            "cid",
            "2",
            "42",
            "张三",
            "补充堆栈信息",
            3_000,
        ));
        mixed_batch.messages.push(sample_chat_msg(
            "cid",
            "1",
            "42",
            "张三",
            "下单接口报 500",
            2_000,
        ));
        let requeued_mixed =
            triage::append_and_steer_or_requeue(&svc, &inner.store, &created.id, &mixed_batch, true)
                .unwrap();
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
        let batch = ingest::MessageBatch::from_single(sample_chat_msg(
            "c1", "99", "10", "张三", "已修复", 2_000,
        ));
        record_triage_audit_at(
            TriageAuditParams {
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
            },
            2_100,
        );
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
        let batch = ingest::MessageBatch::from_single(sample_chat_msg(
            "c_priv",
            "55",
            "42",
            "李四",
            "帮我查一下接口报错",
            5_000,
        ));
        let decision = builtin::TriageDecision {
            action: "create".into(),
            target_task_id: None,
            intent: "bug".into(),
            title: "接口报错".into(),
            project_ids: vec!["p_secret".into()],
            need_fallback: false,
            needs_context: false,
            context_summary: String::new(),
            routing_mode: "fallback".into(),
            routing_reason: "模型尝试跨项目".into(),
        };
        let applied = triage::apply_triage_decision(
            &svc,
            &inner.store,
            5_100,
            std::slice::from_ref(&bound_proj),
            &all_projects,
            false,
            true,
            &batch,
            "single",
            "李四",
            "direct",
            "",
            false,
            &[],
            decision,
            &[],
            "",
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
