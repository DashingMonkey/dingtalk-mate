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
/// 群聊未 @我 的后续讨论相对任务首条消息的硬总跨度上限（45 分钟），防止误归并无限滚雪球续命。
pub const FOLLOWUP_MAX_SPAN_MS: i64 = 45 * 60 * 1000;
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
/// 发起方回溯查询窗口（60 分钟）：大于 SESSION_GAP_MS，避免 15 分钟硬截断把上一轮尾声误判为本轮发起人。
pub const OUTBOUND_LOOKBACK_MS: i64 = 60 * 60 * 1000;
/// 实时乒乓人工接管判定窗（15 分钟内我方多次回复即视为正在实时同步沟通）。
pub const LIVE_TAKEOVER_WINDOW_MS: i64 = 15 * 60 * 1000;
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
            continue;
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
/// 拆分钉钉引用回复（`contentType=1200` 富文本 `> 原文\n#### 回复` / `原文\n\n#### 回复` 或普通 `>` 引用块）
/// 为 `(被引用前缀, 实际回复正文)`。
/// 保证短句确认/寒暄/关键词门禁只检查对方的真实回复，不被我方被引用提问或图片 URL 误伤；
/// 同时排除普通 Markdown 文档（含 `#`/`##`/`###` 标题或代码块），避免误删正文。
pub fn split_quote_and_reply(text: &str) -> (String, String) {
    let lines: Vec<&str> = text.lines().collect();
    if let Some(first_h4) = lines
        .iter()
        .position(|l| l.trim_start().starts_with("#### "))
    {
        if first_h4 > 0 {
            let prefix_lines = &lines[..first_h4];
            let has_md_doc_syntax = prefix_lines.iter().any(|l| {
                let t = l.trim_start();
                t.starts_with("```")
                    || t.starts_with("# ")
                    || t.starts_with("## ")
                    || t.starts_with("### ")
            });
            let reply_has_non_h4_heading = lines[first_h4..].iter().any(|l| {
                let t = l.trim_start();
                t.starts_with("```")
                    || t.starts_with("# ")
                    || t.starts_with("## ")
                    || t.starts_with("### ")
            });
            let first_non_empty_prefix = prefix_lines.iter().find(|l| !l.trim().is_empty());
            let prefix_has_gt = prefix_lines.iter().any(|l| l.trim_start().starts_with('>'));
            let mixed_prose_before_gt = prefix_has_gt
                && first_non_empty_prefix
                    .map(|l| !l.trim_start().starts_with('>'))
                    .unwrap_or(false);
            if !has_md_doc_syntax && !reply_has_non_h4_heading && !mixed_prose_before_gt {
                let quoted = prefix_lines
                    .iter()
                    .map(|l| {
                        let t = l.trim();
                        t.strip_prefix("> ")
                            .or_else(|| t.strip_prefix('>'))
                            .unwrap_or(t)
                            .trim()
                    })
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                let reply = lines[first_h4..]
                    .iter()
                    .map(|l| {
                        let t = l.trim();
                        t.strip_prefix("#### ").unwrap_or(t).trim()
                    })
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                if !quoted.is_empty() && !reply.is_empty() {
                    return (quoted, reply);
                }
            }
        }
    }
    let first_non_quote = lines.iter().position(|l| {
        let t = l.trim();
        !t.is_empty() && !t.starts_with('>')
    });
    if let Some(idx) = first_non_quote {
        let has_leading_quote = lines[..idx].iter().any(|l| l.trim().starts_with('>'));
        if has_leading_quote {
            let quoted = lines[..idx]
                .iter()
                .map(|l| {
                    let t = l.trim();
                    t.strip_prefix("> ")
                        .or_else(|| t.strip_prefix('>'))
                        .unwrap_or(t)
                        .trim()
                })
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            let reply = lines[idx..]
                .iter()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            if !reply.is_empty() {
                return (quoted, reply);
            }
        }
    }
    (String::new(), text.trim().to_string())
}

/// 提取消息中剔除钉钉引用原文后的实际回复正文。
pub fn extract_reply_body(text: &str) -> String {
    split_quote_and_reply(text).1
}

/// 提取钉钉引用消息中的被引用原文（非引用消息返回空串）。
pub fn extract_quoted_prefix(text: &str) -> String {
    split_quote_and_reply(text).0
}

/// 逐条提取合批消息的实际回复正文并拼接（避免后一条 1200 引用把前一条正常提问当成引用前缀吞掉）。
pub fn extract_batch_reply_body(batch: &MessageBatch) -> String {
    if batch.messages.is_empty() {
        return extract_reply_body(&batch.combined_text);
    }
    batch
        .messages
        .iter()
        .map(|m| extract_reply_body(&m.text))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, Clone)]
