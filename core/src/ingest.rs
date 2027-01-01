//! 平台无关的消息筛选、入站合批与会话状态机规则：
//! 1. 识别 @我 / 单聊 / 活跃任务的后续讨论，并解析关联项目列表
//! 2. 入站静默期合批（Inbound Coalescing），解决同人连发消息拆单
//! 3. 会话发起方门禁（Outbound Guard），过滤我方主动提问后的普通回答
//! 4. 终态冷却窗（done/voided Cooldown）与单聊短间隔直归，减少无效 AI 调用与重复建单

use crate::{
    chat::{ChatConversation, ChatMessage, ConvKind, Mentions, QuoteRef},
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
/// 单个入站合批最多合并的消息条数，避免刷屏消息撑爆上下文。
pub const MAX_BATCH_MESSAGES: usize = 20;
/// 单个入站合批拼接正文的最大字符数上限。
pub const MAX_BATCH_CHARS: usize = 8_000;
/// 单聊未审阅任务（pending/detecting）同人 3 分钟内续发直接归并，不重新走新建判断。
pub const DIRECT_FAST_MERGE_WINDOW_MS: i64 = 3 * 60 * 1000;
/// 对话轮次切分间隔（15 分钟）：超过此静默视为新一轮对话。
pub const SESSION_GAP_MS: i64 = 15 * 60 * 1000;
/// 发起方回溯查询窗口（60 分钟）：大于 SESSION_GAP_MS，避免 15 分钟硬截断把上一轮尾声误判为本轮发起人。
pub const OUTBOUND_LOOKBACK_MS: i64 = 60 * 60 * 1000;
/// 实时乒乓人工接管判定窗（15 分钟内我方多次回复即视为正在实时同步沟通）。
pub const LIVE_TAKEOVER_WINDOW_MS: i64 = 15 * 60 * 1000;
/// 本机时钟与服务端时间戳的允许漂移容差（5 秒）。
pub const CLOCK_SKEW_TOLERANCE_MS: i64 = 5 * 1000;
/// 任务完成后收尾确认短句的静默冷却窗（15 分钟）。
pub const DONE_COOLDOWN_MS: i64 = 15 * 60 * 1000;
/// 任务作废后同会话同人的硬冷却窗（20 分钟）。
pub const VOIDED_COOLDOWN_MS: i64 = 20 * 60 * 1000;
/// 传给 Triage 的近 60 分钟已完结/作废任务摘要窗口。
pub const CLOSED_CONTEXT_WINDOW_MS: i64 = 60 * 60 * 1000;
/// 「我主动发起」前文的回看时间窗：消息触发任务时，把此前 30 分钟内连续的本方消息一并并入时间线。
pub const SELF_CONTEXT_WINDOW_MS: i64 = 30 * 60 * 1000;

/// 剥离通用 Markdown `>` 开头引用块（用于仅传入纯文本的场景，不依赖特定平台富文本格式）。
pub fn strip_markdown_quote(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let first_non_quote = lines.iter().position(|l| {
        let t = l.trim();
        !t.is_empty() && !t.starts_with('>')
    });
    if let Some(idx) = first_non_quote {
        let has_leading_quote = lines[..idx].iter().any(|l| l.trim().starts_with('>'));
        if has_leading_quote {
            let reply = lines[idx..]
                .iter()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            if !reply.is_empty() {
                return reply;
            }
        }
    }
    text.trim().to_string()
}

/// 收集当前消息之前由本人连续发送的上下文消息（按时间升序）。
/// 仅回溯紧邻的本人消息（遇到对方的有效消息即停止），并限制在回看时间窗内；
/// 用于把「我主动发起提问、对方回复」这一轮对话完整并入任务时间线。
pub fn preceding_self_messages<'a>(
    history: &'a [ChatMessage],
    current: &ChatMessage,
) -> Vec<&'a ChatMessage> {
    let mut picked: Vec<&ChatMessage> = Vec::new();
    for msg in history.iter().rev() {
        if msg.conv_id() != current.conv_id() || msg.source() != current.source() {
            continue;
        }
        if msg.msg_ref == current.msg_ref && msg.created_at == current.created_at {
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

/// 逐条提取合批消息的实际回复正文并拼接（直接使用适配器归一化后的 `reply_body`）。
pub fn extract_batch_reply_body(batch: &MessageBatch) -> String {
    if batch.messages.is_empty() {
        return strip_markdown_quote(&batch.combined_text);
    }
    batch
        .messages
        .iter()
        .map(|m| m.effective_reply_body())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// 同一会话、同一发送人在短间隔内连发消息合并后的入站批次。
#[derive(Debug, Clone)]
pub struct MessageBatch {
    pub source: String,
    pub cid: String,
    pub sender_id: String,
    pub sender_name: String,
    pub messages: Vec<ChatMessage>,
    pub combined_text: String,
    pub images: Vec<String>,
    pub mentions_me: bool,
    pub mentions_all: bool,
    pub mentions_others: bool,
    pub quote_msg_id: Option<String>,
    pub first_time: i64,
    pub last_time: i64,
}

impl MessageBatch {
    pub fn from_single(msg: ChatMessage) -> Self {
        let sender_name = if msg.sender_name.is_empty() {
            msg.sender_id.clone()
        } else {
            msg.sender_name.clone()
        };
        let combined_text = msg.text.clone();
        let images = msg.images.clone();
        let mentions_me = msg.mentions.me;
        let mentions_all = msg.mentions.all;
        let mentions_others = msg.mentions.others;
        let quote_msg_id = msg.quote_msg_id().map(str::to_string);
        let first_time = msg.created_at;
        let last_time = msg.created_at;
        let source = msg.source().to_string();
        let cid = msg.conv_id().to_string();
        let sender_id = msg.sender_id.clone();
        Self {
            source,
            cid,
            sender_id,
            sender_name,
            messages: vec![msg],
            combined_text,
            images,
            mentions_me,
            mentions_all,
            mentions_others,
            quote_msg_id,
            first_time,
            last_time,
        }
    }

    pub fn push(&mut self, msg: ChatMessage) {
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
        self.mentions_me |= msg.mentions.me;
        self.mentions_all |= msg.mentions.all;
        self.mentions_others |= msg.mentions.others;
        if self.quote_msg_id.is_none() {
            self.quote_msg_id = msg.quote_msg_id().map(str::to_string);
        }
        self.last_time = self.last_time.max(msg.created_at);
        if self.sender_name == self.sender_id && !msg.sender_name.is_empty() {
            self.sender_name = msg.sender_name.clone();
        }
        self.messages.push(msg);
    }

    /// 构造一条代表整批消息的聚合视图，供门禁函数统一判定。
    pub fn as_representative(&self) -> ChatMessage {
        let first = &self.messages[0];
        let reply_body = extract_batch_reply_body(self);
        ChatMessage {
            msg_ref: first.msg_ref.clone(),
            sender_id: self.sender_id.clone(),
            sender_name: self.sender_name.clone(),
            sender_is_bot: first.sender_is_bot,
            created_at: self.last_time,
            text: self.combined_text.clone(),
            reply_body,
            quote: first.quote.clone(),
            images: self.images.clone(),
            mentions: Mentions {
                me: self.mentions_me,
                all: self.mentions_all,
                others: self.mentions_others,
            },
            is_mine: false,
            is_system: false,
            merge_bucket: first.merge_bucket,
        }
    }
}

fn pick_binding<'a>(
    bindings: &'a [Binding],
    source: &str,
    kind: &str,
    pred: impl Fn(&Binding) -> bool,
) -> Option<&'a Binding> {
    bindings
        .iter()
        .filter(|b| b.enabled && b.source == source && b.kind == kind && pred(b))
        .max_by_key(|b| b.updated_at)
}

pub fn find_group_binding<'a>(
    bindings: &'a [Binding],
    source: &str,
    conv_id: &str,
) -> Option<&'a Binding> {
    pick_binding(bindings, source, "group", |b| b.target_id == conv_id)
}

