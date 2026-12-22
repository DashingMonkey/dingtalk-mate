//! 消息筛选、入站合批与会话状态机规则：
//! 1. 识别 @我 / 单聊 / 活跃任务的后续讨论，并解析关联项目列表
//! 2. 入站静默期合批（Inbound Coalescing），解决同人连发消息拆单
//! 3. 会话发起方门禁（Outbound Guard），过滤我方主动提问后的普通回答
//! 4. 终态冷却窗（done/voided Cooldown）与单聊短间隔直归，减少无效 AI 调用与重复建单

use crate::{
    dingtalk::snapshot::{Conversation, ParsedMessage},
    model::{Binding, Project, Todo},
};

/// 群聊未 @我 的后续讨论放行时间窗（30 分钟）。
pub const FOLLOWUP_WINDOW_MS: i64 = 30 * 60 * 1000;
/// 入站静默期防抖窗口（10 秒）：等待同一发送人连发结束再合批分诊。
pub const COALESCE_QUIET_MS: i64 = 10 * 1000;
/// 单批最长等待时间（30 秒）：避免持续输入导致任务久不出现。
pub const COALESCE_MAX_WAIT_MS: i64 = 30 * 1000;
/// 同一发送人连续消息自动合批的最大间隔（15 秒）。
pub const COALESCE_GAP_MS: i64 = 15 * 1000;
/// 单聊未审阅任务（pending/detecting）同人 3 分钟内续发直接归并，不重新走新建判断。
pub const DIRECT_FAST_MERGE_WINDOW_MS: i64 = 3 * 60 * 1000;
/// 对话轮次切分间隔（15 分钟）：超过此静默视为新一轮对话。
pub const SESSION_GAP_MS: i64 = 15 * 60 * 1000;
/// 本机时钟与钉钉服务端时间戳的允许漂移容差（5 秒）。
pub const CLOCK_SKEW_TOLERANCE_MS: i64 = 5 * 1000;
/// 任务完成后收尾确认短句的静默冷却窗（15 分钟）。
pub const DONE_COOLDOWN_MS: i64 = 15 * 60 * 1000;
/// 任务作废后同会话同人的硬冷却窗（20 分钟）。
pub const VOIDED_COOLDOWN_MS: i64 = 20 * 60 * 1000;
/// 传给 Triage 的近 60 分钟已完结/作废任务摘要窗口。
pub const CLOSED_CONTEXT_WINDOW_MS: i64 = 60 * 60 * 1000;

/// 「我主动发起」前文的回看时间窗：消息触发任务时，把此前 30 分钟内连续的本方消息一并并入时间线。
pub const SELF_CONTEXT_WINDOW_MS: i64 = 30 * 60 * 1000;

/// 收集当前消息之前由本人连续发送的上下文消息（按时间升序）。
/// 仅回溯紧邻的本人消息（遇到对方的有效消息即停止），并限制在回看时间窗内；
/// 用于把「我主动发起提问、对方回复」这一轮对话完整并入任务时间线。
pub fn preceding_self_messages<'a>(
    history: &'a [ParsedMessage],
    current: &ParsedMessage,
) -> Vec<&'a ParsedMessage> {
    let mut picked: Vec<&ParsedMessage> = Vec::new();
    for msg in history.iter().rev() {
        if msg.cid != current.cid {
            continue;
        }
        if msg.mid == current.mid && msg.created_at == current.created_at {
            continue;
        }
        if msg.created_at > current.created_at {
            break;
        }
        if current.created_at - msg.created_at > SELF_CONTEXT_WINDOW_MS {
            break;
        }
        if msg.is_system || msg.sender_is_bot {
            continue;
        }
        if msg.text.trim().is_empty() && msg.images.is_empty() {
            continue;
        }
        if !msg.is_mine {
            break;
        }
        picked.push(msg);
    }
    picked.reverse();
    picked
}