pub struct MessageBatch {
    pub cid: String,
    pub sender_id: i64,
    pub sender_name: String,
    pub messages: Vec<ParsedMessage>,
    pub combined_text: String,
    pub images: Vec<String>,
    pub mentions_me: bool,
    pub mentions_others: bool,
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
        let mentions_others = msg.mentions_others;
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
            mentions_others,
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
        self.mentions_others |= msg.mentions_others;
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
            mentions_others: self.mentions_others,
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
    // 0) 群聊未 @我 但明确 @了其他同事：大概率是原发起人在群里找别人聊其他事，直接拦截防串台
    if !msg.mentions_me && msg.mentions_others {
        return false;
    }
    // 1) 下界锚定任务首条消息时间（避免 10s 静默期期间我方先回复把 last_msg_time 推后导致合法追问被丢弃），
    //    上界保持相对最后消息 30 分钟空闲窗 + 相对首条消息 45 分钟总跨度上限。
    let anchor = active_task
        .messages
        .last()
        .map(|m| m.msg_time)
        .filter(|t| *t > 0)
        .unwrap_or(active_task.msg_time);
    let lower_bound = if active_task.msg_time > 0 {
        active_task.msg_time
    } else {
        anchor
    };
    if msg.created_at < lower_bound || msg.created_at - anchor > FOLLOWUP_WINDOW_MS {
        return false;
    }
    if active_task.msg_time > 0 && msg.created_at - active_task.msg_time > FOLLOWUP_MAX_SPAN_MS {
        return false;
    }
    // 纯礼貌确认/短回执（无附图）在群里未 @我 时无需唤醒 AI 分诊
    if msg.images.is_empty() && is_short_non_actionable_ack(&msg.text) {
        return false;
    }
    // 2) 原任务发起人继续补充，直接放行给分诊判断是否为追问（且后续只允许 append、绝不 create）
    if msg.sender_id == active_task.sender_id {
        return true;
    }
    // 3) 群里其他人发言，必须命中项目名/别名才放行，避免无关闲聊持续触发分诊
    let reply_body = extract_reply_body(&msg.text);
    for pid in &active_task.project_ids {
        if let Some(p) = projects.iter().find(|p| &p.id == pid) {
            if matches_project_keyword(&reply_body, &p.name)
                || p.aliases
                    .iter()
                    .any(|a| !a.is_empty() && matches_project_keyword(&reply_body, a))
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

/// 检测当前消息是否属于「我方主动发起对话后的对方回复」（兼容旧调用签名）。
pub fn is_outbound_initiated_reply(
    conv_type: &str,
    batch_first_time: i64,
    quote_mid: Option<i64>,
    recent_conv_msgs: &[ParsedMessage],
    reached_limit: bool,
    has_active_task: bool,
) -> bool {
    is_outbound_initiated_reply_with_quote(
        conv_type,
        batch_first_time,
        quote_mid,
        "",
        &[],
        recent_conv_msgs,
        reached_limit,
        has_active_task,
    )
}

/// 提取钉钉引用块首行中类似「张三：原文」的发言人前缀（仅接受短人名，排除 URL/JSON/代码）。
fn extract_quote_speaker(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    let (sep_idx, _) = trimmed
        .char_indices()
        .find(|&(_, ch)| ch == '：' || ch == ':')?;
    let speaker = trimmed[..sep_idx].trim();
    let count = speaker.chars().count();
    if count == 0 || count > 12 {
        return None;
    }
    if speaker.chars().any(|c| {
        c.is_whitespace()
            || matches!(c, '/' | '\\' | '[' | ']' | '>' | '<' | '"' | '\'' | '(' | ')')
    }) {
        return None;
    }
    if speaker.eq_ignore_ascii_case("http") || speaker.eq_ignore_ascii_case("https") {
        return None;
    }
    // 排除常见业务字段/标签前缀（「订单号：xxx」「错误：xxx」），防止被误认作另一位同事姓名
    let lower = speaker.to_ascii_lowercase();
    const NON_SPEAKER_LABELS: &[&str] = &[
        "订单号", "单号", "表名", "字段", "错误", "报错", "原因", "备注", "提示", "路径", "地址",
        "链接", "问题", "状态", "编号", "代码", "结果", "注意", "说明", "场景", "现象", "结论",
        "建议", "时间", "版本", "环境", "接口", "参数", "标题", "名称", "类型", "sql", "error",
        "warn", "info", "debug", "url", "uri", "id", "code", "msg", "data", "key", "value",
    ];
    if NON_SPEAKER_LABELS.contains(&lower.as_str()) {
        return None;
    }
    Some(speaker)
}

fn quote_prefix_matches_mine(
    quoted: &str,
    self_names: &[String],
    prior: &[&ParsedMessage],
) -> bool {
    let first_qline = quoted.lines().next().unwrap_or("").trim();
    if first_qline.is_empty() {
        return false;
    }
    if let Some(speaker) = extract_quote_speaker(first_qline) {
        if speaker == "我" || self_names.iter().any(|s| s.trim() == speaker) {
            return true;
        }
        // 明确引用了另一位同事的发言（「张辽：...」），不要回退做模糊子串匹配
        return false;
    }
    let q_core = first_qline.trim_end_matches(['.', '…']).trim();
    // 要求引用片段和历史我方消息均至少 6 个字符，避免 1~2 字历史消息（「好」「对」「1」）误命中
    if q_core.chars().count() < 6 {
        return false;
    }
    prior.iter().rev().any(|m| {
        if !m.is_mine {
            return false;
        }
        let mt = m.text.trim();
        let mt_len = mt.chars().count();
        mt_len >= 6 && (mt.contains(q_core) || q_core.contains(mt))
    })
}

/// 批量消息版本：逐条检查 `quote_mid` 与钉钉 1200 引用头，避免合批文本误吞前序消息。
#[allow(clippy::too_many_arguments)]
pub fn is_batch_outbound_initiated_reply(
    conv_type: &str,
    batch: &MessageBatch,
    self_names: &[String],
    recent_conv_msgs: &[ParsedMessage],
    reached_limit: bool,
    has_active_task: bool,
) -> bool {
    if has_active_task {
        return false;
    }
    let prior: Vec<&ParsedMessage> = recent_conv_msgs
        .iter()
        .filter(|m| {
            m.created_at < batch.first_time
                && !m.is_system
                && (!m.text.trim().is_empty() || !m.images.is_empty())
        })
        .collect();
    if prior.is_empty() {
        return false;
    }

    if let Some(qmid) = batch.quote_mid {
        if prior.iter().any(|m| m.mid == qmid && m.is_mine) {
            return true;
        }
    }
    for m in &batch.messages {
        if let Some(qmid) = m.quote_mid {
            if prior.iter().any(|p| p.mid == qmid && p.is_mine) {
                return true;
            }
        }
        let quoted = extract_quoted_prefix(&m.text);
        if !quoted.is_empty() && quote_prefix_matches_mine(&quoted, self_names, &prior) {
            return true;
        }
    }

    if conv_type == "single" {
        let last = prior[prior.len() - 1];
        if batch.first_time.saturating_sub(last.created_at) > SESSION_GAP_MS {
            return false;
        }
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
        if start_idx == 0
            && !found_boundary
            && (reached_limit
                || batch.first_time.saturating_sub(prior[0].created_at)
                    >= OUTBOUND_LOOKBACK_MS - SESSION_GAP_MS)
        {
            return false;
        }
        return prior[start_idx].is_mine;
    }

    false
}

/// 兼容单文本调用版本。
#[allow(clippy::too_many_arguments)]
pub fn is_outbound_initiated_reply_with_quote(
    conv_type: &str,
    batch_first_time: i64,
    quote_mid: Option<i64>,
    batch_text: &str,
    self_names: &[String],
    recent_conv_msgs: &[ParsedMessage],
    reached_limit: bool,
    has_active_task: bool,
) -> bool {
    if has_active_task {
        return false;
    }
    let prior: Vec<&ParsedMessage> = recent_conv_msgs
        .iter()
        .filter(|m| {
            m.created_at < batch_first_time
                && !m.is_system
                && (!m.text.trim().is_empty() || !m.images.is_empty())
        })
        .collect();
    if prior.is_empty() {
        return false;
    }

    // 1) 显式 quote_mid 命中我方消息（单聊/群聊均生效，即使超过 15 分钟）
    if let Some(qmid) = quote_mid {
        if prior.iter().any(|m| m.mid == qmid && m.is_mine) {
            return true;
        }
    }

    // 2) 钉钉 1200 引用块文本匹配我方姓名或我方近期发言
    let quoted = extract_quoted_prefix(batch_text);
    if !quoted.is_empty() && quote_prefix_matches_mine(&quoted, self_names, &prior) {
        return true;
    }

    if conv_type == "single" {
        let last = prior[prior.len() - 1];
        if batch_first_time.saturating_sub(last.created_at) > SESSION_GAP_MS {
            return false;
        }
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
        if start_idx == 0
            && !found_boundary
            && (reached_limit
                || batch_first_time.saturating_sub(prior[0].created_at)
                    >= OUTBOUND_LOOKBACK_MS - SESSION_GAP_MS)
        {
            return false;
        }
        return prior[start_idx].is_mine;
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
/// 先剥离钉钉引用块只看实际回复正文，避免被我方自己的问句或图片 URL 撑爆字数/触发问号信号。
pub fn is_likely_outbound_answer_only(text: &str) -> bool {
    let body = extract_reply_body(text);
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.chars().count() > 24 {
        return false;
    }
    !contains_request_or_problem_signal(trimmed)
}

/// 批量版本：逐条剥离引用头后再判定，避免合批中后一条引用吞掉前一条正常提问。
pub fn is_batch_likely_outbound_answer_only(batch: &MessageBatch) -> bool {
    let body = extract_batch_reply_body(batch);
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.chars().count() > 24 {
        return false;
    }
    !contains_request_or_problem_signal(trimmed)
}

/// 剥离引用头后，判断是否仅为无新排查价值的简短确认/回执（如「好的」「收到」「对的」「配置好了」「弄好了」）。
/// 刻意排除带业务是非回答语义的「有/没有」，把拿不准的边界交给独立轻量 AI 裁判。
pub fn is_short_non_actionable_ack(text: &str) -> bool {
    let body = extract_reply_body(text);
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return true;
    }
    if is_closing_remark(trimmed) {
        return true;
    }
    if trimmed.chars().count() > 16 || contains_request_or_problem_signal(trimmed) {
        return false;
    }
    let lower = trimmed.to_lowercase();
    let stripped = lower.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '!' | '！' | '.' | '。' | ',' | '，' | '~' | '～' | '、' | ';' | '；' | ':' | '：'
            )
    });
    const SHORT_ACKS: &[&str] = &[
        "对", "对的", "是的", "没错", "可以", "可以的", "可以了", "嗯嗯可以", "嗯嗯可以的",
        "嗯可以", "嗯好的", "嗯，好的", "嗯,好的", "弄好了", "好了", "配好了", "配置好了",
        "改好了", "已修改", "已完成", "已处理", "我反馈下", "我确认下", "我在确认下",
    ];
    SHORT_ACKS.contains(&stripped)
}

/// 批量版本：只有当批次不含附图且**每一条**原始消息都是纯确认短句时才返回 `true`。
pub fn is_batch_short_non_actionable_ack(batch: &MessageBatch) -> bool {
    if !batch.images.is_empty() {
        return false;
    }
    if batch.messages.is_empty() {
        return is_short_non_actionable_ack(&batch.combined_text);
    }
    batch
        .messages
        .iter()
        .all(|m| is_short_non_actionable_ack(&m.text))
}

/// 批量版本：逐条剥离引用头后再判定是否属于已完成任务后的收尾确认。
pub fn is_batch_closing_remark(batch: &MessageBatch) -> bool {
    if !batch.images.is_empty() {
        return false;
    }
    if batch.messages.is_empty() {
        return is_closing_remark(&batch.combined_text);
    }
    let body = extract_batch_reply_body(batch);
    if body.trim().is_empty() {
        return true;
    }
    batch
        .messages
        .iter()
        .all(|m| m.text.trim().is_empty() || is_closing_remark(&m.text))
        && is_closing_remark(&body)
}

/// 判断我方在钉钉里发出的回复是否属于「仍在追问/延迟查看」（此时仍需要 AI 继续分析），
/// 与「已直接给出结论/处置」区分开，避免误刹车。
pub fn is_human_deferral_or_question(text: &str) -> bool {
    let body = extract_reply_body(text);
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.contains('?') || trimmed.contains('？') {
        return true;
    }
    let lower = trimmed.to_lowercase();
    const DEFERRALS: &[&str] = &[
        "先看", "我看", "看下", "看一下", "查下", "查一下", "稍等", "等我", "等一下", "等会儿",
        "看看", "再试试", "试试", "发我", "截图", "还是", "吗", "呢",
    ];
    DEFERRALS.iter().any(|k| lower.contains(k))
}

/// 判断我方在任务 `pending` 时是否已直接给出零歧义的确定性答复或已动手修复（如「对」「正常的」「不用」「我刚改好了，刷新一下就行」「改好了你再试试」），
/// 用于人工接管 0ms 自动刹车；刻意排除「好的/好/行/可以」等“收到马上查”类礼貌回应，避免误暂停。
pub fn is_human_instant_direct_answer(text: &str) -> bool {
    let body = extract_reply_body(text);
    let trimmed = body.trim();
    if trimmed.is_empty() || trimmed.contains('?') || trimmed.contains('？') {
        return false;
    }
    let char_len = trimmed.chars().count();
    let lower = trimmed.to_lowercase();
    if char_len <= 80 {
        const NEGATIONS: &[&str] = &["没改好", "没修好", "未修复", "未解决", "没解决", "还没"];
        const RESOLUTION_MARKERS: &[&str] = &[
            "改好了", "修好了", "已修复", "修复了", "已解决", "解决了", "已处理", "处理好了",
            "已更新", "更新好了", "已补上", "补上了", "配好了", "配置好了", "已发布", "已重启",
            "搞定了",
        ];
        if !NEGATIONS.iter().any(|n| lower.contains(n))
            && RESOLUTION_MARKERS.iter().any(|m| lower.contains(m))
        {
            return true;
        }
    }
    if is_human_deferral_or_question(trimmed) {
        return false;
    }
    let stripped = lower.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '!' | '！' | '.' | '。' | ',' | '，' | '~' | '～' | '、' | ';' | '；' | ':' | '：'
            )
    });
    const DIRECT_ANSWERS: &[&str] = &[
        "对", "对的", "是的", "正常", "正常的", "没问题", "不用", "不需要", "不用了", "改好了",
        "已处理", "已解决", "解决了", "已修复", "修复了", "不改了", "先这样",
    ];
    char_len <= 24 && DIRECT_ANSWERS.contains(&stripped)
}