pub fn find_direct_binding<'a>(
    bindings: &'a [Binding],
    source: &str,
    conv_id: &str,
    sender_id: &str,
    peer_id: &str,
) -> Option<&'a Binding> {
    pick_binding(bindings, source, "direct", |b| {
        (!conv_id.is_empty() && b.target_id == conv_id)
            || (!sender_id.is_empty() && b.target_id == sender_id)
            || (!peer_id.is_empty() && b.target_id == peer_id)
    })
}

pub fn find_direct_binding_by_sender<'a>(
    bindings: &'a [Binding],
    source: &str,
    sender_id: &str,
) -> Option<&'a Binding> {
    if sender_id.is_empty() {
        return None;
    }
    pick_binding(bindings, source, "direct", |b| b.target_id == sender_id)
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
    msg: &ChatMessage,
    active_task: &Todo,
    projects: &[Project],
) -> bool {
    // 0) 群聊未 @我 但明确 @了其他同事：大概率是原发起人在群里找别人聊其他事，直接拦截防串台
    if !msg.mentions.me && msg.mentions.others {
        return false;
    }
    // 1) 下界锚定任务首条消息时间，上界保持相对最后消息 30 分钟空闲窗 + 相对首条消息 45 分钟总跨度上限。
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
    let reply_body = msg.effective_reply_body();
    if msg.images.is_empty() && is_short_non_actionable_ack(reply_body) {
        return false;
    }
    // 2) 原任务发起人继续补充，直接放行给分诊判断是否为追问（且后续只允许 append、绝不 create）
    if msg.sender_id == active_task.sender_id {
        return true;
    }
    // 3) 群里其他人发言，必须命中项目名/别名才放行，避免无关闲聊持续触发分诊
    for pid in &active_task.project_ids {
        if let Some(p) = projects.iter().find(|p| &p.id == pid) {
            if matches_project_keyword(reply_body, &p.name)
                || p.aliases
                    .iter()
                    .any(|a| !a.is_empty() && matches_project_keyword(reply_body, a))
            {
                return true;
            }
        }
    }
    false
}

/// 零成本过滤明显营销广告群或机器人通知会话（仅对未显式绑定项目的会话生效）。
pub fn is_system_or_ad_conversation(conv: &ChatConversation, msg: &ChatMessage) -> bool {
    if conv.is_bot {
        return true;
    }
    // 明确 @我 或正文带明显技术提问/故障信号时，跳过启发式广告词过滤，避免误杀电商/营销业务研发群
    let body = msg.effective_reply_body();
    if msg.mentions.me || contains_request_or_problem_signal(body) {
        return false;
    }
    const AD_NAME_KWS: &[&str] = &[
        "福利官",
        "福利群",
        "优惠券群",
        "内部福利",
        "内部券",
        "秒杀群",
        "薅羊毛",
        "羊毛群",
        "购物返现",
        "返利群",
        "淘宝客",
    ];
    if AD_NAME_KWS
        .iter()
        .any(|kw| conv.title.contains(kw) || msg.sender_name.contains(kw))
    {
        return true;
    }
    if msg.images.is_empty() {
        const AD_TEXT_KWS: &[&str] = &[
            "返现 ¥",
            "领券下单",
            "复制口令",
            "淘宝口令",
            "拼多多助力",
            "砍一刀",
            "免单券",
        ];
        if AD_TEXT_KWS.iter().any(|kw| body.contains(kw)) {
            return true;
        }
    }
    false
}

/// 轻量启发式判断一条入站消息是否可能依赖触发前的短窗口原始会话上下文（指代词、短回复等）。
pub fn needs_recent_context_heuristic(reply_body: &str) -> bool {
    let trimmed = reply_body.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.chars().count() <= 14 {
        return true;
    }
    const REF_KWS: &[&str] = &[
        "这个", "那个", "上面", "刚才", "刚刚", "还是不行", "还是报错", "没好", "一样", "同样",
        "这个字段", "那个字段", "那个接口", "这条", "那条", "帮看下", "帮忙看下", "看下",
    ];
    REF_KWS.iter().any(|kw| trimmed.contains(kw))
}

