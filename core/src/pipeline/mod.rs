//! 平台无关的消息摄取、合批、撤回联动、人工接管与 AI 分诊管线。
//!
//! 仅依赖 `chat::*`（`SourceSession` / `ChatMessage` / `MsgRef`）、`clock::Clock`、
//! `inference::ReasoningEngine`、`ingest` 与 `store::AppStore`，不含任何特定 IM 平台实现。

pub mod coalesce;
pub mod mine;
pub mod recall;
pub mod triage;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{
    chat::{ChatMessage, MsgRef, SourceCaps, SourceSession, cursor_floor_meta_key, cursor_meta_key},
    clock::Clock,
    error::Result,
    inference::{HISTORY_WINDOW_MS, ReasoningEngine},
    ingest,
    model::{ModelSettings, Project, Settings, TokenUsage, TriageLogEntry},
    store::{self, AppStore, PrecedingMessage},
};

/// 单次扫描拉取的消息上限（达到上限说明仍有积压，本轮不持久化指纹以便下轮继续补扫）。
pub const MAX_MESSAGES_PER_SCAN: usize = 1000;
/// 增量游标短回看重叠窗口（5 秒），捕获乱序延迟落库的消息（由持久化 `settled_messages` 与 `has_msg_ref` 去重）。
const CURSOR_LOOKBACK_MS: i64 = 5_000;
/// 游标相对本机挂钟允许的最大超前容差（60 秒），防止异常未来时间戳永久锁死采集。
const MAX_FUTURE_CURSOR_SKEW_MS: i64 = 60_000;
/// 静默升级近期任务高清图片缓存的回溯窗口（7 天）、独立节流间隔（60 秒）、
/// 指纹未变时的低频兜底重试间隔（5 分钟）与单次检查消息上限。
const IMAGE_UPGRADE_WINDOW_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub(crate) const IMAGE_UPGRADE_MIN_INTERVAL_MS: i64 = 60 * 1000;
const IMAGE_UPGRADE_FALLBACK_INTERVAL_MS: i64 = 5 * 60 * 1000;
const MAX_IMAGE_UPGRADE_REFS: usize = 200;

pub const CANCEL_REASON_STOPPED: &str = "已停止分析";
pub const CANCEL_REASON_FOLLOWUP: &str = "因新追问消息归并重新分析";
pub const CANCEL_REASON_RESOLVED_BY_SENDER: &str = "对方确认问题已解决，已自动停止分析";
pub const CANCEL_REASON_RECALLED: &str = "原消息已被对方撤回";

pub fn human_takeover_reason(platform_label: &str) -> String {
    let label = if platform_label.trim().is_empty() {
        "聊天软件"
    } else {
        platform_label.trim()
    };
    format!("我方已在{label}实时回复，已自动暂停分析")
}

/// 已处理消息的轻量内存去重环形缓存（按 `MsgRef` 跨数据源隔离），
/// 同时记录各数据源最近一次静默图片升级扫描的时间与图片缓存指纹、以及已检查过前文回补的任务 ID，
/// 避免高频轮询重复扫描历史分表。
#[derive(Default)]
pub struct SettledCache {
    keys: HashSet<MsgRef>,
    order: VecDeque<MsgRef>,
    backfill_checked: HashSet<String>,
    backfill_order: VecDeque<String>,
    image_refresh_state: HashMap<String, (i64, Option<String>, bool)>,
}

impl SettledCache {
    const MAX_ENTRIES: usize = 4000;

    pub fn contains(&self, msg_ref: &MsgRef) -> bool {
        self.keys.contains(msg_ref)
    }

