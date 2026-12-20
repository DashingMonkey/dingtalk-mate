//! 面向 RPC 的用例编排：钉钉本地 SQLite 只读采集、项目库、多对多关联、两阶段 AI 路由与只读分析。

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    builtin::{self, DetectionResult},
    dingtalk::{
        account, crypto,
        snapshot::{MAX_MESSAGES_PER_SCAN, ParsedMessage, Snapshot, build_snapshot},
    },
    error::{CoreError, Result},
    ingest,
    model::{
        Binding, BindingInput, Bootstrap, ConversationInfo, FIXED_MAX_ROUNDS, ModelInfo,
        ModelProbe, ModelProbeInput, ModelSaveInput, ModelSettings, NewTodo, Project, ProjectInput,
        RemoteModelInfo, Settings, SourceStatus, Todo, ToolTraceEntry, now_ms,
    },
    secrets::{MODEL_API_KEY, SecretVault},
    store::{AppStore, PrecedingMessage},
};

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

/// 当前正在进行的分析任务及其停止信号。
struct ActiveDetection {
    todo_id: String,
    cancel: Arc<AtomicBool>,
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
    poll_lock: Mutex<()>,
    active_detection: Mutex<Option<ActiveDetection>>,
    inner: Mutex<Inner>,
}

impl Service {
    pub fn new(data_dir: &Path, app_version: &str) -> Result<Self> {
        fs::create_dir_all(data_dir)?;
        let snapshots_dir = data_dir.join("snapshots");
        fs::create_dir_all(&snapshots_dir)?;
        // 启动时无条件清理异常退出/强杀可能残留的历史明文快照（即使当前处于暂停监听状态）
        cleanup_snapshots_in_dir(&snapshots_dir, None);
        let store = AppStore::open(&data_dir.join("dingtalkmate.db"))?;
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
            poll_lock: Mutex::new(()),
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

    fn resolve_account(&self, inner: &mut Inner, settings: &Settings) -> Result<ResolvedAccount> {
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

        if let Some(existing) = &inner.resolved {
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
        inner
            .store
            .set_meta("resolved_account", &serde_json::to_string(&resolved)?)?;
        inner.resolved = Some(resolved.clone());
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
        let mut settings = stored;
        if let Some(preset) = input.preset_id.filter(|s| !s.trim().is_empty()) {
            settings.preset_id = preset;
        }
        if let Some(url) = input
            .base_url
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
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
        let key = match input
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(k) => k.to_string(),
            None => self
                .vault
                .get(MODEL_API_KEY)
                .ok()
                .flatten()
                .unwrap_or_default(),
        };
        builtin::probe_model(&settings, &key)
    }

    pub fn fetch_remote_models(&self, input: ModelProbeInput) -> Result<Vec<RemoteModelInfo>> {
        let stored = self.lock().store.get_model_settings().unwrap_or_default();
        let base_url = input
            .base_url
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or(stored.base_url);
        let key = match input
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(k) => k.to_string(),
            None => self
                .vault
                .get(MODEL_API_KEY)
                .ok()
                .flatten()
                .unwrap_or_default(),
        };
        builtin::fetch_models(&base_url, &key)
    }

