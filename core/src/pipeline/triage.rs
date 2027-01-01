//! 入站消息批次分诊管线：静默期防抖、引用强绑定、纯规则门禁、独立轻量裁判、
//! 发起方门禁、终态冷却窗、Stage 1 AI 分诊与结果落库（新建/归并/热注入/停跑）。

use std::collections::HashSet;

use crate::{
    chat::{ChatMessage, ConvKind},
    error::Result,
    inference::{
        FollowupSupervisionContext, HISTORY_WINDOW_MS, HistoryMessage, RecentChatLine,
        TriageContext, TriageDecision,
    },
    ingest,
    model::{NewTodo, Project, Todo, TokenUsage},
    pipeline::{
        CANCEL_REASON_FOLLOWUP, CANCEL_REASON_RESOLVED_BY_SENDER, PipelineCtx, PipelineHost,
        SettledCache, TriageAuditParams, append_project_compatible, match_projects_by_alias,
        preceding_for_store, record_triage_audit_at, resolve_project_refs,
    },
    store::{AppStore, CreateTodoAtomicParams, ExtraTaskMessage, PrecedingMessage},
};

/// 引用 `reviewing`/`failed`/`stopped` 旧任务时允许走轻量裁判快轨的最大跨度（24 小时），
/// 超过此跨度的一律交回 Stage 3 分诊，避免无界复活陈旧任务。
const QUOTE_SUPERVISION_MAX_AGE_MS: i64 = 24 * 60 * 60 * 1000;
/// 传递给任务分析模型的一手短窗口原始会话前文时间窗（30 分钟）、最大条数与字符上限。
const RECENT_CONTEXT_WINDOW_MS: i64 = 30 * 60 * 1000;
const RECENT_CONTEXT_MAX_MESSAGES: usize = 12;
const RECENT_CONTEXT_MAX_CHARS: usize = 2_000;

fn format_recent_context_excerpt(history: &[HistoryMessage], trigger_time_ms: i64) -> String {
    let min_ts = trigger_time_ms.saturating_sub(RECENT_CONTEXT_WINDOW_MS);
    let windowed: Vec<&HistoryMessage> = history
        .iter()
        .filter(|m| m.created_at >= min_ts && m.created_at < trigger_time_ms)
        .collect();
    if windowed.is_empty() {
        return String::new();
    }
    let start = windowed.len().saturating_sub(RECENT_CONTEXT_MAX_MESSAGES);
    let slice = &windowed[start..];
    let mut lines: Vec<String> = Vec::new();
    let mut total = 0usize;
    for m in slice.iter().rev() {
        let who = if m.is_mine {
            "我".to_string()
        } else if m.sender_name.trim().is_empty() {
            "对方".to_string()
        } else {
            m.sender_name.clone()
        };
        let line = format!(
            "[{}] {}：{}",
            crate::inference::media::format_time(m.created_at),
            who,
            crate::inference::media::summarize_line(&m.text, 240)
        );
        let len = line.chars().count() + 1;
        if total + len > RECENT_CONTEXT_MAX_CHARS && !lines.is_empty() {
            break;
        }
        total += len;
        lines.push(line);
    }
    lines.reverse();
    lines.join("\n")
}

pub enum BatchEventOutcome {
    Deferred { first_time: i64 },
    Settled { changed: bool, last_time: i64 },
}

pub(crate) struct AppliedTriage {
    pub changed: bool,
    pub outcome: &'static str,
    pub target_todo_id: Option<String>,
}

fn settle_batch(
    store: &AppStore,
    settled: &mut SettledCache,
    batch: &ingest::MessageBatch,
) -> Result<()> {
    for m in &batch.messages {
        settled.mark(m.msg_ref.clone());
        store.mark_settled_message(&m.msg_ref)?;
    }
    Ok(())
}

pub fn append_batch_to_closed_todo(
    store: &AppStore,
    task_id: &str,
    batch: &ingest::MessageBatch,
) -> Result<()> {
    for m in &batch.messages {
        let sender_name = if m.sender_name.is_empty() {
            batch.sender_name.as_str()
        } else {
            m.sender_name.as_str()
        };
        store.append_closed_task_message_with_images(
            task_id,
            &m.msg_ref,
            &m.sender_id,
            sender_name,
            false,
            &m.text,
            m.effective_reply_body(),
            m.created_at,
            &m.images,
        )?;
    }
    Ok(())
}

/// 静默将批次消息追加进任务时间线（不刷新 `updated_at`、不改状态、不重入队），返回是否实际写入新消息。
pub fn append_batch_silent(
    store: &AppStore,
    task_id: &str,
    batch: &ingest::MessageBatch,
) -> Result<bool> {
    let mut any_inserted = false;
    for m in &batch.messages {
        let sender_name = if m.sender_name.is_empty() {
            batch.sender_name.as_str()
        } else {
            m.sender_name.as_str()
        };
        if store.insert_task_message_silent_with_images(
            task_id,
            &m.msg_ref,
            &m.sender_id,
            sender_name,
            false,
            &m.text,
            m.effective_reply_body(),
            m.created_at,
            true,
            &m.images,
        )? {
            any_inserted = true;
        }
    }
    Ok(any_inserted)
}

/// 将实质性追问消息追加进无需重排的任务时间线（刷新 `updated_at` 并返回是否插入新消息以触发 UI 通知，适用于 `captured` 或关闭任务分析模式）。
fn append_batch_touch(
    store: &AppStore,
    task_id: &str,
    batch: &ingest::MessageBatch,
) -> Result<bool> {
    let mut any_inserted = false;
    for m in &batch.messages {
        let sender_name = if m.sender_name.is_empty() {
            batch.sender_name.as_str()
        } else {
            m.sender_name.as_str()
        };
        if store.insert_task_message_with_images(
            task_id,
            &m.msg_ref,
            &m.sender_id,
            sender_name,
            false,
            &m.text,
            m.effective_reply_body(),
            m.created_at,
            true,
            &m.images,
        )? {
            any_inserted = true;
        }
    }
    Ok(any_inserted)
}