/// 判断我方发出的消息是否值得交给独立轻量 AI 裁判，以确认我方是否已经一次性完整答复/结案：
/// 排除纯延迟/追问、纯寒暄短句（「好的」「收到」），仅对含实质信息的非问句触发轻量裁判。
pub fn needs_mine_supervisor_check(text: &str) -> bool {
    let body = extract_reply_body(text);
    let trimmed = body.trim();
    if trimmed.chars().count() < 4 {
        return false;
    }
    if is_human_deferral_or_question(trimmed) || is_short_non_actionable_ack(trimmed) {
        return false;
    }
    true
}

/// 判断活跃任务是否已进入「我方正在钉钉实时乒乓沟通」状态（Chatwoot Human Takeover 模式）：
/// 任务触发后近 15 分钟内我方已发出 ≥ 2 条消息且至少包含 1 条非延迟/非追问、非纯礼貌确认的实质回复。
pub fn is_live_human_takeover(todo: &Todo, now_ms: i64) -> bool {
    let mut my_count = 0usize;
    let mut has_substantive = false;
    for m in &todo.messages {
        if !m.is_mine || m.msg_time < todo.msg_time {
            continue;
        }
        if now_ms.saturating_sub(m.msg_time) > LIVE_TAKEOVER_WINDOW_MS {
            continue;
        }
        my_count += 1;
        if !is_human_deferral_or_question(&m.content) && !is_short_non_actionable_ack(&m.content) {
            has_substantive = true;
        }
    }
    my_count >= 2 && has_substantive
}

