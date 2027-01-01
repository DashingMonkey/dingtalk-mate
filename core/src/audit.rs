//! 诊断审计与复盘 Markdown 导出：
//! 将钉钉原始聊天流、规则/AI 分诊流水、AI 只读分析快照（含原版回复）与用户后续实际回复
//! 按会话交织成单一结构化 Markdown 文档，并内置确定性本地脱敏。

use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    sync::OnceLock,
};

use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};
use chrono::{Local, TimeZone};
use regex::Regex;

use crate::{
    chat::ChatMessage,
    model::{
        AuditExportResult, DetectionRunEntry, ModelConfig, ModelSettings, Project, Settings, Todo,
        TokenUsage, TriageLogEntry,
    },
};

const MAX_RAW_MESSAGE_CHARS: usize = 4000;
const MAX_RAW_RESPONSE_CHARS: usize = 3000;
const MAX_AUDIT_REPORT_CHARS: usize = 32_000;
const MAX_AUDIT_SQL_CHARS: usize = 16_000;
const MAX_AUDIT_DRAFT_CHARS: usize = 16_000;
const MAX_MESSAGES_PER_CONV_AUDIT: usize = 5_000;
const MAX_AUDIT_MARKDOWN_BYTES: usize = 16 * 1024 * 1024;

/// 单个会话的完整导出输入数据。
#[derive(Debug, Clone)]
pub struct AuditConversationBundle {
    pub source: String,
    pub platform_label: String,
    pub snapshot_available: bool,
    pub cid: String,
    pub conv_type: String,
    pub title: String,
    pub other_uid: String,
    pub bound_project_names: Vec<String>,
    pub bound_hint: String,
    pub messages: Vec<ChatMessage>,
    pub todos: Vec<Todo>,
    pub triage_logs: Vec<TriageLogEntry>,
    pub detection_runs: HashMap<String, Vec<DetectionRunEntry>>,
}

/// 渲染参数。
pub struct RenderAuditOptions<'a> {
    pub title: &'a str,
    pub days: Option<u32>,
    pub since_ms: i64,
    pub until_ms: i64,
    pub redact: bool,
    pub redact_projects: bool,
    pub include_bots: bool,
    /// 精简复盘模式：仅输出含任务/分诊流水的会话，且只保留任务/分诊前后 15 分钟窗口内的聊天
    pub compact: bool,
    pub snapshot_available: bool,
    pub focus_todo_id: Option<&'a str>,
    /// 本人已知名称（realName / nick / 群昵称），脱敏时统一替换为「我」
    pub self_names: &'a [String],
    /// 其他参与者的多名称别名组（realName / nick / 群昵称），脱敏时映射为同一代号
    pub participant_alias_groups: &'a [Vec<String>],
    pub settings: &'a Settings,
    pub model_settings: &'a ModelSettings,
    pub model_config: Option<&'a ModelConfig>,
    pub all_projects: &'a [Project],
}

/// 确定性本地脱敏器：在同一份导出文档内保持人名、群名、路径的稳定匿名映射。
/// 管线顺序：项目路径（Aho-Corasick 忽略大小写）→ 凭据与 PII 正则脱敏 → 人名/群名/项目名（Aho-Corasick，跳过 `<...>` 占位符），
/// 杜绝用户名/项目名先替换导致邮箱/密钥/连接串正则失效的漏脱敏问题，并保证 O(N) 性能。
pub struct Redactor {
    enabled: bool,
    redact_projects: bool,
    self_name_set: HashSet<String>,
    protected_project_names: HashSet<String>,
    person_map: HashMap<String, String>,
    conv_id_map: HashMap<(String, String), String>,
    conv_title_map: HashMap<String, String>,
    project_name_map: HashMap<String, String>,
    project_path_map: HashMap<String, String>,
    path_ac: Option<(AhoCorasick, Vec<String>)>,
    entity_ac: Option<(AhoCorasick, Vec<String>)>,
    person_seq: usize,
    group_seq: usize,
    project_seq: usize,
}

impl Redactor {
    pub fn new(enabled: bool, redact_projects: bool) -> Self {
        Self {
            enabled,
            redact_projects,
            self_name_set: HashSet::new(),
            protected_project_names: HashSet::new(),
            person_map: HashMap::new(),
            conv_id_map: HashMap::new(),
            conv_title_map: HashMap::new(),
            project_name_map: HashMap::new(),
            project_path_map: HashMap::new(),
            path_ac: None,
            entity_ac: None,
            person_seq: 0,
            group_seq: 0,
            project_seq: 0,
        }
    }

    pub fn register_project_path_only(&mut self, raw_path: &str) {
        if !self.enabled {
            return;
        }
        let trimmed = raw_path.trim().trim_end_matches(['/', '\\']);
        if trimmed.chars().count() < 3 {
            return;
        }
        let slash = trimmed.replace('\\', "/");
        if self.project_path_map.contains_key(&slash) {
            return;
        }
        self.project_seq += 1;
        let path_alias = format!("<PROJECT_{}>", self.project_seq);
        let backslash = trimmed.replace('/', "\\");
        let escaped_backslash = backslash.replace('\\', "\\\\");
        self.project_path_map
            .insert(trimmed.to_string(), path_alias.clone());
        self.project_path_map.insert(slash, path_alias.clone());
        self.project_path_map.insert(backslash, path_alias.clone());
        self.project_path_map.insert(escaped_backslash, path_alias);
    }

    pub fn register_historical_project_name(&mut self, raw_name: &str) {
        if !self.enabled {
            return;
        }
        let pname = raw_name.trim();
        if pname.chars().count() < 2 {
            return;
        }
        if !self.redact_projects {
            self.protected_project_names
                .insert(pname.to_ascii_lowercase());
            return;
        }
        if self.project_name_map.contains_key(pname) {
            return;
        }
        self.project_seq += 1;
        let name_alias = format!("项目_{:02}", self.project_seq);
        self.project_name_map.insert(pname.to_string(), name_alias);
    }

    pub fn register_projects(&mut self, projects: &[Project]) {
        if !self.enabled {
            return;
        }
        for p in projects {
            self.project_seq += 1;
            let idx = self.project_seq;
            let path_alias = format!("<PROJECT_{idx}>");
            let trimmed_path = p.path.trim().trim_end_matches(['/', '\\']);
            if trimmed_path.chars().count() >= 3 {
                self.project_path_map
                    .insert(trimmed_path.to_string(), path_alias.clone());
                let slash = trimmed_path.replace('\\', "/");
                let backslash = trimmed_path.replace('/', "\\");
                let escaped_backslash = backslash.replace('\\', "\\\\");
                self.project_path_map.insert(slash, path_alias.clone());
                self.project_path_map.insert(backslash, path_alias.clone());
                self.project_path_map.insert(escaped_backslash, path_alias);
            }
            let pname = p.name.trim();
            if self.redact_projects {
                let name_alias = format!("项目_{idx:02}");
                if pname.chars().count() >= 2 {
                    self.project_name_map
                        .insert(pname.to_string(), name_alias.clone());
                }
                for alias in &p.aliases {
                    let a = alias.trim();
                    if a.chars().count() >= 2 {
                        self.project_name_map
                            .entry(a.to_string())
                            .or_insert_with(|| name_alias.clone());
                    }
                }
            } else if pname.chars().count() >= 2 {
                self.protected_project_names
                    .insert(pname.to_ascii_lowercase());
            }
        }
    }

    /// 注册当前账号本人的名称（实名、昵称、群昵称），脱敏时统一替换为「我」。
    pub fn register_self_name(&mut self, raw_name: &str) {
        if !self.enabled {
            return;
        }
        let name = raw_name.trim();
        if name.is_empty() || name == "我" || name == "对方" || name == "系统" {
            return;
        }
        self.self_name_set.insert(name.to_ascii_lowercase());
        self.person_map.insert(name.to_string(), "我".to_string());
    }

    /// 将同一参与者的多个名称（实名、昵称、群昵称）绑定到同一个匿名代号（绝不与本人名称碰撞覆盖）。
    pub fn register_person_aliases(&mut self, raw_names: &[String]) {
        if !self.enabled {
            return;
        }
        let cleaned: Vec<&str> = raw_names
            .iter()
            .map(|s| s.trim())
            .filter(|s| {
                !s.is_empty()
                    && *s != "我"
                    && *s != "对方"
                    && *s != "系统"
                    && !self.self_name_set.contains(&s.to_ascii_lowercase())
            })
            .collect();
        if cleaned.is_empty() {
            return;
        }
        let existing = cleaned
            .iter()
            .find_map(|name| self.person_map.get(*name).filter(|v| v.as_str() != "我").cloned());
        let alias = match existing {
            Some(a) => a,
            None => {
                self.person_seq += 1;
                format!("用户{}", alpha_code(self.person_seq))
            }
        };
        for name in cleaned {
            self.person_map.insert(name.to_string(), alias.clone());
        }
    }

    pub fn register_person(&mut self, raw_name: &str) -> String {
        let name = raw_name.trim();
        if name.is_empty() || name == "我" || name == "对方" || name == "系统" {
            return name.to_string();
        }
        if !self.enabled {
            return name.to_string();
        }
        if self.self_name_set.contains(&name.to_ascii_lowercase()) {
            self.person_map.insert(name.to_string(), "我".to_string());
            return "我".to_string();
        }
        if let Some(existing) = self.person_map.get(name) {
            return existing.clone();
        }
        self.person_seq += 1;
        let alias = format!("用户{}", alpha_code(self.person_seq));
        self.person_map.insert(name.to_string(), alias.clone());
        alias
    }

    pub fn register_conversation(&mut self, cid: &str, conv_type: &str, title: &str) -> String {
        self.register_conversation_for_source("", cid, conv_type, title)
    }

    pub fn register_conversation_for_source(
        &mut self,
        source: &str,
        cid: &str,
        conv_type: &str,
        title: &str,
    ) -> String {
        let clean_title = title.trim();
        if !self.enabled {
            return if clean_title.is_empty() {
                cid.to_string()
            } else {
                clean_title.to_string()
            };
        }
        let key = (source.to_string(), cid.to_string());
        if let Some(existing) = self.conv_id_map.get(&key).cloned() {
            // 历史改名群聊：补充注册旧群名映射到同一代号
            if !clean_title.is_empty()
                && clean_title != cid
                && conv_type != "single"
                && !self
                    .protected_project_names
                    .contains(&clean_title.to_ascii_lowercase())
            {
                self.conv_title_map
                    .entry(clean_title.to_string())
                    .or_insert_with(|| existing.clone());
            }
            return existing;
        }
        let alias = if conv_type == "single" {
            let person = if !clean_title.is_empty() && clean_title != cid {
                self.register_person(clean_title)
            } else {
                self.person_seq += 1;
                format!("用户{}", alpha_code(self.person_seq))
            };
            format!("单聊_{person}")
        } else {
            self.group_seq += 1;
            format!("群聊_{:02}", self.group_seq)
        };
        self.conv_id_map.insert(key, alias.clone());
        self.conv_title_map
            .entry(cid.to_string())
            .or_insert_with(|| alias.clone());
        if !clean_title.is_empty()
            && clean_title != cid
            && conv_type != "single"
            && !self
                .protected_project_names
                .contains(&clean_title.to_ascii_lowercase())
        {
            self.conv_title_map
                .entry(clean_title.to_string())
                .or_insert_with(|| alias.clone());
        }
        alias
    }

    fn build_ac(pairs: HashMap<String, String>) -> Option<(AhoCorasick, Vec<String>)> {
        let mut dedup: HashMap<String, (String, String)> = HashMap::new();
        for (k, v) in pairs {
            let key_lower = k.to_ascii_lowercase();
            dedup
                .entry(key_lower)
                .and_modify(|existing| {
                    // 本人名称（"我"）在大小写冲突时优先级最高，绝不被 "用户A" 覆盖
                    if existing.1 != "我" && (v == "我" || k < existing.0) {
                        *existing = (k.clone(), v.clone());
                    }
                })
                .or_insert((k, v));
        }
        let mut list: Vec<(String, String)> = dedup.into_values().collect();
        if list.is_empty() {
            return None;
        }
        list.sort_by(|a, b| {
            b.0.chars()
                .count()
                .cmp(&a.0.chars().count())
                .then_with(|| a.0.cmp(&b.0))
        });
        let ac = AhoCorasickBuilder::new()
            .ascii_case_insensitive(true)
            .match_kind(MatchKind::LeftmostLongest)
            .build(list.iter().map(|(k, _)| k.as_str()))
            .ok()?;
        let values: Vec<String> = list.into_iter().map(|(_, v)| v).collect();
        Some((ac, values))
    }

    pub fn finalize(&mut self) {
        if !self.enabled {
            return;
        }
        let mut path_pairs: HashMap<String, String> = HashMap::new();
        for (k, v) in &self.project_path_map {
            if k.chars().count() >= 3 {
                path_pairs.insert(k.clone(), v.clone());
            }
        }
        let mut entity_pairs: HashMap<String, String> = HashMap::new();
        for (k, v) in &self.project_name_map {
            if k.chars().count() >= 2 {
                entity_pairs.insert(k.clone(), v.clone());
            }
        }
        for (k, v) in &self.conv_title_map {
            if k.chars().count() >= 2
                && !self
                    .protected_project_names
                    .contains(&k.to_ascii_lowercase())
            {
                entity_pairs.insert(k.clone(), v.clone());
            }
        }
        for (k, v) in &self.person_map {
            if k.chars().count() >= 2 {
                entity_pairs.insert(k.clone(), v.clone());
            }
        }
        self.path_ac = Self::build_ac(path_pairs);
        self.entity_ac = Self::build_ac(entity_pairs);
    }