/// 写入追问消息并决定是「中途注入（steer）」、「重入队+取消旧运行」还是「仅静默追加时间线」。
pub fn append_and_steer_or_requeue<H: PipelineHost>(
    host: &H,
    store: &AppStore,
    task_id: &str,
    batch: &ingest::MessageBatch,
    allow_requeue: bool,
) -> Result<bool> {
    if !allow_requeue {
        let _ = append_batch_silent(store, task_id, batch)?;
        return Ok(false);
    }
    let mut inserted_msgs: Vec<&ChatMessage> = Vec::new();
    for m in &batch.messages {
        let sender_name = if m.sender_name.is_empty() {
            batch.sender_name.as_str()
        } else {
            m.sender_name.as_str()
        };
        if store.insert_task_message_with_images(
            task_id,
            &m.msg_ref,
            &m.sender_id,
            sender_name,
            false,
            &m.text,
            m.effective_reply_body(),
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
    if host.try_steer_active_detection(store, task_id, &inserted_msgs, &batch.sender_name) {
        return Ok(true);
    }
    let requeued = store.requeue_todo_for_followup(task_id)?;
    if requeued {
        host.signal_cancel_with_reason(task_id, CANCEL_REASON_FOLLOWUP.to_string());
    }
    Ok(requeued)
}

pub fn handle_batch_event<H: PipelineHost>(
    host: &H,
    ctx: &PipelineCtx<'_>,
    batch: ingest::MessageBatch,
) -> Result<BatchEventOutcome> {
    let now = ctx.clock.now_ms();
    // 入站静默期防抖：非强制同步时，先于会话元数据查询等待对方停手 10s（最长等 30s），
    // 同时也避免新建会话元数据尚未同步落库时立即结算丢消息。
    let in_quiet_window = !ctx.force
        && now.saturating_sub(batch.last_time) < ingest::COALESCE_QUIET_MS
        && now.saturating_sub(batch.first_time) < ingest::COALESCE_MAX_WAIT_MS;
    if in_quiet_window {
        return Ok(BatchEventOutcome::Deferred {
            first_time: batch.first_time,
        });
    }

    let Some(conv) = ctx.session.conversation(&batch.cid)? else {
        host.with_store_and_settled(|store, settled| settle_batch(store, settled, &batch))?;
        return Ok(BatchEventOutcome::Settled {
            changed: false,
            last_time: batch.last_time,
        });
    };

    let conv_type = conv.kind.as_str();

    struct SupervisionContextData {
        target: Todo,
        trigger: String,
        fallback_cand: Option<ingest::IncomingCandidate>,
        unfinished: Vec<Todo>,
        recent_closed: Vec<Todo>,
        projects: Vec<Project>,
    }
    struct TriageContextData {
        cand: ingest::IncomingCandidate,
        has_active: bool,
        unfinished: Vec<Todo>,
        recent_closed: Vec<Todo>,
        projects: Vec<Project>,
    }
    enum FastPath {
        Handled(bool),
        NeedsSupervision(Box<SupervisionContextData>),
        NeedsTriage(Box<TriageContextData>),
    }

    // 阶段 2.8：每批次实时读取最新的 projects/bindings 快照，执行纯规则快速通道
    let fast = host.with_store_and_settled(|store, settled| {
        let projects = store.list_projects()?;
        let bindings = store.list_bindings()?;
        let reply_body_fast = ingest::extract_batch_reply_body(&batch);

        let quote_fast: Option<FastPath> = if let Some(qmid) = batch.quote_msg_id.as_deref() {
            if let Some(quoted_todo) = store.find_todo_by_msg_ref(&batch.source, &batch.cid, qmid)?
            {
                let is_unfinished = matches!(
                    quoted_todo.status.as_str(),
                    "captured" | "pending" | "detecting" | "reviewing" | "failed" | "stopped"
                );
                // 群聊开启「群内所有消息」时，同群其他成员引用未完成任务（未 @他人）也允许走引用快轨补充或结清
                let group_all_enabled = conv.kind == ConvKind::Group
                    && ingest::find_group_binding(&bindings, &conv.source, &conv.conv_id)
                        .is_some_and(|b| b.trigger_mode == "all");
                // 群聊中未 @我 且明确 @了其他同事时不允许借引用快轨串台复活任务
                let group_quote_allowed = conv.kind == ConvKind::Direct
                    || batch.mentions_me
                    || (!batch.mentions_others
                        && (batch.sender_id == quoted_todo.sender_id || group_all_enabled));
                if is_unfinished && ctx.settings.auto_merge_followups && group_quote_allowed {
                    let is_ack = ingest::is_batch_short_non_actionable_ack(&batch);
                    let paused_by_live_chat =
                        matches!(quoted_todo.status.as_str(), "stopped" | "reviewing")
                            && ingest::is_live_human_takeover(&quoted_todo, batch.last_time);
                    let last_msg_time = quoted_todo
                        .messages
                        .last()
                        .map(|m| m.msg_time)
                        .unwrap_or(quoted_todo.msg_time);
                    let within_resurrect_window =
                        matches!(quoted_todo.status.as_str(), "pending" | "detecting")
                            || batch.first_time.saturating_sub(last_msg_time)
                                <= QUOTE_SUPERVISION_MAX_AGE_MS;

                    if is_ack {
                        let _ = append_batch_silent(store, &quoted_todo.id, &batch)?;
                        record_triage_audit_at(
                            TriageAuditParams {
                                store,
                                audit_enabled: ctx.settings.audit_enabled,
                                batch: &batch,
                                conv_type,
                                conv_title: &conv.title,
                                trigger: "quote",
                                is_outbound_reply: false,
                                stage: "fast_path",
                                outcome: "append_silent",
                                matched_rule: "quote_active_ack_silent",
                                target_todo_id: Some(quoted_todo.id.clone()),
                                model: "",
                                raw_response: "",
                                decision_json: "",
                                duration_ms: 0,
                                usage: None,
                            },
                            ctx.clock.now_ms(),
                        );
                        settle_batch(store, settled, &batch)?;
                        Some(FastPath::Handled(false))
                    } else if within_resurrect_window
                        && append_project_compatible(
                            &quoted_todo,
                            &reply_body_fast,
                            &[],
                            &projects,
                        )
                    {
                        if paused_by_live_chat {
                            let _ = append_batch_silent(store, &quoted_todo.id, &batch)?;
                            record_triage_audit_at(
                                TriageAuditParams {
                                    store,
                                    audit_enabled: ctx.settings.audit_enabled,
                                    batch: &batch,
                                    conv_type,
                                    conv_title: &conv.title,
                                    trigger: "quote",
                                    is_outbound_reply: false,
                                    stage: "fast_path",
                                    outcome: "append_silent",
                                    matched_rule: "quote_live_takeover_silent",
                                    target_todo_id: Some(quoted_todo.id.clone()),
                                    model: "",
                                    raw_response: "",
                                    decision_json: "",
                                    duration_ms: 0,
                                    usage: None,
                                },
                                ctx.clock.now_ms(),
                            );
                            settle_batch(store, settled, &batch)?;
                            Some(FastPath::Handled(false))
                        } else {
                            // 无论 captured/pending/detecting 还是 reviewing/failed/stopped/revoked，非短确认且在窗内的引用回复
                            // 一律经由轻量裁判甄别「已解决/不用查了」「旁白」「换话题」或「有效追问」；
                            // 其中 captured / revoked / 关闭任务分析模式在 NeedsSupervision 内部已通过 allow_requeue=false 严守 H4 与不重排
                            let rep = batch.as_representative();
                            let fallback_cand = ingest::match_incoming(
                                &rep,
                                &conv,
                                &bindings,
                                &projects,
                                ctx.settings.auto_recognize_unbound,
                                Some(&quoted_todo),
                            );
                            let unfinished = store.list_unfinished_todos_in_conv(
                                &batch.source,
                                &batch.cid,
                                50,
                            )?;
                            let closed_since =
                                now.saturating_sub(ingest::CLOSED_CONTEXT_WINDOW_MS);
                            let recent_closed = store
                                .recent_closed_todos_in_conv(
                                    &batch.source,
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
                                    projects: projects.clone(),
                                },
                            )))
                        }
                    } else {
                        // 超龄旧任务或显式切换到其他项目：交回常规门禁与 Stage 3 分诊
                        None
                    }
                } else if quoted_todo.status == "done"
                    && group_quote_allowed
                    && ingest::is_batch_closing_remark(&batch)
                {
                    append_batch_to_closed_todo(store, &quoted_todo.id, &batch)?;
                    record_triage_audit_at(
                        TriageAuditParams {
                            store,
                            audit_enabled: ctx.settings.audit_enabled,
                            batch: &batch,
                            conv_type,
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
                        },
                        ctx.clock.now_ms(),
                    );
                    settle_batch(store, settled, &batch)?;
                    Some(FastPath::Handled(false))
                } else if quoted_todo.status == "voided"
                    && ((conv.kind != ConvKind::Direct && !batch.mentions_me)
                        || ingest::should_block_by_voided_cooldown(
                            &batch,
                            conv.kind,
                            &quoted_todo,
                            &projects,
                            now,
                        ))
                {
                    record_triage_audit_at(
                        TriageAuditParams {
                            store,
                            audit_enabled: ctx.settings.audit_enabled,
                            batch: &batch,
                            conv_type,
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
                        },
                        ctx.clock.now_ms(),
                    );
                    settle_batch(store, settled, &batch)?;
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
            return Ok(res);
        }

        let active_in_conv = store.latest_unfinished_todo_in_conv(&batch.source, &batch.cid)?;
        let rep = batch.as_representative();
        match ingest::match_incoming(
            &rep,
            &conv,
            &bindings,
            &projects,
            ctx.settings.auto_recognize_unbound,
            active_in_conv.as_ref(),
        ) {
            None => {
                let matched_binding = match conv.kind {
                    ConvKind::Group => {
                        ingest::find_group_binding(&bindings, &conv.source, &conv.conv_id)
                    }
                    ConvKind::Direct => ingest::find_direct_binding(
                        &bindings,
                        &conv.source,
                        &conv.conv_id,
                        &batch.sender_id,
                        &conv.peer_id,
                    ),
                };
                let group_all_binding = conv.kind == ConvKind::Group
                    && matched_binding.is_some_and(|b| b.trigger_mode == "all");
                if conv.kind == ConvKind::Direct
                    || batch.mentions_me
                    || batch.mentions_all
                    || active_in_conv.is_some()
                    || group_all_binding
                {
                    let skip_rule =
                        if !ctx.settings.auto_recognize_unbound && matched_binding.is_none() {
                            "unbound_whitelist_skip"
                        } else if group_all_binding && !batch.mentions_me && batch.mentions_others {
                            "group_all_mentions_others"
                        } else {
                            "not_matched_trigger"
                        };
                    record_triage_audit_at(
                        TriageAuditParams {
                            store,
                            audit_enabled: ctx.settings.audit_enabled,
                            batch: &batch,
                            conv_type,
                            conv_title: &conv.title,
                            trigger: "none",
                            is_outbound_reply: false,
                            stage: "rule_filter",
                            outcome: "skip",
                            matched_rule: skip_rule,
                            target_todo_id: None,
                            model: "",
                            raw_response: "",
                            decision_json: "",
                            duration_ms: 0,
                            usage: None,
                        },
                        ctx.clock.now_ms(),
                    );
                }
                settle_batch(store, settled, &batch)?;
                Ok(FastPath::Handled(false))
            }
            Some(cand) => {
                let active_in_ack_window = active_in_conv.as_ref().is_some_and(|a| {
                    let last_t = a
                        .messages
                        .last()
                        .map(|m| m.msg_time)
                        .unwrap_or(a.msg_time);
                    a.sender_id == batch.sender_id
                        && batch.first_time >= last_t
                        && batch.first_time - last_t <= ingest::FOLLOWUP_WINDOW_MS
                });
                if matches!(cand.trigger.as_str(), "direct" | "group_all")
                    && active_in_ack_window
                    && ingest::is_batch_short_non_actionable_ack(&batch)
                {
                    let active_id = active_in_conv.as_ref().unwrap().id.clone();
                    let _ = append_batch_silent(store, &active_id, &batch)?;
                    record_triage_audit_at(
                        TriageAuditParams {
                            store,
                            audit_enabled: ctx.settings.audit_enabled,
                            batch: &batch,
                            conv_type,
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
                        },
                        ctx.clock.now_ms(),
                    );
                    settle_batch(store, settled, &batch)?;
                    Ok(FastPath::Handled(false))
                } else if cand.trigger == "group_all"
                    && ctx.settings.filter_chitchat
                    && ingest::is_batch_short_non_actionable_ack(&batch)
                {
                    record_triage_audit_at(
                        TriageAuditParams {
                            store,
                            audit_enabled: ctx.settings.audit_enabled,
                            batch: &batch,
                            conv_type,
                            conv_title: &conv.title,
                            trigger: &cand.trigger,
                            is_outbound_reply: false,
                            stage: "rule_filter",
                            outcome: "skip",
                            matched_rule: "group_all_non_actionable_ack",
                            target_todo_id: None,
                            model: "",
                            raw_response: "",
                            decision_json: "",
                            duration_ms: 0,
                            usage: None,
                        },
                        ctx.clock.now_ms(),
                    );
                    settle_batch(store, settled, &batch)?;
                    Ok(FastPath::Handled(false))
                } else if matches!(cand.trigger.as_str(), "direct")
                    && ctx.settings.auto_merge_followups
                    && active_in_conv
                        .as_ref()
                        .is_some_and(|a| ingest::should_fast_merge_direct(&batch, a, &projects))
                {
                    let target = active_in_conv.unwrap();
                    let unfinished =
                        store.list_unfinished_todos_in_conv(&batch.source, &batch.cid, 50)?;
                    let closed_since = now.saturating_sub(ingest::CLOSED_CONTEXT_WINDOW_MS);
                    let recent_closed = store
                        .recent_closed_todos_in_conv(&batch.source, &batch.cid, closed_since, 2)
                        .unwrap_or_default();
                    Ok(FastPath::NeedsSupervision(Box::new(
                        SupervisionContextData {
                            target,
                            trigger: cand.trigger.clone(),
                            fallback_cand: Some(cand),
                            unfinished,
                            recent_closed,
                            projects,
                        },
                    )))
                } else {
                    let unfinished =
                        store.list_unfinished_todos_in_conv(&batch.source, &batch.cid, 50)?;
                    let closed_since = now.saturating_sub(ingest::CLOSED_CONTEXT_WINDOW_MS);
                    let recent_closed = store
                        .recent_closed_todos_in_conv(&batch.source, &batch.cid, closed_since, 2)
                        .unwrap_or_default();
                    Ok(FastPath::NeedsTriage(Box::new(TriageContextData {
                        cand,
                        has_active: active_in_conv.is_some(),
                        unfinished,
                        recent_closed,
                        projects,
                    })))
                }
            }
        }
    })?;

    let (cand, has_active, unfinished, recent_closed, projects) = match fast {
        FastPath::Handled(changed) => {
            return Ok(BatchEventOutcome::Settled {
                changed,
                last_time: batch.last_time,
            });
        }
        FastPath::NeedsSupervision(sup_data) => {
            let SupervisionContextData {
                target,
                trigger,
                fallback_cand,
                unfinished,
                recent_closed,
                projects,
            } = *sup_data;
            let reply_body = ingest::extract_batch_reply_body(&batch);
            let sup_ctx = FollowupSupervisionContext {
                platform_label: ctx.platform_label,
                conv_type,
                conv_title: &conv.title,
                active_todo: &target,
                new_sender_is_mine: false,
                new_sender_name: &batch.sender_name,
                new_text: &reply_body,
                new_images: &batch.images,
                cancel: ctx.cancel,
            };
            let sup = ctx
                .engine
                .supervise(ctx.model_settings, ctx.api_key, &sup_ctx);
            if crate::pipeline::is_cancelled(ctx.cancel) {
                return Ok(BatchEventOutcome::Deferred {
                    first_time: batch.first_time,
                });
            }
            let sup_json = if ctx.settings.audit_enabled {
                serde_json::to_string(&sup.decision).unwrap_or_default()
            } else {
                String::new()
            };
            let sup_model = if !sup.fallback_used || sup.usage.is_some() {
                ctx.model_settings.model.as_str()
            } else {
                ""
            };

            if sup.decision.action == "new_task" {
                if let Some(cand) = fallback_cand {
                    host.with_store(|store| {
                        record_triage_audit_at(
                            TriageAuditParams {
                                store,
                                audit_enabled: ctx.settings.audit_enabled,
                                batch: &batch,
                                conv_type,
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
                            },
                            ctx.clock.now_ms(),
                        );
                        Ok(())
                    })?;
                    (cand, true, unfinished, recent_closed, projects)
                } else {
                    host.with_store_and_settled(|store, settled| {
                        record_triage_audit_at(
                            TriageAuditParams {
                                store,
                                audit_enabled: ctx.settings.audit_enabled,
                                batch: &batch,
                                conv_type,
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
                            },
                            ctx.clock.now_ms(),
                        );
                        settle_batch(store, settled, &batch)?;
                        Ok(())
                    })?;
                    return Ok(BatchEventOutcome::Settled {
                        changed: false,
                        last_time: batch.last_time,
                    });
                }
            } else {
                let changed = host.with_store_and_settled(|store, settled| {
                    // 重新加锁后回查最新任务状态，避免裁判期间用户已完成/作废/忽略导致终态任务复活（TOCTOU）
                    let latest_target = store.get_todo(&target.id)?;
                    let still_active = latest_target.as_ref().is_some_and(|t| {
                        matches!(
                            t.status.as_str(),
                            "captured" | "pending" | "detecting" | "reviewing" | "failed" | "stopped"
                        )
                    });
                    if !still_active {
                        record_triage_audit_at(
                            TriageAuditParams {
                                store,
                                audit_enabled: ctx.settings.audit_enabled,
                                batch: &batch,
                                conv_type,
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
                            },
                            ctx.clock.now_ms(),
                        );
                        settle_batch(store, settled, &batch)?;
                        return Ok(false);
                    }
                    let fresh_target = latest_target.unwrap();
                    let fresh_projects = store.list_projects()?;
                    if let Some(ref usage) = sup.usage {
                        let _ = store.add_todo_usage(
                            &fresh_target.id,
                            usage,
                            &ctx.model_settings.model,
                        );
                    }
                    let (outcome_label, matched_rule, changed) =
                        match sup.decision.action.as_str() {
                            "append_silent" => {
                                let _ = append_batch_silent(store, &fresh_target.id, &batch)?;
                                ("append_silent", "supervisor_append_silent", false)
                            }
                            "stop_resolved" => {
                                let _ = append_batch_silent(store, &fresh_target.id, &batch)?;
                                let stop_reason = if sup.decision.reason.trim().is_empty() {
                                    CANCEL_REASON_RESOLVED_BY_SENDER.to_string()
                                } else {
                                    format!(
                                        "{}（{}）",
                                        CANCEL_REASON_RESOLVED_BY_SENDER,
                                        sup.decision.reason.trim()
                                    )
                                };
                                let stopped = store
                                    .stop_todo_if_active(&fresh_target.id, Some(&stop_reason))
                                    .unwrap_or(false);
                                if stopped {
                                    host.signal_cancel_with_reason(
                                        &fresh_target.id,
                                        CANCEL_REASON_RESOLVED_BY_SENDER.to_string(),
                                    );
                                }
                                ("stop_resolved", "supervisor_stop_resolved", stopped)
                            }
                            _ => {
                                let paused_by_live_chat = matches!(
                                    fresh_target.status.as_str(),
                                    "stopped" | "reviewing"
                                ) && ingest::is_live_human_takeover(
                                    &fresh_target,
                                    batch.last_time,
                                );
                                let has_projects = fresh_target
                                    .project_ids
                                    .iter()
                                    .any(|pid| fresh_projects.iter().any(|p| &p.id == pid));
                                let proj_ok = append_project_compatible(
                                    &fresh_target,
                                    &reply_body,
                                    &[],
                                    &fresh_projects,
                                );
                                let allow_requeue = !paused_by_live_chat
                                    && ctx.analyze_enabled
                                    && fresh_target.status != "captured"
                                    && fresh_target.routing_mode != "revoked"
                                    && (fresh_target.status != "stopped" || has_projects)
                                    && proj_ok;
                                let notify_captured = !allow_requeue
                                    && !paused_by_live_chat
                                    && fresh_target.routing_mode != "revoked"
                                    && proj_ok
                                    && (!ctx.analyze_enabled || fresh_target.status == "captured");
                                let changed = if notify_captured {
                                    append_batch_touch(store, &fresh_target.id, &batch)?
                                } else {
                                    append_and_steer_or_requeue(
                                        host,
                                        store,
                                        &fresh_target.id,
                                        &batch,
                                        allow_requeue,
                                    )?
                                };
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
                    record_triage_audit_at(
                        TriageAuditParams {
                            store,
                            audit_enabled: ctx.settings.audit_enabled,
                            batch: &batch,
                            conv_type,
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
                        },
                        ctx.clock.now_ms(),
                    );
                    settle_batch(store, settled, &batch)?;
                    Ok(changed)
                })?;
                return Ok(BatchEventOutcome::Settled {
                    changed,
                    last_time: batch.last_time,
                });
            }
        }
        FastPath::NeedsTriage(triage_data) => (
            triage_data.cand,
            triage_data.has_active,
            triage_data.unfinished,
            triage_data.recent_closed,
            triage_data.projects,
        ),
    };

    // 阶段 2.9：从只读 SourceSession 拉取该会话近 60 分钟最多 40 条前置原始消息（零 AI 成本）
    const RECENT_LOOKBACK_LIMIT: usize = 40;
    let recent_raw = if ctx.caps.history_query {
        ctx.session
            .recent_before(
                &batch.cid,
                batch.first_time.saturating_sub(1),
                ingest::OUTBOUND_LOOKBACK_MS,
                RECENT_LOOKBACK_LIMIT,
            )
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let reached_limit = recent_raw.len() >= RECENT_LOOKBACK_LIMIT;
    let is_outbound_reply = ingest::is_batch_outbound_initiated_reply(
        conv.kind,
        &batch,
        ctx.self_names,
        &recent_raw,
        reached_limit,
        has_active,
    );

    // 纯规则：单聊由我方主动发起，且对方回复仅为普通回答/进度同步 -> 直接忽略
    if is_outbound_reply
        && conv.kind == ConvKind::Direct
        && batch.images.is_empty()
        && ingest::is_batch_likely_outbound_answer_only(&batch)
    {
        host.with_store_and_settled(|store, settled| {
            record_triage_audit_at(
                TriageAuditParams {
                    store,
                    audit_enabled: ctx.settings.audit_enabled,
                    batch: &batch,
                    conv_type,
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
                },
                ctx.clock.now_ms(),
            );
            settle_batch(store, settled, &batch)?;
            Ok(())
        })?;
        return Ok(BatchEventOutcome::Settled {
            changed: false,
            last_time: batch.last_time,
        });
    }

    // 纯规则：终态冷却窗（done 收尾客套 + voided 同人延续，均基于消息时间戳评估）
    if let Some(latest_done) = recent_closed.iter().find(|t| t.status == "done") {
        let sender_ok = conv.kind == ConvKind::Direct
            || batch.sender_id == latest_done.sender_id
            || batch.mentions_me
            || cand.trigger == "group_all";
        if sender_ok
            && batch.first_time >= latest_done.msg_time
            && batch.first_time
                >= latest_done
                    .updated_at
                    .saturating_sub(ingest::CLOCK_SKEW_TOLERANCE_MS)
            && batch.first_time.saturating_sub(latest_done.updated_at) <= ingest::DONE_COOLDOWN_MS
            && ingest::is_batch_closing_remark(&batch)
        {
            host.with_store_and_settled(|store, settled| {
                let _ = append_batch_to_closed_todo(store, &latest_done.id, &batch);
                record_triage_audit_at(
                    TriageAuditParams {
                        store,
                        audit_enabled: ctx.settings.audit_enabled,
                        batch: &batch,
                        conv_type,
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
                    },
                    ctx.clock.now_ms(),
                );
                settle_batch(store, settled, &batch)?;
                Ok(())
            })?;
            return Ok(BatchEventOutcome::Settled {
                changed: false,
                last_time: batch.last_time,
            });
        }
    }
    if let Some(latest_voided) = recent_closed.iter().find(|t| t.status == "voided") {
        if ingest::should_block_by_voided_cooldown(&batch, conv.kind, latest_voided, &projects, now)
        {
            host.with_store_and_settled(|store, settled| {
                record_triage_audit_at(
                    TriageAuditParams {
                        store,
                        audit_enabled: ctx.settings.audit_enabled,
                        batch: &batch,
                        conv_type,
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
                    },
                    ctx.clock.now_ms(),
                );
                settle_batch(store, settled, &batch)?;
                Ok(())
            })?;
            return Ok(BatchEventOutcome::Settled {
                changed: false,
                last_time: batch.last_time,
            });
        }
    }

    // 同会话最近 1 小时聊天记录（含对方与我的回复）：供分诊上下文与「我主动发起」前文补齐使用
    let raw_history = if ctx.caps.history_query {
        ctx.session
            .history(
                &batch.cid,
                batch.first_time.saturating_sub(HISTORY_WINDOW_MS),
                batch.first_time,
                60,
            )
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let batch_refs: HashSet<&str> = batch.messages.iter().map(|m| m.msg_id()).collect();
    let history: Vec<HistoryMessage> = raw_history
        .iter()
        .filter(|m| !batch_refs.contains(m.msg_id()))
        .filter(|m| !m.is_system && !m.sender_is_bot && !m.text.trim().is_empty())
        .map(|m| HistoryMessage {
            sender_name: if m.is_mine {
                "我".to_string()
            } else if m.sender_name.is_empty() {
                m.sender_id.clone()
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
    let recent_chat: Vec<RecentChatLine> = recent_raw[recent_chat_start..]
        .iter()
        .filter(|m| m.created_at < batch.first_time)
        .map(|m| RecentChatLine {
            msg_time: m.created_at,
            sender_name: if m.sender_name.is_empty() {
                m.sender_id.clone()
            } else {
                m.sender_name.clone()
            },
            is_mine: m.is_mine,
            text: m.text.clone(),
        })
        .collect();

    let reply_body = ingest::extract_batch_reply_body(&batch);
    let triage_ctx = TriageContext {
        platform_label: ctx.platform_label,
        cid: &batch.cid,
        conv_type,
        conv_title: &conv.title,
        sender_name: &batch.sender_name,
        content: &batch.combined_text,
        reply_body: &reply_body,
        trigger: &cand.trigger,
        now_ms: now,
        history: &history,
        images: &batch.images,
        allowed_image_roots: ctx.allowed_image_roots,
        bound_projects: &cand.bound_projects,
        all_projects: &projects,
        unfinished_todos: &unfinished,
        recent_closed_todos: &recent_closed,
        recent_chat: &recent_chat,
        is_outbound_reply,
        fallback_all: ctx.settings.fallback_all_projects,
        auto_merge: ctx.settings.auto_merge_followups,
        filter_chitchat: ctx.settings.filter_chitchat,
        cancel: ctx.cancel,
    };

    // 阶段 3：完全在互斥锁外执行远程分诊请求
    let triage_outcome = ctx
        .engine
        .triage(ctx.model_settings, ctx.api_key, &triage_ctx);
    if crate::pipeline::is_cancelled(ctx.cancel) || triage_outcome.stage == "cancelled" {
        return Ok(BatchEventOutcome::Deferred {
            first_time: batch.first_time,
        });
    }
    let decision_json = if ctx.settings.audit_enabled {
        serde_json::to_string(&triage_outcome.decision).unwrap_or_default()
    } else {
        String::new()
    };
    let triage_model =
        if triage_outcome.stage == "ai_triage" || triage_outcome.usage.is_some() {
            ctx.model_settings.model.as_str()
        } else {
            ""
        };

    // 若识别模型标记依赖前文、产生了前文备注，或消息较短/含指代词，提取触发前 30 分钟内的一手原始会话前文直传 Stage 2
    let recent_context = if triage_outcome.decision.needs_context
        || !triage_outcome.decision.context_summary.trim().is_empty()
        || ingest::needs_recent_context_heuristic(&reply_body)
    {
        format_recent_context_excerpt(&history, batch.first_time)
    } else {
        String::new()
    };

    // 阶段 4：短持锁读取最新项目列表并落库任务识别结果（防止识别期间删除的项目被写入新任务）
    let created_now = ctx.clock.now_ms();
    let changed = host.with_store_and_settled(|store, settled| {
        let fresh_projects = store.list_projects()?;
        let fresh_bound_projects: Vec<Project> = cand
            .bound_projects
            .iter()
            .filter_map(|bp| fresh_projects.iter().find(|p| p.id == bp.id).cloned())
            .collect();
        let res = apply_triage_decision(
            host,
            store,
            created_now,
            &fresh_bound_projects,
            &fresh_projects,
            ctx.settings.fallback_all_projects,
            ctx.analyze_enabled,
            &batch,
            conv_type,
            &conv.title,
            &cand.trigger,
            &cand.hint,
            is_outbound_reply,
            &recent_closed,
            triage_outcome.decision,
            &preceding,
            &recent_context,
            triage_outcome.usage.as_ref(),
            triage_model,
        )?;
        record_triage_audit_at(
            TriageAuditParams {
                store,
                audit_enabled: ctx.settings.audit_enabled,
                batch: &batch,
                conv_type,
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
            },
            created_now,
        );
        settle_batch(store, settled, &batch)?;
        Ok(res.changed)
    })?;

    Ok(BatchEventOutcome::Settled {
        changed,
        last_time: batch.last_time,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_triage_decision<H: PipelineHost>(
    host: &H,
    store: &AppStore,
    now_ms: i64,
    bound_projects: &[Project],
    all_projects: &[Project],
    fallback_all: bool,
    analyze_enabled: bool,
    batch: &ingest::MessageBatch,
    conv_type: &str,
    conv_title: &str,
    trigger: &str,
    custom_prompt: &str,
    is_outbound_reply: bool,
    recent_closed: &[Todo],
    decision: TriageDecision,
    preceding: &[PrecedingMessage],
    recent_context: &str,
    triage_usage: Option<&TokenUsage>,
    triage_model: &str,
) -> Result<AppliedTriage> {
    let reply_body = ingest::extract_batch_reply_body(batch);
    let mut reroute_append_to_create = false;
    if matches!(
        decision.action.as_str(),
        "append" | "append_silent" | "stop_resolved"
    ) {
        let matched_target = if let Some(target_id) = decision.target_task_id.as_deref() {
            store.get_todo(target_id)?.filter(|t| {
                t.source == batch.source
                    && t.cid == batch.cid
                    && matches!(
                        t.status.as_str(),
                        "captured" | "pending" | "detecting" | "reviewing" | "failed" | "stopped"
                    )
            })
        } else {
            None
        };

        let Some(target) = matched_target else {
            // 目标任务在分诊期间已完成/作废/忽略/删除，或模型给出了无效 targetTaskId：
            // 严禁把 stop_resolved / append_silent / append 穿透新建为 pending 任务（防止 TOCTOU 误建）。
            return Ok(AppliedTriage {
                changed: false,
                outcome: "skip",
                target_todo_id: None,
            });
        };

        let target_id = target.id.as_str();
        let decision_project_ids = resolve_project_refs(&decision.project_ids, all_projects);
        if decision.action == "append"
            && !append_project_compatible(&target, &reply_body, &decision_project_ids, all_projects)
        {
            // 目标仍未完成但新消息明确指向另一项目：仅允许该场景穿透改建新任务
            reroute_append_to_create = true;
        } else {
            if let Some(usage) = triage_usage {
                if let Err(err) = store.add_todo_usage(target_id, usage, triage_model) {
                    eprintln!(
                        "[dingtalkmate] 写入追问分诊 Token 用量失败（todo={target_id}）：{err}"
                    );
                }
            }
            if decision.action == "stop_resolved" {
                let _ = append_batch_silent(store, target_id, batch)?;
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
                    host.signal_cancel_with_reason(
                        target_id,
                        CANCEL_REASON_RESOLVED_BY_SENDER.to_string(),
                    );
                }
                return Ok(AppliedTriage {
                    changed: stopped,
                    outcome: "stop_resolved",
                    target_todo_id: Some(target_id.to_string()),
                });
            }
            if decision.action == "append_silent" {
                let _ = append_batch_silent(store, target_id, batch)?;
                return Ok(AppliedTriage {
                    changed: false,
                    outcome: "append_silent",
                    target_todo_id: Some(target_id.to_string()),
                });
            }
            let is_ack = ingest::is_batch_short_non_actionable_ack(batch);
            let paused_by_live_chat = matches!(target.status.as_str(), "stopped" | "reviewing")
                && ingest::is_live_human_takeover(&target, batch.last_time);
            let has_projects = target
                .project_ids
                .iter()
                .any(|pid| all_projects.iter().any(|p| &p.id == pid));
            let allow_requeue = !is_ack
                && !paused_by_live_chat
                && analyze_enabled
                && target.status != "captured"
                && target.routing_mode != "revoked"
                && (target.status != "stopped" || has_projects);
            let notify_captured = !allow_requeue
                && !is_ack
                && !paused_by_live_chat
                && target.routing_mode != "revoked"
                && (!analyze_enabled || target.status == "captured");
            let changed = if notify_captured {
                append_batch_touch(store, target_id, batch)?
            } else {
                append_and_steer_or_requeue(host, store, target_id, batch, allow_requeue)?
            };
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

    if decision.action == "ignore_closed" {
        let mut closed_id = None;
        if let Some(closed) = recent_closed.iter().find(|t| t.status == "done") {
            let _ = append_batch_to_closed_todo(store, &closed.id, batch);
            closed_id = Some(closed.id.clone());
        }
        return Ok(AppliedTriage {
            changed: false,
            outcome: "ignore_closed",
            target_todo_id: closed_id,
        });
    }

    if decision.action == "ignore" && is_outbound_reply {
        return Ok(AppliedTriage {
            changed: false,
            outcome: "ignore",
            target_todo_id: None,
        });
    }

    // 仅允许显式 create / ignore（或项目不兼容的 append 改建）进入建单逻辑；未知非法 action 直接跳过
    if !reroute_append_to_create && !matches!(decision.action.as_str(), "create" | "ignore") {
        return Ok(AppliedTriage {
            changed: false,
            outcome: "skip",
            target_todo_id: None,
        });
    }

    if trigger == "followup" {
        return Ok(AppliedTriage {
            changed: false,
            outcome: "skip",
            target_todo_id: None,
        });
    }

    let alias_scope = if fallback_all {
        all_projects
    } else {
        bound_projects
    };
    let mut valid_project_ids = resolve_project_refs(&decision.project_ids, alias_scope);
    // 任务识别阶段不再主动猜全量项目：仅优先附带该会话已绑定的默认项目（零 AI 成本）；
    // 未绑定项目的任务留空，由任务分析模型在 Stage 2 按需决定是否查本地项目库或纯上下文分析。
    if valid_project_ids.is_empty() && decision.action != "ignore" {
        let bound_hits = match_projects_by_alias(&reply_body, bound_projects);
        if !bound_hits.is_empty() {
            valid_project_ids = bound_hits;
        } else {
            for p in bound_projects {
                if !valid_project_ids.contains(&p.id) {
                    valid_project_ids.push(p.id.clone());
                }
            }
        }
    }

    let bound_ids: Vec<&str> = bound_projects.iter().map(|p| p.id.as_str()).collect();
    let (routing_mode, routing_reason) = if decision.action == "ignore" {
        let mode = if !bound_projects.is_empty() {
            "bound"
        } else {
            "unassigned"
        };
        (mode.to_string(), decision.routing_reason.clone())
    } else if valid_project_ids.is_empty() {
        let reason = if decision.routing_reason.trim().is_empty() {
            if !analyze_enabled {
                "任务分析未启用，已生成待处理任务".to_string()
            } else if fallback_all && !all_projects.is_empty() {
                "未预先绑定项目，将在任务分析阶段按需匹配项目或基于对话分析".to_string()
            } else {
                "未关联本地项目，将基于对话上下文进行分析".to_string()
            }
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
    let new_todo = NewTodo {
        source: batch.source.clone(),
        msg_key: first_msg.msg_ref.display_key(),
        msg_id: first_msg.msg_id().to_string(),
        cid: batch.cid.clone(),
        conv_type: conv_type.to_string(),
        conv_title: conv_title.to_string(),
        sender_id: batch.sender_id.clone(),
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
        created_at: now_ms,
        custom_prompt: custom_prompt.to_string(),
        context_summary: decision.context_summary.trim().to_string(),
        recent_context: recent_context.trim().to_string(),
        usage: triage_usage.cloned(),
        usage_model: if triage_usage.is_some() {
            triage_model.to_string()
        } else {
            String::new()
        },
    };

    let initial_status = if decision.action == "ignore" {
        "ignored"
    } else if analyze_enabled {
        "pending"
    } else {
        "captured"
    };
    let preceding_slice: &[PrecedingMessage] = if decision.action == "ignore" {
        &[]
    } else {
        preceding
    };
    let extra_messages: Vec<ExtraTaskMessage<'_>> = batch
        .messages
        .iter()
        .skip(1)
        .map(|m| {
            let sender_name = if m.sender_name.is_empty() {
                batch.sender_name.as_str()
            } else {
                m.sender_name.as_str()
            };
            ExtraTaskMessage {
                msg_ref: &m.msg_ref,
                sender_id: &m.sender_id,
                sender_name,
                is_mine: false,
                content: &m.text,
                reply_body: m.effective_reply_body(),
                msg_time: m.created_at,
                auto_merged: true,
                images: &m.images,
            }
        })
        .collect();

    let Some(inserted) = store.create_todo_atomic(&CreateTodoAtomicParams {
        todo: &new_todo,
        initial_status,
        first_msg_content: &first_msg.text,
        first_msg_reply_body: first_msg.effective_reply_body(),
        first_msg_images: &first_msg.images,
        preceding: preceding_slice,
        extra_messages: &extra_messages,
    })?
    else {
        return Ok(AppliedTriage {
            changed: false,
            outcome: "skip",
            target_todo_id: None,
        });
    };
    let outcome = if decision.action == "ignore" {
        "ignore"
    } else {
        "create"
    };
    Ok(AppliedTriage {
        changed: true,
        outcome,
        target_todo_id: Some(inserted.id),
    })
}
