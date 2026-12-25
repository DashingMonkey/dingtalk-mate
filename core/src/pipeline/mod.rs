//! 平台无关的消息摄取、合批、撤回联动、人工接管与 AI 分诊管线。
//!
//! 仅依赖 `chat::*`（`SourceSession` / `ChatMessage` / `MsgRef`）、`clock::Clock`、
//! `inference::ReasoningEngine`、`ingest` 与 `store::AppStore`，不含任何特定 IM 平台实现。

pub mod coalesce;
pub mod mine;
pub mod recall;
pub mod triage;

use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
};

use crate::{
    chat::{ChatMessage, MsgRef, SourceCaps, SourceSession, cursor_meta_key},
    clock::Clock,
    error::Result,
    inference::{HISTORY_WINDOW_MS, ReasoningEngine},
    ingest,
    model::{ModelSettings, Project, Settings, TokenUsage, TriageLogEntry},
    store::{AppStore, PrecedingMessage},
};

/// 单次扫描拉取的消息上限（达到上限说明仍有积压，本轮不持久化指纹以便下轮继续补扫）。
pub const MAX_MESSAGES_PER_SCAN: usize = 1000;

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

/// 已处理消息的轻量内存去重环形缓存（按 `MsgRef` 跨数据源隔离）。
#[derive(Default)]
pub struct SettledCache {
    keys: HashSet<MsgRef>,
    order: VecDeque<MsgRef>,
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
    pub self_names: &'a [String],
    pub allowed_image_roots: &'a [PathBuf],
    pub force: bool,
}

/// 单次数据源轮询管线的汇总结果。
#[derive(Debug, Clone)]
pub struct SourcePollOutcome {
    pub new_count: usize,
    pub has_deferred: bool,
    pub truncated_batch: bool,
}

/// 执行单个数据源的一次完整摄取与分诊轮询（所有逻辑均平台无关）。
pub fn run_source_poll<H: PipelineHost>(
    host: &H,
    ctx: &PipelineCtx<'_>,
) -> Result<SourcePollOutcome> {
    let mut new_count = 0usize;

    // 1) 撤回消息联动（仅当数据源支持撤回查询时执行）
    new_count += recall::handle_recalled_todos(host, ctx)?;

    // 2) 计算本轮扫描起始游标（首次启动或停机较久最多回补最近 1 小时）
    let cursor_key = cursor_meta_key(ctx.source_id);
    let min_cursor = ctx.clock.now_ms().saturating_sub(HISTORY_WINDOW_MS);
    let cursor_opt = host.with_store(|store| {
        Ok(store
            .get_meta(&cursor_key)?
            .and_then(|s| s.parse::<i64>().ok()))
    })?;
    let start_cursor = match cursor_opt {
        Some(cursor) if cursor >= min_cursor => cursor,
        _ => {
            host.with_store(|store| store.set_meta(&cursor_key, &min_cursor.to_string()))?;
            min_cursor
        }
    };

    let (projects, bindings) =
        host.with_store(|store| Ok((store.list_projects()?, store.list_bindings()?)))?;

    // 3) 拉取增量消息并按 (conv_id, sender_id) + merge_bucket 合批
    let messages = ctx.session.fetch_since(start_cursor, MAX_MESSAGES_PER_SCAN)?;
    let truncated_batch = messages.len() >= MAX_MESSAGES_PER_SCAN;

    let coalesced = coalesce::build_poll_events(host, &messages, start_cursor)?;
    new_count += coalesced.backfilled_images;
    let mut max_settled_ms = coalesced.max_settled_ms;

    // 4) 在互斥锁外读取会话前文并回补旧任务的「我主动发起」前序消息
    if ctx.caps.history_query {
        for (task_id, msg_idx) in coalesced.backfill_candidates {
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
            if !preceding.is_empty() {
                let added =
                    host.with_store(|store| store.backfill_preceding_messages(&task_id, &preceding))?;
                new_count += added;
            }
        }
    }

    // 5) 逐事件执行人工接管 / 轻裁判 / 快速通道 / AI 分诊
    let mut earliest_deferred_ms: Option<i64> = None;
    for event in coalesced.events {
        match event {
            coalesce::PollEvent::Mine(message) => {
                let created_at = message.created_at;
                new_count += mine::handle_mine_event(host, ctx, message)?;
                max_settled_ms = max_settled_ms.max(created_at);
            }
            coalesce::PollEvent::Batch(batch) => {
                let outcome =
                    triage::handle_batch_event(host, ctx, &projects, &bindings, batch)?;
                match outcome {
                    triage::BatchEventOutcome::Deferred { first_time } => {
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
                    }
                }
            }
        }
    }

    // 6) 推进本数据源游标（存在静默期延迟批次时只推进到最早延迟批次起点）
    let has_deferred = earliest_deferred_ms.is_some();
    host.with_store(|store| {
        let current_cursor = store
            .get_meta(&cursor_key)?
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(start_cursor);
        let target_cursor = match earliest_deferred_ms {
            Some(deferred_ms) => deferred_ms,
            None => max_settled_ms,
        };
        if target_cursor > current_cursor {
            store.set_meta(&cursor_key, &target_cursor.to_string())?;
        }
        Ok(())
    })?;

    Ok(SourcePollOutcome {
        new_count,
        has_deferred,
        truncated_batch,
    })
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