fn contains_ascii_word(lower: &str, word: &str) -> bool {
    let bytes = lower.as_bytes();
    let wlen = word.len();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut start = 0;
    while let Some(pos) = lower[start..].find(word) {
        let abs = start + pos;
        let left_ok = abs == 0 || !is_ident(bytes[abs - 1]);
        let right_ok = abs + wlen >= bytes.len() || !is_ident(bytes[abs + wlen]);
        if left_ok && right_ok {
            return true;
        }
        start = abs + wlen;
    }
    false
}

/// 已完成任务后的收尾确认/致谢短句（严格排除否定、故障与单字子串误伤，先剥离钉钉引用原文）。
pub fn is_closing_remark(text: &str) -> bool {
    let body = extract_reply_body(text);
    let trimmed = body.trim();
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
/// 排除：纯确认/寒暄短句、我方已介入回复后的乒乓对话、切换话题或提及新项目。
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
    // 若最后一条是我方已介入回复，或已进入人工实时乒乓，绝不走快速归并盲目重跑
    if active_todo.messages.last().is_some_and(|m| m.is_mine) {
        return false;
    }
    if is_live_human_takeover(active_todo, batch.last_time) {
        return false;
    }
    // 纯确认/寒暄短句（无附图、逐条检查）不触发快速归并重跑
    if is_batch_short_non_actionable_ack(batch) {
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
    let reply_body = extract_batch_reply_body(batch);
    let lower = reply_body.to_lowercase();
    const SWITCH_PHRASES: &[&str] = &["另起一个", "换个问题", "另外问个", "顺便问个别的", "新问题"];
    if SWITCH_PHRASES.iter().any(|p| lower.contains(p)) {
        return false;
    }
    if mentions_other_project(&reply_body, &active_todo.project_ids, projects) {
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
        // 附带新截图/图片时不阻断，交由分诊复核，避免漏掉新故障截图
        if !batch.images.is_empty() {
            return false;
        }
        let reply_body = extract_batch_reply_body(batch);
        let lower = reply_body.to_lowercase();
        const NEW_TOPIC: &[&str] = &["另外", "换个问题", "新问题", "顺便问"];
        if NEW_TOPIC.iter().any(|p| lower.contains(p)) {
            return false;
        }
        if mentions_other_project(&reply_body, &voided_todo.project_ids, projects) {
            return false;
        }
        // 包含明确故障/请求信号（如「订单导出报 500 了，麻烦帮看下」）或长问句时放行给 Triage 复核
        let is_substantive_request = reply_body.chars().count() >= 10
            && contains_request_or_problem_signal(&reply_body);
        return !is_substantive_request;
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
            mentions_others: false,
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
            match_incoming(
                &chatter,
                &conv,
                &[],
                std::slice::from_ref(&proj),
                true,
                Some(&active)
            )
            .is_none()
        );

        let stale = sample_msg(2000, "补充一句", false, 100_000 + FOLLOWUP_WINDOW_MS + 1000);
        assert!(
            match_incoming(
                &stale,
                &conv,
                &[],
                std::slice::from_ref(&proj),
                true,
                Some(&active)
            )
            .is_none()
        );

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
            std::slice::from_ref(&proj_other),
            125_000
        ));
        // 早于作废操作时间的历史消息不应被误拦截
        let b_old = MessageBatch::from_single(sample_msg(2000, "历史消息", false, 80_000));
        assert!(!should_block_by_voided_cooldown(
            &b_old,
            "single",
            &voided,
            std::slice::from_ref(&proj_other),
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

    #[test]
    fn quote_1200_reply_body_splitting_and_outbound_quote_matching() {
        let q1 = "> 物料里允不允许ERP编码重复\n\n\n#### 嗯嗯，不允许";
        let (quoted, reply) = split_quote_and_reply(q1);
        assert_eq!(quoted, "物料里允不允许ERP编码重复");
        assert_eq!(reply, "嗯嗯，不允许");
        assert!(is_likely_outbound_answer_only(q1));

        let q_img = "> ![FromImage](https://down.dingtalk.com/ddmedia/abc1234567890.png_720x720q90.jpg_.webp)\n\n#### 我反馈下。";
        assert_eq!(extract_reply_body(q_img), "我反馈下。");
        assert!(is_likely_outbound_answer_only(q_img));
        assert!(is_short_non_actionable_ack(q_img));

        let q_self_prefix = "许继中：测试发现，只要提交审批后，主表内容都被快照暂存了\n\n#### 哦，再想想办法吧。";
        assert_eq!(extract_reply_body(q_self_prefix), "哦，再想想办法吧。");
        assert!(is_likely_outbound_answer_only(q_self_prefix));

        // 超过 15 分钟但显式引用我方提问时，仍应判定为我方主动发起后回复
        let mut my_q = sample_msg(1000, "物料里允不允许ERP编码重复", false, 100_000);
        my_q.cid = "1000:2000".into();
        my_q.is_mine = true;
        my_q.mid = 10;
        assert!(is_outbound_initiated_reply_with_quote(
            "single",
            100_000 + 25 * 60 * 1000,
            None,
            q1,
            &["许继中".into()],
            &[my_q.clone()],
            false,
            false
        ));
        assert!(is_outbound_initiated_reply_with_quote(
            "single",
            100_000 + 25 * 60 * 1000,
            None,
            q_self_prefix,
            &["许继中".into()],
            &[my_q],
            false,
            false
        ));
    }

    #[test]
    fn group_followup_blocks_mentions_others_and_enforces_hard_span() {
        let conv = sample_group();
        let mut active = sample_todo(2000, 1_000_000, vec!["p1".into()]);
        active.msg_time = 1_000_000;
        active.messages = vec![crate::model::TaskMessage {
            id: "m1".into(),
            task_id: "t1".into(),
            msg_key: "g1:1".into(),
            sender_id: 2000,
            sender_name: "周玉先".into(),
            is_mine: false,
            content: "物资编码以ERP为准".into(),
            images: vec![],
            msg_time: 1_000_000 + 25 * 60 * 1000,
            auto_merged: false,
        }];

        // 原发起人在群里 @其他同事 → 直接拦截
        let mut at_other = sample_msg(2000, "@赵国兴 数据不完整吧", false, 1_000_000 + 26 * 60 * 1000);
        at_other.mentions_others = true;
        assert!(match_incoming(&at_other, &conv, &[], &[], true, Some(&active)).is_none());

        // 即使距上一条消息 < 30min，但相对任务首条消息超过 45min 硬上限 → 不再续命
        let beyond_span = sample_msg(2000, "再看下", false, 1_000_000 + FOLLOWUP_MAX_SPAN_MS + 1);
        assert!(match_incoming(&beyond_span, &conv, &[], &[], true, Some(&active)).is_none());
    }

    #[test]
    fn fast_merge_blocks_short_acks_and_live_human_takeover() {
        let mut active = sample_todo(2000, 100_000, vec!["p1".into()]);
        active.status = "detecting".into();
        active.msg_time = 100_000;
        active.messages = vec![crate::model::TaskMessage {
            id: "m1".into(),
            task_id: "t1".into(),
            msg_key: "c:1".into(),
            sender_id: 2000,
            sender_name: "施泰龙".into(),
            is_mine: false,
            content: "点哪里看？".into(),
            images: vec![],
            msg_time: 100_000,
            auto_merged: false,
        }];

        // 短确认词（含 1200 引用后的 "#### 对的"）不走 direct_fast_merge；
        // 但含业务是非回答语义的 "有的" 不再全局静默，以及合批中前条正常提问+后条引用短确认绝不被误吞
        let ack1 = MessageBatch::from_single(sample_msg(2000, "好的", false, 120_000));
        assert!(!should_fast_merge_direct(&ack1, &active, &[]));
        let ack2 = MessageBatch::from_single(sample_msg(
            2000,
            "现场流程设计的任务监听里有这个吗\n\n#### 对的",
            false,
            125_000,
        ));
        assert!(!should_fast_merge_direct(&ack2, &active, &[]));

        let mut mixed_batch = MessageBatch::from_single(sample_msg(
            2000,
            "导出接口报 500 了，帮忙查下",
            false,
            126_000,
        ));
        mixed_batch.push(sample_msg(
            2000,
            "> 昨天那个单子\n\n#### 好的",
            false,
            127_000,
        ));
        assert!(!is_batch_short_non_actionable_ack(&mixed_batch));
        assert!(extract_batch_reply_body(&mixed_batch).contains("导出接口报 500"));
        assert!(should_fast_merge_direct(&mixed_batch, &active, &[]));

        // 1 字历史我方消息「好」绝不能触发模糊引用误判；引用其他同事也不误判为我方发起
        let mut short_mine = sample_msg(1000, "好", false, 100_000);
        short_mine.is_mine = true;
        assert!(!is_outbound_initiated_reply_with_quote(
            "group",
            120_000,
            None,
            "> 今天天气很好啊大家注意防晒\n\n#### 收到",
            &["许继中".into()],
            &[short_mine],
            false,
            false,
        ));
        let mut long_mine = sample_msg(1000, "这个流程节点审批规则已经调整好了", false, 100_000);
        long_mine.is_mine = true;
        assert!(!is_outbound_initiated_reply_with_quote(
            "group",
            120_000,
            None,
            "张辽：这个流程节点审批规则已经调整好了\n\n#### 明白",
            &["许继中".into()],
            &[long_mine],
            false,
            false,
        ));

        // 延迟查看/追问及礼貌回应「好的」不应触发直接答复刹车，而明确结论短答会触发
        assert!(!is_human_instant_direct_answer("我先看一下 OrderService"));
        assert!(!is_human_instant_direct_answer("第一次提交还是驳回后提交"));
        assert!(!is_human_instant_direct_answer("好的"));
        assert!(!is_human_instant_direct_answer("行"));
        assert!(is_human_instant_direct_answer("正常的"));
        assert!(is_human_instant_direct_answer("对"));
        assert!(needs_mine_supervisor_check("这个字段在表里是按区域维度的，你在页面直接选运行部就行"));
        assert!(!needs_mine_supervisor_check("好的"));
        assert!(!needs_mine_supervisor_check("我先看一下"));

        // 我方介入回复后，不走 direct_fast_merge，且 ≥2 条实质回复判定为实时人工接管
        active.messages.push(crate::model::TaskMessage {
            id: "m2".into(),
            task_id: "t1".into(),
            msg_key: "c:2".into(),
            sender_id: 1000,
            sender_name: "我".into(),
            is_mine: true,
            content: "任务监听".into(),
            images: vec![],
            msg_time: 130_000,
            auto_merged: true,
        });
        let q = MessageBatch::from_single(sample_msg(2000, "具体改哪里？", false, 140_000));
        assert!(!should_fast_merge_direct(&q, &active, &[]));
        assert!(!is_live_human_takeover(&active, 140_000));

        active.messages.push(crate::model::TaskMessage {
            id: "m3".into(),
            task_id: "t1".into(),
            msg_key: "c:3".into(),
            sender_id: 1000,
            sender_name: "我".into(),
            is_mine: true,
            content: "先点一个节点，然后新增任务监听".into(),
            images: vec![],
            msg_time: 145_000,
            auto_merged: true,
        });
        assert!(is_live_human_takeover(&active, 150_000));

        // 延迟查看/追问不应触发直接答复刹车，而明确结论短答与「改好了你再试试」会触发
        assert!(!is_human_instant_direct_answer("我先看一下 OrderService"));
        assert!(!is_human_instant_direct_answer("第一次提交还是驳回后提交"));
        assert!(is_human_instant_direct_answer("正常的"));
        assert!(is_human_instant_direct_answer("对"));
        assert!(is_human_instant_direct_answer("改好了你再试试"));

        // 1) preceding_self_messages 遇到晚于 current 的消息必须 continue 而非 break
        let mut mine_before = sample_msg(1000, "我先问个问题", false, 100_000);
        mine_before.is_mine = true;
        let current_msg = sample_msg(2000, "对方的回答", false, 110_000);
        let future_msg = sample_msg(2000, "更晚的一条消息", false, 120_000);
        let history_with_future = [mine_before.clone(), current_msg.clone(), future_msg];
        let picked = preceding_self_messages(&history_with_future, &current_msg);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].mid, mine_before.mid);

        // 2) 「好的」+「我先看一下」均非实质答复，不得触发人工接管杀掉 AI
        let mut ack_todo = sample_todo(2000, 100_000, vec!["p1".into()]);
        ack_todo.messages.push(crate::model::TaskMessage {
            id: "a1".into(),
            task_id: "t1".into(),
            msg_key: "c:a1".into(),
            sender_id: 1000,
            sender_name: "我".into(),
            is_mine: true,
            content: "好的".into(),
            images: vec![],
            msg_time: 105_000,
            auto_merged: true,
        });
        ack_todo.messages.push(crate::model::TaskMessage {
            id: "a2".into(),
            task_id: "t1".into(),
            msg_key: "c:a2".into(),
            sender_id: 1000,
            sender_name: "我".into(),
            is_mine: true,
            content: "我先看一下".into(),
            images: vec![],
            msg_time: 106_000,
            auto_merged: true,
        });
        assert!(
            !is_live_human_takeover(&ack_todo, 110_000),
            "纯确认+延迟查看不应误判为实时人工接管"
        );

        // 3) 作废冷却窗在单聊遇到新故障报错或附图时必须放行，不静默丢弃
        let mut voided_single = sample_todo(2000, 100_000, vec!["p1".into()]);
        voided_single.status = "voided".into();
        let bug_batch = MessageBatch::from_single(sample_msg(
            2000,
            "订单导出报 500 了，麻烦帮看下",
            false,
            120_000,
        ));
        assert!(
            !should_block_by_voided_cooldown(&bug_batch, "single", &voided_single, &[], 125_000),
            "作废冷却窗内明确的新报错请求应放行给分诊"
        );
        let mut img_msg = sample_msg(2000, "[图片]", false, 121_000);
        img_msg.images = vec!["/tmp/err.png".into()];
        let img_batch = MessageBatch::from_single(img_msg);
        assert!(
            !should_block_by_voided_cooldown(&img_batch, "single", &voided_single, &[], 125_000),
            "作废冷却窗内附带截图的新消息应放行给分诊"
        );

        // 4) 下划线属于标识符字符，不误命中短 ASCII 关键词
        assert!(!is_closing_remark("order_ok_flag"));
        assert!(!matches_project_keyword("my_ai_service 报错", "ai"));
    }
}