    pub fn mark(&mut self, msg_ref: MsgRef) {
        if !self.keys.insert(msg_ref.clone()) {
            return;
        }
        self.order.push_back(msg_ref);
        while self.order.len() > Self::MAX_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.keys.remove(&oldest);
            }
        }
    }

    pub fn is_backfill_checked(&self, task_id: &str) -> bool {
        self.backfill_checked.contains(task_id)
    }

    pub fn mark_backfill_checked(&mut self, task_id: String) {
        if !self.backfill_checked.insert(task_id.clone()) {
            return;
        }
        self.backfill_order.push_back(task_id);
        while self.backfill_order.len() > Self::MAX_ENTRIES {
            if let Some(oldest) = self.backfill_order.pop_front() {
                self.backfill_checked.remove(&oldest);
            }
        }
    }

    pub(crate) fn has_pending_unready_images(&self, source_id: &str) -> bool {
        self.image_refresh_state
            .get(source_id)
            .is_some_and(|(_, _, had_unready)| *had_unready)
    }

    pub(crate) fn should_run_image_refresh(
        &self,
        source_id: &str,
        now_ms: i64,
        cache_fp: Option<&str>,
        force: bool,
    ) -> bool {
        if force {
            return true;
        }
        let Some((last_ms, last_fp, _had_unready)) = self.image_refresh_state.get(source_id) else {
            return true;
        };
        if let (Some(cur), Some(prev)) = (cache_fp, last_fp.as_deref()) {
            // 数据源提供了图片缓存指纹（如钉钉 im_image_info）：变化时立即响应，
            // 未变化时保留 5 分钟低频兜底重试（覆盖极端场景下的延迟落盘/原路径覆盖）。
            if cur != prev {
                return true;
            }
            return now_ms.saturating_sub(*last_ms) >= IMAGE_UPGRADE_FALLBACK_INTERVAL_MS;
        }
        now_ms.saturating_sub(*last_ms) >= IMAGE_UPGRADE_MIN_INTERVAL_MS
    }

    pub(crate) fn record_image_refresh(
        &mut self,
        source_id: &str,
        now_ms: i64,
        cache_fp: Option<String>,
        had_unready: bool,
    ) {
        self.image_refresh_state
            .insert(source_id.to_string(), (now_ms, cache_fp, had_unready));
    }
}

/// 管线回调宿主接口：保证 `AppStore` 锁仅在短同步读写期间持有，绝不跨 IO 或远程模型调用持锁。
pub trait PipelineHost {
    fn with_store<R>(&self, f: impl FnOnce(&AppStore) -> Result<R>) -> Result<R>;
    fn with_store_and_settled<R>(
        &self,
        f: impl FnOnce(&AppStore, &mut SettledCache) -> Result<R>,
    ) -> Result<R>;
    fn signal_cancel_with_reason(&self, todo_id: &str, reason: String);
    fn try_steer_active_detection(
        &self,
        store: &AppStore,
        todo_id: &str,
        inserted_msgs: &[&ChatMessage],
        fallback_sender: &str,
    ) -> bool;
}

/// 单次数据源轮询管线的执行上下文。
pub struct PipelineCtx<'a> {
    pub source_id: &'a str,
    pub platform_label: &'a str,
    pub caps: SourceCaps,
    pub session: &'a dyn SourceSession,
    pub clock: &'a dyn Clock,
    pub engine: &'a dyn ReasoningEngine,
    pub settings: &'a Settings,
    pub model_settings: &'a ModelSettings,
    pub api_key: &'a str,
    /// 当前是否已启用「任务分析」模型（未启用时新任务落入 `captured` 待处理状态，不触发自动分析）
    pub analyze_enabled: bool,
    pub self_names: &'a [String],
    pub allowed_image_roots: &'a [PathBuf],
    pub force: bool,
    pub cancel: Option<&'a AtomicBool>,
}

/// 单次数据源轮询管线的汇总结果。
#[derive(Debug, Clone)]
pub struct SourcePollOutcome {
    pub new_count: usize,
    pub has_deferred: bool,
    pub truncated_batch: bool,
    pub has_unready_images: bool,
}

pub(super) fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