#[derive(Debug, Clone)]
pub struct IncomingCandidate {
    /// mention | direct | followup
    pub trigger: String,
    pub bound_projects: Vec<Project>,
    pub hint: String,
}

/// 同一会话、同一发送人在短间隔内连发消息合并后的入站批次。
#[derive(Debug, Clone)]
pub struct MessageBatch {
    pub cid: String,
    pub sender_id: i64,
    pub sender_name: String,
    pub messages: Vec<ParsedMessage>,
    pub combined_text: String,
    pub images: Vec<String>,
    pub mentions_me: bool,
    pub quote_mid: Option<i64>,
    pub first_time: i64,
    pub last_time: i64,
}

impl MessageBatch {
    pub fn from_single(msg: ParsedMessage) -> Self {
        let sender_name = if msg.sender_name.is_empty() {
            msg.sender_id.to_string()
        } else {
            msg.sender_name.clone()
        };
        let combined_text = msg.text.clone();
        let images = msg.images.clone();
        let mentions_me = msg.mentions_me;
        let quote_mid = msg.quote_mid;
        let first_time = msg.created_at;
        let last_time = msg.created_at;
        let cid = msg.cid.clone();
        let sender_id = msg.sender_id;
        Self {
            cid,
            sender_id,
            sender_name,
            messages: vec![msg],
            combined_text,
            images,
            mentions_me,
            quote_mid,
            first_time,
            last_time,
        }
    }

    pub fn push(&mut self, msg: ParsedMessage) {
        if !msg.text.trim().is_empty() {
            if !self.combined_text.is_empty() {
                self.combined_text.push('\n');
            }
            self.combined_text.push_str(msg.text.trim());
        }
        for img in &msg.images {
            if !self.images.contains(img) {
                self.images.push(img.clone());
            }
        }
        self.mentions_me |= msg.mentions_me;
        if self.quote_mid.is_none() {
            self.quote_mid = msg.quote_mid;
        }
        self.last_time = self.last_time.max(msg.created_at);
        if self.sender_name == self.sender_id.to_string() && !msg.sender_name.is_empty() {
            self.sender_name = msg.sender_name.clone();
        }
        self.messages.push(msg);
    }

    /// 构造一条代表整批消息的聚合视图，供现有门禁函数统一判定。
    pub fn as_representative(&self) -> ParsedMessage {
        let first = &self.messages[0];
        ParsedMessage {
            mid: first.mid,
            cid: self.cid.clone(),
            sender_id: self.sender_id,
            sender_name: self.sender_name.clone(),
            sender_is_bot: first.sender_is_bot,
            created_at: self.last_time,
            content_type: first.content_type,
            text: self.combined_text.clone(),
            images: self.images.clone(),
            mentions_me: self.mentions_me,
            mentions_all: self.messages.iter().any(|m| m.mentions_all),
            is_mine: false,
            is_system: false,
            creator_type: first.creator_type,
            quote_mid: self.quote_mid,
        }
    }
}

fn pick_binding<'a>(
    bindings: &'a [Binding],
    kind: &str,
    pred: impl Fn(&Binding) -> bool,
) -> Option<&'a Binding> {
    bindings
        .iter()
        .filter(|b| b.enabled && b.kind == kind && pred(b))
        .max_by_key(|b| b.updated_at)
}

pub fn resolve_bound_projects(
    binding: Option<&Binding>,
    projects: &[Project],
) -> (Vec<Project>, String) {
    let Some(b) = binding else {
        return (Vec::new(), String::new());
    };
    let mut matched = Vec::new();
    for pid in &b.project_ids {
        if let Some(p) = projects.iter().find(|p| &p.id == pid) {
            matched.push(p.clone());
        }
    }
    (matched, b.hint.clone())
}