    pub fn person_label(&self, raw_name: &str, is_mine: bool) -> String {
        if is_mine {
            return "我".to_string();
        }
        let name = raw_name.trim();
        if name.is_empty() {
            return "对方".to_string();
        }
        if !self.enabled {
            return name.to_string();
        }
        if self.self_name_set.contains(&name.to_ascii_lowercase()) {
            return "我".to_string();
        }
        self.person_map
            .get(name)
            .cloned()
            .unwrap_or_else(|| self.text(name))
    }

    pub fn conv_label(&self, cid: &str, title: &str) -> String {
        self.conv_label_for_source("", cid, title)
    }

    pub fn conv_label_for_source(&self, source: &str, cid: &str, title: &str) -> String {
        if !self.enabled {
            return if title.trim().is_empty() {
                cid.to_string()
            } else {
                title.trim().to_string()
            };
        }
        self.conv_id_map
            .get(&(source.to_string(), cid.to_string()))
            .cloned()
            .or_else(|| self.conv_title_map.get(title.trim()).cloned())
            .or_else(|| self.conv_title_map.get(cid).cloned())
            .unwrap_or_else(|| "会话_未知".to_string())
    }

    pub fn project_label(&self, name: &str) -> String {
        if !self.enabled || !self.redact_projects {
            return name.to_string();
        }
        self.project_name_map
            .get(name.trim())
            .cloned()
            .unwrap_or_else(|| self.text(name))
    }

    fn is_redaction_placeholder(tag: &str) -> bool {
        if matches!(
            tag,
            "<SECRET>"
                | "<PRIVATE_KEY>"
                | "<CONN_URL>"
                | "<EMAIL>"
                | "<PHONE>"
                | "<ID_CARD>"
                | "<HOME>"
                | "<IP>"
        ) {
            return true;
        }
        if let Some(rest) = tag
            .strip_prefix("<PROJECT_")
            .and_then(|s| s.strip_suffix('>'))
        {
            return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
        }
        false
    }

    fn apply_ac(input: &str, ac: &AhoCorasick, values: &[String], skip_placeholders: bool) -> String {
        const MAX_PLACEHOLDER_LEN: usize = 24;
        let mut out = String::with_capacity(input.len());
        let mut last = 0usize;
        for m in ac.find_iter(input) {
            if skip_placeholders {
                // 仅在有界 24 字节窗口内精确校验已知脱敏占位符（O(1)），
                // 避免 `count < 10，张三 -> 完成` 等普通尖括号或箭头造成大段免脱敏与 O(N²) 退化。
                let mut left_bound = m.start().saturating_sub(MAX_PLACEHOLDER_LEN);
                while left_bound < m.start() && !input.is_char_boundary(left_bound) {
                    left_bound += 1;
                }
                let mut right_bound = (m.end() + MAX_PLACEHOLDER_LEN).min(input.len());
                while right_bound > m.end() && !input.is_char_boundary(right_bound) {
                    right_bound -= 1;
                }
                let before = &input[left_bound..m.start()];
                let after = &input[m.end()..right_bound];
                let inside_placeholder = before
                    .rfind('<')
                    .filter(|&lt| !before[lt..].contains('>'))
                    .and_then(|lt| {
                        after
                            .find('>')
                            .filter(|&gt| !after[..gt].contains('<'))
                            .map(|gt| &input[left_bound + lt..=m.end() + gt])
                    })
                    .is_some_and(Self::is_redaction_placeholder);
                if inside_placeholder {
                    continue;
                }
            }
            out.push_str(&input[last..m.start()]);
            out.push_str(&values[m.pattern().as_usize()]);
            last = m.end();
        }
        out.push_str(&input[last..]);
        out
    }

    pub fn text(&self, raw: &str) -> String {
        if !self.enabled || raw.is_empty() {
            return raw.to_string();
        }
        // 1) 先替换项目绝对路径（防止项目路径先被 HOME_RE 截断）
        let step1 = match &self.path_ac {
            Some((ac, vals)) => Self::apply_ac(raw, ac, vals, false),
            None => raw.to_string(),
        };
        // 2) 再做凭据与 PII 正则脱敏（在人名/项目名替换之前执行，防止 `alice@corp.com` / `sk-zhangsan...` 破坏正则）
        let step2 = scrub_secrets_and_pii(&step1);
        // 3) 最后做人名/群名/项目名词表替换，自动跳过 `<...>` 占位符
        match &self.entity_ac {
            Some((ac, vals)) => Self::apply_ac(&step2, ac, vals, true),
            None => step2,
        }
    }
}

fn alpha_code(mut n: usize) -> String {
    let mut chars = Vec::new();
    while n > 0 {
        n -= 1;
        chars.push((b'A' + (n % 26) as u8) as char);
        n /= 26;
    }
    chars.reverse();
    chars.into_iter().collect()
}

