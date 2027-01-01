//! 我方发出的消息处理：时间线追加、0ms 人工接管刹车与独立轻量 AI 裁判。

use crate::{
    chat::{ChatMessage, ConvKind},
    error::Result,
    inference::FollowupSupervisionContext,
    ingest,
    model::Todo,
    pipeline::{
        PipelineCtx, PipelineHost, TriageAuditParams, human_takeover_reason, is_cancelled,
        record_triage_audit_at,
    },
};

pub enum MineEventOutcome {
    Settled { changed: usize },
    Deferred { created_at: i64 },
}

pub fn handle_mine_event<H: PipelineHost>(
    host: &H,
    ctx: &PipelineCtx<'_>,
    message: ChatMessage,
) -> Result<MineEventOutcome> {
    let conv_info = ctx.session.conversation(message.conv_id())?;
    let is_single = conv_info
        .as_ref()
        .map(|c| c.kind == ConvKind::Direct)
        .unwrap_or(false);
    let conv_type_str = conv_info
        .as_ref()
        .map(|c| c.kind.as_str())
        .unwrap_or("group");
    let conv_title_str = conv_info
        .as_ref()
        .map(|c| c.title.as_str())
        .unwrap_or("");
    let takeover_reason = human_takeover_reason(ctx.platform_label);

    let mut changed = 0usize;
    let mut supervisor_target: Option<Todo> = None;

    host.with_store_and_settled(|store, settled| {
        if !message.is_system && (!message.text.trim().is_empty() || !message.images.is_empty()) {
            // 群聊优先按显式 quote_msg_id 定位被回复的任务，避免大群回复另一位同事时误刹车当前任务
            let quoted_target = if let Some(qmid) = message.quote_msg_id() {
                store
                    .find_todo_by_msg_ref(message.source(), message.conv_id(), qmid)?
                    .filter(|t| {
                        matches!(
                            t.status.as_str(),
                            "captured" | "pending" | "detecting" | "reviewing" | "failed" | "stopped"
                        )
                    })
            } else {
                None
            };
            let is_explicit_quote = quoted_target.is_some();
            let active_opt = if quoted_target.is_some() {
                quoted_target
            } else if !is_single && message.quote_msg_id().is_some() {
                // 群聊中显式引用了一条非任务消息：不要错挂到其他活跃任务上
                None
            } else {
                store.latest_unfinished_todo_in_conv(message.source(), message.conv_id())?
            };

            if let Some(active) = active_opt {
                let last_msg_time = active
                    .messages
                    .last()
                    .map(|m| m.msg_time)
                    .unwrap_or(active.msg_time);
                let mentions_task_sender = !active.sender_name.is_empty()
                    && message.text.contains(&format!("@{}", active.sender_name));
                let group_attach_ok = is_single
                    || is_explicit_quote
                    || mentions_task_sender
                    || (!message.mentions.others
                        && message.created_at.saturating_sub(last_msg_time)
                            <= ingest::LIVE_TAKEOVER_WINDOW_MS);

                // 仅把任务创建之后的本人消息追加到时间线；更早的消息由新建任务时按发起前文统一补齐
                if message.created_at >= active.msg_time && group_attach_ok {
                    let reply_body = message.effective_reply_body();
                    // 人工接管刹车（单聊默认启用；群聊需明确引用或 @原发起人，防止大群误刹车）：
                    // 1) 0ms 规则：pending/detecting + 零歧义确定性短答/已修复；或 15 分钟内我方实时乒乓 >= 2 条；
                    // 2) 独立轻量 AI 裁判：pending/detecting 期间我方发出实质回复时，判断是否已一次性完整答复。
                    let takeover_eligible =
                        is_single || is_explicit_quote || mentions_task_sender;
                    let is_active_detect =
                        matches!(active.status.as_str(), "pending" | "detecting");
                    let instant_answer = ingest::is_human_instant_direct_answer(reply_body);
                    let live_takeover = ingest::would_be_live_human_takeover(
                        &active,
                        reply_body,
                        message.created_at,
                    );
                    let needs_supervisor = takeover_eligible
                        && is_active_detect
                        && !instant_answer
                        && !live_takeover
                        && ingest::needs_mine_supervisor_check(reply_body);

                    if needs_supervisor {
                        // 延后落库与结算直至轻量裁判完成：若停机取消打断裁判，返回 Deferred，
                        // 下次启动会重新拉取并完成裁判，避免漏刹车或写入虚假 fallback 审计。
                        supervisor_target = Some(active);
                        return Ok(());
                    }

                    let updated = store.append_task_message_with_images(
                        &active.id,
                        &message.msg_ref,
                        &message.sender_id,
                        "我",
                        true,
                        &message.text,
                        reply_body,
                        message.created_at,
                        true,
                        false,
                        &message.images,
                    )?;
                    if takeover_eligible
                        && matches!(updated.status.as_str(), "pending" | "detecting")
                        && (instant_answer || live_takeover)
                    {
                        if store
                            .stop_todo_if_active(&updated.id, Some(&takeover_reason))
                            .unwrap_or(false)
                        {
                            host.signal_cancel_with_reason(&updated.id, takeover_reason.clone());
                        }
                    }
                    changed += 1;
                }
            }
        }
        settled.mark(message.msg_ref.clone());
        store.mark_settled_message(&message.msg_ref)?;
        Ok(())
    })?;

    // 在锁外执行独立轻量 AI 裁判（<1s，无工具，关 thinking），判断我方是否已直接完成答复
    if let Some(target_todo) = supervisor_target {
        if is_cancelled(ctx.cancel) {
            return Ok(MineEventOutcome::Deferred {
                created_at: message.created_at,
            });
        }
        let reply_body = message.effective_reply_body();
        let sup_ctx = FollowupSupervisionContext {
            platform_label: ctx.platform_label,
            conv_type: conv_type_str,
            conv_title: conv_title_str,
            active_todo: &target_todo,
            new_sender_is_mine: true,
            new_sender_name: "我",
            new_text: reply_body,
            new_images: &message.images,
            cancel: ctx.cancel,
        };
        let sup = ctx
            .engine
            .supervise(ctx.model_settings, ctx.api_key, &sup_ctx);
        if is_cancelled(ctx.cancel) {
            return Ok(MineEventOutcome::Deferred {
                created_at: message.created_at,
            });
        }
        let sup_json = if ctx.settings.audit_enabled {
            serde_json::to_string(&sup.decision).unwrap_or_default()
        } else {
            String::new()
        };
        let now_audit = ctx.clock.now_ms();
        host.with_store_and_settled(|store, settled| {
            // 重新加锁后核查目标任务是否仍存在，避免裁判期间被删除导致 append 报错
            if store.get_todo(&target_todo.id)?.is_some() {
                store.append_task_message_with_images(
                    &target_todo.id,
                    &message.msg_ref,
                    &message.sender_id,
                    "我",
                    true,
                    &message.text,
                    reply_body,
                    message.created_at,
                    true,
                    false,
                    &message.images,
                )?;
                changed += 1;
                if let Some(ref usage) = sup.usage {
                    let _ =
                        store.add_todo_usage(&target_todo.id, usage, &ctx.model_settings.model);
                }
                let mut outcome_label = "append_silent";
                if sup.decision.action == "stop_resolved" {
                    let stop_reason = if sup.decision.reason.trim().is_empty() {
                        takeover_reason.clone()
                    } else {
                        format!("{}（{}）", takeover_reason, sup.decision.reason.trim())
                    };
                    if store
                        .stop_todo_if_active(&target_todo.id, Some(&stop_reason))
                        .unwrap_or(false)
                    {
                        host.signal_cancel_with_reason(&target_todo.id, takeover_reason.clone());
                        outcome_label = "stop_resolved";
                        changed += 1;
                    }
                }
                let mine_batch = ingest::MessageBatch::from_single(message.clone());
                record_triage_audit_at(
                    TriageAuditParams {
                        store,
                        audit_enabled: ctx.settings.audit_enabled,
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
                            ctx.model_settings.model.as_str()
                        } else {
                            ""
                        },
                        raw_response: &sup.raw_response,
                        decision_json: &sup_json,
                        duration_ms: sup.duration_ms,
                        usage: sup.usage,
                    },
                    now_audit,
                );
            }
            settled.mark(message.msg_ref.clone());
            store.mark_settled_message(&message.msg_ref)?;
            Ok(())
        })?;
    }

    Ok(MineEventOutcome::Settled { changed })
}