fn is_relevant_group_followup(
    msg: &ParsedMessage,
    active_task: &Todo,
    projects: &[Project],
) -> bool {
    // 1) 必须在活跃任务最后一条消息时间之后的 30 分钟时间窗内
    // 锚点用消息时间而非建库墙钟 updated_at，避免回补批次中旧消息/新消息差值失真
    let anchor = active_task
        .messages
        .last()
        .map(|m| m.msg_time)
        .filter(|t| *t > 0)
        .unwrap_or(active_task.msg_time);
    if msg.created_at < anchor || msg.created_at - anchor > FOLLOWUP_WINDOW_MS {
        return false;
    }
    // 2) 原任务发起人继续补充，直接放行给分诊判断是否为追问（且后续只允许 append、绝不 create）
    if msg.sender_id == active_task.sender_id {
        return true;
    }
    // 3) 群里其他人发言，必须命中项目名/别名才放行，避免无关闲聊持续触发分诊
    let lower = msg.text.to_lowercase();
    for pid in &active_task.project_ids {
        if let Some(p) = projects.iter().find(|p| &p.id == pid) {
            if lower.contains(&p.name.to_lowercase())
                || p.aliases
                    .iter()
                    .any(|a| !a.is_empty() && lower.contains(&a.to_lowercase()))
            {
                return true;
            }
        }
    }
    false
}

/// 判断一条钉钉新消息是否应该进入 AI 路由管线。
pub fn match_incoming(
    msg: &ParsedMessage,
    conv: &Conversation,
    bindings: &[Binding],
    projects: &[Project],
    fallback_all_projects: bool,
    active_task_in_conv: Option<&Todo>,
) -> Option<IncomingCandidate> {
    if msg.is_mine || msg.is_system || msg.sender_is_bot {
        return None;
    }
    if msg.text.trim().is_empty() && msg.images.is_empty() {
        return None;
    }

    let sender = msg.sender_id.to_string();
    match conv.conv_type.as_str() {
        "group" => {
            let followup_allowed = active_task_in_conv
                .map(|t| is_relevant_group_followup(msg, t, projects))
                .unwrap_or(false);
            if !msg.mentions_me && !followup_allowed {
                return None;
            }
            let binding = pick_binding(bindings, "group", |b| b.target_id == conv.cid)
                .or_else(|| pick_binding(bindings, "direct", |b| b.target_id == sender));
            let (bound_projects, hint) = resolve_bound_projects(binding, projects);
            if binding.is_none() && !fallback_all_projects && !followup_allowed {
                return None;
            }
            Some(IncomingCandidate {
                trigger: if msg.mentions_me {
                    "mention".into()
                } else {
                    "followup".into()
                },
                bound_projects,
                hint,
            })
        }
        "single" => {
            let other = conv.other_uid.as_str();
            let binding = pick_binding(bindings, "direct", |b| {
                b.target_id == conv.cid
                    || b.target_id == sender
                    || (!other.is_empty() && b.target_id == other)
            });
            let (bound_projects, hint) = resolve_bound_projects(binding, projects);
            if binding.is_none() && !fallback_all_projects && active_task_in_conv.is_none() {
                return None;
            }
            Some(IncomingCandidate {
                trigger: "direct".into(),
                bound_projects,
                hint,
            })
        }
        _ => None,
    }
}

