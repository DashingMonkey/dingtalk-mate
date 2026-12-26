//! 入站消息去重、历史补图与短间隔连发合批（Inbound Coalescing）。

use std::collections::HashMap;

use crate::{
    chat::{ChatMessage, MsgRef},
    error::Result,
    ingest,
    pipeline::PipelineHost,
    store,
};

pub enum PollEvent {
    Mine(ChatMessage),
    Batch(ingest::MessageBatch),
}

pub struct CoalescedEvents {
    pub events: Vec<PollEvent>,
    pub max_settled_ms: i64,
    pub backfilled_images: usize,
    pub backfill_candidates: Vec<(String, usize)>,
}

/// 过滤已落库/已忽略消息（锁外预检图片文件后批量补图，并收集待回补前文的任务），
/// 并按 `(conv_id, sender_id)` 在 15s 间隔且总跨度 <= 30s、相同 `merge_bucket` / `quote_msg_id` / `mentions.others` 内合批。
pub fn build_poll_events<H: PipelineHost>(
    host: &H,
    messages: &[ChatMessage],
    start_cursor: i64,
) -> Result<CoalescedEvents> {
    let mut events: Vec<PollEvent> = Vec::new();
    let mut open_batches: HashMap<(String, String), usize> = HashMap::new();
    let mut max_settled_ms = start_cursor;
    let mut backfill_candidates: Vec<(String, usize)> = Vec::new();
    let mut pending_image_syncs: Vec<(MsgRef, Vec<String>, Vec<String>)> = Vec::new();

    host.with_store_and_settled(|store, settled| {
        for (msg_idx, message) in messages.iter().enumerate() {
            if store.has_msg_ref(&message.msg_ref)? {
                if !message.images.is_empty() {
                    let stored = store.stored_image_state_for_ref(&message.msg_ref)?;
                    if stored.msg_images != message.images || stored.todo_out_of_sync {
                        pending_image_syncs.push((
                            message.msg_ref.clone(),
                            stored.all_paths,
                            message.images.clone(),
                        ));
                    }
                }
                if !message.is_mine
                    && !message.is_system
                    && !message.sender_is_bot
                    && (!message.text.trim().is_empty() || !message.images.is_empty())
                {
                    if let Some((task_id, status)) =
                        store.todo_id_and_status_by_msg_ref(&message.msg_ref)?
                    {
                        if !matches!(status.as_str(), "ignored" | "voided")
                            && !settled.is_backfill_checked(&task_id)
                            && !store.has_self_message_before(&task_id, message.created_at)?
                        {
                            backfill_candidates.push((task_id, msg_idx));
                        }
                    }
                }
                max_settled_ms = max_settled_ms.max(message.created_at);
                continue;
            }
            if settled.contains(&message.msg_ref) || store.is_settled_message(&message.msg_ref)? {
                settled.mark(message.msg_ref.clone());
                max_settled_ms = max_settled_ms.max(message.created_at);
                continue;
            }
            if message.is_mine {
                open_batches.retain(|(c, _), _| c != message.conv_id());
                events.push(PollEvent::Mine(message.clone()));
                continue;
            }
            if message.is_system
                || message.sender_is_bot
                || (message.text.trim().is_empty() && message.images.is_empty())
            {
                settled.mark(message.msg_ref.clone());
                store.mark_settled_message(&message.msg_ref)?;
                max_settled_ms = max_settled_ms.max(message.created_at);
                continue;
            }
            let batch_key = (message.conv_id().to_string(), message.sender_id.clone());
            let can_coalesce = open_batches.get(&batch_key).copied().and_then(|idx| {
                if let PollEvent::Batch(b) = &events[idx] {
                    let same_quote = b.quote_msg_id.as_deref() == message.quote_msg_id();
                    let last_msg = b.messages.last();
                    let same_bucket = last_msg.map(|m| m.merge_bucket) == Some(message.merge_bucket);
                    // 1200 等无 quote_msg_id 的引用消息仅在引用原文相同时才允许合并，避免串台
                    let same_quote_text =
                        if message.merge_bucket != 0 && message.quote_msg_id().is_none() {
                            let prev_qt = last_msg
                                .and_then(|m| m.quote.as_ref())
                                .map(|q| q.text.trim());
                            let cur_qt = message.quote.as_ref().map(|q| q.text.trim());
                            prev_qt == cur_qt
                        } else {
                            true
                        };
                    let same_other_mention = b.mentions_others == message.mentions.others;
                    let non_negative_delta =
                        message.created_at >= b.last_time && message.created_at >= b.first_time;
                    let under_caps = b.messages.len() < ingest::MAX_BATCH_MESSAGES
                        && b.combined_text.chars().count() + message.text.chars().count()
                            <= ingest::MAX_BATCH_CHARS;
                    if same_quote
                        && same_quote_text
                        && same_bucket
                        && same_other_mention
                        && non_negative_delta
                        && under_caps
                        && message.created_at - b.last_time <= ingest::COALESCE_GAP_MS
                        && message.created_at - b.first_time <= ingest::COALESCE_MAX_WAIT_MS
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
        Ok(())
    })?;

    let backfilled_images = if pending_image_syncs.is_empty() {
        0
    } else {
        // 在锁外完成磁盘 fs::metadata 统计，再以单事务短持锁写库
        let sizes = store::stat_image_paths(pending_image_syncs.iter().flat_map(|(_, old, new)| {
            old.iter()
                .map(String::as_str)
                .chain(new.iter().map(String::as_str))
        }));
        let updates: Vec<(MsgRef, Vec<String>)> = pending_image_syncs
            .into_iter()
            .map(|(r, _, new)| (r, new))
            .collect();
        let sync_res =
            host.with_store(|store| store.sync_message_images_batch(&updates, &sizes, true))?;
        for todo_id in sync_res.requeued_detecting_todo_ids {
            host.signal_cancel_with_reason(&todo_id, "消息截图已补齐，正在结合图片重新分析".into());
        }
        sync_res.changed
    };

    Ok(CoalescedEvents {
        events,
        max_settled_ms,
        backfilled_images,
        backfill_candidates,
    })
}