pub(crate) fn scrub_secrets_and_pii(input: &str) -> String {
    static PEM_RE: OnceLock<Regex> = OnceLock::new();
    static PEM_UNCLOSED_RE: OnceLock<Regex> = OnceLock::new();
    static TOKEN_RE: OnceLock<Regex> = OnceLock::new();
    static COOKIE_RE: OnceLock<Regex> = OnceLock::new();
    static KV_QUOTED_SECRET_RE: OnceLock<Regex> = OnceLock::new();
    static KV_SECRET_RE: OnceLock<Regex> = OnceLock::new();
    static CONN_URL_RE: OnceLock<Regex> = OnceLock::new();
    static JDBC_RE: OnceLock<Regex> = OnceLock::new();
    static HTTP_CRED_RE: OnceLock<Regex> = OnceLock::new();
    static EMAIL_RE: OnceLock<Regex> = OnceLock::new();
    static PHONE_RE: OnceLock<Regex> = OnceLock::new();
    static ID_CARD_RE: OnceLock<Regex> = OnceLock::new();
    static IPV4_RE: OnceLock<Regex> = OnceLock::new();
    static IPV6_RE: OnceLock<Regex> = OnceLock::new();
    static HOME_RE: OnceLock<Regex> = OnceLock::new();

    let pem_re = PEM_RE.get_or_init(|| {
        Regex::new(r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----").unwrap()
    });
    // 兜底匹配被截断的未闭合 PEM 私钥块（含加密头 Proc-Type/DEK-Info 及截断行），避免日志全文泄露私钥
    let pem_unclosed_re = PEM_UNCLOSED_RE.get_or_init(|| {
        Regex::new(r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[A-Za-z0-9+/=_:.,\r\n\t -]{16,}")
            .unwrap()
    });
    // 全部采用 ASCII 词边界 `(?-u:\b)`，确保紧邻中文汉字（如「密钥sk-...麻烦看下」）仍能命中脱敏
    let token_re = TOKEN_RE.get_or_init(|| {
        Regex::new(concat!(
            r"(?i)(?-u:\b)(?:",
            r"sk-[a-z0-9_-]{12,}",
            r"|gh[pousr]_[a-z0-9]{20,}",
            r"|github_pat_[a-z0-9_]{20,}",
            r"|AIza[0-9A-Za-z_-]{35}",
            r"|A(?:KIA|SIA)[0-9A-Z]{16}",
            r"|LTAI[0-9A-Za-z]{12,}",
            r"|xox[baprs]-[a-z0-9-]{12,}",
            r"|Bearer\s+[A-Za-z0-9._+/=-]{16,}",
            r"|Basic\s+[A-Za-z0-9+/=]{12,}",
            r"|eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
            r")"
        ))
        .unwrap()
    });
    let cookie_re = COOKIE_RE.get_or_init(|| {
        Regex::new(r#"(?i)(?-u:\b)((?:set-)?cookie)(\s*[:=]\s*)([^\r\n"'`]{6,})"#).unwrap()
    });
    // 带引号（含 JSON 转义引号 `\"password\":\"...\"` 与含空格口令）的 KV 凭据，支持前缀键如 DB_PASSWORD/dbPassword
    let kv_quoted_re = KV_QUOTED_SECRET_RE.get_or_init(|| {
        Regex::new(concat!(
            r#"(?i)(?-u:\b)([A-Za-z0-9_-]*(?:password|passwd|pwd|secret|api[-_]?key|access[-_]?token|refresh[-_]?token|auth[-_]?token|private[-_]?key|secret[-_]?key|client[-_]?secret|app[-_]?secret|token))"#,
            r#"((?:\\?["'])?\s*[:=]\s*(?:\\?["']))"#,
            r#"([^\r\n"'`\\]{4,})"#,
            r#"(\\?["'])"#
        ))
        .unwrap()
    });
    // 无引号的普通 KV 凭据（支持 `配置DB_PASSWORD=SuperSecret123`、`x-api-key: xxx` 等，停在空白/引号/中文字符前）
    let kv_re = KV_SECRET_RE.get_or_init(|| {
        Regex::new(concat!(
            r#"(?i)(?-u:\b)([A-Za-z0-9_-]*(?:password|passwd|pwd|secret|api[-_]?key|access[-_]?token|refresh[-_]?token|auth[-_]?token|private[-_]?key|secret[-_]?key|client[-_]?secret|app[-_]?secret|token))"#,
            r#"(\s*[:=]\s*)"#,
            r#"([^\s"',;}{\\<>`\u{3000}-\u{9fff}\u{ff00}-\u{ffef}]{6,})"#
        ))
        .unwrap()
    });
    let conn_re = CONN_URL_RE.get_or_init(|| {
        Regex::new(
            r#"(?i)(?-u:\b)(?:mysql|postgres(?:ql)?|mongodb(?:\+srv)?|rediss?|amqps?|mssql|sqlserver|jdbc:[a-z0-9:]+)://[^\s"'<>`\u{3000}-\u{9fff}\u{ff00}-\u{ffef}]+"#,
        )
        .unwrap()
    });
    let jdbc_re = JDBC_RE.get_or_init(|| {
        Regex::new(
            r#"(?i)(?-u:\b)jdbc:[a-z0-9_]+:[^\s"'<>`\u{3000}-\u{9fff}\u{ff00}-\u{ffef}]+"#,
        )
        .unwrap()
    });
    let http_cred_re = HTTP_CRED_RE.get_or_init(|| {
        Regex::new(
            r#"(?i)(?-u:\b)https?://[^/\s:@"'<>`\u{3000}-\u{9fff}]+:[^@\s"'<>`\u{3000}-\u{9fff}]+@[^\s"'<>`\u{3000}-\u{9fff}\u{ff00}-\u{ffef}]+"#,
        )
        .unwrap()
    });
    let email_re = EMAIL_RE.get_or_init(|| {
        Regex::new(r"(?-u:\b)[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}(?-u:\b)").unwrap()
    });
    let phone_re = PHONE_RE.get_or_init(|| {
        Regex::new(r"(^|[^\d])((?:\+?86[-\s]?)?1[3-9]\d[-\s]?\d{4}[-\s]?\d{4})([^\d]|$)").unwrap()
    });
    let id_card_re = ID_CARD_RE.get_or_init(|| {
        Regex::new(r"(^|[^\d])([1-9]\d{5}(?:19|20)\d{2}(?:0[1-9]|1[0-2])(?:0[1-9]|[12]\d|3[01])\d{3}[\dXx])([^\dA-Za-z]|$)").unwrap()
    });
    let ipv4_re = IPV4_RE.get_or_init(|| {
        Regex::new(r"(?-u:\b)(?:(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)\.){3}(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(?-u:\b)").unwrap()
    });
    let ipv6_re = IPV6_RE.get_or_init(|| {
        Regex::new(r"(?i)(?-u:\b)(?:(?:[0-9a-f]{1,4}:){4,7}[0-9a-f]{1,4}|(?:[0-9a-f]{1,4}:){1,6}:[0-9a-f]{1,4}(?::[0-9a-f]{1,4})*)(?-u:\b)").unwrap()
    });
    // 拆分 Unix 与 Windows 路径正则：
    // - Unix `/Users/`、`/home/` 严格排除空白与 CJK 字符，避免中英混排句中吞噬中间正文；
    // - Windows 盘符路径允许用户名中至多 2 处空格（如 `C:\Users\John Doe\`），同时排除 CJK 及非法文件名字符 `:<>|*?`。
    let home_re = HOME_RE.get_or_init(|| {
        Regex::new(concat!(
            r#"(?i)(?:"#,
            r#"(?:/Users/|/home/)[^/\\\s"'`()\[\]{},;:<>|*?，。；：、）\]\r\n\u{3000}-\u{9fff}\u{ff00}-\u{ffef}]+(?:[/\\]+)?"#,
            r#"|[A-Z]:[/\\]+Users[/\\]+[^/\\\s"'`()\[\]{},;:<>|*?，。；：、）\]\r\n\u{3000}-\u{9fff}\u{ff00}-\u{ffef}]+(?: [^/\\\s"'`()\[\]{},;:<>|*?，。；：、）\]\r\n\u{3000}-\u{9fff}\u{ff00}-\u{ffef}]+){0,2}[/\\]+"#,
            r#"|[A-Z]:[/\\]+Users[/\\]+[^/\\\s"'`()\[\]{},;:<>|*?，。；：、）\]\r\n\u{3000}-\u{9fff}\u{ff00}-\u{ffef}]+"#,
            r#")"#
        ))
        .unwrap()
    });

    let s = pem_re.replace_all(input, "<PRIVATE_KEY>");
    let s = pem_unclosed_re.replace_all(&s, "<PRIVATE_KEY>");
    let s = token_re.replace_all(&s, "<SECRET>");
    let s = cookie_re.replace_all(&s, "$1$2<SECRET>");
    let s = kv_quoted_re.replace_all(&s, "$1$2<SECRET>$4");
    let s = kv_re.replace_all(&s, "$1$2<SECRET>");
    let s = conn_re.replace_all(&s, "<CONN_URL>");
    let s = jdbc_re.replace_all(&s, "<CONN_URL>");
    let s = http_cred_re.replace_all(&s, "<CONN_URL>");
    let s = email_re.replace_all(&s, "<EMAIL>");

    let mut cleaned = s.into_owned();
    if cleaned.as_bytes().contains(&b'1') {
        loop {
            let next = phone_re
                .replace_all(&cleaned, "${1}<PHONE>${3}")
                .into_owned();
            if next == cleaned {
                break;
            }
            cleaned = next;
        }
    }
    if cleaned.bytes().any(|b| b.is_ascii_digit()) {
        loop {
            let next = id_card_re
                .replace_all(&cleaned, "${1}<ID_CARD>${3}")
                .into_owned();
            if next == cleaned {
                break;
            }
            cleaned = next;
        }
    }
    let s = ipv4_re.replace_all(&cleaned, "<IP>");
    let s = ipv6_re.replace_all(&s, "<IP>");
    let s = home_re.replace_all(&s, |caps: &regex::Captures<'_>| {
        let m = caps.get(0).map(|x| x.as_str()).unwrap_or("");
        if m.ends_with("\\\\") {
            "<HOME>\\\\"
        } else if m.ends_with('\\') {
            "<HOME>\\"
        } else if m.ends_with('/') {
            "<HOME>/"
        } else {
            "<HOME>"
        }
    });
    s.into_owned()
}

/// 渲染最终结构化 Markdown 复盘报告。
pub fn render_audit_markdown(
    bundles: &[AuditConversationBundle],
    opts: &RenderAuditOptions<'_>,
) -> AuditExportResult {
    render_audit_markdown_with_limit(bundles, opts, MAX_AUDIT_MARKDOWN_BYTES)
}

fn render_audit_markdown_with_limit(
    bundles: &[AuditConversationBundle],
    opts: &RenderAuditOptions<'_>,
    max_bytes: usize,
) -> AuditExportResult {
    let mut redactor = Redactor::new(opts.redact, opts.redact_projects);
    redactor.register_projects(opts.all_projects);
    for self_name in opts.self_names {
        redactor.register_self_name(self_name);
    }
    for alias_group in opts.participant_alias_groups {
        redactor.register_person_aliases(alias_group);
    }

    // 预扫描所有会话名与参与者，建立稳定全局匿名映射（按 (source, cid) 跨源隔离）
    for b in bundles {
        redactor.register_conversation_for_source(&b.source, &b.cid, &b.conv_type, &b.title);
        for m in &b.messages {
            if m.is_mine {
                redactor.register_self_name(&m.sender_name);
            } else {
                redactor.register_person(&m.sender_name);
            }
            if let Some(q) = &m.quote {
                if let Some(speaker) = q.sender_name.as_deref() {
                    redactor.register_person(speaker);
                }
            }
        }
        for t in &b.todos {
            redactor.register_person(&t.sender_name);
            redactor.register_project_path_only(&t.project_path);
            if !t.conv_title.trim().is_empty() {
                redactor.register_conversation_for_source(&t.source, &t.cid, &t.conv_type, &t.conv_title);
            }
            for step in &t.tool_trace {
                if !step.project.trim().is_empty() {
                    redactor.register_historical_project_name(&step.project);
                }
            }
            for tm in &t.messages {
                if tm.is_mine {
                    redactor.register_self_name(&tm.sender_name);
                } else {
                    redactor.register_person(&tm.sender_name);
                }
            }
            // 注册触发前一手原始上下文 `[HH:MM:SS] 发言人：内容` 中的第三方人名，防止快照不可用或群昵称变更时脱敏漏网
            for line in t.recent_context.lines() {
                if let Some(after_ts) = line.strip_prefix('[').and_then(|s| s.split_once("] ")).map(|(_, rest)| rest) {
                    if let Some((speaker, _)) = after_ts.split_once('：') {
                        let speaker = speaker.trim();
                        if !speaker.is_empty() && speaker != "我" && speaker != "对方" {
                            redactor.register_person(speaker);
                        }
                    }
                }
            }
        }
        for runs in b.detection_runs.values() {
            for r in runs {
                for pname in &r.project_names {
                    redactor.register_historical_project_name(pname);
                }
                for step in &r.tool_trace {
                    if !step.project.trim().is_empty() {
                        redactor.register_historical_project_name(&step.project);
                    }
                }
            }
        }
        for log in &b.triage_logs {
            if log.trigger == "mine" {
                redactor.register_self_name(&log.sender_name);
            } else {
                redactor.register_person(&log.sender_name);
            }
            if !log.conv_title.trim().is_empty() {
                redactor.register_conversation_for_source(&log.source, &log.cid, &log.conv_type, &log.conv_title);
            }
        }
    }
    redactor.finalize();

    // 为全部任务分配简短文档内编号 #T1, #T2 ...
    let mut all_todos: Vec<&Todo> = bundles.iter().flat_map(|b| b.todos.iter()).collect();
    all_todos.sort_by(|a, b| a.msg_time.cmp(&b.msg_time).then(a.created_at.cmp(&b.created_at)));
    let mut todo_tag_by_id: HashMap<String, String> = HashMap::new();
    for (idx, t) in all_todos.iter().enumerate() {
        todo_tag_by_id
            .entry(t.id.clone())
            .or_insert_with(|| format!("#T{}", idx + 1));
    }

    let proj_name_by_id: HashMap<&str, &str> = opts
        .all_projects
        .iter()
        .map(|p| (p.id.as_str(), p.name.as_str()))
        .collect();

    let mut total_messages = 0usize;
    let mut total_todos = 0usize;
    let mut total_triages = 0usize;
    let mut total_runs = 0usize;
    let mut stage_counts: HashMap<&str, usize> = HashMap::new();
    let mut outcome_counts: HashMap<&str, usize> = HashMap::new();
    let mut run_ok = 0usize;
    let mut run_failed = 0usize;
    let mut run_cancelled = 0usize;
    let mut run_duration_sum = 0i64;
    let mut run_rounds_sum = 0i64;
    let mut run_tokens_sum = 0u64;
    let mut triage_tokens_sum = 0u64;

    for b in bundles {
        total_messages += b.messages.len();
        total_todos += b.todos.len();
        total_triages += b.triage_logs.len();
        for log in &b.triage_logs {
            *stage_counts.entry(log.stage.as_str()).or_insert(0) += 1;
            *outcome_counts.entry(log.outcome.as_str()).or_insert(0) += 1;
            if let Some(u) = &log.usage {
                triage_tokens_sum = triage_tokens_sum.saturating_add(u.total_tokens);
            }
        }
        for runs in b.detection_runs.values() {
            total_runs += runs.len();
            for r in runs {
                run_duration_sum += r.duration_ms;
                run_rounds_sum += r.rounds;
                if let Some(u) = &r.usage {
                    run_tokens_sum = run_tokens_sum.saturating_add(u.total_tokens);
                }
                match r.status.as_str() {
                    "ok" => run_ok += 1,
                    "cancelled" => run_cancelled += 1,
                    _ => run_failed += 1,
                }
            }
        }
    }

    let mut md = String::with_capacity(16 * 1024);
    let _ = writeln!(md, "# {}", opts.title);
    let _ = writeln!(md);
    let _ = writeln!(md, "- 导出时间：{}", format_datetime(opts.until_ms));
    let range_desc = match opts.days {
        Some(d) => format!(
            "近 {d} 天（{} ~ {}）",
            format_datetime(opts.since_ms),
            format_datetime(opts.until_ms)
        ),
        None => format!(
            "{} ~ {}",
            format_datetime(opts.since_ms),
            format_datetime(opts.until_ms)
        ),
    };
    let _ = writeln!(md, "- 时间范围：{range_desc}");
    let group_cnt = bundles.iter().filter(|b| b.conv_type != "single").count();
    let single_cnt = bundles.len().saturating_sub(group_cnt);
    let _ = writeln!(
        md,
        "- 导出范围：{} 个会话（群聊 {} / 单聊 {}）· {} 条消息 · {} 个任务 · {} 条分诊/规则流水 · {} 次 AI 分析快照",
        bundles.len(),
        group_cnt,
        single_cnt,
        total_messages,
        total_todos,
        total_triages,
        total_runs
    );
    let redact_desc = if !opts.redact {
        "未脱敏（原始人名与群名）"
    } else if opts.redact_projects {
        "已开启（人名、群名、项目名、本地路径与敏感凭据已匿名化）"
    } else {
        "已开启（人名、群名、本地路径与敏感凭据已匿名化；保留项目名）"
    };
    let _ = writeln!(md, "- 脱敏模式：{redact_desc}");
    let engine_desc = if let Some(cfg) = opts.model_config.filter(|c| c.allocation.advanced_split) {
        let fmt_slot = |slot: Option<&crate::model::ModelSlotRef>| -> String {
            match slot.and_then(|s| cfg.resolve_slot(s)) {
                Some((prov, ms)) => format!(
                    "`{}` / `{}`",
                    prov.preset_id,
                    single_line(&redactor.text(&ms.model))
                ),
                None => "未配置".to_string(),
            }
        };
        let triage_desc = fmt_slot(cfg.effective_triage_slot());
        let analyze_desc = if cfg.is_analyze_enabled() {
            fmt_slot(cfg.effective_analyze_slot())
        } else {
            "暂不启用（仅生成任务）".to_string()
        };
        format!("双阶段拆分（任务识别：{triage_desc}；任务分析：{analyze_desc}）")
    } else {
        format!(
            "`{}` / `{}`（thinking: `{}`）",
            opts.model_settings.preset_id,
            single_line(&redactor.text(&opts.model_settings.model)),
            opts.model_settings.thinking,
        )
    };
    let _ = writeln!(
        md,
        "- 当前引擎配置：{engine_desc} | 未关联自动识别：{} | 全量项目兜底：{} | 自动归并：{} | 过滤寒暄：{} | 包含机器人：{} | 精简模式：{}",
        yn(opts.settings.auto_recognize_unbound),
        yn(opts.settings.fallback_all_projects),
        yn(opts.settings.auto_merge_followups),
        yn(opts.settings.filter_chitchat),
        yn(opts.include_bots),
        yn(opts.compact)
    );
    if !opts.snapshot_available {
        let _ = writeln!(
            md,
            "- > ⚠️ 导出时未能读取数据源只读快照，聊天记录仅包含应用内已落库的任务时间线。"
        );
    }
    let _ = writeln!(md);

    // 审计统计摘要
    if total_triages > 0 || total_runs > 0 {
        let _ = writeln!(md, "## 管线审计统计");
        let _ = writeln!(md);
        if total_triages > 0 {
            let _ = writeln!(
                md,
                "- **分诊阶段分布**：fast_path={} · rule_filter={} · ai_triage={} · ai_supervisor={} · heuristic_fallback={}",
                stage_counts.get("fast_path").copied().unwrap_or(0),
                stage_counts.get("rule_filter").copied().unwrap_or(0),
                stage_counts.get("ai_triage").copied().unwrap_or(0),
                stage_counts.get("ai_supervisor").copied().unwrap_or(0),
                stage_counts.get("heuristic_fallback").copied().unwrap_or(0),
            );
            let _ = writeln!(
                md,
                "- **分诊动作分布**：create={} · append={} · append_silent={} · stop_resolved={} · append_closed={} · ignore={} · ignore_closed={} · skip={}",
                outcome_counts.get("create").copied().unwrap_or(0),
                outcome_counts.get("append").copied().unwrap_or(0),
                outcome_counts.get("append_silent").copied().unwrap_or(0),
                outcome_counts.get("stop_resolved").copied().unwrap_or(0),
                outcome_counts.get("append_closed").copied().unwrap_or(0),
                outcome_counts.get("ignore").copied().unwrap_or(0),
                outcome_counts.get("ignore_closed").copied().unwrap_or(0),
                outcome_counts.get("skip").copied().unwrap_or(0),
            );
        }
        if total_runs > 0 {
            let avg_ms = run_duration_sum / (total_runs as i64);
            let avg_rounds = (run_rounds_sum as f64) / (total_runs as f64);
            let tokens_note = if run_tokens_sum > 0 {
                format!(" · 累计 {run_tokens_sum} tokens")
            } else {
                String::new()
            };
            let _ = writeln!(
                md,
                "- **AI 分析运行**：成功 {} · 失败 {} · 停止 {} · 平均耗时 {:.1}s · 平均 {:.1} 轮{}",
                run_ok,
                run_failed,
                run_cancelled,
                (avg_ms as f64) / 1000.0,
                avg_rounds,
                tokens_note
            );
        }
        if triage_tokens_sum > 0 {
            let _ = writeln!(md, "- **分诊 Token 消耗**：累计 {triage_tokens_sum} tokens");
        }
        let _ = writeln!(md);
    }

    // 会话总览表（多会话时展示）
    if bundles.len() > 1 {
        let _ = writeln!(md, "## 会话总览");
        let _ = writeln!(md);
        let _ = writeln!(
            md,
            "| # | 会话 | 类型 | 关联项目 | 原始消息 | 我方回复 | 任务数 | 分诊流水 |"
        );
        let _ = writeln!(md, "| --- | --- | --- | --- | ---: | ---: | ---: | ---: |");
        for (idx, b) in bundles.iter().enumerate() {
            let conv_name = redactor.conv_label_for_source(&b.source, &b.cid, &b.title);
            let conv_kind = if b.conv_type == "single" {
                "单聊"
            } else {
                "群聊"
            };
            let proj_str = if b.bound_project_names.is_empty() {
                "未绑定".to_string()
            } else {
                b.bound_project_names
                    .iter()
                    .map(|p| redactor.project_label(p))
                    .collect::<Vec<_>>()
                    .join("、")
            };
            let my_cnt = b.messages.iter().filter(|m| m.is_mine).count();
            let _ = writeln!(
                md,
                "| {} | {} | {} | {} | {} | {} | {} | {} |",
                idx + 1,
                escape_table(&conv_name),
                conv_kind,
                escape_table(&proj_str),
                b.messages.len(),
                my_cnt,
                b.todos.len(),
                b.triage_logs.len()
            );
        }
        let _ = writeln!(md);
    }

    // 逐会话输出交织时间线（精简模式下跳过既无任务也无分诊流水的纯聊天会话；超 16 MiB 体积上限时在会话间及单会话/单任务内部均截断保护防 OOM）
    let mut skipped_idle_convs = 0usize;
    let mut truncated_by_size = false;
    for (idx, b) in bundles.iter().enumerate() {
        if md.len() >= max_bytes {
            truncated_by_size = true;
            break;
        }
        if opts.compact && bundles.len() > 1 && b.todos.is_empty() && b.triage_logs.is_empty() {
            skipped_idle_convs += 1;
            continue;
        }
        let _ = writeln!(md, "---");
        let _ = writeln!(md);
        let conv_name = redactor.conv_label_for_source(&b.source, &b.cid, &b.title);
        let conv_kind = if b.conv_type == "single" {
            "单聊"
        } else {
            "群聊"
        };
        let proj_str = if b.bound_project_names.is_empty() {
            "未绑定".to_string()
        } else {
            b.bound_project_names
                .iter()
                .map(|p| redactor.project_label(p))
                .collect::<Vec<_>>()
                .join("、")
        };
        let _ = writeln!(
            md,
            "## 会话 {}：{}（{} | 关联项目：{}）",
            idx + 1,
            conv_name,
            conv_kind,
            proj_str
        );
        if opts.snapshot_available && !b.snapshot_available {
            let label = if b.platform_label.trim().is_empty() {
                "数据源"
            } else {
                b.platform_label.trim()
            };
            let _ = writeln!(
                md,
                "- > ⚠️ 导出时未能读取{label}只读快照，本会话聊天记录仅包含应用内已落库的任务时间线。"
            );
        }
        if !b.bound_hint.trim().is_empty() {
            let _ = writeln!(
                md,
                "- 会话补充说明：{}",
                single_line(&redactor.text(b.bound_hint.trim()))
            );
        }
        let _ = writeln!(md);

        let use_compact_timeline =
            opts.compact && (!b.todos.is_empty() || !b.triage_logs.is_empty());
        render_conversation_timeline(
            &mut md,
            b,
            &redactor,
            &todo_tag_by_id,
            &proj_name_by_id,
            opts.focus_todo_id,
            use_compact_timeline,
            max_bytes,
            &mut truncated_by_size,
        );
        if truncated_by_size {
            break;
        }
    }
    if truncated_by_size {
        let _ = writeln!(
            md,
            "---\n\n> ⚠️ 导出内容达到单次体积上限（{} MiB），剩余内容已截断；建议缩短导出天数、启用精简模式或分批勾选会话导出。\n",
            (max_bytes / (1024 * 1024)).max(1)
        );
    }
    if skipped_idle_convs > 0 {
        let _ = writeln!(
            md,
            "---\n\n> 精简复盘模式已跳过 {skipped_idle_convs} 个既无任务也无分诊流水的纯聊天会话（会话统计见上方总览表）。\n"
        );
    }

    let ts = Local
        .timestamp_millis_opt(opts.until_ms)
        .single()
        .map(|dt| dt.format("%Y%m%d_%H%M%S").to_string())
        .unwrap_or_else(|| "export".to_string());
    let suffix = if opts.redact { "redacted" } else { "raw" };
    let suggested_filename = if opts.focus_todo_id.is_some() {
        format!("dingtalkmate-task-{ts}-{suffix}.md")
    } else if let Some(d) = opts.days {
        format!("dingtalkmate-audit-{d}d-{ts}-{suffix}.md")
    } else {
        format!("dingtalkmate-audit-{ts}-{suffix}.md")
    };

    AuditExportResult {
        markdown: md,
        suggested_filename,
        conversation_count: bundles.len(),
        message_count: total_messages,
        todo_count: total_todos,
        triage_count: total_triages,
        detection_run_count: total_runs,
        saved_path: None,
        saved_dir: None,
        cancelled: false,
    }
}

#[allow(clippy::too_many_arguments)]
fn render_conversation_timeline(
    md: &mut String,
    bundle: &AuditConversationBundle,
    redactor: &Redactor,
    todo_tag_by_id: &HashMap<String, String>,
    proj_name_by_id: &HashMap<&str, &str>,
    focus_todo_id: Option<&str>,
    compact: bool,
    max_bytes: usize,
    truncated_by_size: &mut bool,
) {
    // 先截断超过单会话导出上限的早期消息，再基于可见消息构建 msg_key_set，
    // 确保锚定在被省略早期消息上的分诊流水与历史任务自动落入 orphan 分区展示，不会静默丢失。
    let dropped_conv_msgs = bundle.messages.len().saturating_sub(MAX_MESSAGES_PER_CONV_AUDIT);
    let visible_messages = if dropped_conv_msgs > 0 {
        &bundle.messages[dropped_conv_msgs..]
    } else {
        bundle.messages.as_slice()
    };
    let msg_key_set: HashSet<String> = visible_messages
        .iter()
        .map(|m| m.msg_ref.display_key())
        .collect();

    let todos_by_id: HashMap<&str, &Todo> =
        bundle.todos.iter().map(|t| (t.id.as_str(), t)).collect();

    // 映射：锚点 msg_key -> 挂在它后面的分诊流水
    let mut triages_by_anchor: HashMap<String, Vec<&TriageLogEntry>> = HashMap::new();
    let mut orphan_triages: Vec<&TriageLogEntry> = Vec::new();
    let mut todos_claimed_by_triage: HashSet<String> = HashSet::new();

    for log in &bundle.triage_logs {
        if matches!(log.outcome.as_str(), "create" | "ignore") {
            if let Some(tid) = log.target_todo_id.as_deref() {
                if todos_by_id.contains_key(tid) {
                    todos_claimed_by_triage.insert(tid.to_string());
                }
            }
        }
        // 优先锚定到批次的最后一条（存在于快照中的）消息
        let anchor = log
            .msg_keys
            .iter()
            .rev()
            .find(|k| msg_key_set.contains(*k))
            .cloned();
        if let Some(key) = anchor {
            triages_by_anchor.entry(key).or_default().push(log);
        } else {
            orphan_triages.push(log);
        }
    }

    // 尚未被 create 分诊流水认领的任务（例如开启审计前的历史任务）：锚定到任务触发 msg_key
    let mut legacy_todos_by_anchor: HashMap<String, Vec<&Todo>> = HashMap::new();
    let mut orphan_todos: Vec<&Todo> = Vec::new();
    for t in &bundle.todos {
        if todos_claimed_by_triage.contains(&t.id) {
            continue;
        }
        if msg_key_set.contains(&t.msg_key) {
            legacy_todos_by_anchor
                .entry(t.msg_key.clone())
                .or_default()
                .push(t);
        } else {
            orphan_todos.push(t);
        }
    }

    enum TimelineItem<'a> {
        Message(&'a ChatMessage),
        OrphanTriage(&'a TriageLogEntry),
        OrphanTodo(&'a Todo),
    }

    let mut items: Vec<(i64, u8, TimelineItem<'_>)> =
        Vec::with_capacity(visible_messages.len() + orphan_triages.len() + orphan_todos.len());
    if dropped_conv_msgs > 0 {
        let _ = writeln!(
            md,
            "> ⚠️ 本会话原始消息超过单会话导出上限（{MAX_MESSAGES_PER_CONV_AUDIT} 条），已省略最早的 {dropped_conv_msgs} 条消息。\n"
        );
    }
    for m in visible_messages {
        items.push((m.created_at, 0, TimelineItem::Message(m)));
    }
    for log in orphan_triages {
        items.push((log.last_msg_time, 1, TimelineItem::OrphanTriage(log)));
    }
    for t in orphan_todos {
        items.push((t.msg_time, 2, TimelineItem::OrphanTodo(t)));
    }
    items.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));

    if items.is_empty() {
        let _ = writeln!(md, "（所选时间范围内无消息与任务记录）\n");
        return;
    }

    const COMPACT_CONTEXT_WINDOW_MS: i64 = 15 * 60 * 1000;
    let compact_anchors: Vec<i64> = if compact {
        let mut pts = Vec::new();
        for t in &bundle.todos {
            pts.push(t.msg_time);
            if let Some(copied_at) = t.copied_at {
                pts.push(copied_at);
            }
            if let Some(done_at) = t.completed_at {
                pts.push(done_at);
            }
            for tm in &t.messages {
                pts.push(tm.msg_time);
            }
            if let Some(runs) = bundle.detection_runs.get(&t.id) {
                for r in runs {
                    pts.push(r.created_at);
                }
            }
        }
        for l in &bundle.triage_logs {
            pts.push(l.first_msg_time);
            pts.push(l.last_msg_time);
        }
        pts
    } else {
        Vec::new()
    };

    let focus_todo = focus_todo_id.and_then(|id| todos_by_id.get(id).copied());
    let mut rendered_todos: HashSet<String> = HashSet::new();
    let mut current_date = String::new();
    let mut skipped_msgs = 0usize;

    for (ts, _, item) in items {
        if md.len() >= max_bytes {
            *truncated_by_size = true;
            break;
        }
        if compact {
            if let TimelineItem::Message(m) = item {
                let msg_key = m.msg_ref.display_key();
                let has_attachment = triages_by_anchor.contains_key(&msg_key)
                    || legacy_todos_by_anchor.contains_key(&msg_key);
                let near_anchor = compact_anchors
                    .iter()
                    .any(|&a| m.created_at.abs_diff(a) <= COMPACT_CONTEXT_WINDOW_MS as u64);
                if !has_attachment && !near_anchor {
                    skipped_msgs += 1;
                    continue;
                }
            }
        }

        let date_str = format_date(ts);
        if date_str != current_date {
            if skipped_msgs > 0 {
                let _ = writeln!(md, "- *（精简模式已省略 {skipped_msgs} 条非任务窗口聊天）*");
                let _ = writeln!(md);
                skipped_msgs = 0;
            }
            current_date = date_str;
            let _ = writeln!(md, "### {current_date}");
            let _ = writeln!(md);
        } else if skipped_msgs > 0 {
            let _ = writeln!(md, "- *（精简模式已省略 {skipped_msgs} 条非任务窗口聊天）*");
            skipped_msgs = 0;
        }

        match item {
            TimelineItem::Message(m) => {
                let msg_key = m.msg_ref.display_key();
                let who = redactor.person_label(&m.sender_name, m.is_mine);
                let mut badges: Vec<String> = Vec::new();
                if m.mentions.me {
                    badges.push("@我".to_string());
                }
                if m.mentions.all {
                    badges.push("@所有人".to_string());
                }
                if !m.mentions.me && m.mentions.others {
                    badges.push("@他人".to_string());
                }
                if m.sender_is_bot {
                    badges.push("机器人".to_string());
                }
                if let Some(qmid) = m.quote_msg_id() {
                    badges.push(format!("引用#{qmid}"));
                }
                if !m.images.is_empty() {
                    badges.push(format!("图片x{}", m.images.len()));
                }
                if let Some(ft) = focus_todo {
                    if m.is_mine && m.created_at >= ft.msg_time {
                        let label = if bundle.platform_label.trim().is_empty() {
                            "钉钉"
                        } else {
                            bundle.platform_label.trim()
                        };
                        badges.push(format!("任务后你的{label}实际回复"));
                    }
                }
                let badge_str = if badges.is_empty() {
                    String::new()
                } else {
                    format!(" `[{}]`", badges.join(" · "))
                };
                let body = truncate_with_notice(&redactor.text(&m.text), MAX_RAW_MESSAGE_CHARS);
                let body_display = if body.trim().is_empty() {
                    if !m.images.is_empty() {
                        "（仅图片）".to_string()
                    } else {
                        "（空消息）".to_string()
                    }
                } else {
                    format_inline_or_multiline(&body)
                };
                let _ = writeln!(
                    md,
                    "- **{}** `{}`{}：{}",
                    format_hms(m.created_at),
                    who,
                    badge_str,
                    body_display
                );

                if let Some(logs) = triages_by_anchor.get(&msg_key) {
                    for log in logs {
                        if md.len() >= max_bytes {
                            *truncated_by_size = true;
                            break;
                        }
                        render_triage_block(
                            md,
                            log,
                            &todos_by_id,
                            &bundle.detection_runs,
                            redactor,
                            todo_tag_by_id,
                            proj_name_by_id,
                            &mut rendered_todos,
                            max_bytes,
                            truncated_by_size,
                        );
                    }
                }
                if *truncated_by_size {
                    break;
                }
                if let Some(legacy_todos) = legacy_todos_by_anchor.get(&msg_key) {
                    for t in legacy_todos {
                        if md.len() >= max_bytes {
                            *truncated_by_size = true;
                            break;
                        }
                        if rendered_todos.insert(t.id.clone()) {
                            render_todo_block(
                                md,
                                t,
                                bundle.detection_runs.get(&t.id),
                                redactor,
                                todo_tag_by_id,
                                proj_name_by_id,
                                max_bytes,
                                truncated_by_size,
                            );
                        }
                    }
                }
            }
            TimelineItem::OrphanTriage(log) => {
                let who = redactor.person_label(&log.sender_name, log.trigger == "mine");
                let _ = writeln!(
                    md,
                    "- **{}** `{}` `[审计流水·无对应快照原文]`：{}",
                    format_hms(ts),
                    who,
                    format_inline_or_multiline(&truncate_with_notice(
                        &redactor.text(&log.content),
                        MAX_RAW_MESSAGE_CHARS
                    ))
                );
                render_triage_block(
                    md,
                    log,
                    &todos_by_id,
                    &bundle.detection_runs,
                    redactor,
                    todo_tag_by_id,
                    proj_name_by_id,
                    &mut rendered_todos,
                    max_bytes,
                    truncated_by_size,
                );
            }
            TimelineItem::OrphanTodo(t) => {
                if rendered_todos.insert(t.id.clone()) {
                    let who = redactor.person_label(&t.sender_name, false);
                    let _ = writeln!(
                        md,
                        "- **{}** `{}` `[已落库任务·无对应快照原文]`：{}",
                        format_hms(t.msg_time),
                        who,
                        format_inline_or_multiline(&truncate_with_notice(
                            &redactor.text(&t.content),
                            MAX_RAW_MESSAGE_CHARS
                        ))
                    );
                    render_todo_block(
                        md,
                        t,
                        bundle.detection_runs.get(&t.id),
                        redactor,
                        todo_tag_by_id,
                        proj_name_by_id,
                        max_bytes,
                        truncated_by_size,
                    );
                }
            }
        }
        if *truncated_by_size {
            break;
        }
    }
    if skipped_msgs > 0 {
        let _ = writeln!(md, "- *（精简模式已省略 {skipped_msgs} 条非任务窗口聊天）*");
    }
    let _ = writeln!(md);
}

/// 按语义比对两段 JSON（忽略空白、缩进与字段顺序差异），避免把相同的分诊 JSON 重复输出两遍。
fn json_semantically_equal(a: &str, b: &str) -> bool {
    let ta = a.trim();
    let tb = b.trim();
    if ta == tb {
        return true;
    }
    if let (Ok(va), Ok(vb)) = (
        serde_json::from_str::<serde_json::Value>(ta),
        serde_json::from_str::<serde_json::Value>(tb),
    ) {
        return va == vb;
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn render_triage_block(
    md: &mut String,
    log: &TriageLogEntry,
    todos_by_id: &HashMap<&str, &Todo>,
    runs_by_todo: &HashMap<String, Vec<DetectionRunEntry>>,
    redactor: &Redactor,
    todo_tag_by_id: &HashMap<String, String>,
    proj_name_by_id: &HashMap<&str, &str>,
    rendered_todos: &mut HashSet<String>,
    max_bytes: usize,
    truncated_by_size: &mut bool,
) {
    let target_label = log
        .target_todo_id
        .as_deref()
        .map(|tid| {
            todo_tag_by_id
                .get(tid)
                .cloned()
                .unwrap_or_else(|| format!("#{}", tid.chars().take(8).collect::<String>()))
        })
        .unwrap_or_default();

    let outcome_zh = match log.outcome.as_str() {
        "create" => format!("新建任务 {target_label}"),
        "append" => format!("归并到进行中任务 {target_label}"),
        "append_silent" => format!("静默记入对话流（不动查询） {target_label}"),
        "stop_resolved" => format!("判定已解决并停止后台查询 {target_label}"),
        "append_closed" => format!("静默挂到已完结任务 {target_label}"),
        "ignore" if !target_label.is_empty() => format!("过滤入「已过滤」 {target_label}"),
        "ignore" => "静默过滤（不入列表）".to_string(),
        "ignore_closed" => format!("终态收尾确认 {target_label}"),
        _ => "跳过（未触发）".to_string(),
    };
    let batch_note = if log.msg_keys.len() > 1 {
        format!(" · 合批 {} 条", log.msg_keys.len())
    } else {
        String::new()
    };
    let outbound_note = if log.is_outbound_reply {
        " · 我方主动发起后回复"
    } else {
        ""
    };
    let model_note = if !log.model.is_empty() {
        format!(" · model=`{}`", single_line(&redactor.text(&log.model)))
    } else {
        String::new()
    };
    let usage_note = log
        .usage
        .as_ref()
        .map(|u| format!(" · {}", format_usage_brief(u)))
        .unwrap_or_default();

    let _ = writeln!(
        md,
        "  > **[AI 触发 / 分诊]** `{}` / `{}`（{}ms{}{}{}{}）→ **{}**",
        log.stage,
        log.matched_rule,
        log.duration_ms,
        batch_note,
        outbound_note,
        model_note,
        usage_note,
        outcome_zh
    );
    if !log.trigger.is_empty() && log.trigger != "none" {
        let _ = writeln!(md, "  > - 触发方式：`{}`", log.trigger);
    }
    if !log.decision_json.trim().is_empty() {
        let clean_json = truncate_with_notice(
            &redactor.text(log.decision_json.trim()),
            MAX_RAW_RESPONSE_CHARS,
        );
        let _ = writeln!(md, "  > - 分诊决策 JSON：`{}`", single_line(&clean_json));
    }
    if !log.raw_response.trim().is_empty()
        && !json_semantically_equal(&log.raw_response, &log.decision_json)
    {
        let clean_raw = truncate_with_notice(
            &redactor.text(log.raw_response.trim()),
            MAX_RAW_RESPONSE_CHARS,
        );
        let _ = writeln!(md, "  > - 分诊原始返回：`{}`", single_line(&clean_raw));
    }

    // 如果这条分诊新建了任务（含 ignore 入「已过滤」），紧接着展开该任务的完整状态与分析快照
    if matches!(log.outcome.as_str(), "create" | "ignore") {
        if let Some(tid) = log.target_todo_id.as_deref() {
            if let Some(todo) = todos_by_id.get(tid).copied() {
                if rendered_todos.insert(todo.id.clone()) {
                    render_todo_block(
                        md,
                        todo,
                        runs_by_todo.get(&todo.id),
                        redactor,
                        todo_tag_by_id,
                        proj_name_by_id,
                        max_bytes,
                        truncated_by_size,
                    );
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_todo_block(
    md: &mut String,
    todo: &Todo,
    runs: Option<&Vec<DetectionRunEntry>>,
    redactor: &Redactor,
    todo_tag_by_id: &HashMap<String, String>,
    proj_name_by_id: &HashMap<&str, &str>,
    max_bytes: usize,
    truncated_by_size: &mut bool,
) {
    let tag = todo_tag_by_id
        .get(&todo.id)
        .map(String::as_str)
        .unwrap_or("#T?");
    let proj_labels: Vec<String> = todo
        .project_ids
        .iter()
        .map(|pid| {
            proj_name_by_id
                .get(pid.as_str())
                .map(|n| redactor.project_label(n))
                .unwrap_or_else(|| pid.clone())
        })
        .collect();
    let proj_str = if proj_labels.is_empty() {
        "未匹配项目".to_string()
    } else {
        proj_labels.join("、")
    };

    let _ = writeln!(
        md,
        "  > **[任务 {}]** {} | 状态：`{}` · 意图：`{}` · 触发：`{}` · 路由：`{}`（{}）",
        tag,
        single_line(&redactor.text(&todo.title)),
        todo.status,
        todo.intent,
        todo.trigger,
        todo.routing_mode,
        proj_str
    );
    if !todo.routing_reason.trim().is_empty() {
        let _ = writeln!(
            md,
            "  > - 路由/过滤理由：{}",
            single_line(&redactor.text(todo.routing_reason.trim()))
        );
    }
    if !todo.context_summary.trim().is_empty() {
        let _ = writeln!(
            md,
            "  > - 分诊上下文摘要：{}",
            single_line(&redactor.text(todo.context_summary.trim()))
        );
    }
    if !todo.recent_context.trim().is_empty() {
        let _ = writeln!(
            md,
            "  > - 触发前原始上下文：{}",
            single_line(&redactor.text(todo.recent_context.trim()))
        );
    }
    if let Some(copied) = todo.copied_at {
        let _ = writeln!(md, "  > - 复制回复时间：{}", format_datetime(copied));
    }
    if let Some(done_at) = todo.completed_at {
        let _ = writeln!(md, "  > - 标记完成时间：{}", format_datetime(done_at));
    }
    if let Some(usage) = todo.usage.as_ref().filter(|u| u.is_positive()) {
        let model_suffix = if !todo.usage_model.trim().is_empty() {
            format!("（模型 `{}`）", single_line(&redactor.text(todo.usage_model.trim())))
        } else {
            String::new()
        };
        let _ = writeln!(
            md,
            "  > - 累计 Token 用量：{}{}",
            format_usage_brief(usage),
            model_suffix
        );
    }

    if let Some(runs) = runs.filter(|r| !r.is_empty()) {
        for run in runs {
            if md.len() >= max_bytes {
                *truncated_by_size = true;
                return;
            }
            let run_projs = if run.project_names.is_empty() {
                "无".to_string()
            } else {
                run.project_names
                    .iter()
                    .map(|p| redactor.project_label(p))
                    .collect::<Vec<_>>()
                    .join("、")
            };
            let expand_note = if run.expanded {
                " · 已升级全量项目库"
            } else {
                ""
            };
            let finish_note = run
                .finish_reason
                .as_deref()
                .map(|f| format!(" · finish=`{f}`"))
                .unwrap_or_default();
            let usage_note = run
                .usage
                .as_ref()
                .map(|u| format!(" · {}", format_usage_brief(u)))
                .unwrap_or_default();
            let _ = writeln!(
                md,
                "  > - **[AI 分析 #{}]** `{}`（thinking:`{}` · {:.1}s · {} 轮{} · 状态:`{}`{}{} · 挂载：{}）",
                run.run_seq,
                single_line(&redactor.text(&run.model)),
                run.thinking,
                (run.duration_ms as f64) / 1000.0,
                run.rounds,
                usage_note,
                run.status,
                finish_note,
                expand_note,
                run_projs
            );
            if !run.tool_trace.is_empty() {
                let _ = writeln!(md, "  >   - **工具检索轨迹**（{} 步）：", run.tool_trace.len());
                for (i, step) in run.tool_trace.iter().enumerate() {
                    let proj = if step.project.is_empty() {
                        String::new()
                    } else {
                        format!("[{}] ", redactor.project_label(&step.project))
                    };
                    let _ = writeln!(
                        md,
                        "  >     {}. `{}` {}`{}` → {}",
                        i + 1,
                        step.tool,
                        proj,
                        single_line(&redactor.text(&step.args)),
                        single_line(&redactor.text(&step.result_summary))
                    );
                }
            }
            if let Some(err) = run.error.as_deref().filter(|e| !e.trim().is_empty()) {
                let _ = writeln!(
                    md,
                    "  >   - **分析错误**：{}",
                    single_line(&redactor.text(err.trim()))
                );
            }
            if let Some(report) = run.report_md.as_deref().filter(|s| !s.trim().is_empty()) {
                let _ = writeln!(md, "  >   - **AI 返回报告**：");
                write_quoted_block(
                    md,
                    &truncate_with_notice(&redactor.text(report.trim()), MAX_AUDIT_REPORT_CHARS),
                    "  >     ",
                );
            }
            if let Some(sql) = run.sql_snippet.as_deref().filter(|s| !s.trim().is_empty()) {
                let cleaned_sql =
                    truncate_with_notice(&redactor.text(sql.trim()), MAX_AUDIT_SQL_CHARS);
                let fence = markdown_fence_for(&cleaned_sql);
                let _ = writeln!(md, "  >   - **AI 提取 SQL**：");
                let _ = writeln!(md, "  >     {fence}sql");
                for line in cleaned_sql.lines() {
                    let _ = writeln!(md, "  >     {line}");
                }
                let _ = writeln!(md, "  >     {fence}");
            }
            if let Some(ai_reply) = run
                .ai_reply_draft
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                let _ = writeln!(md, "  >   - **AI 自动生成的回复（原版）**：");
                write_quoted_block(
                    md,
                    &truncate_with_notice(&redactor.text(ai_reply.trim()), MAX_AUDIT_DRAFT_CHARS),
                    "  >     ",
                );
            }
            if run.status != "ok" && !run.raw_output.trim().is_empty() {
                let _ = writeln!(md, "  >   - **模型原始输出**：");
                write_quoted_block(
                    md,
                    &truncate_with_notice(&redactor.text(run.raw_output.trim()), MAX_RAW_RESPONSE_CHARS),
                    "  >     ",
                );
            }
        }

        // 如果用户在应用内修改过草稿，单独对比展示
        let latest_ai_reply = runs
            .iter()
            .rev()
            .find_map(|r| r.ai_reply_draft.as_deref())
            .map(str::trim)
            .unwrap_or("");
        if let Some(current_draft) = todo.reply_draft.as_deref().map(str::trim) {
            if !current_draft.is_empty() && current_draft != latest_ai_reply {
                let _ = writeln!(md, "  > - **应用内人工修改后的草稿**：");
                write_quoted_block(
                    md,
                    &truncate_with_notice(&redactor.text(current_draft), MAX_AUDIT_DRAFT_CHARS),
                    "  >   ",
                );
            }
        }
    } else {
        // 兼容开启审计前的历史任务（无 detection_runs 快照）
        if !todo.tool_trace.is_empty() {
            let _ = writeln!(
                md,
                "  > - **工具检索轨迹（历史任务）**（{} 步）：",
                todo.tool_trace.len()
            );
            for (i, step) in todo.tool_trace.iter().enumerate() {
                let proj = if step.project.is_empty() {
                    String::new()
                } else {
                    format!("[{}] ", redactor.project_label(&step.project))
                };
                let _ = writeln!(
                    md,
                    "  >   {}. `{}` {}`{}` → {}",
                    i + 1,
                    step.tool,
                    proj,
                    single_line(&redactor.text(&step.args)),
                    single_line(&redactor.text(&step.result_summary))
                );
            }
        }
        if let Some(err) = todo.error.as_deref().filter(|e| !e.trim().is_empty()) {
            let _ = writeln!(
                md,
                "  > - **分析错误**：{}",
                single_line(&redactor.text(err.trim()))
            );
        }
        if let Some(report) = todo.report_md.as_deref().filter(|s| !s.trim().is_empty()) {
            let _ = writeln!(md, "  > - **AI 返回报告**：");
            write_quoted_block(
                md,
                &truncate_with_notice(&redactor.text(report.trim()), MAX_AUDIT_REPORT_CHARS),
                "  >   ",
            );
        }
        if let Some(sql) = todo.sql_snippet.as_deref().filter(|s| !s.trim().is_empty()) {
            let cleaned_sql =
                truncate_with_notice(&redactor.text(sql.trim()), MAX_AUDIT_SQL_CHARS);
            let fence = markdown_fence_for(&cleaned_sql);
            let _ = writeln!(md, "  > - **AI 提取 SQL**：");
            let _ = writeln!(md, "  >   {fence}sql");
            for line in cleaned_sql.lines() {
                let _ = writeln!(md, "  >   {line}");
            }
            let _ = writeln!(md, "  >   {fence}");
        }
        if let Some(draft) = todo.reply_draft.as_deref().filter(|s| !s.trim().is_empty()) {
            let _ = writeln!(md, "  > - **建议回复草稿（历史任务，可能含手工编辑）**：");
            write_quoted_block(
                md,
                &truncate_with_notice(&redactor.text(draft.trim()), MAX_AUDIT_DRAFT_CHARS),
                "  >   ",
            );
        }
    }
}

/// 生成长度严格大于内容中任意连续反引号串的 Markdown 围栏，避免 SQL/代码中的 ``` 截断代码块。
fn markdown_fence_for(content: &str) -> String {
    let mut max_run = 0usize;
    let mut cur = 0usize;
    for b in content.bytes() {
        if b == b'`' {
            cur += 1;
            if cur > max_run {
                max_run = cur;
            }
        } else {
            cur = 0;
        }
    }
    "`".repeat(max_run.max(2) + 1)
}

fn format_usage_brief(u: &TokenUsage) -> String {
    if u.input_tokens > 0 || u.output_tokens > 0 {
        let mut details = vec![format!("输入 {}", u.input_tokens)];
        if let Some(cached) = u.cached_input_tokens.filter(|&v| v > 0) {
            details.push(format!("缓存 {cached}"));
        }
        details.push(format!("输出 {}", u.output_tokens));
        if let Some(reasoning) = u.reasoning_tokens.filter(|&v| v > 0) {
            details.push(format!("推理 {reasoning}"));
        }
        let unsplit = u
            .total_tokens
            .saturating_sub(u.input_tokens.saturating_add(u.output_tokens));
        if unsplit > 0 {
            details.push(format!("未拆分 {unsplit}"));
        }
        format!("{} tokens（{}）", u.total_tokens, details.join(" / "))
    } else {
        format!("{} tokens", u.total_tokens)
    }
}

fn write_quoted_block(md: &mut String, text: &str, prefix: &str) {
    for line in text.lines() {
        if line.is_empty() {
            let _ = writeln!(md, "{prefix}");
        } else {
            let _ = writeln!(md, "{prefix}{line}");
        }
    }
}

fn format_inline_or_multiline(text: &str) -> String {
    let trimmed = text.trim();
    if !trimmed.contains('\n') {
        return trimmed.to_string();
    }
    let indented = trimmed
        .lines()
        .map(|l| format!("  {l}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!("\n{indented}")
}

fn single_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ").replace('`', "'")
}

fn truncate_with_notice(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let head_len = max_chars * 2 / 3;
    let tail_len = max_chars.saturating_sub(head_len);
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text.chars().skip(total - tail_len).collect();
    let skipped = total.saturating_sub(head_len + tail_len);
    format!("{head}\n...（内容过长，中间已省略 {skipped} 字）...\n{tail}")
}

fn escape_table(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

fn yn(v: bool) -> &'static str {
    if v { "开" } else { "关" }
}

fn format_datetime(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| ms.to_string())
}

fn format_date(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "未知日期".to_string())
}

fn format_hms(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.format("%H:%M:%S").to_string())
        .unwrap_or_else(|| ms.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{TaskMessage, ToolTraceEntry};

    #[test]
    fn redactor_masks_names_groups_paths_and_secrets_deterministically() {
        let projects = vec![Project {
            id: "p1".into(),
            name: "订单中心".into(),
            aliases: vec!["OMS".into()],
            path: "/Users/alice/work/oms-core".into(),
            notes: String::new(),
            created_at: 0,
            updated_at: 0,
        }];
        let mut r = Redactor::new(true, false);
        r.register_projects(&projects);
        r.register_self_name("林工");
        r.register_self_name("林工（架构）");
        r.register_conversation("cid_1", "group", "华东交付群");
        let a1 = r.register_person("张三");
        let a2 = r.register_person("张三丰");
        r.finalize();

        assert_eq!(a1, "用户A");
        assert_eq!(a2, "用户B");

        let sample = "@林工（架构） @林工 @张三丰 和 @张三 在华东交付群排查 /Users/alice/work/oms-core/src/a.rs，\
                      联系 a@test.com 手机 13812345678,13912345678,13712345678，库 mysql://root:pass@10.0.0.1/oms，key sk-1234567890abcdef";
        let masked = r.text(sample);
        assert!(!masked.contains("林工"));
        assert!(!masked.contains("张三"));
        assert!(!masked.contains("华东交付群"));
        assert!(!masked.contains("/Users/alice/work/oms-core"));
        assert!(!masked.contains("a@test.com"));
        assert!(!masked.contains("13812345678"));
        assert!(!masked.contains("13912345678"));
        assert!(!masked.contains("13712345678"));
        assert!(!masked.contains("mysql://"));
        assert!(!masked.contains("sk-1234567890abcdef"));
        // 本人多名称优先匹配为「我」，长名字优先匹配：张三丰 → 用户B，张三 → 用户A
        assert!(masked.contains("@我 @我 @用户B"));
        assert!(masked.contains("@用户A"));
        assert!(masked.contains("群聊_01"));
        assert!(masked.contains("<PROJECT_1>/src/a.rs"));
        assert!(masked.contains("<EMAIL>"));
        assert!(masked.contains("<PHONE>,<PHONE>,<PHONE>"));
        assert!(masked.contains("<CONN_URL>"));
        assert!(masked.contains("<SECRET>"));
        // redact_projects = false 时保留项目名
        assert_eq!(r.project_label("订单中心"), "订单中心");
    }

    #[test]
    fn redactor_single_pass_does_not_corrupt_generated_placeholders() {
        let projects = vec![Project {
            id: "p1".into(),
            name: "核心系统".into(),
            aliases: vec!["PROJECT".into()],
            path: "/Users/dev/work/core".into(),
            notes: String::new(),
            created_at: 0,
            updated_at: 0,
        }];
        let mut r = Redactor::new(true, true);
        r.register_projects(&projects);
        // 故意注册含 "用户" 的名称，验证单遍替换不会二次破坏先生成的「用户A」或「<PROJECT_1>」
        r.register_person("张三");
        r.register_person("用户");
        r.finalize();

        let out = r.text("张三在 /Users/dev/work/core 排查问题");
        assert_eq!(out, "用户A在 <PROJECT_1> 排查问题");
    }

    #[test]
    fn render_interleaves_messages_triage_ai_runs_draft_diff_and_my_reply() {
        let projects = vec![Project {
            id: "p1".into(),
            name: "OMS".into(),
            aliases: vec![],
            path: "/Users/dev/oms".into(),
            notes: String::new(),
            created_at: 0,
            updated_at: 0,
        }];
        let todo = Todo {
            id: "todo-1".into(),
            source: crate::chat::DEFAULT_DINGTALK_SOURCE_ID.into(),
            msg_key: "cid_g:10".into(),
            msg_id: "10".into(),
            cid: "cid_g".into(),
            conv_type: "group".into(),
            conv_title: "测试交付群".into(),
            sender_id: "201".into(),
            sender_name: "李四".into(),
            title: "订单导入 500 排查".into(),
            intent: "bug".into(),
            project_path: "/Users/dev/oms".into(),
            project_ids: vec!["p1".into()],
            routing_mode: "bound".into(),
            routing_reason: "命中绑定项目 OMS".into(),
            content: "@我 订单导入报 500".into(),
            images: vec![],
            msg_time: 1_700_000_010_000,
            trigger: "mention".into(),
            status: "done".into(),
            error: None,
            report_md: Some("根因在 import.rs:42".into()),
            reply_draft: Some("已确认是空指针，我改完草稿发给你".into()),
            sql_snippet: None,
            tool_trace: vec![],
            messages: vec![TaskMessage {
                id: "tm1".into(),
                task_id: "todo-1".into(),
                source: crate::chat::DEFAULT_DINGTALK_SOURCE_ID.into(),
                cid: "cid_g".into(),
                msg_id: "10".into(),
                msg_key: "cid_g:10".into(),
                sender_id: "201".into(),
                sender_name: "李四".into(),
                is_mine: false,
                content: "@我 订单导入报 500".into(),
                reply_body: "@我 订单导入报 500".into(),
                images: vec![],
                msg_time: 1_700_000_010_000,
                auto_merged: false,
            }],
            duration_ms: Some(2500),
            usage: None,
            usage_model: String::new(),
            created_at: 1_700_000_011_000,
            updated_at: 1_700_000_050_000,
            copied_at: Some(1_700_000_040_000),
            completed_at: Some(1_700_000_050_000),
            custom_prompt: String::new(),
            context_summary: String::new(),
            recent_context: String::new(),
        };
        let triage = TriageLogEntry {
            id: "tl1".into(),
            source: crate::chat::DEFAULT_DINGTALK_SOURCE_ID.into(),
            cid: "cid_g".into(),
            conv_type: "group".into(),
            conv_title: "测试交付群".into(),
            sender_id: "201".into(),
            sender_name: "李四".into(),
            msg_keys: vec!["cid_g:10".into()],
            first_msg_time: 1_700_000_010_000,
            last_msg_time: 1_700_000_010_000,
            content: "@我 订单导入报 500".into(),
            image_count: 0,
            mentions_me: true,
            mentions_all: false,
            quote_mid: None,
            trigger: "mention".into(),
            is_outbound_reply: false,
            stage: "ai_triage".into(),
            outcome: "create".into(),
            matched_rule: "ai_bound".into(),
            target_todo_id: Some("todo-1".into()),
            model: "deepseek-chat".into(),
            raw_response: r#"{"action":"create"}"#.into(),
            decision_json: r#"{"action":"create","intent":"bug"}"#.into(),
            duration_ms: 820,
            usage: None,
            created_at: 1_700_000_011_000,
        };
        let run = DetectionRunEntry {
            id: "dr1".into(),
            todo_id: "todo-1".into(),
            run_seq: 1,
            model: "deepseek-chat".into(),
            thinking: "default".into(),
            project_ids: vec!["p1".into()],
            project_names: vec!["OMS".into()],
            allow_expand: true,
            expanded: false,
            rounds: 3,
            finish_reason: Some("stop".into()),
            status: "ok".into(),
            duration_ms: 2500,
            usage: None,
            tool_trace: vec![ToolTraceEntry {
                tool: "search_code".into(),
                project: "OMS".into(),
                args: r#"{"query":"importOrder"}"#.into(),
                result_summary: "命中 1 处".into(),
            }],
            raw_output: "## 定位结论\n根因在 import.rs:42\n## 建议回复\nAI原版回复内容".into(),
            report_md: Some("根因在 import.rs:42".into()),
            ai_reply_draft: Some("AI原版回复内容".into()),
            sql_snippet: None,
            error: None,
            created_at: 1_700_000_020_000,
        };
        let messages = vec![
            ChatMessage {
                msg_ref: crate::chat::MsgRef::new(
                    crate::chat::DEFAULT_DINGTALK_SOURCE_ID,
                    "cid_g",
                    "10",
                ),
                sender_id: "201".into(),
                sender_name: "李四".into(),
                sender_is_bot: false,
                created_at: 1_700_000_010_000,
                text: "@我 订单导入报 500".into(),
                reply_body: "@我 订单导入报 500".into(),
                quote: None,
                images: vec![],
                mentions: crate::chat::Mentions {
                    me: true,
                    all: false,
                    others: false,
                },
                is_mine: false,
                is_system: false,
                merge_bucket: 0,
            },
            ChatMessage {
                msg_ref: crate::chat::MsgRef::new(
                    crate::chat::DEFAULT_DINGTALK_SOURCE_ID,
                    "cid_g",
                    "11",
                ),
                sender_id: "100".into(),
                sender_name: "我".into(),
                sender_is_bot: false,
                created_at: 1_700_000_060_000,
                text: "我实际发到钉钉的回复：先填 0 绕过".into(),
                reply_body: "我实际发到钉钉的回复：先填 0 绕过".into(),
                quote: None,
                images: vec![],
                mentions: crate::chat::Mentions::default(),
                is_mine: true,
                is_system: false,
                merge_bucket: 0,
            },
        ];

        let mut runs_map = HashMap::new();
        runs_map.insert("todo-1".to_string(), vec![run]);
        let bundle = AuditConversationBundle {
            source: crate::chat::DEFAULT_DINGTALK_SOURCE_ID.into(),
            platform_label: "钉钉".into(),
            snapshot_available: true,
            cid: "cid_g".into(),
            conv_type: "group".into(),
            title: "测试交付群".into(),
            other_uid: String::new(),
            bound_project_names: vec!["OMS".into()],
            bound_hint: String::new(),
            messages,
            todos: vec![todo],
            triage_logs: vec![triage],
            detection_runs: runs_map,
        };
        let settings = Settings::default();
        let model_settings = ModelSettings::default();
        let res = render_audit_markdown(
            &[bundle],
            &RenderAuditOptions {
                title: "DingTalkMate 复盘导出",
                days: Some(30),
                since_ms: 1_700_000_000_000,
                until_ms: 1_700_000_100_000,
                redact: true,
                redact_projects: false,
                include_bots: false,
                compact: false,
                snapshot_available: true,
                focus_todo_id: None,
                self_names: &[],
                participant_alias_groups: &[],
                settings: &settings,
                model_settings: &model_settings,
                model_config: None,
                all_projects: &projects,
            },
        );
        assert!(res.markdown.contains("群聊_01"));
        assert!(!res.markdown.contains("测试交付群"));
        assert!(!res.markdown.contains("李四"));
        assert!(res.markdown.contains("AI原版回复内容"));
        assert!(res.markdown.contains("应用内人工修改后的草稿"));
        assert!(res.markdown.contains("我实际发到钉钉的回复：先填 0 绕过"));
        assert!(res.markdown.contains("[AI 触发 / 分诊]"));
        assert!(res.markdown.contains("[AI 分析 #1]"));
        // 触发消息与 AI 块必须在我的钉钉回复之前
        let ai_pos = res.markdown.find("AI原版回复内容").unwrap();
        let my_reply_pos = res.markdown.find("我实际发到钉钉的回复").unwrap();
        assert!(ai_pos < my_reply_pos);
    }

    #[test]
    fn ignored_coalesced_todo_renders_after_triage_and_tool_trace_escapes_newlines() {
        let todo = Todo {
            id: "todo-ign".into(),
            source: crate::chat::DEFAULT_DINGTALK_SOURCE_ID.into(),
            msg_key: "cid_g:20".into(),
            msg_id: "20".into(),
            cid: "cid_g".into(),
            conv_type: "group".into(),
            conv_title: "测试群".into(),
            sender_id: "201".into(),
            sender_name: "王五".into(),
            title: "寒暄（已过滤）".into(),
            intent: "chitchat".into(),
            project_path: String::new(),
            project_ids: vec![],
            routing_mode: "bound".into(),
            routing_reason: "礼貌\n确认".into(),
            content: "收到\n谢谢".into(),
            images: vec![],
            msg_time: 1_700_000_010_000,
            trigger: "mention".into(),
            status: "ignored".into(),
            error: None,
            report_md: None,
            reply_draft: None,
            sql_snippet: None,
            tool_trace: vec![ToolTraceEntry {
                tool: "grep_code".into(),
                project: "OMS".into(),
                args: "{\"q\":\"a`b\nc\"}".into(),
                result_summary: "第一行\n第二行 `code`".into(),
            }],
            messages: vec![],
            duration_ms: None,
            usage: None,
            usage_model: String::new(),
            created_at: 1_700_000_012_000,
            updated_at: 1_700_000_012_000,
            copied_at: None,
            completed_at: None,
            custom_prompt: String::new(),
            context_summary: String::new(),
            recent_context: String::new(),
        };
        let triage = TriageLogEntry {
            id: "tl-ign".into(),
            source: crate::chat::DEFAULT_DINGTALK_SOURCE_ID.into(),
            cid: "cid_g".into(),
            conv_type: "group".into(),
            conv_title: "测试群".into(),
            sender_id: "201".into(),
            sender_name: "王五".into(),
            msg_keys: vec!["cid_g:20".into(), "cid_g:21".into()],
            first_msg_time: 1_700_000_010_000,
            last_msg_time: 1_700_000_011_000,
            content: "收到\n谢谢".into(),
            image_count: 0,
            mentions_me: true,
            mentions_all: false,
            quote_mid: None,
            trigger: "mention".into(),
            is_outbound_reply: false,
            stage: "ai_triage".into(),
            outcome: "ignore".into(),
            matched_rule: "ai_bound".into(),
            target_todo_id: Some("todo-ign".into()),
            model: "mock".into(),
            raw_response: String::new(),
            decision_json: r#"{"action":"ignore"}"#.into(),
            duration_ms: 120,
            usage: None,
            created_at: 1_700_000_012_000,
        };
        let messages = vec![
            ChatMessage {
                msg_ref: crate::chat::MsgRef::new(
                    crate::chat::DEFAULT_DINGTALK_SOURCE_ID,
                    "cid_g",
                    "20",
                ),
                sender_id: "201".into(),
                sender_name: "王五".into(),
                sender_is_bot: false,
                created_at: 1_700_000_010_000,
                text: "收到".into(),
                reply_body: "收到".into(),
                quote: None,
                images: vec![],
                mentions: crate::chat::Mentions {
                    me: true,
                    all: false,
                    others: false,
                },
                is_mine: false,
                is_system: false,
                merge_bucket: 0,
            },
            ChatMessage {
                msg_ref: crate::chat::MsgRef::new(
                    crate::chat::DEFAULT_DINGTALK_SOURCE_ID,
                    "cid_g",
                    "21",
                ),
                sender_id: "201".into(),
                sender_name: "王五".into(),
                sender_is_bot: false,
                created_at: 1_700_000_011_000,
                text: "谢谢".into(),
                reply_body: "谢谢".into(),
                quote: None,
                images: vec![],
                mentions: crate::chat::Mentions::default(),
                is_mine: false,
                is_system: false,
                merge_bucket: 0,
            },
        ];
        let bundle = AuditConversationBundle {
            source: crate::chat::DEFAULT_DINGTALK_SOURCE_ID.into(),
            platform_label: "钉钉".into(),
            snapshot_available: true,
            cid: "cid_g".into(),
            conv_type: "group".into(),
            title: "测试群".into(),
            other_uid: String::new(),
            bound_project_names: vec![],
            bound_hint: String::new(),
            messages,
            todos: vec![todo],
            triage_logs: vec![triage],
            detection_runs: HashMap::new(),
        };
        let settings = Settings::default();
        let model_settings = ModelSettings::default();
        let res = render_audit_markdown(
            &[bundle],
            &RenderAuditOptions {
                title: "合批过滤顺序校验",
                days: Some(1),
                since_ms: 1_700_000_000_000,
                until_ms: 1_700_000_100_000,
                redact: false,
                redact_projects: false,
                include_bots: false,
                compact: false,
                snapshot_available: true,
                focus_todo_id: None,
                self_names: &[],
                participant_alias_groups: &[],
                settings: &settings,
                model_settings: &model_settings,
                model_config: None,
                all_projects: &[],
            },
        );
        let msg2_pos = res.markdown.find("谢谢").unwrap();
        let triage_pos = res.markdown.find("[AI 触发 / 分诊]").unwrap();
        let todo_pos = res.markdown.find("[任务 #T1]").unwrap();
        assert!(msg2_pos < triage_pos && triage_pos < todo_pos);
        // 工具参数中的换行与反引号应被单行转义，不破坏引用块
        assert!(res.markdown.contains("`{\"q\":\"a'b c\"}` → 第一行 第二行 'code'"));
    }

    #[test]
    fn compact_audit_skips_idle_conversations_far_messages_and_dedups_json() {
        assert!(json_semantically_equal(
            "{\n  \"action\": \"ignore\",\n  \"intent\": \"chitchat\"\n}",
            "{\"intent\":\"chitchat\",\"action\":\"ignore\"}"
        ));
        assert!(!json_semantically_equal(
            "{\"action\":\"ignore\"}",
            "{\"action\":\"create\"}"
        ));

        let idle_bundle = AuditConversationBundle {
            source: crate::chat::DEFAULT_DINGTALK_SOURCE_ID.into(),
            platform_label: "钉钉".into(),
            snapshot_available: true,
            cid: "cid_idle".into(),
            conv_type: "single".into(),
            title: "纯闲聊同事".into(),
            other_uid: "999".into(),
            bound_project_names: vec![],
            bound_hint: String::new(),
            messages: vec![ChatMessage {
                msg_ref: crate::chat::MsgRef::new(
                    crate::chat::DEFAULT_DINGTALK_SOURCE_ID,
                    "cid_idle",
                    "1",
                ),
                sender_id: "999".into(),
                sender_name: "纯闲聊同事".into(),
                sender_is_bot: false,
                created_at: 1_700_000_010_000,
                text: "中午吃啥".into(),
                reply_body: "中午吃啥".into(),
                quote: None,
                images: vec![],
                mentions: crate::chat::Mentions::default(),
                is_mine: false,
                is_system: false,
                merge_bucket: 0,
            }],
            todos: vec![],
            triage_logs: vec![],
            detection_runs: HashMap::new(),
        };

        let active_bundle = AuditConversationBundle {
            source: crate::chat::DEFAULT_DINGTALK_SOURCE_ID.into(),
            platform_label: "钉钉".into(),
            snapshot_available: true,
            cid: "cid_active".into(),
            conv_type: "single".into(),
            title: "开发同事".into(),
            other_uid: "201".into(),
            bound_project_names: vec![],
            bound_hint: String::new(),
            messages: vec![
                ChatMessage {
                    msg_ref: crate::chat::MsgRef::new(
                        crate::chat::DEFAULT_DINGTALK_SOURCE_ID,
                        "cid_active",
                        "1",
                    ),
                    sender_id: "201".into(),
                    sender_name: "开发同事".into(),
                    sender_is_bot: false,
                    created_at: 1_700_000_000_000,
                    text: "早上好无关聊天".into(),
                    reply_body: "早上好无关聊天".into(),
                    quote: None,
                    images: vec![],
                    mentions: crate::chat::Mentions::default(),
                    is_mine: false,
                    is_system: false,
                    merge_bucket: 0,
                },
                ChatMessage {
                    msg_ref: crate::chat::MsgRef::new(
                        crate::chat::DEFAULT_DINGTALK_SOURCE_ID,
                        "cid_active",
                        "2",
                    ),
                    sender_id: "201".into(),
                    sender_name: "开发同事".into(),
                    sender_is_bot: false,
                    created_at: 1_700_007_200_000,
                    text: "接口 500 帮忙排查".into(),
                    reply_body: "接口 500 帮忙排查".into(),
                    quote: None,
                    images: vec![],
                    mentions: crate::chat::Mentions::default(),
                    is_mine: false,
                    is_system: false,
                    merge_bucket: 0,
                },
            ],
            todos: vec![],
            triage_logs: vec![TriageLogEntry {
                id: "tl1".into(),
                source: crate::chat::DEFAULT_DINGTALK_SOURCE_ID.into(),
                cid: "cid_active".into(),
                conv_type: "single".into(),
                conv_title: "开发同事".into(),
                sender_id: "201".into(),
                sender_name: "开发同事".into(),
                msg_keys: vec!["cid_active:2".into()],
                first_msg_time: 1_700_007_200_000,
                last_msg_time: 1_700_007_200_000,
                content: "接口 500 帮忙排查".into(),
                image_count: 0,
                mentions_me: false,
                mentions_all: false,
                quote_mid: None,
                trigger: "direct".into(),
                is_outbound_reply: false,
                stage: "ai_triage".into(),
                outcome: "ignore".into(),
                matched_rule: "ai_bound".into(),
                target_todo_id: None,
                model: "deepseek-flash".into(),
                raw_response: "{\n  \"action\": \"ignore\"\n}".into(),
                decision_json: "{\"action\":\"ignore\"}".into(),
                duration_ms: 500,
                usage: None,
                created_at: 1_700_007_201_000,
            }],
            detection_runs: HashMap::new(),
        };

        let settings = Settings::default();
        let model_settings = ModelSettings::default();
        let res = render_audit_markdown(
            &[idle_bundle, active_bundle],
            &RenderAuditOptions {
                title: "精简复盘测试",
                days: Some(7),
                since_ms: 1_700_000_000_000,
                until_ms: 1_700_010_000_000,
                redact: false,
                redact_projects: false,
                include_bots: false,
                compact: true,
                snapshot_available: true,
                focus_todo_id: None,
                self_names: &[],
                participant_alias_groups: &[],
                settings: &settings,
                model_settings: &model_settings,
                model_config: None,
                all_projects: &[],
            },
        );
        assert!(!res.markdown.contains("中午吃啥"), "应跳过无任务/分诊的闲聊会话正文");
        assert!(res.markdown.contains("精简复盘模式已跳过 1 个"));
        assert!(!res.markdown.contains("早上好无关聊天"), "应省略远于 15 分钟的无关消息");
        assert!(res.markdown.contains("接口 500 帮忙排查"));
        assert!(!res.markdown.contains("分诊原始返回"), "语义相同的 JSON 不应重复输出");
    }

    #[test]
    fn redactor_masks_json_secrets_email_before_names_pem_jwt_and_case_insensitive_paths() {
        let mut r = Redactor::new(true, true);
        r.register_self_name("alice");
        r.register_person("Bob");
        r.register_projects(&[Project {
            id: "p1".into(),
            name: "DemoProj".into(),
            aliases: vec![],
            path: r"D:\Work\DemoRepo".into(),
            notes: String::new(),
            created_at: 0,
            updated_at: 0,
        }]);
        r.finalize();

        // 运行期拼接伪造测试串，避免源码文本触发 GitHub Secret Scanning 假阳性告警
        let fake_ak = ["LTAI", "5tAbCdEfGhIjKlMnOpQr"].concat();
        let fake_rsa_pem = [
            "-----BEGIN ",
            "RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\n-----END ",
            "RSA PRIVATE KEY-----",
        ]
        .concat();
        let sample = format!(
            "{{\"password\": \"TopSecretPwd99\", \"api_key\": \"my_super_secret_key\", \"client_secret\": \"cs_123456\"}} \
             联系 alice@corp.example.com 或看 D:\\work\\demorepo\\src\\Main.java \
             Token: eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U \
             AK: {fake_ak} \
             {fake_rsa_pem}"
        );
        let out = r.text(&sample);
        assert!(!out.contains("TopSecretPwd99"), "JSON password 漏脱敏：{out}");
        assert!(!out.contains("my_super_secret_key"), "JSON api_key 漏脱敏：{out}");
        assert!(!out.contains("cs_123456"), "JSON client_secret 漏脱敏：{out}");
        assert!(!out.contains("corp.example.com"), "本人邮箱域名因替换顺序泄露：{out}");
        assert!(!out.contains("demorepo"), "Windows 大小写路径变体漏脱敏：{out}");
        assert!(!out.contains("eyJhbGciOiJIUzI1Ni"), "JWT 漏脱敏：{out}");
        assert!(!out.contains(&fake_ak), "阿里云 AK 漏脱敏：{out}");
        assert!(!out.contains("MIIEpAIBAAKCAQEA"), "PEM 私钥块漏脱敏：{out}");
        assert!(out.contains("<EMAIL>"));
        assert!(out.contains("<SECRET>"));
        assert!(out.contains("<PRIVATE_KEY>"));
    }

    #[test]
    fn redactor_blocks_c4_cjk_adjacent_leaks_and_h1_angle_brackets_and_patterns() {
        let mut r = Redactor::new(true, true);
        r.register_person("张三");
        r.register_conversation("g1", "group", "华东交付群");
        r.register_projects(&[Project {
            id: "p1".into(),
            name: "核心中台".into(),
            aliases: vec![],
            path: r"C:\Users\alice\work\core".into(),
            notes: String::new(),
            created_at: 0,
            updated_at: 0,
        }]);
        r.finalize();

        // 运行期拼接伪造密钥样例，确保完整测试覆盖且不触发 GitHub Secret Scanning 静态误报
        let fake_sk = ["sk-", "1234567890abcdef"].concat();
        let fake_ghp = ["ghp_", "secret1234567890"].concat();
        let fake_gemini = ["AIza", "SyD1234567890abcdefghijk12345678901"].concat();
        let fake_pat = ["github_pat_", "11ABCDEFGH0123456789abcdef"].concat();
        let fake_aws = ["ASIA", "IOSFODNN7EXAMPLE"].concat();
        let fake_unclosed_pem = [
            "-----BEGIN ",
            "PRIVATE KEY-----\nTRUNCATED_SECRET_KEY_MATERIAL_NO_END_LINE",
        ]
        .concat();

        // C4: 中文紧邻密钥、数据库连接串、HTTP 凭据、邮箱与口令
        let c4_sample = format!(
            "密钥{fake_sk}麻烦看下 \
             连mysql://root:SuperPass@10.0.0.1/oms报错 \
             仓库https://deploy:{fake_ghp}@git.corp.com/a.git \
             联系alice@corp.example.com处理 \
             配置password=SuperSecret123"
        );
        let c4_out = r.text(&c4_sample);
        assert!(!c4_out.contains(&fake_sk), "C4 sk- 漏脱敏：{c4_out}");
        assert!(!c4_out.contains("SuperPass"), "C4 mysql 密码漏脱敏：{c4_out}");
        assert!(!c4_out.contains(&fake_ghp), "C4 HTTP 凭据漏脱敏：{c4_out}");
        assert!(!c4_out.contains("alice@corp.example.com"), "C4 中文紧邻邮箱漏脱敏：{c4_out}");
        assert!(!c4_out.contains("SuperSecret123"), "C4 中文紧邻 password 漏脱敏：{c4_out}");

        // H1: 普通 `< ... >` 不得令中间的人名/群名免脱敏；覆盖前缀键、JSON 转义引号、未闭合 PEM、
        //     Gemini/GitHub PAT/AWS ASIA/+86 手机/IP/双反斜杠路径
        let h1_sample = format!(
            "if count < 10，张三在华东交付群确认 -> 完成\n\
             DB_PASSWORD=DbSecret999 SPRING_DATASOURCE_PASSWORD=SpringPwd888 dbPassword=\"CamelPwd 777\"\n\
             json: {{\\\"password\\\":\\\"EscapedJsonPwd666\\\"}}\n\
             Gemini: {fake_gemini}\n\
             PAT: {fake_pat}\n\
             AWS: {fake_aws} 手机+8613812345678 节点10.20.30.40\n\
             path: \"C:\\\\Users\\\\alice\\\\work\\\\core\\\\src\\\\app.rs\"\n\
             {fake_unclosed_pem}"
        );
        let h1_out = r.text(&h1_sample);
        assert!(!h1_out.contains("张三"), "H1 <...> 绕过人名脱敏：{h1_out}");
        assert!(!h1_out.contains("华东交付群"), "H1 <...> 绕过群名脱敏：{h1_out}");
        assert!(!h1_out.contains("DbSecret999"), "H1 DB_PASSWORD 漏脱敏：{h1_out}");
        assert!(!h1_out.contains("SpringPwd888"), "H1 SPRING_DATASOURCE_PASSWORD 漏脱敏：{h1_out}");
        assert!(!h1_out.contains("CamelPwd 777"), "H1 含空格引号密码漏脱敏：{h1_out}");
        assert!(!h1_out.contains("EscapedJsonPwd666"), "H1 JSON 转义引号密码漏脱敏：{h1_out}");
        assert!(!h1_out.contains(&fake_gemini), "H1 Gemini key 漏脱敏：{h1_out}");
        assert!(!h1_out.contains(&fake_pat), "H1 github_pat 漏脱敏：{h1_out}");
        assert!(!h1_out.contains(&fake_aws), "H1 AWS ASIA key 漏脱敏：{h1_out}");
        assert!(!h1_out.contains("13812345678"), "H1 +86 手机号漏脱敏：{h1_out}");
        assert!(!h1_out.contains("10.20.30.40"), "H1 IPv4 漏脱敏：{h1_out}");
        assert!(!h1_out.contains("alice"), "H1 JSON 双反斜杠路径漏脱敏：{h1_out}");
        assert!(
            !h1_out.contains("TRUNCATED_SECRET_KEY_MATERIAL"),
            "H1 未闭合 PEM 私钥漏脱敏：{h1_out}"
        );
    }

    #[test]
    fn home_re_preserves_chinese_prose_and_single_conv_respects_size_limit() {
        let mut r = Redactor::new(true, true);
        r.finalize();

        // Unix 路径在中英混排中不得吞噬中间正文
        let unix_prose = r.text("我在 /Users/alice 看了一下 /tmp/foo 和 /home/bob/src/app.rs");
        assert!(
            unix_prose.contains("看了一下 /tmp/foo"),
            "home_re 不得吞噬中英混排正文：{unix_prose}"
        );
        assert!(!unix_prose.contains("alice"), "{unix_prose}");
        assert!(!unix_prose.contains("bob"), "{unix_prose}");
        assert!(unix_prose.contains("<HOME>/src/app.rs"), "{unix_prose}");

        // Windows 含空格用户名应脱敏，同时不跨中文或盘符吞噬正文
        let win_space = r.text(r"路径 C:\Users\John Doe\work\a.rs 与 我在 C:\Users\alice 看了一下 D:\tmp\foo");
        assert!(!win_space.contains("John Doe"), "{win_space}");
        assert!(win_space.contains(r"<HOME>\work\a.rs"), "{win_space}");
        assert!(win_space.contains(r"看了一下 D:\tmp\foo"), "{win_space}");

        // 单会话大量消息/分析在受限 max_bytes 下必须在会话内部触发截断保护
        let mut msgs = Vec::new();
        for i in 0..40 {
            let body = format!("第 {i} 条长消息：{}", "日志内容".repeat(40));
            msgs.push(ChatMessage {
                msg_ref: crate::chat::MsgRef::new("dingtalk:main", "c_big", format!("m{i}")),
                sender_id: "u1".into(),
                sender_name: "张三".into(),
                is_mine: false,
                is_system: false,
                sender_is_bot: false,
                created_at: 1_700_000_000_000 + (i as i64) * 1000,
                reply_body: body.clone(),
                text: body,
                images: vec![],
                mentions: Default::default(),
                quote: None,
                merge_bucket: 0,
            });
        }
        let bundle = AuditConversationBundle {
            source: "dingtalk:main".into(),
            platform_label: "钉钉".into(),
            snapshot_available: true,
            cid: "c_big".into(),
            conv_type: "group".into(),
            title: "大群".into(),
            other_uid: String::new(),
            bound_project_names: vec![],
            bound_hint: String::new(),
            messages: msgs,
            todos: vec![],
            triage_logs: vec![],
            detection_runs: HashMap::new(),
        };
        let settings = Settings::default();
        let model_settings = ModelSettings::default();
        let opts = RenderAuditOptions {
            title: "体积截断测试",
            days: Some(1),
            since_ms: 1_700_000_000_000,
            until_ms: 1_700_000_060_000,
            redact: true,
            redact_projects: true,
            include_bots: false,
            compact: false,
            snapshot_available: true,
            focus_todo_id: None,
            self_names: &[],
            participant_alias_groups: &[],
            settings: &settings,
            model_settings: &model_settings,
            model_config: None,
            all_projects: &[],
        };
        let res = render_audit_markdown_with_limit(&[bundle], &opts, 2048);
        assert!(
            res.markdown.contains("导出内容达到单次体积上限"),
            "单会话超限时必须在内部截断并附带提示"
        );
        assert!(
            res.markdown.len() < 6000,
            "单会话内部截断后体积应受控，实际 {} 字节",
            res.markdown.len()
        );

        // L1：当单会话原始消息超过 MAX_MESSAGES_PER_CONV_AUDIT（5000）条截断早期消息时，
        // 锚定到被省略早期消息的分诊流水不得静默丢失，应自动转为 orphan 区块输出。
        let total = MAX_MESSAGES_PER_CONV_AUDIT + 5;
        let mut many_msgs = Vec::with_capacity(total);
        for i in 0..total {
            let body = format!("m{i}");
            many_msgs.push(ChatMessage {
                msg_ref: crate::chat::MsgRef::new("dingtalk:main", "c_over", format!("msg_{i}")),
                sender_id: "u1".into(),
                sender_name: "张三".into(),
                is_mine: false,
                is_system: false,
                sender_is_bot: false,
                created_at: 1_700_000_000_000 + (i as i64) * 1000,
                reply_body: body.clone(),
                text: body,
                images: vec![],
                mentions: Default::default(),
                quote: None,
                merge_bucket: 0,
            });
        }
        let early_key = many_msgs[0].msg_ref.display_key();
        let early_log = TriageLogEntry {
            id: "tl_early".into(),
            source: "dingtalk:main".into(),
            cid: "c_over".into(),
            conv_type: "group".into(),
            conv_title: "超长群".into(),
            sender_id: "u1".into(),
            sender_name: "张三".into(),
            msg_keys: vec![early_key],
            content: "早期被截断消息上的关键分诊".into(),
            image_count: 0,
            mentions_me: true,
            mentions_all: false,
            quote_mid: None,
            first_msg_time: 1_700_000_000_000,
            last_msg_time: 1_700_000_000_000,
            trigger: "mention".into(),
            is_outbound_reply: false,
            stage: "ai_triage".into(),
            outcome: "skip".into(),
            matched_rule: "early_anchor_preserved".into(),
            target_todo_id: None,
            model: "test-model".into(),
            raw_response: String::new(),
            decision_json: String::new(),
            duration_ms: 12,
            usage: None,
            created_at: 1_700_000_000_000,
        };
        let over_bundle = AuditConversationBundle {
            source: "dingtalk:main".into(),
            platform_label: "钉钉".into(),
            snapshot_available: true,
            cid: "c_over".into(),
            conv_type: "group".into(),
            title: "超长群".into(),
            other_uid: String::new(),
            bound_project_names: vec![],
            bound_hint: String::new(),
            messages: many_msgs,
            todos: vec![],
            triage_logs: vec![early_log],
            detection_runs: HashMap::new(),
        };
        let over_res = render_audit_markdown(&[over_bundle], &opts);
        assert!(
            over_res.markdown.contains("early_anchor_preserved"),
            "L1：被截断早期消息关联的分诊流水必须降级为 orphan 输出，不得静默消失"
        );
    }
}