/// 检测当前消息是否属于「我方主动发起对话后的对方回复」。
/// `recent_conv_msgs` 需为按时间升序排列的会话近期非系统消息；`reached_limit` 表示查询条数已触及上限（可能截断）。
pub fn is_outbound_initiated_reply(
    conv_type: &str,
    batch_first_time: i64,
    quote_mid: Option<i64>,
    recent_conv_msgs: &[ParsedMessage],
    reached_limit: bool,
    has_active_task: bool,
) -> bool {
    if has_active_task {
        return false;
    }
    let prior: Vec<&ParsedMessage> = recent_conv_msgs
        .iter()
        .filter(|m| m.created_at < batch_first_time && !m.is_system && !m.text.trim().is_empty())
        .collect();
    if prior.is_empty() {
        return false;
    }

    if conv_type == "single" {
        let last = prior[prior.len() - 1];
        if batch_first_time.saturating_sub(last.created_at) > SESSION_GAP_MS {
            return false;
        }
        // 回溯找到本轮对话（相邻间隔 <= SESSION_GAP_MS）的第一条消息
        let mut start_idx = prior.len() - 1;
        let mut found_boundary = false;
        while start_idx > 0 {
            let gap = prior[start_idx]
                .created_at
                .saturating_sub(prior[start_idx - 1].created_at);
            if gap > SESSION_GAP_MS {
                found_boundary = true;
                break;
            }
            start_idx -= 1;
        }
        // 若回溯到窗口首条仍未遇到断层且拉取条数已达上限，说明可能被截断，保守返回 false 避免误判
        if start_idx == 0 && !found_boundary && reached_limit {
            return false;
        }
        return prior[start_idx].is_mine;
    }

    if conv_type == "group" {
        // 群聊仅在对方明确引用了我方消息时才视为对我方发言的回复，避免误伤同事的新 @我 请求
        if let Some(qmid) = quote_mid {
            if prior.iter().any(|m| m.mid == qmid && m.is_mine) {
                return true;
            }
        }
    }
    false
}

fn contains_request_or_problem_signal(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.contains('?') || trimmed.contains('？') {
        return true;
    }
    let lower = trimmed.to_lowercase();
    const SIGNALS: &[&str] = &[
        "帮看", "帮忙", "帮我", "看下", "看一下", "查下", "查一下", "排查", "报错", "异常",
        "bug", "sql", "为什么", "啥原因", "怎么", "能不能", "可以加", "好加", "可行", "麻烦",
        "字段", "从哪来", "有什么用", "401", "403", "404", "500", "502", "503", "504", "npe",
        "空指针", "失败", "超时", "不对", "有问题", "顺便", "另外问", "复现", "挂了", "发我",
        "给我", "打不开", "进不去", "连不上", "登不上", "查不到", "看不到", "导不出", "提交不了",
        "用不了", "不好用", "不行", "没用", "不生效", "没生效", "白屏", "卡死", "卡住", "没反应",
        "闪退", "崩溃", "乱码", "出错", "错了", "有错", "没数据", "为空", "缺字段", "丢数据",
        "不通", "无权限",
    ];
    SIGNALS.iter().any(|k| lower.contains(k))
}

/// 我方发起对话后，对方回复是否明显只是普通回答/进度同步（无需调 AI 也不建单）。
/// 仅拦截较短且不含问题/请求信号的常规回复，拿不准的较长回复交给 AI 分诊判断。
pub fn is_likely_outbound_answer_only(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.chars().count() > 24 {
        return false;
    }
    !contains_request_or_problem_signal(trimmed)
}

fn contains_ascii_word(lower: &str, word: &str) -> bool {
    let bytes = lower.as_bytes();
    let wlen = word.len();
    let mut start = 0;
    while let Some(pos) = lower[start..].find(word) {
        let abs = start + pos;
        let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let right_ok = abs + wlen >= bytes.len() || !bytes[abs + wlen].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = abs + wlen;
    }
    false
}