/// 判断一条归一化新消息是否应该进入 AI 任务识别管线。
pub fn match_incoming(
    msg: &ChatMessage,
    conv: &ChatConversation,
    bindings: &[Binding],
    projects: &[Project],
    auto_recognize_unbound: bool,
    active_task_in_conv: Option<&Todo>,
) -> Option<IncomingCandidate> {
    if msg.is_mine || msg.is_system || msg.sender_is_bot {
        return None;
    }
    if msg.text.trim().is_empty() && msg.images.is_empty() {
        return None;
    }

    let sender = msg.sender_id.as_str();
    match conv.kind {
        ConvKind::Group => {
            let group_binding = find_group_binding(bindings, &conv.source, &conv.conv_id);
            if !auto_recognize_unbound && group_binding.is_none() {
                return None;
            }
            let group_all_mode = group_binding.is_some_and(|b| b.trigger_mode == "all");
            let trigger = if msg.mentions.me {
                "mention"
            } else if group_all_mode {
                // 全消息群聊默认跳过明确 @其他同事 且未 @我 的消息，避免同事间分工串台
                if msg.mentions.others {
                    return None;
                }
                "group_all"
            } else {
                let followup_allowed = active_task_in_conv
                    .map(|t| is_relevant_group_followup(msg, t, projects))
                    .unwrap_or(false);
                if !followup_allowed {
                    return None;
                }
                "followup"
            };
            let (mut bound_projects, mut hint) = resolve_bound_projects(group_binding, projects);
            // 群绑定不存在、或已启用但未关联任何现存项目时，允许回退到发起人的直聊绑定
            if bound_projects.is_empty() {
                let direct_binding = find_direct_binding_by_sender(bindings, &conv.source, sender);
                let (direct_projects, direct_hint) =
                    resolve_bound_projects(direct_binding, projects);
                if !direct_projects.is_empty() {
                    bound_projects = direct_projects;
                    if hint.trim().is_empty() {
                        hint = direct_hint;
                    }
                } else if group_binding.is_none() {
                    hint = direct_hint;
                }
            }
            if group_binding.is_none()
                && bound_projects.is_empty()
                && active_task_in_conv.is_none()
                && is_system_or_ad_conversation(conv, msg)
            {
                return None;
            }
            Some(IncomingCandidate {
                trigger: trigger.into(),
                bound_projects,
                hint,
            })
        }
        ConvKind::Direct => {
            let other = conv.peer_id.as_str();
            let binding =
                find_direct_binding(bindings, &conv.source, &conv.conv_id, sender, other);
            if !auto_recognize_unbound && binding.is_none() {
                return None;
            }
            let (bound_projects, hint) = resolve_bound_projects(binding, projects);
            if binding.is_none()
                && bound_projects.is_empty()
                && active_task_in_conv.is_none()
                && is_system_or_ad_conversation(conv, msg)
            {
                return None;
            }
            Some(IncomingCandidate {
                trigger: "direct".into(),
                bound_projects,
                hint,
            })
        }
    }
}