/// 执行单个数据源的一次完整摄取与分诊轮询（所有逻辑均平台无关）。
pub fn run_source_poll<H: PipelineHost>(
    host: &H,
    ctx: &PipelineCtx<'_>,
) -> Result<SourcePollOutcome> {
    let mut new_count = 0usize;

    // 1) 撤回消息联动（仅当数据源支持撤回查询时执行）
    new_count += recall::handle_recalled_todos(host, ctx)?;
    if is_cancelled(ctx.cancel) {
        return Ok(SourcePollOutcome {
            new_count,
            has_deferred: true,
            truncated_batch: false,
            has_unready_images: false,
        });
    }

    // 2) 计算本轮扫描起始游标（首次启动或停机较久最多回补最近 1 小时；夹取超前时钟防止游标锁死）
    let cursor_key = cursor_meta_key(ctx.source_id);
    let floor_key = cursor_floor_meta_key(ctx.source_id);
    let now_ms = ctx.clock.now_ms();
    let min_cursor = now_ms.saturating_sub(HISTORY_WINDOW_MS);
    let max_allowed_cursor = now_ms.saturating_add(MAX_FUTURE_CURSOR_SKEW_MS);
    let (cursor_opt, cursor_floor) = host.with_store(|store| {
        let cur = store
            .get_meta(&cursor_key)?
            .and_then(|s| s.parse::<i64>().ok());
        let floor = store
            .get_meta(&floor_key)?
            .and_then(|s| s.parse::<i64>().ok());
        Ok((cur, floor))
    })?;
    let start_cursor = match cursor_opt {
        Some(cursor) if cursor >= min_cursor && cursor <= max_allowed_cursor => cursor,
        Some(cursor) if cursor > max_allowed_cursor => {
            host.with_store(|store| store.set_meta(&cursor_key, &now_ms.to_string()))?;
            now_ms
        }
        _ => {
            host.with_store(|store| store.set_meta(&cursor_key, &min_cursor.to_string()))?;
            min_cursor
        }
    };

    // 3) 带短回看重叠窗口拉取增量消息（捕获乱序延迟落库的消息），由持久化去重表避免重复处理；
    //    若回看区间本身已满 1000 条旧消息则跳过回看避免饿死新消息。
    let lookback_start = if cursor_opt.is_some() {
        start_cursor
            .saturating_sub(CURSOR_LOOKBACK_MS)
            .max(min_cursor)
    } else {
        start_cursor
    };
    let fetch_cursor = match cursor_floor {
        Some(floor) => lookback_start.max(floor),
        None => lookback_start,
    };
    let mut messages = ctx.session.fetch_since(fetch_cursor, MAX_MESSAGES_PER_SCAN)?;
    if fetch_cursor < start_cursor
        && messages.len() >= MAX_MESSAGES_PER_SCAN
        && messages.last().map(|m| m.created_at).unwrap_or(0) <= start_cursor
    {
        messages = ctx.session.fetch_since(start_cursor, MAX_MESSAGES_PER_SCAN)?;
    }
    let truncated_batch = messages.len() >= MAX_MESSAGES_PER_SCAN;

    let coalesced = coalesce::build_poll_events(host, &messages, start_cursor)?;
    new_count += coalesced.backfilled_images;
    let mut max_settled_ms = coalesced.max_settled_ms;

    // 3.5) 静默检查近期任务的本地高清缓存（如模糊预览图已下载清晰图），仅刷新路径不触发 AI 重跑
    let (img_upgraded, has_unready_images) = refresh_recent_task_images(host, ctx)?;
    new_count += img_upgraded;

    // 4) 在互斥锁外读取会话前文并回补旧任务的「我主动发起」前序消息，完成后标记已检查避免每轮重扫
    if ctx.caps.history_query {
        for (task_id, msg_idx) in coalesced.backfill_candidates {
            if is_cancelled(ctx.cancel) {
                break;
            }
            let message = &messages[msg_idx];
            let prior = ctx
                .session
                .history(
                    message.conv_id(),
                    message
                        .created_at
                        .saturating_sub(ingest::SELF_CONTEXT_WINDOW_MS),
                    message.created_at,
                    60,
                )
                .unwrap_or_default();
            let preceding = preceding_for_store(ingest::preceding_self_messages(&prior, message));
            let added = host.with_store_and_settled(|store, settled| {
                let inserted = if preceding.is_empty() {
                    0
                } else {
                    store.backfill_preceding_messages(&task_id, &preceding)?
                };
                settled.mark_backfill_checked(task_id.clone());
                Ok(inserted)
            })?;
            new_count += added;
        }
    }

    // 5) 逐事件执行人工接管 / 轻裁判 / 快速通道 / AI 分诊：
    //    - 维护 deferred_convs，保证同一会话内若前序批次处于静默期延迟，后续 Mine/Batch 一并延后，严守因果序；
    //    - 计算剩余事件最小时间戳 suffix_min_ts，无延迟前缀按安全水位增量推进游标。
    let events = coalesced.events;
    let n_events = events.len();
    let mut suffix_min_ts = vec![i64::MAX; n_events + 1];
    for i in (0..n_events).rev() {
        let ev_first = match &events[i] {
            coalesce::PollEvent::Mine(m) => m.created_at,
            coalesce::PollEvent::Batch(b) => b.first_time,
        };
        suffix_min_ts[i] = ev_first.min(suffix_min_ts[i + 1]);
    }

    let mut earliest_deferred_ms: Option<i64> = None;
    let mut deferred_convs: HashSet<String> = HashSet::new();
    for (idx, event) in events.into_iter().enumerate() {
        if is_cancelled(ctx.cancel) {
            let rem_min = suffix_min_ts[idx];
            if rem_min < i64::MAX {
                earliest_deferred_ms = Some(match earliest_deferred_ms {
                    Some(prev) => prev.min(rem_min),
                    None => rem_min,
                });
            }
            break;
        }
        match event {
            coalesce::PollEvent::Mine(message) => {
                if deferred_convs.contains(message.conv_id()) {
                    earliest_deferred_ms = Some(match earliest_deferred_ms {
                        Some(prev) => prev.min(message.created_at),
                        None => message.created_at,
                    });
                    continue;
                }
                let cid = message.conv_id().to_string();
                let created_at = message.created_at;
                match mine::handle_mine_event(host, ctx, message)? {
                    mine::MineEventOutcome::Deferred {
                        created_at: def_time,
                    } => {
                        deferred_convs.insert(cid);
                        earliest_deferred_ms = Some(match earliest_deferred_ms {
                            Some(prev) => prev.min(def_time),
                            None => def_time,
                        });
                    }
                    mine::MineEventOutcome::Settled { changed } => {
                        new_count += changed;
                        max_settled_ms = max_settled_ms.max(created_at);
                        if earliest_deferred_ms.is_none() {
                            let safe_prefix = created_at.min(suffix_min_ts[idx + 1]);
                            advance_cursor_if_needed(
                                host,
                                ctx,
                                &cursor_key,
                                start_cursor,
                                safe_prefix,
                            )?;
                        }
                    }
                }
            }
            coalesce::PollEvent::Batch(batch) => {
                if deferred_convs.contains(&batch.cid) {
                    earliest_deferred_ms = Some(match earliest_deferred_ms {
                        Some(prev) => prev.min(batch.first_time),
                        None => batch.first_time,
                    });
                    continue;
                }
                let cid = batch.cid.clone();
                let outcome = triage::handle_batch_event(host, ctx, batch)?;
                match outcome {
                    triage::BatchEventOutcome::Deferred { first_time } => {
                        deferred_convs.insert(cid);
                        earliest_deferred_ms = Some(match earliest_deferred_ms {
                            Some(prev) => prev.min(first_time),
                            None => first_time,
                        });
                    }
                    triage::BatchEventOutcome::Settled { changed, last_time } => {
                        if changed {
                            new_count += 1;
                        }
                        max_settled_ms = max_settled_ms.max(last_time);
                        if earliest_deferred_ms.is_none() {
                            let safe_prefix = last_time.min(suffix_min_ts[idx + 1]);
                            advance_cursor_if_needed(
                                host,
                                ctx,
                                &cursor_key,
                                start_cursor,
                                safe_prefix,
                            )?;
                        }
                    }
                }
            }
        }
    }

    // 6) 推进本数据源游标（存在静默期延迟批次时只推进到最早延迟批次起点；始终夹取在挂钟合理范围内，并破除同毫秒满载活锁）
    let has_deferred = earliest_deferred_ms.is_some();
    let mut target_cursor = match earliest_deferred_ms {
        Some(deferred_ms) => deferred_ms,
        None => max_settled_ms,
    };
    if truncated_batch
        && earliest_deferred_ms.is_none()
        && target_cursor <= start_cursor
        && messages.last().map(|m| m.created_at).unwrap_or(0) <= start_cursor
    {
        target_cursor = start_cursor.saturating_add(1);
    }
    advance_cursor_if_needed(host, ctx, &cursor_key, start_cursor, target_cursor)?;

    Ok(SourcePollOutcome {
        new_count,
        has_deferred,
        truncated_batch,
        has_unready_images,
    })
}