/// 已完成任务后的收尾确认/致谢短句（严格排除否定、故障与单字子串误伤）。
pub fn is_closing_remark(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 28 {
        return false;
    }
    if contains_request_or_problem_signal(trimmed) {
        return false;
    }
    let lower = trimmed.to_lowercase();
    const REOPEN_SIGNALS: &[&str] = &[
        "还是", "不行", "没用", "但是", "不过", "依然", "还是报", "又", "另外", "不好", "不能",
        "不对", "不是", "不知", "不懂", "没解决", "未解决", "不生效", "没生效", "但",
    ];
    if REOPEN_SIGNALS.iter().any(|k| lower.contains(k)) {
        return false;
    }

    let stripped = lower.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '!' | '！' | '.' | '。' | ',' | '，' | '~' | '～' | '、' | ';' | '；' | ':' | '：'
            )
    });
    const EXACT_SHORT: &[&str] = &[
        "好", "行", "嗯", "嗯嗯", "1", "ok", "okay", "thx", "thanks", "知道", "👍", "👌", "🤝",
    ];
    if EXACT_SHORT.contains(&stripped) {
        return true;
    }

    const CLOSING_PHRASES: &[&str] = &[
        "好的", "好滴", "好嘞", "收到", "谢谢", "多谢", "感谢", "辛苦", "明白", "了解",
        "知道了", "可以了", "没问题", "解决了", "已解决", "搞定", "我试", "试下", "试试",
        "先这样", "关单", "👍", "👌",
    ];
    if CLOSING_PHRASES.iter().any(|p| lower.contains(p)) {
        return true;
    }
    const ASCII_CLOSING: &[&str] = &["ok", "okay", "thx", "thanks"];
    ASCII_CLOSING.iter().any(|w| contains_ascii_word(&lower, w))
}

/// 项目名/别名关键词匹配：
/// - 纯 ASCII 关键词（如 `oa`、`ui`、`ai`、`go`、`bi`、`oms`）要求词边界匹配，避免误命中 `load`/`build`/`email`/`mobile`；
/// - 含中文或非 ASCII 字符的关键词直接做忽略大小写子串匹配。
pub fn matches_project_keyword(text: &str, keyword: &str) -> bool {
    let kw = keyword.trim();
    if kw.is_empty() {
        return false;
    }
    let lower_text = text.to_lowercase();
    let lower_kw = kw.to_lowercase();
    if lower_kw.is_ascii() {
        contains_ascii_word(&lower_text, &lower_kw)
    } else {
        lower_text.contains(&lower_kw)
    }
}

fn mentions_other_project(text: &str, existing_project_ids: &[String], projects: &[Project]) -> bool {
    for p in projects {
        if existing_project_ids.contains(&p.id) {
            continue;
        }
        if matches_project_keyword(text, &p.name)
            || p.aliases
                .iter()
                .any(|a| matches_project_keyword(text, a))
        {
            return true;
        }
    }
    false
}

/// 单聊中若已有尚未审阅的活跃任务（pending/detecting），同人短间隔续发直接归并。
pub fn should_fast_merge_direct(
    batch: &MessageBatch,
    active_todo: &Todo,
    projects: &[Project],
) -> bool {
    if !matches!(active_todo.status.as_str(), "pending" | "detecting") {
        return false;
    }
    if batch.sender_id != active_todo.sender_id {
        return false;
    }
    // 统一使用钉钉消息时间戳对比，避免本机时钟与服务端时钟混用产生偏差
    let last_msg_time = active_todo
        .messages
        .last()
        .map(|m| m.msg_time)
        .unwrap_or(active_todo.msg_time);
    if batch.first_time < last_msg_time {
        return false;
    }
    if batch.first_time - last_msg_time > DIRECT_FAST_MERGE_WINDOW_MS {
        return false;
    }
    let lower = batch.combined_text.to_lowercase();
    const SWITCH_PHRASES: &[&str] = &["另起一个", "换个问题", "另外问个", "顺便问个别的", "新问题"];
    if SWITCH_PHRASES.iter().any(|p| lower.contains(p)) {
        return false;
    }
    if mentions_other_project(&batch.combined_text, &active_todo.project_ids, projects) {
        return false;
    }
    true
}