    pub fn reset_cursor(&self) -> Result<SourceStatus> {
        let mut inner = self.lock();
        let now = now_ms();
        inner.store.set_meta("cursor_ms", &now.to_string())?;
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

    /// 判断当前是否具备开始监听/分析的条件：至少有一个项目资产，且 AI 引擎可用（或演示模式）。
    /// 返回 None 表示就绪；Some(reason) 表示暂停监听的原因。
    fn listening_block_reason(&self, inner: &Inner) -> Option<String> {
        let has_projects = inner
            .store
            .list_projects()
            .map(|list| !list.is_empty())
            .unwrap_or(false);
        let settings = inner.store.get_settings().unwrap_or_default();
        let model = inner.store.get_model_settings().unwrap_or_default();
        let base_url = model.base_url.trim();
        let is_local = base_url.contains("127.0.0.1") || base_url.contains("localhost");
        let ai_ready = settings.demo_mode
            || (!base_url.is_empty()
                && !model.model.trim().is_empty()
                && (is_local || self.vault.has(MODEL_API_KEY)));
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
        {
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
            if inner.source.paused || inner.source.pause_reason.is_some() {
                inner.source.paused = false;
                inner.source.pause_reason = None;
                // 恢复监听立即落盘，避免指纹未变化提前返回时持久化状态仍停留在“已暂停”。
                self.save_source(&mut inner)?;
            }
        }

        // 阶段 1：短持锁读取配置、解析账号与检查文件指纹
        let (settings, resolved, fingerprint) = {
            let mut inner = self.lock();
            let settings = inner.store.get_settings()?;
            inner.settings = settings.clone();
            let resolved = match self.resolve_account(&mut inner, &settings) {
                Ok(r) => r,
                Err(err) => {
                    inner.source.configured = !settings.dingtalk_dir.is_empty();
                    inner.source.ok = false;
                    inner.source.error = Some(err.to_string());
                    let _ = self.save_source(&mut inner);
                    return Err(err);
                }
            };
            let db_path = resolved.dir.join("DBFiles").join("dingtalk.db");
            inner.source.configured = true;
            inner.source.dir = Some(resolved.dir.to_string_lossy().to_string());
            inner.source.version = Some(resolved.version.clone());
            inner.source.uid = Some(resolved.uid.clone());

            let fingerprint = format!("{}|{}", crypto::fingerprint_source(&db_path), resolved.uid);
            let stored = inner.store.get_meta("source_fingerprint")?;
            if !force
                && !inner.has_deferred_batches
                && stored.as_deref() == Some(fingerprint.as_str())
            {
                return Ok(false);
            }
            (settings, resolved, fingerprint)
        };

        // 阶段 2：无锁解密并打开本地钉钉只读快照，避免 IO 阻塞界面 RPC。
        // 先清理历史残留临时库；本轮快照由 RAII guard 托管，任何 `?` 提前返回或 panic
        // 都会在 Snapshot 连接释放后删除明文文件与边车文件。
        self.cleanup_snapshots(None);
        let info = build_snapshot(&resolved.dir, &resolved.uid, &self.snapshots_dir)?;
        let snapshot_guard = SnapshotGuard::new(info.path.clone());
        let my_uid = resolved.uid.parse::<i64>().unwrap_or(0);
        let snapshot = Snapshot::open(&info.path, my_uid)?;
        let conversations = snapshot.conversations_info();
        let (message_count, latest_message_at) = snapshot.stats();
        let mut new_count = 0usize;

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

            // 阶段 2.5：过滤已落库/已忽略消息（同步补图与前文回补），并按 (cid, sender_id) 在 15s 间隔且总跨度 <= 30s 内合批
            let mut events: Vec<PollEvent> = Vec::new();
            let mut open_batches: HashMap<(String, i64), usize> = HashMap::new();
            let mut max_settled_ms = start_cursor;
            {
                let mut inner = self.lock();
                for message in &messages {
                    let msg_key = format!("{}:{}", message.cid, message.mid);
                    if inner.store.has_msg_key(&msg_key)? {
                        // 旧版本未保存图片的消息：重扫到时补齐，并让 reviewing/failed 任务自动用截图重新分析
                        if !message.images.is_empty() {
                            let _ = inner
                                .store
                                .backfill_message_images(&msg_key, &message.images)?;
                        }
                        // 旧任务补齐「我主动发起」的前文：只对任务的触发消息，且时间线尚无更早本人消息时回补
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
                                    let prior = snapshot
                                        .conversation_history(
                                            &message.cid,
                                            message.created_at - ingest::SELF_CONTEXT_WINDOW_MS,
                                            message.created_at,
                                            60,
                                        )
                                        .unwrap_or_default();
                                    let preceding = preceding_for_store(
                                        ingest::preceding_self_messages(&prior, message),
                                    );
                                    if !preceding.is_empty() {
                                        let added = inner
                                            .store
                                            .backfill_preceding_messages(&task_id, &preceding)?;
                                        if added > 0 {
                                            new_count += added;
                                        }
                                    }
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
                            if message.created_at.saturating_sub(b.last_time)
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

            let mut earliest_deferred_ms: Option<i64> = None;

            for event in events {
                match event {
                    PollEvent::Mine(message) => {
                        let msg_key = format!("{}:{}", message.cid, message.mid);
                        let mut inner = self.lock();
                        if !message.is_system
                            && (!message.text.trim().is_empty() || !message.images.is_empty())
                        {
                            if let Some(active) =
                                inner.store.latest_unfinished_todo_in_conv(&message.cid)?
                            {
                                // 仅把任务创建之后的本人消息追加到时间线；更早的消息由新建任务时按发起前文统一补齐
                                if message.created_at >= active.msg_time {
                                    let _ = inner.store.append_task_message_with_images(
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
                                    );
                                    new_count += 1;
                                }
                            }
                        }
                        inner.mark_settled(msg_key);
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

                        // 阶段 2.8：纯规则快速通道（引用回复强绑定 / 门禁 / 单聊未审阅快速归并）
                        enum FastPath {
                            Handled(bool),
                            NeedsTriage {
                                cand: ingest::IncomingCandidate,
                                has_active: bool,
                                unfinished: Vec<Todo>,
                                recent_closed: Vec<Todo>,
                            },
                        }

                        let fast = {
                            let mut inner = self.lock();
                            // 1) 钉钉原生引用强绑定
                            let quote_handled = if let Some(qmid) = batch.quote_mid {
                                if let Some(quoted_todo) =
                                    inner.store.find_todo_by_msg_id(&batch.cid, qmid)?
                                {
                                    let is_unfinished = matches!(
                                        quoted_todo.status.as_str(),
                                        "pending" | "detecting" | "reviewing" | "failed" | "stopped"
                                    );
                                    if is_unfinished && settings.auto_merge_followups {
                                        Self::append_batch_to_todo(
                                            &inner.store,
                                            &quoted_todo.id,
                                            &batch,
                                            true,
                                        )?;
                                        settle_batch(&mut inner, &batch);
                                        Some(true)
                                    } else if quoted_todo.status == "done"
                                        && batch.images.is_empty()
                                        && ingest::is_closing_remark(&batch.combined_text)
                                    {
                                        Self::append_batch_to_closed_todo(
                                            &inner.store,
                                            &quoted_todo.id,
                                            &batch,
                                        )?;
                                        settle_batch(&mut inner, &batch);
                                        Some(false)
                                    } else if quoted_todo.status == "voided" && !batch.mentions_me {
                                        settle_batch(&mut inner, &batch);
                                        Some(false)
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            };

                            if let Some(changed) = quote_handled {
                                FastPath::Handled(changed)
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
                                        settle_batch(&mut inner, &batch);
                                        FastPath::Handled(false)
                                    }
                                    Some(cand) => {
                                        if matches!(cand.trigger.as_str(), "direct")
                                            && settings.auto_merge_followups
                                            && active_in_conv.as_ref().is_some_and(|a| {
                                                ingest::should_fast_merge_direct(
                                                    &batch, a, &projects,
                                                )
                                            })
                                        {
                                            let active_id =
                                                active_in_conv.as_ref().unwrap().id.clone();
                                            Self::append_batch_to_todo(
                                                &inner.store,
                                                &active_id,
                                                &batch,
                                                true,
                                            )?;
                                            settle_batch(&mut inner, &batch);
                                            FastPath::Handled(true)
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
                                            FastPath::NeedsTriage {
                                                cand,
                                                has_active: active_in_conv.is_some(),
                                                unfinished,
                                                recent_closed,
                                            }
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
                            FastPath::NeedsTriage {
                                cand,
                                has_active,
                                unfinished,
                                recent_closed,
                            } => (cand, has_active, unfinished, recent_closed),
                        };

                        // 阶段 2.9：从只读 Snapshot 拉取该会话近 15 分钟最多 24 条前置原始消息（零 AI 成本）
                        const RECENT_LOOKBACK_LIMIT: usize = 24;
                        let recent_raw = snapshot
                            .recent_messages_in_conv(
                                &batch.cid,
                                batch.first_time.saturating_sub(1),
                                ingest::SESSION_GAP_MS,
                                RECENT_LOOKBACK_LIMIT,
                            )
                            .unwrap_or_default();
                        let reached_limit = recent_raw.len() >= RECENT_LOOKBACK_LIMIT;
                        let is_outbound_reply = ingest::is_outbound_initiated_reply(
                            &conv.conv_type,
                            batch.first_time,
                            batch.quote_mid,
                            &recent_raw,
                            reached_limit,
                            has_active,
                        );

                        // 纯规则：单聊由我方主动发起，且对方回复仅为普通回答/进度同步 → 直接忽略
                        if is_outbound_reply
                            && conv.conv_type == "single"
                            && batch.images.is_empty()
                            && ingest::is_likely_outbound_answer_only(&batch.combined_text)
                        {
                            let mut inner = self.lock();
                            settle_batch(&mut inner, &batch);
                            max_settled_ms = max_settled_ms.max(batch.last_time);
                            continue;
                        }

                        // 纯规则：终态冷却窗（刚 done 后的收尾客套 / 刚 voided 后的同人延续消息）
                        if let Some(latest_closed) = recent_closed.first() {
                            if latest_closed.status == "done"
                                && batch.images.is_empty()
                                && now >= latest_closed.updated_at
                                && now - latest_closed.updated_at <= ingest::DONE_COOLDOWN_MS
                                && batch.first_time >= latest_closed.msg_time
                                && batch.first_time
                                    >= latest_closed
                                        .updated_at
                                        .saturating_sub(ingest::CLOCK_SKEW_TOLERANCE_MS)
                                && ingest::is_closing_remark(&batch.combined_text)
                            {
                                let mut inner = self.lock();
                                let _ = Self::append_batch_to_closed_todo(
                                    &inner.store,
                                    &latest_closed.id,
                                    &batch,
                                );
                                settle_batch(&mut inner, &batch);
                                max_settled_ms = max_settled_ms.max(batch.last_time);
                                continue;
                            }
                            if latest_closed.status == "voided"
                                && ingest::should_block_by_voided_cooldown(
                                    &batch,
                                    &conv.conv_type,
                                    latest_closed,
                                    &projects,
                                    now,
                                )
                            {
                                let mut inner = self.lock();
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
                            now_ms: now,
                            history: &history,
                            images: &batch.images,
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
                        let decision = if settings.demo_mode {
                            if settings.filter_chitchat
                                && batch.images.is_empty()
                                && builtin::is_obvious_chitchat(&batch.combined_text)
                            {
                                builtin::TriageDecision {
                                    action: "ignore".into(),
                                    target_task_id: None,
                                    intent: "chitchat".into(),
                                    title: format!("{} 确认收到（已过滤）", batch.sender_name),
                                    project_ids: vec![],
                                    need_fallback: false,
                                    context_summary: String::new(),
                                    routing_mode: "bound".into(),
                                    routing_reason: "识别为礼貌确认/寒暄消息，无需创建待办"
                                        .into(),
                                }
                            } else {
                                builtin::heuristic_triage(&triage_ctx)
                            }
                        } else {
                            builtin::triage_message(&model_settings, &api_key, &triage_ctx)
                        };

                        // 阶段 4：短持锁落库分诊结果
                        let applied = {
                            let mut inner = self.lock();
                            let res = self.apply_triage_decision(
                                &inner.store,
                                &cand.bound_projects,
                                &projects,
                                &batch,
                                &conv.conv_type,
                                &conv.title,
                                &cand.trigger,
                                &cand.hint,
                                is_outbound_reply,
                                &recent_closed,
                                decision,
                                &preceding,
                            )?;
                            settle_batch(&mut inner, &batch);
                            res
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
                match earliest_deferred_ms {
                    Some(deferred_ms) => {
                        inner.has_deferred_batches = true;
                        if deferred_ms > start_cursor {
                            inner
                                .store
                                .set_meta("cursor_ms", &deferred_ms.to_string())?;
                        }
                    }
                    None => {
                        inner.has_deferred_batches = false;
                        if max_settled_ms > start_cursor {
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
        drop(snapshot_guard);
        Ok(new_count > 0)
    }

    fn append_batch_to_todo(
        store: &AppStore,
        task_id: &str,
        batch: &ingest::MessageBatch,
        requeue_last: bool,
    ) -> Result<()> {
        let total = batch.messages.len();
        for (idx, m) in batch.messages.iter().enumerate() {
            let msg_key = format!("{}:{}", m.cid, m.mid);
            let sender_name = if m.sender_name.is_empty() {
                batch.sender_name.as_str()
            } else {
                m.sender_name.as_str()
            };
            let requeue = requeue_last && idx + 1 == total;
            store.append_task_message_with_images(
                task_id,
                &msg_key,
                m.sender_id,
                sender_name,
                false,
                &m.text,
                m.created_at,
                true,
                requeue,
                &m.images,
            )?;
        }
        Ok(())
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

    #[allow(clippy::too_many_arguments)]
    fn apply_triage_decision(
        &self,
        store: &AppStore,
        bound_projects: &[Project],
        all_projects: &[Project],
        batch: &ingest::MessageBatch,
        conv_type: &str,
        conv_title: &str,
        trigger: &str,
        custom_prompt: &str,
        is_outbound_reply: bool,
        recent_closed: &[Todo],
        decision: builtin::TriageDecision,
        preceding: &[PrecedingMessage],
    ) -> Result<bool> {
        if decision.action == "append" {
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
                        && append_project_compatible(
                            &target,
                            &batch.combined_text,
                            &decision_project_ids,
                            all_projects,
                        )
                    {
                        Self::append_batch_to_todo(store, target_id, batch, true)?;
                        return Ok(true);
                    }
                }
            }
        }

        if decision.action == "ignore_closed" {
            if let Some(closed) = recent_closed.first().filter(|t| t.status == "done") {
                let _ = Self::append_batch_to_closed_todo(store, &closed.id, batch);
            }
            return Ok(false);
        }

        // 我方发起对话后的对方普通回复，直接静默忽略，不在「已过滤」列表产生噪音
        if decision.action == "ignore" && is_outbound_reply {
            return Ok(false);
        }

        // 群内未 @我 的后续讨论（trigger == "followup"）只允许归并，绝不允许反向新建任务
        if trigger == "followup" {
            return Ok(false);
        }

        // 校验并归一化模型返回的 project_ids（支持精确 ID 或名称/别名容错映射）
        let mut valid_project_ids = resolve_project_refs(&decision.project_ids, all_projects);
        // 消息中明确提到项目名/别名时优先采用（例如模型误把新问题归并到旧任务时，纠正到新项目）
        let local_hits = match_projects_by_alias(&batch.combined_text, all_projects);
        if !local_hits.is_empty() {
            let overlaps_local = valid_project_ids.iter().any(|pid| local_hits.contains(pid));
            if valid_project_ids.is_empty() || !overlaps_local {
                valid_project_ids = local_hits;
            }
        }
        let explicit_unassigned = decision.routing_mode == "unassigned";
        if valid_project_ids.is_empty() && !explicit_unassigned {
            for p in bound_projects {
                if !valid_project_ids.contains(&p.id) {
                    valid_project_ids.push(p.id.clone());
                }
            }
        }

        // 根据实际选中的项目计算路由模式，避免模型自报的 routingMode 与真实结果不一致
        let bound_ids: Vec<&str> = bound_projects.iter().map(|p| p.id.as_str()).collect();
        let (routing_mode, routing_reason) = if decision.action == "ignore" {
            (
                decision.routing_mode.clone(),
                decision.routing_reason.clone(),
            )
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
            (mode.to_string(), decision.routing_reason.clone())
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
        };

        let Some(inserted) = store.insert_todo_with_first_message(
            &new_todo,
            &first_msg.text,
            &first_msg.images,
        )? else {
            return Ok(false);
        };
        // 把触发消息之前「我主动发起」的消息并入时间线，让对话完整、分析与分诊也能看到我方问题
        if !preceding.is_empty() {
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
        if decision.action == "ignore" {
            store.ignore_todo(&inserted.id, Some(&decision.routing_reason))?;
        } else if inserted.project_ids.is_empty() {
            // 没有匹配到任何项目：先置为 stopped，不空跑分析，等用户手动选择项目后重新分析
            store.stop_todo(&inserted.id)?;
        }
        Ok(true)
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
        self.lock().store.recheck_todo(id)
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
        if let Ok(slot) = self.active_detection.lock() {
            if let Some(active) = slot.as_ref() {
                if active.todo_id == todo_id {
                    active.cancel.store(true, Ordering::SeqCst);
                }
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
        Ok(binding_candidates_for(&inner.store, &todo, &all_projects))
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
        let candidates = binding_candidates_for(&inner.store, &todo, &all_projects);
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
        let target = binding_target_for(&todo);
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
        let (todo, status_version, settings, model_settings, target_projects, all_projects, cancel) = {
            let inner = self.lock();
            // 未添加项目或未配置 AI 时，不消费 pending 队列（保留待配置完成后再分析）
            if self.listening_block_reason(&inner).is_some() {
                return Ok(false);
            }
            let Some(todo) = inner.store.take_next_pending()? else {
                return Ok(false);
            };
            let status_version = inner.store.todo_status_version(&todo.id)?;
            let settings = inner.store.get_settings()?;
            let model_settings = inner.store.get_model_settings()?;
            let all_projects = inner.store.list_projects()?;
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
            let cancel = Arc::new(AtomicBool::new(false));
            if let Ok(mut slot) = self.active_detection.lock() {
                *slot = Some(ActiveDetection {
                    todo_id: todo.id.clone(),
                    cancel: cancel.clone(),
                });
            }
            (
                todo,
                status_version,
                settings,
                model_settings,
                matched,
                all_projects,
                cancel,
            )
        };

        let started = std::time::Instant::now();
        let result = match self.vault.get(MODEL_API_KEY) {
            Ok(api_key) => {
                let api_key = api_key.unwrap_or_default();
                if settings.demo_mode {
                    if wait_cancellable(std::time::Duration::from_millis(450), &cancel) {
                        Ok(builtin::demo_result(&todo, &target_projects))
                    } else {
                        Err(CoreError::cancelled())
                    }
                } else {
                    builtin::run_detection(
                        &model_settings,
                        &api_key,
                        &todo,
                        &target_projects,
                        &all_projects,
                        settings.fallback_all_projects,
                        &cancel,
                    )
                }
            }
            Err(err) => Err(err),
        };
        let duration_ms = started.elapsed().as_millis() as i64;
        self.clear_active_detection(&todo.id, &cancel);
        let inner = self.lock();
        match result {
            Ok(DetectionResult {
                report_md,
                reply_draft,
                sql_snippet,
                tool_trace,
                expanded,
            }) => {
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
                    apply_escalation_update(&inner.store, &todo, &tool_trace, &all_projects);
                }
            }
            Err(err) if err.is_cancelled() => {
                let _ = inner
                    .store
                    .stop_detection_if_active(&todo.id, status_version);
            }
            Err(err) => {
                inner.store.fail_detection_if_active(
                    &todo.id,
                    status_version,
                    &err.to_string(),
                )?;
            }
        }
        Ok(true)
    }

    fn clear_active_detection(&self, todo_id: &str, cancel: &Arc<AtomicBool>) {
        if let Ok(mut slot) = self.active_detection.lock() {
            let same = slot
                .as_ref()
                .map(|active| active.todo_id == todo_id && Arc::ptr_eq(&active.cancel, cancel))
                .unwrap_or(false);
            if same {
                *slot = None;
            }
        }
    }

    // ------------------------------------------------------------------ demo data
    pub fn seed_demo(&self) -> Result<()> {
        let inner = self.lock();
        let now = now_ms();

        // 若还没有项目，先创建示例项目与多对多关联
        let projects = if inner.store.list_projects()?.is_empty() {
            let p1 = inner.store.save_project(&ProjectInput {
                id: None,
                name: "订单结算中心".into(),
                aliases: vec!["OMS".into(), "订单系统".into(), "结算中心".into()],
                path: "D:/work/oms-settlement-service".into(),
                notes: "SpringBoot + MyBatis，线上主版本 release/2.4，Mapper 在 resources/mapper/"
                    .into(),
            })?;
            let p2 = inner.store.save_project(&ProjectInput {
                id: None,
                name: "ERP 管理后台前端".into(),
                aliases: vec!["ERP前端".into(), "后台页面".into(), "运营端".into()],
                path: "D:/work/erp-admin-web".into(),
                notes: "Vue 3 + ElementPlus，包含客户看板、对账单、入库单页面".into(),
            })?;
            let p3 = inner.store.save_project(&ProjectInput {
                id: None,
                name: "WMS 仓储物流系统".into(),
                aliases: vec!["WMS".into(), "仓储".into(), "盘点".into()],
                path: "D:/work/wms-inventory-service".into(),
                notes: "Java + PostgreSQL，盘点差异 SQL 在 mapper/InventoryCheckMapper.xml".into(),
            })?;
            let _ = inner.store.save_binding(&BindingInput {
                id: None,
                kind: "group".into(),
                target_id: "demo-group-hd".into(),
                target_name: "华东大区实施支持群".into(),
                project_ids: vec![p1.id.clone(), p2.id.clone()],
                hint: "本群客户使用 release/2.4 分支，回复尽量简洁方便实施转述".into(),
                enabled: true,
            });
            let _ = inner.store.save_binding(&BindingInput {
                id: None,
                kind: "direct".into(),
                target_id: "demo-user-wanglei".into(),
                target_name: "王磊（实施）".into(),
                project_ids: vec![p1.id.clone(), p2.id.clone()],
                hint: "常排查订单结算与页面字段问题".into(),
                enabled: true,
            });
            vec![p1, p2, p3]
        } else {
            inner.store.list_projects()?
        };

        let p_oms = projects.first().cloned();
        let p_web = projects.get(1).cloned().or_else(|| p_oms.clone());
        let p_wms = projects.get(2).cloned().or_else(|| p_oms.clone());

        if let Some(p) = &p_oms {
            if let Some(t1) = inner.store.insert_todo_if_new(&NewTodo {
                msg_key: format!("demo:{}", Uuid::new_v4()),
                msg_id: now,
                cid: "demo-user-wanglei".into(),
                conv_type: "single".into(),
                conv_title: "王磊（实施）".into(),
                sender_id: 1001,
                sender_name: "王磊（实施）".into(),
                title: "未选优惠券提交结算触发空指针异常".into(),
                intent: "bug".into(),
                project_path: p.path.clone(),
                project_ids: vec![p.id.clone()],
                routing_mode: "bound".into(),
                images: Vec::new(),
                routing_reason: format!("命中联系人「王磊（实施）」关联项目：{}", p.name),
                content: "哥，华东客户反馈下单页面不选优惠券直接点结算会报 500，日志里是 NPE，帮忙看下这是不是 bug？".into(),
                msg_time: now - 4 * 60 * 1000,
                trigger: "direct".into(),
                created_at: now - 4 * 60 * 1000,
                custom_prompt: "重点关注 release/2.4 分支".into(),
                context_summary: String::new(),
            })? {
                let _ = inner.store.append_task_message(
                    &t1.id,
                    &format!("demo:{}", Uuid::new_v4()),
                    0,
                    "我",
                    true,
                    "收到，是今天刚升的 2.4 环境吗？",
                    now - 3 * 60 * 1000,
                    true,
                    false,
                );
                let _ = inner.store.append_task_message(
                    &t1.id,
                    &format!("demo:{}", Uuid::new_v4()),
                    1001,
                    "王磊（实施）",
                    false,
                    "对的，华东 2.4，复现必现。",
                    now - 2 * 60 * 1000,
                    true,
                    false,
                );
                inner.store.finish_detection(
                    &t1.id,
                    "- **根因定位**：`PriceCalculator.java:84` 在 `applyCoupon()` 中未对 `order.getCoupon()` 做 null 判断，未选优惠券时直接调用 `getDiscountRate()` 触发空指针。\n- **影响范围**：仅影响 `release/2.4` 普通订单结算接口。",
                    "确认是 Bug。结算计算里没判断优惠券为空，直接取了 coupon.getDiscountRate() 导致空指针（PriceCalculator.java 第 84 行）。我今天发个热修复补上判空。",
                    None,
                    &[ToolTraceEntry {
                        tool: "git_grep".into(),
                        project: p.name.clone(),
                        args: "{\"ref\":\"release/2.4\",\"pattern\":\"getDiscountRate\"}".into(),
                        result_summary: "命中 PriceCalculator.java:84".into(),
                    }],
                    3200,
                )?;
            }
        }

        if let (Some(pw), Some(po)) = (&p_web, &p_oms) {
            if let Some(t2) = inner.store.insert_todo_if_new(&NewTodo {
                msg_key: format!("demo:{}", Uuid::new_v4()),
                msg_id: now + 1,
                cid: "demo-group-hd".into(),
                conv_type: "group".into(),
                conv_title: "华东大区实施支持群".into(),
                sender_id: 1002,
                sender_name: "陈芳（实施）".into(),
                title: "客户看板「核销滞留额」字段来源与业务含义".into(),
                intent: "field".into(),
                project_path: pw.path.clone(),
                project_ids: vec![pw.id.clone(), po.id.clone()],
                routing_mode: "bound".into(),
                images: Vec::new(),
                routing_reason: format!("跨项目联动定位：{} + {}", pw.name, po.name),
                content: "@我 请教下客户看板里“核销滞留额”这个字段是从哪算出来的、具体有什么用？"
                    .into(),
                msg_time: now - 16 * 60 * 1000,
                trigger: "mention".into(),
                created_at: now - 16 * 60 * 1000,
                custom_prompt: String::new(),
                context_summary: String::new(),
            })? {
                inner.store.finish_detection(
                    &t2.id,
                    "- **前后端链路**：前端 `CustomerBoard.vue:156` 绑定 `pendingWriteOffAmt` → 后端 `ArSummaryService.java:211` 聚合计算。\n- **计算口径**：`SUM(invoice.tax_included_amt) - SUM(writeoff.confirmed_amt)`。",
                    "「核销滞留额」对应后端 `pendingWriteOffAmt`，口径是【已开票金额 - 已核销回款金额】，用来给财务看还有多少已开票但尚未冲账的挂账余额。",
                    None,
                    &[ToolTraceEntry {
                        tool: "search_code".into(),
                        project: pw.name.clone(),
                        args: "{\"pattern\":\"核销滞留额\"}".into(),
                        result_summary: "命中 CustomerBoard.vue:156 (pendingWriteOffAmt)".into(),
                    }],
                    4100,
                )?;
            }
        }

        if let Some(p) = &p_wms {
            if let Some(t3) = inner.store.insert_todo_if_new(&NewTodo {
                msg_key: format!("demo:{}", Uuid::new_v4()),
                msg_id: now + 2,
                cid: "demo-user-zhaomin".into(),
                conv_type: "single".into(),
                conv_title: "赵敏（测试）".into(),
                sender_id: 1003,
                sender_name: "赵敏（测试）".into(),
                title: "提取 WMS 仓库盘点差异统计 SQL".into(),
                intent: "sql".into(),
                project_path: p.path.clone(),
                project_ids: vec![p.id.clone()],
                routing_mode: "fallback".into(),
                images: Vec::new(),
                routing_reason: format!("该联系人未绑定 WMS，已触发全量项目兜底命中：{}", p.name),
                content: "能不能把 WMS 仓库盘点差异统计的 SQL 发我一份？我要核对月底测试数据。"
                    .into(),
                msg_time: now - 32 * 60 * 1000,
                trigger: "direct".into(),
                created_at: now - 32 * 60 * 1000,
                custom_prompt: String::new(),
                context_summary: String::new(),
            })? {
                inner.store.finish_detection(
                    &t3.id,
                    "- **SQL 来源**：提取自 `mapper/InventoryCheckMapper.xml:74`，已将动态条件展开为可直接执行的标准 SQL。",
                    "在 WMS 项目的 InventoryCheckMapper.xml 找到了盘点差异统计 SQL，直接替换月份参数就能跑：",
                    Some("SELECT\n  w.warehouse_name,\n  i.sku_code,\n  c.book_qty,\n  c.actual_qty,\n  (c.actual_qty - c.book_qty) AS diff_qty\nFROM t_wms_inventory_check c\nJOIN t_wms_warehouse w ON w.id = c.warehouse_id\nJOIN t_wms_sku i ON i.id = c.sku_id\nWHERE c.check_month = '2026-12'\n  AND c.actual_qty <> c.book_qty\nORDER BY ABS(c.actual_qty - c.book_qty) DESC;"),
                    &[ToolTraceEntry {
                        tool: "search_sql".into(),
                        project: p.name.clone(),
                        args: "{\"pattern\":\"inventory_check\"}".into(),
                        result_summary: "命中 mapper/InventoryCheckMapper.xml:74".into(),
                    }],
                    2900,
                )?;
            }
        }

        Ok(())
    }

    pub fn list_conversations(&self) -> Result<Vec<ConversationInfo>> {
        self.lock().store.list_conversations()
    }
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

/// 按项目名/别名在消息文本中做本地命中（用于纠正路由与校验归并）。
fn match_projects_by_alias(content: &str, all_projects: &[Project]) -> Vec<String> {
    let lower = content.to_lowercase();
    all_projects
        .iter()
        .filter(|p| {
            let name = p.name.trim().to_lowercase();
            (!name.is_empty() && lower.contains(&name))
                || p.aliases.iter().any(|a| {
                    let alias = a.trim().to_lowercase();
                    !alias.is_empty() && lower.contains(&alias)
                })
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

/// 可被终止信号打断的等待，返回 false 表示等待期间收到终止请求。
fn wait_cancellable(duration: std::time::Duration, cancel: &AtomicBool) -> bool {
    let deadline = std::time::Instant::now() + duration;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep((deadline - now).min(std::time::Duration::from_millis(50)));
    }
}

struct BindingTarget {
    kind: &'static str,
    primary_id: String,
    name: String,
    match_ids: Vec<String>,
}

/// 计算任务对应的会话/联系人关联目标（与 ingest 的匹配口径保持一致）。
fn binding_target_for(todo: &Todo) -> BindingTarget {
    if todo.conv_type == "single" {
        let sender = todo.sender_id.to_string();
        let mut match_ids = vec![todo.cid.clone()];
        if todo.sender_id > 0 {
            match_ids.push(sender.clone());
        }
        if let Some(other) = todo.cid.rsplit(':').next() {
            let other = other.trim();
            if !other.is_empty() && !match_ids.iter().any(|x| x == other) {
                match_ids.push(other.to_string());
            }
        }
        let primary_id = if todo.sender_id > 0 {
            sender
        } else {
            todo.cid.clone()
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
fn binding_candidates_for(store: &AppStore, todo: &Todo, all_projects: &[Project]) -> Vec<Project> {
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
    let target = binding_target_for(todo);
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

/// 分析过程中升级到全量项目库后，把实际检索到资料的新项目并入任务路由并标记为兜底命中。
fn apply_escalation_update(
    store: &AppStore,
    todo: &Todo,
    trace: &[ToolTraceEntry],
    all_projects: &[Project],
) {
    let used = trace_project_ids(trace, all_projects);
    let mut merged = todo.project_ids.clone();
    let mut added_names: Vec<String> = Vec::new();
    for pid in used {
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
}
