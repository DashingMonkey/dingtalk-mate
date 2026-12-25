//! 撤回消息联动：若活跃待办的所有对方消息均已被撤回，自动取消并归入已过滤（不触发 voided 冷却）。

use crate::{
    chat::MsgRef,
    error::Result,
    pipeline::{CANCEL_REASON_RECALLED, PipelineCtx, PipelineHost},
};

pub fn handle_recalled_todos<H: PipelineHost>(
    host: &H,
    ctx: &PipelineCtx<'_>,
) -> Result<usize> {
    if !ctx.caps.recall_lookup {
        return Ok(0);
    }

    let active_targets: Vec<(String, Vec<MsgRef>)> = host.with_store(|store| {
        Ok(store
            .list_unfinished_todos_for_source(ctx.source_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|t| matches!(t.status.as_str(), "pending" | "detecting"))
            .map(|t| {
                let mut incoming: Vec<MsgRef> = t
                    .messages
                    .iter()
                    .filter(|m| !m.is_mine)
                    .map(|m| {
                        let cid = if m.cid.is_empty() {
                            t.cid.as_str()
                        } else {
                            m.cid.as_str()
                        };
                        let mid = if m.msg_id.is_empty() {
                            t.msg_id.as_str()
                        } else {
                            m.msg_id.as_str()
                        };
                        MsgRef::new(&m.source, cid, mid)
                    })
                    .collect();
                if incoming.is_empty() {
                    incoming.push(MsgRef::new(&t.source, &t.cid, &t.msg_id));
                }
                (t.id, incoming)
            })
            .collect())
    })?;

    if active_targets.is_empty() {
        return Ok(0);
    }

    let all_refs: Vec<MsgRef> = active_targets
        .iter()
        .flat_map(|(_, refs)| refs.iter().cloned())
        .collect();
    let recalled = ctx.session.recalled(&all_refs)?;
    if recalled.is_empty() {
        return Ok(0);
    }

    let mut changed = 0usize;
    host.with_store(|store| {
        for (tid, incoming) in &active_targets {
            if incoming.iter().all(|r| recalled.contains(r))
                && store
                    .ignore_todo_if_active(tid, CANCEL_REASON_RECALLED)
                    .unwrap_or(false)
            {
                host.signal_cancel_with_reason(tid, CANCEL_REASON_RECALLED.to_string());
                changed += 1;
            }
        }
        Ok(())
    })?;

    Ok(changed)
}