fn advance_cursor_if_needed<H: PipelineHost>(
    host: &H,
    ctx: &PipelineCtx<'_>,
    cursor_key: &str,
    start_cursor: i64,
    target_cursor: i64,
) -> Result<()> {
    if target_cursor == i64::MAX {
        return Ok(());
    }
    let clamped_target = target_cursor.min(
        ctx.clock
            .now_ms()
            .saturating_add(MAX_FUTURE_CURSOR_SKEW_MS),
    );
    host.with_store(|store| {
        let current_cursor = store
            .get_meta(cursor_key)?
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(start_cursor);
        if clamped_target > current_cursor {
            store.set_meta(cursor_key, &clamped_target.to_string())?;
        }
        Ok(())
    })
}

/// 静默检查近期任务的消息是否已有更高清（或延迟落盘）的本地图片缓存；
/// 具备缓存指纹跳过 + 独立节流，且所有磁盘 `fs::metadata` 预检均在锁外完成；
/// 仅静默更新展示路径，不将任务改回 `pending`，确保不会产生额外 AI Token 消耗。
/// 返回 `(升级条目数, 是否仍有未落盘/0 字节图片待重试)`。
fn refresh_recent_task_images<H: PipelineHost>(
    host: &H,
    ctx: &PipelineCtx<'_>,
) -> Result<(usize, bool)> {
    if !ctx.caps.images {
        return Ok((0, false));
    }
    let now_ms = ctx.clock.now_ms();
    let cache_fp = ctx.session.image_cache_fingerprint();
    let since_ms = now_ms.saturating_sub(IMAGE_UPGRADE_WINDOW_MS);

    let (candidates, pending_unready) = host.with_store_and_settled(|store, settled| {
        if !settled.should_run_image_refresh(ctx.source_id, now_ms, cache_fp.as_deref(), ctx.force)
        {
            return Ok((None, settled.has_pending_unready_images(ctx.source_id)));
        }
        let list =
            store.list_recent_image_candidates(ctx.source_id, since_ms, MAX_IMAGE_UPGRADE_REFS)?;
        if list.is_empty() {
            settled.record_image_refresh(ctx.source_id, now_ms, cache_fp.clone(), false);
        }
        Ok((Some(list), false))
    })?;
    let Some(candidates) = candidates else {
        return Ok((0, pending_unready));
    };
    if candidates.is_empty() {
        return Ok((0, false));
    }

    let query_candidates: Vec<(MsgRef, Vec<String>)> = candidates
        .iter()
        .map(|(r, st)| (r.clone(), st.msg_images.clone()))
        .collect();
    let latest_batch = ctx.session.latest_images_for(&query_candidates)?;
    let mut has_unready = latest_batch.has_unready_files;
    if latest_batch.images.is_empty() {
        let fp_to_record = if has_unready { None } else { cache_fp };
        host.with_store_and_settled(|_, settled| {
            settled.record_image_refresh(ctx.source_id, now_ms, fp_to_record, has_unready);
            Ok(())
        })?;
        return Ok((0, has_unready));
    }

    let mut updates: Vec<(MsgRef, Vec<String>)> = Vec::new();
    let mut state_by_ref: HashMap<&MsgRef, &store::StoredImageState> =
        HashMap::with_capacity(candidates.len());
    for (r, st) in &candidates {
        state_by_ref.insert(r, st);
    }
    for (msg_ref, new_images) in latest_batch.images {
        if new_images.is_empty() {
            continue;
        }
        if state_by_ref
            .get(&msg_ref)
            .is_some_and(|st| st.msg_images == new_images && !st.todo_out_of_sync)
        {
            continue;
        }
        updates.push((msg_ref, new_images));
    }
    if updates.is_empty() {
        let fp_to_record = if has_unready { None } else { cache_fp };
        host.with_store_and_settled(|_, settled| {
            settled.record_image_refresh(ctx.source_id, now_ms, fp_to_record, has_unready);
            Ok(())
        })?;
        return Ok((0, has_unready));
    }

    // 在互斥锁外批量统计所有新旧图片路径（含父表路径）的文件字节数
    let sizes = store::stat_image_paths(updates.iter().flat_map(|(r, new)| {
        let old_all = state_by_ref
            .get(r)
            .map(|st| st.all_paths.as_slice())
            .unwrap_or(&[]);
        old_all
            .iter()
            .map(String::as_str)
            .chain(new.iter().map(String::as_str))
    }));
    let before_retain = updates.len();
    updates.retain(|(_, new)| {
        new.iter()
            .any(|p| sizes.get(p.trim()).copied().unwrap_or(0) > 0)
    });
    if updates.len() < before_retain {
        has_unready = true;
    }

    // 若存在缓存表有记录但磁盘尚未落盘/0 字节的候选，不固化 cache_fp，确保后续在 60s 节流后自动重试
    let fp_to_record = if has_unready { None } else { cache_fp };
    let changed = host.with_store_and_settled(|store, settled| {
        let changed = if updates.is_empty() {
            0
        } else {
            store
                .sync_message_images_batch(&updates, &sizes, false)?
                .changed
        };
        settled.record_image_refresh(ctx.source_id, now_ms, fp_to_record, has_unready);
        Ok(changed)
    })?;
    Ok((changed, has_unready))
}