fn quote_ref_matches_mine(
    quote: &QuoteRef,
    self_names: &[String],
    prior: &[&ChatMessage],
) -> bool {
    if let Some(ref qid) = quote.msg_id {
        if prior.iter().any(|m| m.msg_id() == qid && m.is_mine) {
            return true;
        }
    }
    if let Some(ref speaker) = quote.sender_name {
        let s = speaker.trim();
        if !s.is_empty() {
            if s == "我" || self_names.iter().any(|me| me.trim() == s) {
                return true;
            }
            // 明确引用了另一位同事的发言，不要回退做模糊子串匹配
            return false;
        }
    }
    let first_qline = quote.text.lines().next().unwrap_or("").trim();
    if first_qline.is_empty() {
        return false;
    }
    let q_core = first_qline.trim_end_matches(['.', '…']).trim();
    // 要求引用片段和历史我方消息均至少 6 个字符，避免 1~2 字历史消息误命中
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

/// 批量消息版本：逐条检查结构化 `QuoteRef`（msg_id / sender_name / quoted text）与单聊对话发起方。
#[allow(clippy::too_many_arguments)]
pub fn is_batch_outbound_initiated_reply(
    conv_kind: ConvKind,
    batch: &MessageBatch,
    self_names: &[String],
    recent_conv_msgs: &[ChatMessage],
    reached_limit: bool,
    has_active_task: bool,
) -> bool {
    if has_active_task {
        return false;
    }
    let prior: Vec<&ChatMessage> = recent_conv_msgs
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

    if let Some(ref qid) = batch.quote_msg_id {
        if prior.iter().any(|m| m.msg_id() == qid && m.is_mine) {
            return true;
        }
    }
    for m in &batch.messages {
        if let Some(ref quote) = m.quote {
            if quote_ref_matches_mine(quote, self_names, &prior) {
                return true;
            }
        }
    }

    if conv_kind == ConvKind::Direct {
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

/// 我方发起对话后，对方回复正文是否明显只是普通回答/进度同步（无需调 AI 也不建单）。
pub fn is_likely_outbound_answer_only(reply_body: &str) -> bool {
    let body = strip_markdown_quote(reply_body);
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.chars().count() > 24 {
        return false;
    }
    !contains_request_or_problem_signal(trimmed)
}

/// 批量版本：直接使用适配器归一化后的回复正文判定。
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

/// 判断回复正文是否仅为无新排查价值的简短确认/回执（如「好的」「收到」「对的」「配置好了」「弄好了」）。
pub fn is_short_non_actionable_ack(reply_body: &str) -> bool {
    let body = strip_markdown_quote(reply_body);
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

/// 批量版本：只有当批次不含附图且**每一条**原始消息的回复正文都是纯确认短句时才返回 `true`。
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
        .all(|m| is_short_non_actionable_ack(m.effective_reply_body()))
}

/// 批量版本：判定是否属于已完成任务后的收尾确认。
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
    batch.messages.iter().all(|m| {
        let rb = m.effective_reply_body();
        rb.is_empty() || is_closing_remark(rb)
    }) && is_closing_remark(&body)
}

/// 判断我方发出的回复正文是否属于「仍在追问/延迟查看」（此时仍需要 AI 继续分析）。
pub fn is_human_deferral_or_question(reply_body: &str) -> bool {
    let body = strip_markdown_quote(reply_body);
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

fn contains_positive_resolution_marker(lower: &str) -> bool {
    const NEGATIONS: &[&str] = &["没改好", "没修好", "未修复", "未解决", "没解决", "还没"];
    const RESOLUTION_MARKERS: &[&str] = &[
        "改好了", "修好了", "已修复", "修复了", "已解决", "解决了", "已处理", "处理好了",
        "已更新", "更新好了", "已补上", "补上了", "配好了", "配置好了", "已发布", "已重启",
        "搞定了",
    ];
    !NEGATIONS.iter().any(|n| lower.contains(n))
        && RESOLUTION_MARKERS.iter().any(|m| lower.contains(m))
}

/// 判断我方在任务 `pending`/`detecting` 时是否已直接给出零歧义的确定性答复或已动手修复，用于人工接管 0ms 自动刹车。
pub fn is_human_instant_direct_answer(reply_body: &str) -> bool {
    let body = strip_markdown_quote(reply_body);
    let trimmed = body.trim();
    if trimmed.is_empty() || trimmed.contains('?') || trimmed.contains('？') {
        return false;
    }
    let char_len = trimmed.chars().count();
    let lower = trimmed.to_lowercase();
    if char_len <= 80 && contains_positive_resolution_marker(&lower) {
        return true;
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

/// 判断我方发出的消息是否值得交给独立轻量 AI 裁判，以确认我方是否已经一次性完整答复/结案。
pub fn needs_mine_supervisor_check(reply_body: &str) -> bool {
    let body = strip_markdown_quote(reply_body);
    let trimmed = body.trim();
    if trimmed.chars().count() < 4 {
        return false;
    }
    // 包含明确修复/解决标记的长回复（即使末尾带「你再试试」）也应交由轻裁判判断是否结案
    let lower = trimmed.to_lowercase();
    if !trimmed.contains('?')
        && !trimmed.contains('？')
        && contains_positive_resolution_marker(&lower)
    {
        return true;
    }
    if is_human_deferral_or_question(trimmed) || is_short_non_actionable_ack(trimmed) {
        return false;
    }
    true
}

/// 判断活跃任务是否已进入「我方正在实时乒乓沟通」状态（Chatwoot Human Takeover 模式）：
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
        let text = m.effective_reply_body();
        if !is_human_deferral_or_question(text) && !is_short_non_actionable_ack(text) {
            has_substantive = true;
        }
    }
    my_count >= 2 && has_substantive
}

/// 预判将本次我方回复追加后是否会满足 0ms 实时接管条件（无需先落库，供可取消的异步裁判前判定使用）。
pub fn would_be_live_human_takeover(
    todo: &Todo,
    incoming_reply_body: &str,
    incoming_time_ms: i64,
) -> bool {
    let mut my_count = 0usize;
    let mut has_substantive = false;
    for m in &todo.messages {
        if !m.is_mine || m.msg_time < todo.msg_time {
            continue;
        }
        if incoming_time_ms.saturating_sub(m.msg_time) > LIVE_TAKEOVER_WINDOW_MS {
            continue;
        }
        my_count += 1;
        let text = m.effective_reply_body();
        if !is_human_deferral_or_question(text) && !is_short_non_actionable_ack(text) {
            has_substantive = true;
        }
    }
    if incoming_time_ms >= todo.msg_time {
        my_count += 1;
        if !is_human_deferral_or_question(incoming_reply_body)
            && !is_short_non_actionable_ack(incoming_reply_body)
        {
            has_substantive = true;
        }
    }
    my_count >= 2 && has_substantive
}

fn contains_ascii_word(lower: &str, word: &str) -> bool {
    let wlen = word.len();
    if wlen == 0 {
        return false;
    }
    let bytes = lower.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut start = 0;
    while let Some(pos) = lower[start..].find(word) {
        let abs = start + pos;
        let left_ok = abs == 0 || !is_ident(bytes[abs - 1]);
        let right_ok = abs + wlen >= bytes.len() || !is_ident(bytes[abs + wlen]);
        if left_ok && right_ok {
            return true;
        }
        let step = lower[abs..]
            .chars()
            .next()
            .map(char::len_utf8)
            .unwrap_or(1);
        start = abs + step;
    }
    false
}

/// 已完成任务后的收尾确认/致谢短句（严格排除否定、故障与单字子串误伤）。
pub fn is_closing_remark(reply_body: &str) -> bool {
    let body = strip_markdown_quote(reply_body);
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
/// - 纯 ASCII 关键词（如 `oa`、`ui`、`ai`、`go`、`bi`、`oms`）要求词边界匹配；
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
    if existing_project_ids.is_empty() {
        return false;
    }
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
    if active_todo.messages.last().is_some_and(|m| m.is_mine) {
        return false;
    }
    if is_live_human_takeover(active_todo, batch.last_time) {
        return false;
    }
    if is_batch_short_non_actionable_ack(batch) {
        return false;
    }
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
/// 冷却窗基于消息时间戳 `batch.first_time` 评估，防止重启或延后重扫时因挂钟推进而绕过冷却。
pub fn should_block_by_voided_cooldown(
    batch: &MessageBatch,
    conv_kind: ConvKind,
    voided_todo: &Todo,
    projects: &[Project],
    _now_ms: i64,
) -> bool {
    if voided_todo.status != "voided" {
        return false;
    }
    if batch.first_time < voided_todo.msg_time
        || batch.first_time < voided_todo.updated_at.saturating_sub(CLOCK_SKEW_TOLERANCE_MS)
    {
        return false;
    }
    if batch.first_time.saturating_sub(voided_todo.updated_at) > VOIDED_COOLDOWN_MS {
        return false;
    }
    if conv_kind == ConvKind::Group {
        return !batch.mentions_me;
    }
    if conv_kind == ConvKind::Direct && batch.sender_id == voided_todo.sender_id {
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
        let is_substantive_request = reply_body.chars().count() >= 10
            && contains_request_or_problem_signal(&reply_body);
        return !is_substantive_request;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{DEFAULT_DINGTALK_SOURCE_ID, MsgRef};

    fn sample_msg(sender_id: &str, text: &str, mentions_me: bool, created_at: i64) -> ChatMessage {
        ChatMessage {
            msg_ref: MsgRef::new(DEFAULT_DINGTALK_SOURCE_ID, "g1", created_at.to_string()),
            sender_id: sender_id.into(),
            sender_name: "张三".into(),
            sender_is_bot: false,
            created_at,
            text: text.into(),
            reply_body: text.into(),
            quote: None,
            images: Vec::new(),
            mentions: Mentions {
                me: mentions_me,
                all: false,
                others: false,
            },
            is_mine: false,
            is_system: false,
            merge_bucket: 0,
        }
    }

    fn sample_group() -> ChatConversation {
        ChatConversation {
            source: DEFAULT_DINGTALK_SOURCE_ID.into(),
            conv_id: "g1".into(),
            kind: ConvKind::Group,
            title: "研发群".into(),
            nick_name: String::new(),
            peer_id: String::new(),
            member_count: 10,
            last_active: 1000,
            is_bot: false,
        }
    }

    fn sample_todo(sender_id: &str, updated_at: i64, project_ids: Vec<String>) -> Todo {
        Todo {
            id: "t1".into(),
            source: DEFAULT_DINGTALK_SOURCE_ID.into(),
            msg_key: "g1:1".into(),
            msg_id: "1".into(),
            cid: "g1".into(),
            conv_type: "group".into(),
            conv_title: "研发群".into(),
            sender_id: sender_id.into(),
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
            recent_context: String::new(),
        }
    }

    fn sample_task_msg(id: &str, sender_id: &str, sender_name: &str, is_mine: bool, content: &str, msg_time: i64, auto_merged: bool) -> crate::model::TaskMessage {
        crate::model::TaskMessage {
            id: id.into(),
            task_id: "t1".into(),
            source: DEFAULT_DINGTALK_SOURCE_ID.into(),
            cid: "g1".into(),
            msg_id: id.into(),
            msg_key: format!("g1:{id}"),
            sender_id: sender_id.into(),
            sender_name: sender_name.into(),
            is_mine,
            content: content.into(),
            reply_body: content.into(),
            images: Vec::new(),
            msg_time,
            auto_merged,
        }
    }

    #[test]
    fn followup_window_uses_last_message_anchor_not_wall_clock() {
        let mut active = sample_todo("2000", 9_000_000, vec!["p1".into()]);
        active.msg_time = 1_000_000;
        active.messages = vec![sample_task_msg("m1", "2000", "张三", false, "原问题", 1_000_000, false)];
        let conv = sample_group();
        let recent = sample_msg("2000", "补充", false, 1_000_000 + FOLLOWUP_WINDOW_MS);
        assert!(match_incoming(&recent, &conv, &[], &[], true, Some(&active)).is_some());
        let stale = sample_msg("2000", "很久以后", false, 1_000_000 + FOLLOWUP_WINDOW_MS + 1);
        assert!(match_incoming(&stale, &conv, &[], &[], true, Some(&active)).is_none());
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
        let active = sample_todo("2000", 100_000, vec!["p1".into()]);
        let chatter = sample_msg("3000", "中午吃什么？", false, 110_000);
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

        let stale = sample_msg("2000", "补充一句", false, 100_000 + FOLLOWUP_WINDOW_MS + 1000);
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

        let followup = sample_msg("2000", "补充下报错日志", false, 120_000);
        let cand = match_incoming(&followup, &conv, &[], &[proj], true, Some(&active)).unwrap();
        assert_eq!(cand.trigger, "followup");
    }

    #[test]
    fn preceding_self_messages_collects_consecutive_own_messages() {
        let mut mine1 = sample_msg("1000", "菜单按公司环境配置了吗？", false, 100_000);
        mine1.is_mine = true;
        let mut mine2 = sample_msg("1000", "现场环境也一起看下", false, 110_000);
        mine2.is_mine = true;
        let other_earlier = sample_msg("2000", "嗯", false, 90_000);
        let current = sample_msg("2000", "目前还没有。。。", false, 120_000);

        let history = vec![
            other_earlier.clone(),
            mine1.clone(),
            mine2.clone(),
            current.clone(),
        ];
        let picked = preceding_self_messages(&history, &current);
        assert_eq!(picked.len(), 2);
        assert_eq!(picked[0].msg_ref, mine1.msg_ref);
        assert_eq!(picked[1].msg_ref, mine2.msg_ref);

        let other_between = sample_msg("2000", "我查一下", false, 105_000);
        let history2 = vec![mine1.clone(), other_between, mine2.clone(), current.clone()];
        let picked2 = preceding_self_messages(&history2, &current);
        assert_eq!(picked2.len(), 1);
        assert_eq!(picked2[0].msg_ref, mine2.msg_ref);

        let mut stale = sample_msg(
            "1000",
            "昨天问的",
            false,
            120_000 - SELF_CONTEXT_WINDOW_MS - 1,
        );
        stale.is_mine = true;
        let stale_history = [stale, current.clone()];
        assert!(preceding_self_messages(&stale_history, &current).is_empty());

        let mut mine_img = sample_msg("1000", "", false, 115_000);
        mine_img.is_mine = true;
        mine_img.images = vec!["/tmp/a.png".into()];
        let img_history = [mine_img, current.clone()];
        assert_eq!(preceding_self_messages(&img_history, &current).len(), 1);
    }

    #[test]
    fn outbound_guard_detects_my_initiated_single_chat_and_filters_plain_answers() {
        let mut my_q = sample_msg("1000", "2.4 发版了吗？", false, 100_000);
        my_q.msg_ref.conv_id = "1000:2000".into();
        my_q.msg_ref.msg_id = "500".into();
        my_q.is_mine = true;

        let reply_120 = MessageBatch::from_single(sample_msg("2000", "发完了", false, 120_000));
        assert!(is_batch_outbound_initiated_reply(
            ConvKind::Direct,
            &reply_120,
            &[],
            &[my_q.clone()],
            false,
            false
        ));
        assert!(!is_batch_outbound_initiated_reply(
            ConvKind::Direct,
            &reply_120,
            &[],
            &[my_q.clone()],
            true,
            false
        ));

        let late = MessageBatch::from_single(sample_msg(
            "2000",
            "发完了",
            false,
            100_000 + SESSION_GAP_MS + 1000,
        ));
        assert!(!is_batch_outbound_initiated_reply(
            ConvKind::Direct,
            &late,
            &[],
            &[my_q.clone()],
            false,
            false
        ));
        assert!(!is_batch_outbound_initiated_reply(
            ConvKind::Group,
            &reply_120,
            &[],
            &[my_q.clone()],
            false,
            false
        ));

        let mut quoted_msg = sample_msg("2000", "发完了", false, 120_000);
        quoted_msg.quote = Some(QuoteRef {
            msg_id: Some("500".into()),
            sender_name: None,
            text: "2.4 发版了吗？".into(),
        });
        let quoted_batch = MessageBatch::from_single(quoted_msg);
        assert!(is_batch_outbound_initiated_reply(
            ConvKind::Group,
            &quoted_batch,
            &[],
            &[my_q],
            false,
            false
        ));

        assert!(is_likely_outbound_answer_only("发完了，刚上生产"));
        assert!(!is_likely_outbound_answer_only("发了，有个页面打不开"));
        assert!(!is_likely_outbound_answer_only(
            "发完了，顺便帮我看下订单导出为什么超时"
        ));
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

        let mut voided = sample_todo("2000", 100_000, vec!["p1".into()]);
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
        let b1 = MessageBatch::from_single(sample_msg("2000", "那我先这样处理", false, 120_000));
        assert!(should_block_by_voided_cooldown(
            &b1,
            ConvKind::Direct,
            &voided,
            std::slice::from_ref(&proj_other),
            125_000
        ));
        let b_old = MessageBatch::from_single(sample_msg("2000", "历史消息", false, 80_000));
        assert!(!should_block_by_voided_cooldown(
            &b_old,
            ConvKind::Direct,
            &voided,
            std::slice::from_ref(&proj_other),
            125_000
        ));

        let b_other_proj =
            MessageBatch::from_single(sample_msg("2000", "wms 盘点差异怎么算", false, 120_000));
        assert!(!should_block_by_voided_cooldown(
            &b_other_proj,
            ConvKind::Direct,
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
    fn structured_quote_ref_outbound_matching() {
        let mut my_q = sample_msg("1000", "物料里允不允许ERP编码重复", false, 100_000);
        my_q.msg_ref.conv_id = "1000:2000".into();
        my_q.msg_ref.msg_id = "10".into();
        my_q.is_mine = true;

        let mut reply_text_match = sample_msg(
            "2000",
            "> 物料里允不允许ERP编码重复\n\n#### 嗯嗯，不允许",
            false,
            100_000 + 25 * 60 * 1000,
        );
        reply_text_match.reply_body = "嗯嗯，不允许".into();
        reply_text_match.quote = Some(QuoteRef {
            msg_id: None,
            sender_name: None,
            text: "物料里允不允许ERP编码重复".into(),
        });
        let b1 = MessageBatch::from_single(reply_text_match);
        assert!(is_batch_likely_outbound_answer_only(&b1));
        assert!(is_batch_outbound_initiated_reply(
            ConvKind::Direct,
            &b1,
            &["许继中".into()],
            &[my_q.clone()],
            false,
            false
        ));

        let mut reply_speaker_match = sample_msg("2000", "原文\n#### 哦，再想想办法吧。", false, 100_000 + 25 * 60 * 1000);
        reply_speaker_match.reply_body = "哦，再想想办法吧。".into();
        reply_speaker_match.quote = Some(QuoteRef {
            msg_id: None,
            sender_name: Some("许继中".into()),
            text: "许继中：测试发现主表快照暂存了".into(),
        });
        let b2 = MessageBatch::from_single(reply_speaker_match);
        assert!(is_batch_outbound_initiated_reply(
            ConvKind::Direct,
            &b2,
            &["许继中".into()],
            &[my_q],
            false,
            false
        ));
    }

    #[test]
    fn group_followup_blocks_mentions_others_and_enforces_hard_span() {
        let conv = sample_group();
        let mut active = sample_todo("2000", 1_000_000, vec!["p1".into()]);
        active.msg_time = 1_000_000;
        active.messages = vec![sample_task_msg(
            "m1",
            "2000",
            "周玉先",
            false,
            "物资编码以ERP为准",
            1_000_000 + 25 * 60 * 1000,
            false,
        )];

        let mut at_other = sample_msg("2000", "@赵国兴 数据不完整吧", false, 1_000_000 + 26 * 60 * 1000);
        at_other.mentions.others = true;
        assert!(match_incoming(&at_other, &conv, &[], &[], true, Some(&active)).is_none());

        let beyond_span = sample_msg("2000", "再看下", false, 1_000_000 + FOLLOWUP_MAX_SPAN_MS + 1);
        assert!(match_incoming(&beyond_span, &conv, &[], &[], true, Some(&active)).is_none());
    }

    #[test]
    fn fast_merge_blocks_short_acks_and_live_human_takeover() {
        let mut active = sample_todo("2000", 100_000, vec!["p1".into()]);
        active.status = "detecting".into();
        active.msg_time = 100_000;
        active.messages = vec![sample_task_msg("m1", "2000", "施泰龙", false, "点哪里看？", 100_000, false)];

        let ack1 = MessageBatch::from_single(sample_msg("2000", "好的", false, 120_000));
        assert!(!should_fast_merge_direct(&ack1, &active, &[]));
        let mut ack2_msg = sample_msg("2000", "现场流程设计的任务监听里有这个吗\n\n#### 对的", false, 125_000);
        ack2_msg.reply_body = "对的".into();
        let ack2 = MessageBatch::from_single(ack2_msg);
        assert!(!should_fast_merge_direct(&ack2, &active, &[]));

        let mut mixed_batch = MessageBatch::from_single(sample_msg(
            "2000",
            "导出接口报 500 了，帮忙查下",
            false,
            126_000,
        ));
        let mut trailing_ack = sample_msg("2000", "> 昨天那个单子\n\n#### 好的", false, 127_000);
        trailing_ack.reply_body = "好的".into();
        mixed_batch.push(trailing_ack);
        assert!(!is_batch_short_non_actionable_ack(&mixed_batch));
        assert!(extract_batch_reply_body(&mixed_batch).contains("导出接口报 500"));
        assert!(should_fast_merge_direct(&mixed_batch, &active, &[]));

        let mut short_mine = sample_msg("1000", "好", false, 100_000);
        short_mine.is_mine = true;
        let mut unrelated_quote = sample_msg("2000", "> 今天天气很好啊大家注意防晒\n\n#### 收到", false, 120_000);
        unrelated_quote.reply_body = "收到".into();
        unrelated_quote.quote = Some(QuoteRef {
            msg_id: None,
            sender_name: None,
            text: "今天天气很好啊大家注意防晒".into(),
        });
        assert!(!is_batch_outbound_initiated_reply(
            ConvKind::Group,
            &MessageBatch::from_single(unrelated_quote),
            &["许继中".into()],
            &[short_mine],
            false,
            false,
        ));

        let mut long_mine = sample_msg("1000", "这个流程节点审批规则已经调整好了", false, 100_000);
        long_mine.is_mine = true;
        let mut colleague_quote = sample_msg("2000", "张辽：这个流程节点审批规则已经调整好了\n\n#### 明白", false, 120_000);
        colleague_quote.reply_body = "明白".into();
        colleague_quote.quote = Some(QuoteRef {
            msg_id: None,
            sender_name: Some("张辽".into()),
            text: "张辽：这个流程节点审批规则已经调整好了".into(),
        });
        assert!(!is_batch_outbound_initiated_reply(
            ConvKind::Group,
            &MessageBatch::from_single(colleague_quote),
            &["许继中".into()],
            &[long_mine],
            false,
            false,
        ));

        assert!(!is_human_instant_direct_answer("我先看一下 OrderService"));
        assert!(!is_human_instant_direct_answer("第一次提交还是驳回后提交"));
        assert!(!is_human_instant_direct_answer("好的"));
        assert!(!is_human_instant_direct_answer("行"));
        assert!(is_human_instant_direct_answer("正常的"));
        assert!(is_human_instant_direct_answer("对"));
        assert!(is_human_instant_direct_answer("改好了你再试试"));
        assert!(needs_mine_supervisor_check(
            "这个字段在表里是按区域维度的，你在页面直接选运行部就行"
        ));
        assert!(!needs_mine_supervisor_check("好的"));
        assert!(!needs_mine_supervisor_check("我先看一下"));

        active.messages.push(sample_task_msg("m2", "1000", "我", true, "任务监听", 130_000, true));
        let q = MessageBatch::from_single(sample_msg("2000", "具体改哪里？", false, 140_000));
        assert!(!should_fast_merge_direct(&q, &active, &[]));
        assert!(!is_live_human_takeover(&active, 140_000));

        active.messages.push(sample_task_msg("m3", "1000", "我", true, "先点一个节点，然后新增任务监听", 145_000, true));
        assert!(is_live_human_takeover(&active, 150_000));

        let mut mine_before = sample_msg("1000", "我先问个问题", false, 100_000);
        mine_before.is_mine = true;
        let current_msg = sample_msg("2000", "对方的回答", false, 110_000);
        let future_msg = sample_msg("2000", "更晚的一条消息", false, 120_000);
        let history_with_future = [mine_before.clone(), current_msg.clone(), future_msg];
        let picked = preceding_self_messages(&history_with_future, &current_msg);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].msg_ref, mine_before.msg_ref);

        let mut ack_todo = sample_todo("2000", 100_000, vec!["p1".into()]);
        ack_todo.messages.push(sample_task_msg("a1", "1000", "我", true, "好的", 105_000, true));
        ack_todo.messages.push(sample_task_msg("a2", "1000", "我", true, "我先看一下", 106_000, true));
        assert!(
            !is_live_human_takeover(&ack_todo, 110_000),
            "纯确认+延迟查看不应误判为实时人工接管"
        );

        let mut voided_single = sample_todo("2000", 100_000, vec!["p1".into()]);
        voided_single.status = "voided".into();
        let bug_batch = MessageBatch::from_single(sample_msg(
            "2000",
            "订单导出报 500 了，麻烦帮看下",
            false,
            120_000,
        ));
        assert!(!should_block_by_voided_cooldown(
            &bug_batch,
            ConvKind::Direct,
            &voided_single,
            &[],
            125_000
        ));
        let mut img_msg = sample_msg("2000", "[图片]", false, 121_000);
        img_msg.images = vec!["/tmp/err.png".into()];
        let img_batch = MessageBatch::from_single(img_msg);
        assert!(!should_block_by_voided_cooldown(
            &img_batch,
            ConvKind::Direct,
            &voided_single,
            &[],
            125_000
        ));

        assert!(!is_closing_remark("order_ok_flag"));
        assert!(!matches_project_keyword("my_ai_service 报错", "ai"));
    }

    #[test]
    fn system_or_ad_conversation_filters_noise_and_preserves_engineering_chats() {
        let mk_conv = |id: &str, kind: ConvKind, title: &str| ChatConversation {
            source: DEFAULT_DINGTALK_SOURCE_ID.into(),
            conv_id: id.into(),
            kind,
            title: title.into(),
            nick_name: String::new(),
            peer_id: id.into(),
            member_count: if kind == ConvKind::Group { 10 } else { 2 },
            last_active: 100_000,
            is_bot: false,
        };
        let dummy_msg = sample_msg("sender_1", "普通消息", false, 100_000);

        assert!(is_system_or_ad_conversation(
            &mk_conv("cid_ad_group", ConvKind::Group, "京东内部福利秒杀群"),
            &dummy_msg
        ));
        let coupon_msg = sample_msg("sender_2", "限时领券下单，复制口令即可参与", false, 100_000);
        assert!(is_system_or_ad_conversation(
            &mk_conv("cid_normal", ConvKind::Direct, "外部推广"),
            &coupon_msg
        ));
        assert!(!is_system_or_ad_conversation(
            &mk_conv("10001:20002", ConvKind::Direct, "张三"),
            &dummy_msg
        ));

        // 电商/营销研发群或明确 @我 / 带技术报错信号的消息不得被启发式广告词误杀
        let mut mention_bug = sample_msg("u_dev", "@我 立即购买按钮报错 500 帮看下", false, 100_000);
        mention_bug.mentions.me = true;
        assert!(!is_system_or_ad_conversation(
            &mk_conv("cid_coupon_dev", ConvKind::Group, "优惠券系统研发群"),
            &mention_bug
        ));
        let plain_problem = sample_msg("u_dev", "秒杀接口并发报错 500，帮查下库存扣减", false, 100_000);
        assert!(!is_system_or_ad_conversation(
            &mk_conv("cid_seckill", ConvKind::Group, "秒杀压测支持群"),
            &plain_problem
        ));
    }

    #[test]
    fn recent_context_heuristic_catches_short_and_referential_messages() {
        assert!(needs_recent_context_heuristic("这个帮我看下"));
        assert!(needs_recent_context_heuristic("上面那个字段改完还是不行，帮我确认下怎么回事"));
        assert!(needs_recent_context_heuristic("短消息"));
        assert!(!needs_recent_context_heuristic(
            "订单服务 POST /api/orders/export 在导出 2026-04 月账单时报 NullPointerException，麻烦帮忙核查字段映射"
        ));
    }

    #[test]
    fn group_trigger_mode_all_and_whitelist_policy() {
        let proj = Project {
            id: "p1".into(),
            name: "OMS".into(),
            aliases: vec![],
            path: "/tmp/oms".into(),
            notes: String::new(),
            created_at: 0,
            updated_at: 0,
        };
        let group_all_binding = Binding {
            id: "b_all".into(),
            source: "dingtalk".into(),
            kind: "group".into(),
            target_id: "cid_vip".into(),
            target_name: "华东客户反馈群".into(),
            project_ids: vec![proj.id.clone()],
            auto_project_ids: vec![],
            trigger_mode: "all".into(),
            hint: "VIP群".into(),
            enabled: true,
            created_at: 0,
            updated_at: 0,
        };
        let zero_proj_group = Binding {
            id: "b_zero".into(),
            source: "dingtalk".into(),
            kind: "group".into(),
            target_id: "cid_general".into(),
            target_name: "综合沟通群".into(),
            project_ids: vec![],
            auto_project_ids: vec![],
            trigger_mode: "mention".into(),
            hint: String::new(),
            enabled: true,
            created_at: 0,
            updated_at: 0,
        };
        let direct_binding = Binding {
            id: "b_dir".into(),
            source: "dingtalk".into(),
            kind: "direct".into(),
            target_id: "u_boss".into(),
            target_name: "张总".into(),
            project_ids: vec![],
            auto_project_ids: vec![],
            trigger_mode: "mention".into(),
            hint: String::new(),
            enabled: true,
            created_at: 0,
            updated_at: 0,
        };
        let disabled_all_group = Binding {
            id: "b_off".into(),
            source: "dingtalk".into(),
            kind: "group".into(),
            target_id: "cid_off".into(),
            target_name: "停用全消息群".into(),
            project_ids: vec![proj.id.clone()],
            auto_project_ids: vec![],
            trigger_mode: "all".into(),
            hint: String::new(),
            enabled: false,
            created_at: 0,
            updated_at: 0,
        };
        let bindings = vec![
            group_all_binding,
            zero_proj_group,
            direct_binding,
            disabled_all_group,
        ];
        let projects = vec![proj];
        let mk_conv = |id: &str, kind: ConvKind| ChatConversation {
            source: "dingtalk".into(),
            conv_id: id.into(),
            kind,
            title: id.into(),
            nick_name: String::new(),
            peer_id: if kind == ConvKind::Direct {
                id.into()
            } else {
                String::new()
            },
            member_count: 10,
            last_active: 100_000,
            is_bot: false,
        };

        let vip_conv = mk_conv("cid_vip", ConvKind::Group);
        let plain = sample_msg("u_cust", "下单接口一直报 500 帮看下", false, 100_000);
        let cand = match_incoming(&plain, &vip_conv, &bindings, &projects, false, None).unwrap();
        assert_eq!(cand.trigger, "group_all");
        assert_eq!(cand.bound_projects.len(), 1);

        let mut at_me = sample_msg("u_cust", "@我 下单报 500", false, 100_000);
        at_me.mentions.me = true;
        let cand_me = match_incoming(&at_me, &vip_conv, &bindings, &projects, false, None).unwrap();
        assert_eq!(cand_me.trigger, "mention");

        let mut at_other = sample_msg("u_colleague", "@小王 看下部署没", false, 100_000);
        at_other.mentions.others = true;
        assert!(match_incoming(&at_other, &vip_conv, &bindings, &projects, true, None).is_none());

        let off_conv = mk_conv("cid_off", ConvKind::Group);
        assert!(match_incoming(&plain, &off_conv, &bindings, &projects, true, None).is_none());

        let unlisted_group = mk_conv("cid_unlisted", ConvKind::Group);
        let mut boss_at_me = sample_msg("u_boss", "@我 顺便看下这个", false, 100_000);
        boss_at_me.mentions.me = true;
        assert!(
            match_incoming(&boss_at_me, &unlisted_group, &bindings, &projects, false, None)
                .is_none(),
            "白名单模式下未关联群聊不得因发送人有单聊绑定而越权放行"
        );
        assert!(
            match_incoming(&boss_at_me, &unlisted_group, &bindings, &projects, true, None)
                .is_some()
        );

        let unlisted_dir = mk_conv("u_stranger", ConvKind::Direct);
        let dir_msg = sample_msg("u_stranger", "帮忙查下日志", false, 100_000);
        assert!(match_incoming(&dir_msg, &unlisted_dir, &bindings, &projects, false, None).is_none());

        let zero_group_conv = mk_conv("cid_general", ConvKind::Group);
        let cand_zero_g =
            match_incoming(&at_me, &zero_group_conv, &bindings, &projects, false, None).unwrap();
        assert_eq!(cand_zero_g.trigger, "mention");
        assert!(cand_zero_g.bound_projects.is_empty());

        let boss_dir = mk_conv("u_boss", ConvKind::Direct);
        let boss_msg = sample_msg("u_boss", "明天评审材料帮我看下", false, 100_000);
        let cand_boss =
            match_incoming(&boss_msg, &boss_dir, &bindings, &projects, false, None).unwrap();
        assert_eq!(cand_boss.trigger, "direct");
        assert!(cand_boss.bound_projects.is_empty());

        let empty_target = Binding {
            id: "b_corrupt".into(),
            source: "dingtalk".into(),
            kind: "direct".into(),
            target_id: String::new(),
            target_name: "损坏记录".into(),
            project_ids: vec![],
            auto_project_ids: vec![],
            trigger_mode: "mention".into(),
            hint: String::new(),
            enabled: true,
            created_at: 0,
            updated_at: 0,
        };
        assert!(find_direct_binding(&[empty_target.clone()], "dingtalk", "", "u_any", "").is_none());
        assert!(find_direct_binding_by_sender(&[empty_target], "dingtalk", "u_any").is_none());
    }
}
