//! 入站消息去重、历史补图与短间隔连发合批（Inbound Coalescing）。

use std::collections::HashMap;

use crate::{
    chat::ChatMessage,
    error::Result,
    ingest,
    pipeline::PipelineHost,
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

/// 过滤已落库/已忽略消息（同步补图并收集待回补前文的任务），
/// 并按 `(conv_id, sender_id)` 在 15s 间隔且总跨度 <= 30s、相同 `merge_bucket` / `quote_msg_id` / `mentions.others` 内合批。
pub fn build_poll_events<H: PipelineHost>(
    host: &H,
    messages: &[ChatMessage],
    start_cursor: i64,
) -> Result<CoalescedEvents> {
    let mut events: Vec<PollEvent> = Vec::new();
    let mut open_batches: HashMap<(String, String), usize> = HashMap::new();
    let mut max_settled_ms = start_cursor;
    let mut backfilled_images = 0usize;
    let mut backfill_candidates: Vec<(String, usize)> = Vec::new();

    host.with_store_and_settled(|store, settled| {
        for (msg_idx, message) in messages.iter().enumerate() {
            if store.has_msg_ref(&message.msg_ref)? {
                if !message.images.is_empty()
                    && store.backfill_message_images_by_ref(&message.msg_ref, &message.images)?
                {
                    backfilled_images += 1;
                }
                if !message.is_mine
                    && !message.is_system
                    && !message.sender_is_bot
                    && (!message.text.trim().is_empty() || !message.images.is_empty())
                {
                    if let Some(task_id) = store.todo_id_by_msg_ref(&message.msg_ref)? {
                        if !store.has_self_message_before(&task_id, message.created_at)? {
                            backfill_candidates.push((task_id, msg_idx));
                        }
                    }
                }
                max_settled_ms = max_settled_ms.max(message.created_at);
                continue;
            }
            if settled.contains(&message.msg_ref) {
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
                max_settled_ms = max_settled_ms.max(message.created_at);
                continue;
            }
            let batch_key = (message.conv_id().to_string(), message.sender_id.clone());
            let can_coalesce = open_batches.get(&batch_key).copied().and_then(|idx| {
                if let PollEvent::Batch(b) = &events[idx] {
                    let same_quote = b.quote_msg_id.as_deref() == message.quote_msg_id();
                    let same_bucket =
                        b.messages.last().map(|m| m.merge_bucket) == Some(message.merge_bucket);
                    let same_other_mention = b.mentions_others == message.mentions.others;
                    if same_quote
                        && same_bucket
                        && same_other_mention
                        && message.created_at.saturating_sub(b.last_time) <= ingest::COALESCE_GAP_MS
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
        Ok(())
    })?;

    Ok(CoalescedEvents {
        events,
        max_settled_ms,
        backfilled_images,
        backfill_candidates,
    })
}