/// 把「我主动发起」的上下文消息转换为待写入时间线的结构。
pub fn preceding_for_store(rows: Vec<&ChatMessage>) -> Vec<PrecedingMessage> {
    rows.into_iter()
        .map(|m| PrecedingMessage {
            msg_ref: m.msg_ref.clone(),
            sender_id: m.sender_id.clone(),
            sender_name: "我".to_string(),
            content: m.text.clone(),
            reply_body: m.effective_reply_body().to_string(),
            msg_time: m.created_at,
            images: m.images.clone(),
        })
        .collect()
}

pub(crate) struct TriageAuditParams<'a> {
    pub store: &'a AppStore,
    pub audit_enabled: bool,
    pub batch: &'a ingest::MessageBatch,
    pub conv_type: &'a str,
    pub conv_title: &'a str,
    pub trigger: &'a str,
    pub is_outbound_reply: bool,
    pub stage: &'a str,
    pub outcome: &'a str,
    pub matched_rule: &'a str,
    pub target_todo_id: Option<String>,
    pub model: &'a str,
    pub raw_response: &'a str,
    pub decision_json: &'a str,
    pub duration_ms: i64,
    pub usage: Option<TokenUsage>,
}

pub(crate) fn record_triage_audit_at(params: TriageAuditParams<'_>, created_at: i64) {
    if !params.audit_enabled {
        return;
    }
    let msg_keys: Vec<String> = params
        .batch
        .messages
        .iter()
        .map(|m| m.msg_ref.display_key())
        .collect();
    let entry = TriageLogEntry {
        id: String::new(),
        source: params.batch.source.clone(),
        cid: params.batch.cid.clone(),
        conv_type: params.conv_type.to_string(),
        conv_title: params.conv_title.to_string(),
        sender_id: params.batch.sender_id.clone(),
        sender_name: params.batch.sender_name.clone(),
        msg_keys,
        first_msg_time: params.batch.first_time,
        last_msg_time: params.batch.last_time,
        content: params.batch.combined_text.clone(),
        image_count: params.batch.images.len() as i64,
        mentions_me: params.batch.mentions_me,
        mentions_all: params.batch.mentions_all,
        quote_mid: params.batch.quote_msg_id.clone(),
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
        created_at,
    };
    let _ = params.store.insert_triage_log(&entry);
}