/// 任务被手动 `voided`（作废）后，在冷却窗内抑制同一会话原发送人的延续消息。
pub fn should_block_by_voided_cooldown(
    batch: &MessageBatch,
    conv_type: &str,
    voided_todo: &Todo,
    projects: &[Project],
    now_ms: i64,
) -> bool {
    if voided_todo.status != "voided" {
        return false;
    }
    // 冷却窗按同源本机时间判定，同时校验消息时间不早于作废操作（允许 ±5s 时钟漂移）
    if now_ms < voided_todo.updated_at || now_ms - voided_todo.updated_at > VOIDED_COOLDOWN_MS {
        return false;
    }
    if batch.first_time < voided_todo.msg_time
        || batch.first_time < voided_todo.updated_at.saturating_sub(CLOCK_SKEW_TOLERANCE_MS)
    {
        return false;
    }
    if conv_type == "group" {
        // 群聊作废后：未 @我 一律拦截；重新 @我 放给 Triage 结合终态上下文判断
        return !batch.mentions_me;
    }
    if conv_type == "single" && batch.sender_id == voided_todo.sender_id {
        let lower = batch.combined_text.to_lowercase();
        const NEW_TOPIC: &[&str] = &["另外", "换个问题", "新问题", "顺便问"];
        if NEW_TOPIC.iter().any(|p| lower.contains(p)) {
            return false;
        }
        if mentions_other_project(&batch.combined_text, &voided_todo.project_ids, projects) {
            return false;
        }
        // 较长且带明确提问的实质新消息放给 Triage 复核，其余延续讨论直接拦截
        let is_substantive_question = (batch.combined_text.contains('?')
            || batch.combined_text.contains('？'))
            && batch.combined_text.chars().count() > 30;
        return !is_substantive_question;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_msg(sender_id: i64, text: &str, mentions_me: bool, created_at: i64) -> ParsedMessage {
        ParsedMessage {
            mid: created_at,
            cid: "g1".into(),
            sender_id,
            sender_name: "张三".into(),
            sender_is_bot: false,
            is_mine: false,
            is_system: false,
            mentions_me,
            mentions_all: false,
            content_type: 1,
            creator_type: 0,
            quote_mid: None,
            created_at,
            text: text.into(),
            images: Vec::new(),
        }
    }

    fn sample_group() -> Conversation {
        Conversation {
            cid: "g1".into(),
            conv_type: "group".into(),
            title: "研发群".into(),
            other_uid: String::new(),
            member_count: 10,
            last_modify: 1000,
            is_bot: false,
        }
    }

    fn sample_todo(sender_id: i64, updated_at: i64, project_ids: Vec<String>) -> Todo {
        Todo {
            id: "t1".into(),
            msg_key: "g1:1".into(),
            msg_id: 1,
            cid: "g1".into(),
            conv_type: "group".into(),
            conv_title: "研发群".into(),
            sender_id,
            sender_name: "张三".into(),
            title: "下单报错".into(),
            intent: "bug".into(),
            project_path: "/repo/oms".into(),
            project_ids,
            routing_mode: "bound".into(),
            images: Vec::new(),
            routing_reason: String::new(),
            content: "下单报错".into(),
            msg_time: updated_at,
            trigger: "mention".into(),
            status: "reviewing".into(),
            error: None,
            report_md: None,
            reply_draft: None,
            sql_snippet: None,
            tool_trace: vec![],
            messages: vec![],
            duration_ms: None,
            usage: None,
            usage_model: String::new(),
            created_at: updated_at,
            updated_at,
            copied_at: None,
            completed_at: None,
            custom_prompt: String::new(),
            context_summary: String::new(),
        }
    }

    #[test]
    fn followup_window_uses_last_message_anchor_not_wall_clock() {
        let mut active = sample_todo(2000, 9_000_000, vec!["p1".into()]);
        active.msg_time = 1_000_000;
        active.messages = vec![crate::model::TaskMessage {
            id: "m1".into(),
            task_id: "t1".into(),
            msg_key: "g1:1".into(),
            sender_id: 2000,
            sender_name: "张三".into(),
            is_mine: false,
            content: "原问题".into(),
            images: Vec::new(),
            msg_time: 1_000_000,
            auto_merged: false,
        }];
        let conv = sample_group();
        let recent = sample_msg(
            2000,
            "补充",
            false,
            1_000_000 + FOLLOWUP_WINDOW_MS,
        );
        assert!(match_incoming(
            &recent,
            &conv,
            &[],
            &[],
            true,
            Some(&active)
        )
        .is_some());
        let stale = sample_msg(
            2000,
            "很久以后",
            false,
            1_000_000 + FOLLOWUP_WINDOW_MS + 1,
        );
        assert!(match_incoming(
            &stale,
            &conv,
            &[],
            &[],
            true,
            Some(&active)
        )
        .is_none());
    }

    #[test]
    fn group_unmentioned_unrelated_chat_is_blocked_even_with_active_task() {
        let conv = sample_group();
        let proj = Project {
            id: "p1".into(),
            name: "OMS订单中心".into(),
            aliases: vec!["oms".into()],
            path: "/repo/oms".into(),
            notes: String::new(),
            created_at: 0,
            updated_at: 0,
        };
        let active = sample_todo(2000, 100_000, vec!["p1".into()]);
        let chatter = sample_msg(3000, "中午吃什么？", false, 110_000);
        assert!(
            match_incoming(&chatter, &conv, &[], &[proj.clone()], true, Some(&active)).is_none()
        );

        let stale = sample_msg(2000, "补充一句", false, 100_000 + FOLLOWUP_WINDOW_MS + 1000);
        assert!(match_incoming(&stale, &conv, &[], &[proj.clone()], true, Some(&active)).is_none());

        let followup = sample_msg(2000, "补充下报错日志", false, 120_000);
        let cand = match_incoming(&followup, &conv, &[], &[proj], true, Some(&active)).unwrap();
        assert_eq!(cand.trigger, "followup");
    }

    #[test]
    fn preceding_self_messages_collects_consecutive_own_messages() {
        let mut mine1 = sample_msg(1000, "菜单按公司环境配置了吗？", false, 100_000);
        mine1.is_mine = true;
        let mut mine2 = sample_msg(1000, "现场环境也一起看下", false, 110_000);
        mine2.is_mine = true;
        let other_earlier = sample_msg(2000, "嗯", false, 90_000);
        let current = sample_msg(2000, "目前还没有。。。", false, 120_000);

        let history = vec![other_earlier.clone(), mine1.clone(), mine2.clone(), current.clone()];
        let picked = preceding_self_messages(&history, &current);
        assert_eq!(picked.len(), 2);
        assert_eq!(picked[0].mid, mine1.mid);
        assert_eq!(picked[1].mid, mine2.mid);

        // 中间夹了对方消息 → 只保留当前回复之前连续的我方消息
        let other_between = sample_msg(2000, "我查一下", false, 105_000);
        let history2 = vec![mine1.clone(), other_between, mine2.clone(), current.clone()];
        let picked2 = preceding_self_messages(&history2, &current);
        assert_eq!(picked2.len(), 1);
        assert_eq!(picked2[0].mid, mine2.mid);

        // 超出回看时间窗 → 不并入
        let stale = sample_msg(
            1000,
            "昨天问的",
            false,
            120_000 - SELF_CONTEXT_WINDOW_MS - 1,
        );
        let mut stale = stale;
        stale.is_mine = true;
        let stale_history = [stale, current.clone()];
        let picked3 = preceding_self_messages(&stale_history, &current);
        assert!(picked3.is_empty());

        // 图片消息（正文为空）也属于我方发起内容
        let mut mine_img = sample_msg(1000, "", false, 115_000);
        mine_img.is_mine = true;
        mine_img.images = vec!["/tmp/a.png".into()];
        let img_history = [mine_img, current.clone()];
        let picked4 = preceding_self_messages(&img_history, &current);
        assert_eq!(picked4.len(), 1);
    }

    #[test]
    fn outbound_guard_detects_my_initiated_single_chat_and_filters_plain_answers() {
        let mut my_q = sample_msg(1000, "2.4 发版了吗？", false, 100_000);
        my_q.cid = "1000:2000".into();
        my_q.is_mine = true;
        my_q.mid = 500;

        assert!(is_outbound_initiated_reply(
            "single",
            120_000,
            None,
            &[my_q.clone()],
            false,
            false
        ));
        // 触及查询上限且未找到断层时保守返回 false
        assert!(!is_outbound_initiated_reply(
            "single",
            120_000,
            None,
            &[my_q.clone()],
            true,
            false
        ));
        // 超过 15 分钟静默后不再视为同一轮我方发起的对话
        assert!(!is_outbound_initiated_reply(
            "single",
            100_000 + SESSION_GAP_MS + 1000,
            None,
            &[my_q.clone()],
            false,
            false
        ));
        // 群聊仅明确引用我方消息时才视为对我方发言的回复
        assert!(!is_outbound_initiated_reply(
            "group",
            120_000,
            None,
            &[my_q.clone()],
            false,
            false
        ));
        assert!(is_outbound_initiated_reply(
            "group",
            120_000,
            Some(500),
            &[my_q],
            false,
            false
        ));

        assert!(is_likely_outbound_answer_only("发完了，刚上生产"));
        assert!(!is_likely_outbound_answer_only("发了，有个页面打不开"));
        assert!(!is_likely_outbound_answer_only("发完了，顺便帮我看下订单导出为什么超时"));
        assert!(!is_likely_outbound_answer_only("发完了，但登录接口报错 500"));
    }

    #[test]
    fn closing_remark_and_voided_cooldown_work_as_expected() {
        assert!(is_closing_remark("好的我试下"));
        assert!(is_closing_remark("明白了，辛苦了"));
        assert!(is_closing_remark("客户确认没问题了"));
        assert!(is_closing_remark("好"));
        assert!(is_closing_remark("行！"));
        assert!(is_closing_remark("ok"));
        assert!(!is_closing_remark("这个方案不好用"));
        assert!(!is_closing_remark("第一行数据少了"));
        assert!(!is_closing_remark("我不知道哪里配"));
        assert!(!is_closing_remark("okhttp 请求超时"));
        assert!(!is_closing_remark("我试了下还是报 500"));
        assert!(!is_closing_remark("好的，顺便帮看下另一个报错？"));

        let mut voided = sample_todo(2000, 100_000, vec!["p1".into()]);
        voided.status = "voided".into();
        let proj_other = Project {
            id: "p2".into(),
            name: "WMS仓储".into(),
            aliases: vec!["wms".into()],
            path: "/repo/wms".into(),
            notes: String::new(),
            created_at: 0,
            updated_at: 0,
        };
        let b1 = MessageBatch::from_single(sample_msg(2000, "那我先这样处理", false, 120_000));
        assert!(should_block_by_voided_cooldown(
            &b1,
            "single",
            &voided,
            &[proj_other.clone()],
            125_000
        ));
        // 早于作废操作时间的历史消息不应被误拦截
        let b_old = MessageBatch::from_single(sample_msg(2000, "历史消息", false, 80_000));
        assert!(!should_block_by_voided_cooldown(
            &b_old,
            "single",
            &voided,
            &[proj_other.clone()],
            125_000
        ));

        let b_other_proj =
            MessageBatch::from_single(sample_msg(2000, "wms 盘点差异怎么算", false, 120_000));
        assert!(!should_block_by_voided_cooldown(
            &b_other_proj,
            "single",
            &voided,
            &[proj_other],
            125_000
        ));
    }

    #[test]
    fn matches_project_keyword_enforces_ascii_word_boundaries() {
        assert!(!matches_project_keyword("页面 load 失败了", "oa"));
        assert!(!matches_project_keyword("jenkins build 报错", "ui"));
        assert!(!matches_project_keyword("发一下 email 通知", "ai"));
        assert!(!matches_project_keyword("mobile 端样式不对", "bi"));
        assert!(matches_project_keyword("OA审批流报错", "oa"));
        assert!(matches_project_keyword("OMS 接口 500", "oms"));
        assert!(matches_project_keyword("请看下订单中心日志", "订单中心"));
    }
}