/// 把模型返回的项目 ID / 名称 / 别名归一化为项目库中真实存在的项目 ID。
pub(crate) fn resolve_project_refs(refs: &[String], all_projects: &[Project]) -> Vec<String> {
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
pub(crate) fn match_projects_by_alias(content: &str, projects: &[Project]) -> Vec<String> {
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
pub(crate) fn append_project_compatible(
    target: &crate::model::Todo,
    content: &str,
    decision_project_ids: &[String],
    all_projects: &[Project],
) -> bool {
    // 仅对活跃的非 revoked/stopped 无预设项目任务放行后续补充项目名；
    // revoked 或 stopped 空项目任务不再视作无冲突活跃槽，避免吞掉明确转向其他项目的新请求
    if target.project_ids.is_empty()
        && target.routing_mode != "revoked"
        && target.status != "stopped"
    {
        return true;
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_refresh_respects_fingerprint_unready_retry_and_fallback() {
        let mut cache = SettledCache::default();
        let sid = "dingtalk:main";
        let t0 = 1_000_000i64;

        // 首次必须放行
        assert!(cache.should_run_image_refresh(sid, t0, Some("fp1"), false));
        cache.record_image_refresh(sid, t0, Some("fp1".into()), false);

        // 指纹未变且未到 5 分钟兜底：跳过
        assert!(!cache.should_run_image_refresh(sid, t0 + 30_000, Some("fp1"), false));
        assert!(!cache.should_run_image_refresh(sid, t0 + 299_000, Some("fp1"), false));

        // 指纹变化：立即放行
        assert!(cache.should_run_image_refresh(sid, t0 + 10_000, Some("fp2"), false));

        // 指纹未变但超过 5 分钟兜底：放行一次
        assert!(cache.should_run_image_refresh(
            sid,
            t0 + IMAGE_UPGRADE_FALLBACK_INTERVAL_MS,
            Some("fp1"),
            false
        ));

        // 存在 DB 已入库但文件未落盘时，不固化 cache_fp（记为 None），60s 后即使指纹不变也能重试
        cache.record_image_refresh(sid, t0 + 10_000, None, true);
        assert!(cache.has_pending_unready_images(sid));
        assert!(!cache.should_run_image_refresh(sid, t0 + 40_000, Some("fp2"), false));
        assert!(cache.should_run_image_refresh(
            sid,
            t0 + 10_000 + IMAGE_UPGRADE_MIN_INTERVAL_MS,
            Some("fp2"),
            false
        ));
    }
}
