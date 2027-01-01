//! 应用自身的 SQLite 存储（v2 多源干净 Schema）：
//! 设置、元数据、项目资产库、多数据源会话缓存、群/人多对多关联、待办与时间线、诊断审计日志及推送源短保留缓存 `inbox_messages`。

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    sync::Arc,
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use uuid::Uuid;

use crate::{
    chat::{
        ChatConversation, ChatMessage, ConvKind, DEFAULT_DINGTALK_SOURCE_ID, Mentions, MsgRef,
        QuoteRef, SourceConvActivity, SourceStats,
    },
    clock::{Clock, SystemClock},
    error::{CoreError, Result},
    model::{
        AuditStats, Binding, BindingInput, ConversationInfo, DetectionRunEntry,
        GROUP_TRIGGER_MODES, ModelConfig, ModelSettings, NewTodo, Project, ProjectInput, Settings,
        TaskMessage, Todo, TokenUsage, ToolTraceEntry, TriageLogEntry,
    },
};

pub const SCHEMA_VERSION: &str = "2";
const SCHEMA_VERSION_NUM: u32 = 2;
/// 推送型数据源默认本地消息缓存保留期（2 小时，覆盖 60 分钟上下文与合批/回补余量）。
pub const INBOX_DEFAULT_RETENTION_MS: i64 = 2 * 60 * 60 * 1000;
/// 已结算（跳过/过滤/外发拦截）消息持久化去重表默认保留期（7 天）。
pub const SETTLED_DEFAULT_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// 在锁外批量统计本地图片路径的文件字节数（不存在、目录或空文件记为 0），
/// 保证 `AppStore` 持锁期间只做纯 SQLite 与内存比对，绝不跨磁盘 I/O 阻塞并发 RPC。
pub fn stat_image_paths<'a>(paths: impl IntoIterator<Item = &'a str>) -> HashMap<String, u64> {
    let mut sizes = HashMap::new();
    for raw in paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() || sizes.contains_key(trimmed) {
            continue;
        }
        let len = fs::metadata(trimmed)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .unwrap_or(0);
        sizes.insert(trimmed.to_string(), len);
    }
    sizes
}

fn image_slice_quality_with_sizes(paths: &[String], sizes: &HashMap<String, u64>) -> (usize, u64) {
    let mut valid = 0usize;
    let mut bytes = 0u64;
    let mut seen: HashSet<&str> = HashSet::new();
    for p in paths {
        let trimmed = p.trim();
        if trimmed.is_empty() || !seen.insert(trimmed) {
            continue;
        }
        let len = sizes.get(trimmed).copied().unwrap_or(0);
        if len > 0 {
            valid += 1;
            bytes = bytes.saturating_add(len);
        }
    }
    (valid, bytes)
}

fn should_upgrade_images_with_sizes(
    old: &[String],
    new: &[String],
    sizes: &HashMap<String, u64>,
) -> bool {
    if new.is_empty() || old == new {
        return false;
    }
    let (new_valid, new_bytes) = image_slice_quality_with_sizes(new, sizes);
    // 无论 old 是否为空，新路径列表必须至少包含 1 个有效非空本地文件，杜绝写入死链/无效路径
    if new_valid == 0 {
        return false;
    }
    if old.is_empty() {
        return true;
    }
    let (old_valid, old_bytes) = image_slice_quality_with_sizes(old, sizes);
    if new_valid > old_valid {
        return true;
    }
    new_valid == old_valid && new_bytes > old_bytes
}

/// 单条消息在库中的图片存储快照：拆分「消息自身路径」与「需参与锁外 stat 的全量关联路径」，
/// 避免把合批兄弟消息的图片混入单条消息比对或 `latest_images_for` 过滤。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredImageState {
    /// 单条消息自身已存路径（优先 `task_messages.images_json`，无明细行时退回 `todos.images_json`）。
    pub msg_images: Vec<String>,
    /// 锁外 `stat_image_paths` 需预检的全部相关路径（含单条消息与所属 `todos.images_json`）。
    pub all_paths: Vec<String>,
    /// 直接对应的 `todos.images_json` 是否滞后于 `task_messages`（缺少 `msg_images` 中任意路径）。
    pub todo_out_of_sync: bool,
}

#[derive(Debug, Default, Clone)]
pub struct ImageSyncBatchResult {
    pub changed: usize,
    /// 因首次补齐图片而从 `detecting` 重置为 `pending` 的任务 ID，调用方需立即取消其旧的在途检测。
    pub requeued_detecting_todo_ids: Vec<String>,
}

fn parse_clean_images_json(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let list: Vec<String> = serde_json::from_str(raw).unwrap_or_default();
    for p in list {
        let t = p.trim();
        if !t.is_empty() && !out.iter().any(|x| x == t) {
            out.push(t.to_string());
        }
    }
    out
}

fn merge_replaced_images(
    existing: &[String],
    old_msg: &[String],
    new_msg: &[String],
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push_unique = |p: &str| {
        if !p.is_empty() && !out.iter().any(|x| x == p) {
            out.push(p.to_string());
        }
    };
    if old_msg.is_empty() {
        for p in existing {
            push_unique(p);
        }
        for p in new_msg {
            push_unique(p);
        }
        return out;
    }
    let mut inserted_new = false;
    for p in existing {
        if old_msg.iter().any(|o| o == p) {
            if !inserted_new {
                for n in new_msg {
                    push_unique(n);
                }
                inserted_new = true;
            }
        } else {
            push_unique(p);
        }
    }
    if !inserted_new {
        for n in new_msg {
            push_unique(n);
        }
    }
    out
}

const SCHEMA_V2: &str = r#"
CREATE TABLE IF NOT EXISTS settings (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS projects (
  id           TEXT PRIMARY KEY,
  name         TEXT NOT NULL,
  aliases_json TEXT NOT NULL DEFAULT '[]',
  path         TEXT NOT NULL,
  notes        TEXT NOT NULL DEFAULT '',
  created_at   INTEGER NOT NULL,
  updated_at   INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS bindings (
  id           TEXT PRIMARY KEY,
  source       TEXT NOT NULL DEFAULT 'dingtalk:main',
  kind         TEXT NOT NULL CHECK (kind IN ('group','direct')),
  target_id    TEXT NOT NULL,
  target_name  TEXT NOT NULL DEFAULT '',
  trigger_mode TEXT NOT NULL DEFAULT 'mention',
  hint         TEXT NOT NULL DEFAULT '',
  enabled      INTEGER NOT NULL DEFAULT 1,
  created_at   INTEGER NOT NULL,
  updated_at   INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS binding_projects (
  binding_id TEXT NOT NULL REFERENCES bindings(id) ON DELETE CASCADE,
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  source     TEXT NOT NULL DEFAULT 'manual',
  PRIMARY KEY (binding_id, project_id)
);

CREATE TABLE IF NOT EXISTS conversations (
  source       TEXT NOT NULL DEFAULT 'dingtalk:main',
  cid          TEXT NOT NULL,
  type         TEXT NOT NULL,
  title        TEXT NOT NULL DEFAULT '',
  nick_name    TEXT NOT NULL DEFAULT '',
  other_uid    TEXT NOT NULL DEFAULT '',
  member_count INTEGER NOT NULL DEFAULT 0,
  last_modify  INTEGER NOT NULL DEFAULT 0,
  updated_at   INTEGER NOT NULL,
  PRIMARY KEY (source, cid)
);

CREATE TABLE IF NOT EXISTS todos (
  id               TEXT PRIMARY KEY,
  source           TEXT NOT NULL DEFAULT 'dingtalk:main',
  msg_key          TEXT NOT NULL,
  msg_id           TEXT NOT NULL,
  cid              TEXT NOT NULL,
  conv_type        TEXT NOT NULL,
  conv_title       TEXT NOT NULL DEFAULT '',
  sender_id        TEXT NOT NULL,
  sender_name      TEXT NOT NULL DEFAULT '',
  project_path     TEXT NOT NULL DEFAULT '',
  content          TEXT NOT NULL,
  msg_time         INTEGER NOT NULL,
  trigger          TEXT NOT NULL DEFAULT 'mention',
  status           TEXT NOT NULL DEFAULT 'pending',
  error            TEXT,
  report_md        TEXT,
  reply_draft      TEXT,
  dsh_duration_ms  INTEGER,
  created_at       INTEGER NOT NULL,
  updated_at       INTEGER NOT NULL,
  copied_at        INTEGER,
  completed_at     INTEGER,
  custom_prompt    TEXT NOT NULL DEFAULT '',
  title            TEXT NOT NULL DEFAULT '',
  intent           TEXT NOT NULL DEFAULT 'general',
  project_ids_json TEXT NOT NULL DEFAULT '[]',
  routing_mode     TEXT NOT NULL DEFAULT 'bound',
  routing_reason   TEXT NOT NULL DEFAULT '',
  sql_snippet      TEXT,
  tool_trace_json  TEXT NOT NULL DEFAULT '[]',
  context_summary  TEXT NOT NULL DEFAULT '',
  recent_context   TEXT NOT NULL DEFAULT '',
  status_version   INTEGER NOT NULL DEFAULT 0,
  images_json      TEXT NOT NULL DEFAULT '[]',
  usage_json       TEXT,
  usage_model      TEXT NOT NULL DEFAULT '',
  UNIQUE(source, cid, msg_id)
);

CREATE TABLE IF NOT EXISTS task_messages (
  id          TEXT PRIMARY KEY,
  task_id     TEXT NOT NULL REFERENCES todos(id) ON DELETE CASCADE,
  source      TEXT NOT NULL DEFAULT 'dingtalk:main',
  cid         TEXT NOT NULL,
  msg_id      TEXT NOT NULL,
  msg_key     TEXT NOT NULL,
  sender_id   TEXT NOT NULL DEFAULT '',
  sender_name TEXT NOT NULL DEFAULT '',
  is_mine     INTEGER NOT NULL DEFAULT 0,
  content     TEXT NOT NULL,
  reply_body  TEXT NOT NULL DEFAULT '',
  msg_time    INTEGER NOT NULL,
  auto_merged INTEGER NOT NULL DEFAULT 0,
  images_json TEXT NOT NULL DEFAULT '[]',
  UNIQUE(source, cid, msg_id)
);

CREATE TABLE IF NOT EXISTS triage_logs (
  id                TEXT PRIMARY KEY,
  source            TEXT NOT NULL DEFAULT 'dingtalk:main',
  cid               TEXT NOT NULL,
  conv_type         TEXT NOT NULL DEFAULT '',
  conv_title        TEXT NOT NULL DEFAULT '',
  sender_id         TEXT NOT NULL DEFAULT '',
  sender_name       TEXT NOT NULL DEFAULT '',
  msg_keys_json     TEXT NOT NULL DEFAULT '[]',
  first_msg_time    INTEGER NOT NULL,
  last_msg_time     INTEGER NOT NULL,
  content           TEXT NOT NULL DEFAULT '',
  image_count       INTEGER NOT NULL DEFAULT 0,
  mentions_me       INTEGER NOT NULL DEFAULT 0,
  mentions_all      INTEGER NOT NULL DEFAULT 0,
  quote_mid         TEXT,
  trigger           TEXT NOT NULL DEFAULT '',
  is_outbound_reply INTEGER NOT NULL DEFAULT 0,
  stage             TEXT NOT NULL DEFAULT '',
  outcome           TEXT NOT NULL DEFAULT '',
  matched_rule      TEXT NOT NULL DEFAULT '',
  target_todo_id    TEXT,
  model             TEXT NOT NULL DEFAULT '',
  raw_response      TEXT NOT NULL DEFAULT '',
  decision_json     TEXT NOT NULL DEFAULT '',
  duration_ms       INTEGER NOT NULL DEFAULT 0,
  usage_json        TEXT,
  created_at        INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS detection_runs (
  id                 TEXT PRIMARY KEY,
  todo_id            TEXT NOT NULL,
  run_seq            INTEGER NOT NULL DEFAULT 1,
  model              TEXT NOT NULL DEFAULT '',
  thinking           TEXT NOT NULL DEFAULT '',
  project_ids_json   TEXT NOT NULL DEFAULT '[]',
  project_names_json TEXT NOT NULL DEFAULT '[]',
  allow_expand       INTEGER NOT NULL DEFAULT 0,
  expanded           INTEGER NOT NULL DEFAULT 0,
  rounds             INTEGER NOT NULL DEFAULT 0,
  finish_reason      TEXT,
  status             TEXT NOT NULL DEFAULT 'ok',
  duration_ms        INTEGER NOT NULL DEFAULT 0,
  usage_json         TEXT,
  tool_trace_json    TEXT NOT NULL DEFAULT '[]',
  raw_output         TEXT NOT NULL DEFAULT '',
  report_md          TEXT,
  ai_reply_draft     TEXT,
  sql_snippet        TEXT,
  error              TEXT,
  created_at         INTEGER NOT NULL
);

-- 仅推送型数据源（微信桥接 / Webhook / 未来模拟器）使用的短保留本地缓存表；钉钉本机快照源绝不写入。
CREATE TABLE IF NOT EXISTS inbox_messages (
  source         TEXT NOT NULL,
  conv_id        TEXT NOT NULL,
  msg_id         TEXT NOT NULL,
  conv_type      TEXT NOT NULL,
  conv_title     TEXT NOT NULL DEFAULT '',
  peer_id        TEXT NOT NULL DEFAULT '',
  sender_id      TEXT NOT NULL,
  sender_name    TEXT NOT NULL DEFAULT '',
  sender_is_bot  INTEGER NOT NULL DEFAULT 0,
  created_at     INTEGER NOT NULL,
  text           TEXT NOT NULL DEFAULT '',
  reply_body     TEXT NOT NULL DEFAULT '',
  quote_json     TEXT,
  images_json    TEXT NOT NULL DEFAULT '[]',
  mentions_json  TEXT NOT NULL DEFAULT '{}',
  is_mine        INTEGER NOT NULL DEFAULT 0,
  is_system      INTEGER NOT NULL DEFAULT 0,
  merge_bucket   INTEGER NOT NULL DEFAULT 0,
  recalled       INTEGER NOT NULL DEFAULT 0,
  received_at    INTEGER NOT NULL,
  PRIMARY KEY (source, conv_id, msg_id)
);

-- 已结算（冷却/外发拦截/跳过且未建任务）消息的持久化去重表，避免重启或批内中断后重复分诊或绕过冷却。
CREATE TABLE IF NOT EXISTS settled_messages (
  source     TEXT NOT NULL,
  conv_id    TEXT NOT NULL,
  msg_id     TEXT NOT NULL,
  settled_at INTEGER NOT NULL,
  PRIMARY KEY (source, conv_id, msg_id)
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_bindings_unique_target ON bindings(source, kind, target_id);
CREATE INDEX IF NOT EXISTS idx_bindings_source_target ON bindings(source, kind, target_id);
CREATE INDEX IF NOT EXISTS idx_todos_status ON todos(status, created_at);
CREATE INDEX IF NOT EXISTS idx_todos_status_updated ON todos(status, updated_at ASC);
CREATE INDEX IF NOT EXISTS idx_todos_updated ON todos(updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_todos_created ON todos(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_todos_source_cid ON todos(source, cid, status);
CREATE INDEX IF NOT EXISTS idx_todos_source_cid_status_updated ON todos(source, cid, status, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_task_messages_task ON task_messages(task_id, msg_time ASC);
CREATE INDEX IF NOT EXISTS idx_triage_logs_source_cid_time ON triage_logs(source, cid, first_msg_time ASC);
CREATE INDEX IF NOT EXISTS idx_triage_logs_todo ON triage_logs(target_todo_id);
CREATE INDEX IF NOT EXISTS idx_triage_logs_created ON triage_logs(created_at);
CREATE UNIQUE INDEX IF NOT EXISTS idx_detection_runs_todo_seq ON detection_runs(todo_id, run_seq);
CREATE INDEX IF NOT EXISTS idx_detection_runs_todo ON detection_runs(todo_id, run_seq ASC);
CREATE INDEX IF NOT EXISTS idx_detection_runs_created ON detection_runs(created_at);
CREATE INDEX IF NOT EXISTS idx_inbox_source_time ON inbox_messages(source, created_at ASC);
CREATE INDEX IF NOT EXISTS idx_inbox_conv_time ON inbox_messages(source, conv_id, created_at ASC);
CREATE INDEX IF NOT EXISTS idx_inbox_received ON inbox_messages(source, received_at ASC);
CREATE INDEX IF NOT EXISTS idx_settled_messages_at ON settled_messages(settled_at ASC);
"#;

const TODO_COLS: &str = "id, source, msg_key, msg_id, cid, conv_type, conv_title, sender_id, sender_name, \
                          project_path, content, msg_time, trigger, status, error, report_md, reply_draft, \
                          dsh_duration_ms, created_at, updated_at, copied_at, completed_at, custom_prompt, \
                          title, intent, project_ids_json, routing_mode, routing_reason, sql_snippet, \
                          tool_trace_json, context_summary, images_json, usage_json, usage_model, recent_context";

fn table_exists(conn: &Connection, table: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1",
            params![table],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .is_some())
}

fn read_schema_version(conn: &Connection) -> Result<Option<String>> {
    if !table_exists(conn, "meta")? {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |row| row.get(0),
        )
        .optional()?)
}

enum DbSchemaCheck {
    Current,
    EmptyOrNew,
    LegacyV1,
}

fn check_db_schema(path: &Path) -> Result<DbSchemaCheck> {
    if !path.exists() {
        return Ok(DbSchemaCheck::EmptyOrNew);
    }
    let meta = fs::metadata(path)?;
    if meta.len() == 0 {
        return Ok(DbSchemaCheck::EmptyOrNew);
    }
    let conn = Connection::open(path)?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
    let has_any_table = table_exists(&conn, "todos")?
        || table_exists(&conn, "rules")?
        || table_exists(&conn, "projects")?
        || table_exists(&conn, "settings")?
        || table_exists(&conn, "meta")?;
    if !has_any_table {
        return Ok(DbSchemaCheck::EmptyOrNew);
    }
    if let Some(raw) = read_schema_version(&conn)? {
        let trimmed = raw.trim();
        let parsed = trimmed.parse::<u32>().map_err(|_| {
            CoreError::msg(format!(
                "无法识别数据库 schema_version=\"{trimmed}\"，为防止误清空数据已拒绝打开"
            ))
        })?;
        if parsed > SCHEMA_VERSION_NUM {
            return Err(CoreError::msg(format!(
                "数据库版本（v{parsed}）高于当前程序支持的 v{SCHEMA_VERSION_NUM}，请升级应用后再打开，已拒绝降级覆写"
            )));
        }
        if parsed == SCHEMA_VERSION_NUM {
            return Ok(DbSchemaCheck::Current);
        }
    }
    // 确认为旧版 v1（无 schema_version 或版本 < 2）：先强制校验 WAL checkpoint 完整落盘再关闭
    let (busy, log, checkpointed): (i64, i64, i64) = conn.query_row(
        "PRAGMA wal_checkpoint(TRUNCATE)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if busy != 0 || checkpointed != log {
        return Err(CoreError::msg(format!(
            "旧版数据库仍有并发连接占用（WAL checkpoint 未完成：busy={busy}, log={log}, checkpointed={checkpointed}），请关闭其他实例后重试"
        )));
    }
    drop(conn);
    Ok(DbSchemaCheck::LegacyV1)
}

fn set_private_db_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::Permissions::from_mode(0o600);
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let target = append_file_suffix(path, suffix);
            if target.exists() {
                let _ = fs::set_permissions(&target, mode.clone());
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn acquire_migration_lock(path: &Path) -> Result<fs::File> {
    let lock_path = append_file_suffix(path, ".migrate.lock");
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let f = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&lock_path)?;
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
            f
        }
        #[cfg(not(unix))]
        {
            fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&lock_path)?
        }
    };
    file.lock()
        .map_err(|e| CoreError::msg(format!("获取数据库初始化文件锁失败：{e}")))?;
    Ok(file)
}

fn index_exists(conn: &Connection, index_name: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1",
            params![index_name],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .is_some())
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM pragma_table_info(?1) WHERE lower(name) = lower(?2) LIMIT 1",
            params![table, column],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .is_some())
}

fn ensure_v2_extensions(conn: &Connection) -> Result<()> {
    let needs_settled = !table_exists(conn, "settled_messages")?;
    let needs_todos_idx = !index_exists(conn, "idx_todos_updated")?;
    let needs_bindings_uniq = !index_exists(conn, "idx_bindings_unique_target")?;
    let needs_runs_uniq = !index_exists(conn, "idx_detection_runs_todo_seq")?;
    let needs_conv_nick = !column_exists(conn, "conversations", "nick_name")?;
    let needs_todo_recent_ctx = !column_exists(conn, "todos", "recent_context")?;
    let needs_binding_trigger_mode = !column_exists(conn, "bindings", "trigger_mode")?;
    if !needs_settled
        && !needs_todos_idx
        && !needs_bindings_uniq
        && !needs_runs_uniq
        && !needs_conv_nick
        && !needs_todo_recent_ctx
        && !needs_binding_trigger_mode
    {
        return Ok(());
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    if needs_conv_nick {
        // 补齐 nick_name 列并清理历史数据源指纹，确保升级后的首次轮询能静默回填已有单聊昵称/花名
        tx.execute_batch(
            "ALTER TABLE conversations ADD COLUMN nick_name TEXT NOT NULL DEFAULT '';
             DELETE FROM meta WHERE key LIKE 'source_fingerprint:%';",
        )?;
    }
    if needs_todo_recent_ctx {
        tx.execute_batch(
            "ALTER TABLE todos ADD COLUMN recent_context TEXT NOT NULL DEFAULT '';",
        )?;
    }
    if needs_binding_trigger_mode {
        tx.execute_batch(
            "ALTER TABLE bindings ADD COLUMN trigger_mode TEXT NOT NULL DEFAULT 'mention';",
        )?;
    }
    if needs_settled {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS settled_messages (
               source     TEXT NOT NULL,
               conv_id    TEXT NOT NULL,
               msg_id     TEXT NOT NULL,
               settled_at INTEGER NOT NULL,
               PRIMARY KEY (source, conv_id, msg_id)
             );
             CREATE INDEX IF NOT EXISTS idx_settled_messages_at ON settled_messages(settled_at ASC);",
        )?;
    }
    if needs_todos_idx {
        tx.execute_batch("CREATE INDEX IF NOT EXISTS idx_todos_updated ON todos(updated_at DESC);")?;
    }
    if needs_bindings_uniq {
        // 先收敛历史可能存在的重复 (source, kind, target_id) 行（保留最新 updated_at），再建唯一索引
        tx.execute_batch(
            "DELETE FROM bindings WHERE rowid NOT IN (
               SELECT keep_rowid FROM (
                 SELECT rowid AS keep_rowid,
                        ROW_NUMBER() OVER (PARTITION BY source, kind, target_id ORDER BY updated_at DESC, rowid DESC) AS rn
                 FROM bindings
               ) WHERE rn = 1
             );
             CREATE UNIQUE INDEX IF NOT EXISTS idx_bindings_unique_target ON bindings(source, kind, target_id);",
        )?;
    }
    if needs_runs_uniq {
        tx.execute_batch(
            "DELETE FROM detection_runs WHERE rowid NOT IN (
               SELECT MAX(rowid) FROM detection_runs GROUP BY todo_id, run_seq
             );
             CREATE UNIQUE INDEX IF NOT EXISTS idx_detection_runs_todo_seq ON detection_runs(todo_id, run_seq);",
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn append_file_suffix(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    os.into()
}

fn backup_legacy_db(path: &Path, now_ms: i64) -> Result<()> {
    let default_bak = append_file_suffix(path, ".v1.bak");
    let bak_base = if default_bak.exists() {
        append_file_suffix(path, &format!(".v1.{now_ms}.bak"))
    } else {
        default_bak
    };
    fs::rename(path, &bak_base)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = append_file_suffix(path, suffix);
        if sidecar.exists() {
            fs::rename(&sidecar, append_file_suffix(&bak_base, suffix))?;
        }
    }
    Ok(())
}

fn row_to_todo(row: &Row<'_>) -> rusqlite::Result<Todo> {
    let content: String = row.get(10)?;
    let raw_title: String = row.get(23)?;
    let title = if raw_title.trim().is_empty() {
        content.chars().take(36).collect()
    } else {
        raw_title
    };
    let project_ids_json: String = row.get(25)?;
    let tool_trace_json: String = row.get(29)?;
    Ok(Todo {
        id: row.get(0)?,
        source: row.get(1)?,
        msg_key: row.get(2)?,
        msg_id: row.get(3)?,
        cid: row.get(4)?,
        conv_type: row.get(5)?,
        conv_title: row.get(6)?,
        sender_id: row.get(7)?,
        sender_name: row.get(8)?,
        project_path: row.get(9)?,
        content,
        msg_time: row.get(11)?,
        trigger: row.get(12)?,
        status: row.get(13)?,
        error: row.get(14)?,
        report_md: row.get(15)?,
        reply_draft: row.get(16)?,
        duration_ms: row.get(17)?,
        created_at: row.get(18)?,
        updated_at: row.get(19)?,
        copied_at: row.get(20)?,
        completed_at: row.get(21)?,
        custom_prompt: row.get(22)?,
        title,
        intent: row.get(24)?,
        project_ids: serde_json::from_str(&project_ids_json).unwrap_or_default(),
        routing_mode: row.get(26)?,
        routing_reason: row.get(27)?,
        sql_snippet: row.get(28)?,
        tool_trace: serde_json::from_str(&tool_trace_json).unwrap_or_default(),
        context_summary: row.get(30)?,
        images: row
            .get::<_, String>(31)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default(),
        usage: row
            .get::<_, Option<String>>(32)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<TokenUsage>(&s).ok())
            .filter(|u| u.is_positive()),
        usage_model: row.get::<_, String>(33).unwrap_or_default(),
        recent_context: row.get::<_, String>(34).unwrap_or_default(),
        messages: Vec::new(),
    })
}

fn row_to_project(row: &Row<'_>) -> rusqlite::Result<Project> {
    let aliases_json: String = row.get(2)?;
    Ok(Project {
        id: row.get(0)?,
        name: row.get(1)?,
        aliases: serde_json::from_str(&aliases_json).unwrap_or_default(),
        path: row.get(3)?,
        notes: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
    })
}

fn row_to_task_message(row: &Row<'_>) -> rusqlite::Result<TaskMessage> {
    let images_json: String = row.get(13)?;
    Ok(TaskMessage {
        id: row.get(0)?,
        task_id: row.get(1)?,
        source: row.get(2)?,
        cid: row.get(3)?,
        msg_id: row.get(4)?,
        msg_key: row.get(5)?,
        sender_id: row.get(6)?,
        sender_name: row.get(7)?,
        is_mine: row.get::<_, i64>(8)? != 0,
        content: row.get(9)?,
        reply_body: row.get(10)?,
        msg_time: row.get(11)?,
        auto_merged: row.get::<_, i64>(12)? != 0,
        images: serde_json::from_str(&images_json).unwrap_or_default(),
    })
}

/// 新建任务时，作为「我方主动发起」前文并入任务时间线的消息。
#[derive(Debug, Clone, PartialEq)]
pub struct PrecedingMessage {
    pub msg_ref: MsgRef,
    pub sender_id: String,
    pub sender_name: String,
    pub content: String,
    pub reply_body: String,
    pub msg_time: i64,
    pub images: Vec<String>,
}

/// 向推送型缓存表写入一条消息的入参。
#[derive(Debug, Clone)]
pub struct InboxMessageRecord {
    pub msg: ChatMessage,
    pub conv_kind: ConvKind,
    pub conv_title: String,
    pub peer_id: String,
    pub received_at: i64,
}

/// 原子新建任务时一起落库的合批后续消息。
#[derive(Debug, Clone)]
pub struct ExtraTaskMessage<'a> {
    pub msg_ref: &'a MsgRef,
    pub sender_id: &'a str,
    pub sender_name: &'a str,
    pub is_mine: bool,
    pub content: &'a str,
    pub reply_body: &'a str,
    pub msg_time: i64,
    pub auto_merged: bool,
    pub images: &'a [String],
}

/// 原子创建任务参数（单事务校验占有、建任务、设初始状态、回补前文并写入合批全部消息）。
pub struct CreateTodoAtomicParams<'a> {
    pub todo: &'a NewTodo,
    pub initial_status: &'a str,
    pub first_msg_content: &'a str,
    pub first_msg_reply_body: &'a str,
    pub first_msg_images: &'a [String],
    pub preceding: &'a [PrecedingMessage],
    pub extra_messages: &'a [ExtraTaskMessage<'a>],
}

pub struct AppStore {
    conn: Connection,
    clock: Arc<dyn Clock>,
}

fn normalize_binding_trigger_mode(
    kind: &str,
    raw: Option<&str>,
    fallback: &str,
) -> Result<String> {
    if kind != "group" {
        return Ok("mention".to_string());
    }
    let default_mode = if fallback.eq_ignore_ascii_case("all") {
        "all"
    } else {
        "mention"
    };
    let Some(val) = raw else {
        return Ok(default_mode.to_string());
    };
    let trimmed = val.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Ok(default_mode.to_string());
    }
    if GROUP_TRIGGER_MODES.contains(&trimmed.as_str()) {
        Ok(trimmed)
    } else {
        Err(CoreError::msg("群聊触发时机只能是 mention 或 all"))
    }
}

fn sanitize_stored_trigger_mode(kind: &str, raw: String) -> String {
    if kind == "group" && raw.trim().eq_ignore_ascii_case("all") {
        "all".to_string()
    } else {
        "mention".to_string()
    }
}

impl AppStore {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_clock(path, Arc::new(SystemClock))
    }

    pub fn open_with_clock(path: &Path, clock: Arc<dyn Clock>) -> Result<Self> {
        let _mig_lock = acquire_migration_lock(path)?;
        match check_db_schema(path)? {
            DbSchemaCheck::LegacyV1 => {
                backup_legacy_db(path, clock.now_ms())?;
            }
            DbSchemaCheck::Current | DbSchemaCheck::EmptyOrNew => {}
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON; PRAGMA secure_delete = ON;",
        )?;
        let already_v2 = read_schema_version(&conn)?.as_deref() == Some(SCHEMA_VERSION);
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        }
        if !already_v2 {
            // 将建表 DDL 与写入 schema_version 置于同一 BEGIN IMMEDIATE 写事务，避免并发打开观察到中间态
            let tx = rusqlite::Transaction::new_unchecked(
                &conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            tx.execute_batch(SCHEMA_V2)?;
            tx.execute(
                "INSERT INTO meta (key, value) VALUES ('schema_version', ?1) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![SCHEMA_VERSION],
            )?;
            tx.commit()?;
        } else {
            ensure_v2_extensions(&conn)?;
        }
        set_private_db_permissions(path);
        Ok(Self { conn, clock })
    }

    /// 轻量打开已初始化的 v2 数据库（跳过迁移检查、DDL 与元信息写入），供并发推送源写操作使用。
    pub fn open_existing_with_clock(path: &Path, clock: Arc<dyn Clock>) -> Result<Self> {
        if !path.exists() {
            return Self::open_with_clock(path, clock);
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON; PRAGMA secure_delete = ON;",
        )?;
        if read_schema_version(&conn)?.as_deref() != Some(SCHEMA_VERSION) {
            drop(conn);
            return Self::open_with_clock(path, clock);
        }
        Ok(Self { conn, clock })
    }

    /// 纯只读打开已初始化的 v2 数据库（不获取写锁、不触发迁移或 DDL；版本不符时显式报错而不触碰文件）。
    pub fn open_readonly_with_clock(path: &Path, clock: Arc<dyn Clock>) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA query_only = ON;")?;
        if read_schema_version(&conn)?.as_deref() != Some(SCHEMA_VERSION) {
            return Err(CoreError::msg(format!(
                "数据库 schema 版本不匹配（期望 v{SCHEMA_VERSION}），只读连接拒绝打开：{}",
                path.display()
            )));
        }
        Ok(Self { conn, clock })
    }

    /// 统一 RAII `BEGIN IMMEDIATE` 写事务助手：提前持有写锁，配合 `busy_timeout` 杜绝 `DEFERRED` 升级锁抛
    /// `SQLITE_BUSY_SNAPSHOT`，并在任何早退或提交失败时自动回滚防止连接永久锁死在未提交事务中。
    fn begin_immediate(&self) -> rusqlite::Result<rusqlite::Transaction<'_>> {
        rusqlite::Transaction::new_unchecked(&self.conn, rusqlite::TransactionBehavior::Immediate)
    }

    /// 启动恢复：把上次异常退出时停留在 `detecting` 状态的任务重新放回 `pending` 队列。
    pub fn reset_stale_detecting_todos(&self) -> Result<usize> {
        let changed = self.conn.execute(
            "UPDATE todos SET status = 'pending', status_version = status_version + 1 WHERE status = 'detecting'",
            [],
        )?;
        Ok(changed)
    }

    fn now(&self) -> i64 {
        self.clock.now_ms()
    }

    // ------------------------------------------------------------------ settings
    pub fn get_settings(&self) -> Result<Settings> {
        let raw: Option<String> = self
            .conn
            .query_row("SELECT value FROM settings WHERE key = 'app'", [], |row| {
                row.get(0)
            })
            .optional()?;
        let settings = match raw {
            Some(text) => serde_json::from_str::<Settings>(&text).map_err(|e| {
                CoreError::msg(format!(
                    "应用设置 JSON 已损坏，为防止静默回退覆盖配置已拒绝加载：{e}"
                ))
            })?,
            None => Settings::default(),
        };
        Ok(settings.sanitized())
    }

    pub fn save_settings(&self, settings: &Settings) -> Result<Settings> {
        let settings = settings.clone().sanitized();
        let text = serde_json::to_string(&settings)?;
        self.conn.execute(
            "INSERT INTO settings (key, value) VALUES ('app', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![text],
        )?;
        Ok(settings)
    }

    // ------------------------------------------------------------------ model settings
    pub fn get_model_settings(&self) -> Result<ModelSettings> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'model'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let model = match raw {
            Some(text) => serde_json::from_str::<ModelSettings>(&text).map_err(|e| {
                CoreError::msg(format!(
                    "模型配置 JSON 已损坏，为防止静默回退到第三方默认端点泄露密钥已拒绝加载：{e}"
                ))
            })?,
            None => ModelSettings::default(),
        };
        Ok(model.sanitized())
    }

    pub fn save_model_settings(&self, settings: &ModelSettings) -> Result<ModelSettings> {
        let settings = settings.clone().sanitized();
        let text = serde_json::to_string(&settings)?;
        self.conn.execute(
            "INSERT INTO settings (key, value) VALUES ('model', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![text],
        )?;
        Ok(settings)
    }

    pub fn get_model_config(&self) -> Result<ModelConfig> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'model_config'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(text) => {
                let parsed = serde_json::from_str::<ModelConfig>(&text).map_err(|e| {
                    CoreError::msg(format!(
                        "多服务商模型配置 JSON 已损坏，为防止静默回退到第三方默认端点泄露密钥已拒绝加载：{e}"
                    ))
                })?;
                if parsed.providers.is_empty() {
                    return Err(CoreError::msg(
                        "多服务商模型配置 providers 为空（配置已损坏），为防止回退默认端点泄露密钥已拒绝加载",
                    ));
                }
                Ok(parsed.sanitized())
            }
            None => {
                let legacy = self.get_model_settings()?;
                Ok(ModelConfig::from_legacy(&legacy).sanitized())
            }
        }
    }

    pub fn save_model_config(&self, config: &ModelConfig) -> Result<ModelConfig> {
        let config = config.clone().sanitized();
        let text = serde_json::to_string(&config)?;
        self.conn.execute(
            "INSERT INTO settings (key, value) VALUES ('model_config', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![text],
        )?;
        Ok(config)
    }

    // ------------------------------------------------------------------ meta
    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------ settled_messages (持久化去重)
    pub fn is_settled_message(&self, msg_ref: &MsgRef) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM settled_messages WHERE source = ?1 AND conv_id = ?2 AND msg_id = ?3",
                params![msg_ref.source, msg_ref.conv_id, msg_ref.msg_id],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false))
    }

    pub fn mark_settled_message(&self, msg_ref: &MsgRef) -> Result<()> {
        let now = self.now();
        self.conn.execute(
            "INSERT INTO settled_messages (source, conv_id, msg_id, settled_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(source, conv_id, msg_id) DO UPDATE SET settled_at = excluded.settled_at",
            params![msg_ref.source, msg_ref.conv_id, msg_ref.msg_id, now],
        )?;
        Ok(())
    }

    pub fn prune_settled_messages(&self, older_than_ms: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM settled_messages WHERE settled_at < ?1",
            params![older_than_ms],
        )?)
    }

    // ------------------------------------------------------------------ projects
    pub fn list_projects(&self) -> Result<Vec<Project>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, aliases_json, path, notes, created_at, updated_at \
             FROM projects ORDER BY updated_at DESC",
        )?;
        let rows = stmt
            .query_map([], row_to_project)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_project(&self, id: &str) -> Result<Option<Project>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, name, aliases_json, path, notes, created_at, updated_at \
                 FROM projects WHERE id = ?1",
                params![id],
                row_to_project,
            )
            .optional()?)
    }

    pub fn save_project(&self, input: &ProjectInput) -> Result<Project> {
        let name = input.name.trim();
        if name.is_empty() {
            return Err(CoreError::msg("请填写项目名称"));
        }
        let path = input.path.trim();
        if path.is_empty() {
            return Err(CoreError::msg("请填写项目本地目录"));
        }
        let aliases: Vec<String> = input
            .aliases
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let aliases_json = serde_json::to_string(&aliases)?;
        let notes = input.notes.trim().to_string();
        let now = self.now();

        let existing = match input.id.as_deref() {
            Some(id) if !id.is_empty() => self.get_project(id)?,
            _ => None,
        };
        let project = if let Some(old) = existing {
            let p = Project {
                id: old.id,
                name: name.to_string(),
                aliases,
                path: path.to_string(),
                notes,
                created_at: old.created_at,
                updated_at: now,
            };
            self.conn.execute(
                "UPDATE projects SET name=?2, aliases_json=?3, path=?4, notes=?5, updated_at=?6 WHERE id=?1",
                params![p.id, p.name, aliases_json, p.path, p.notes, p.updated_at],
            )?;
            p
        } else {
            let p = Project {
                id: Uuid::new_v4().to_string(),
                name: name.to_string(),
                aliases,
                path: path.to_string(),
                notes,
                created_at: now,
                updated_at: now,
            };
            self.conn.execute(
                "INSERT INTO projects (id, name, aliases_json, path, notes, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![p.id, p.name, aliases_json, p.path, p.notes, p.created_at, p.updated_at],
            )?;
            p
        };
        Ok(project)
    }

    pub fn delete_project(&self, id: &str) -> Result<()> {
        let _ = self.delete_project_and_revoke_todos(id)?;
        Ok(())
    }

    /// 在单个 `BEGIN IMMEDIATE` 事务中删除项目并同步撤销所有非终态任务对该项目目录的读权限，
    /// 返回需要通知取消正在运行 AI 分析的任务 ID 列表。
    pub fn delete_project_and_revoke_todos(&self, id: &str) -> Result<Vec<String>> {
        let tx = self.begin_immediate()?;
        let deleted_path: Option<String> = tx
            .query_row(
                "SELECT path FROM projects WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        tx.execute("DELETE FROM projects WHERE id = ?1", params![id])?;

        // 查询剩余项目路径映射，以便多项目任务回退到剩余有效项目的目录
        let remaining_paths: HashMap<String, String> = {
            let mut stmt = tx.prepare("SELECT id, path FROM projects")?;
            let pairs = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            pairs.into_iter().collect()
        };

        let affected_todos: Vec<(String, String, String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT id, status, project_ids_json, project_path FROM todos \
                 WHERE status NOT IN ('done', 'voided', 'ignored')",
            )?;
            stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };

        let now = self.now();
        let mut to_cancel = Vec::new();
        for (todo_id, status, pids_json, proj_path) in affected_todos {
            let mut pids: Vec<String> = serde_json::from_str(&pids_json).unwrap_or_default();
            let had_id = pids.iter().any(|p| p == id);
            let had_path = deleted_path
                .as_deref()
                .is_some_and(|dp| !dp.is_empty() && proj_path == dp);
            if !had_id && !had_path {
                continue;
            }
            pids.retain(|p| p != id && remaining_paths.contains_key(p));
            let next_pids_json = serde_json::to_string(&pids)?;
            let next_path = pids
                .first()
                .and_then(|pid| remaining_paths.get(pid))
                .cloned()
                .unwrap_or_default();
            let should_stop = pids.is_empty() && matches!(status.as_str(), "pending" | "detecting");
            if should_stop || status == "detecting" {
                to_cancel.push(todo_id.clone());
            }
            if pids.is_empty() {
                let next_status = if should_stop { "stopped" } else { status.as_str() };
                tx.execute(
                    "UPDATE todos SET project_ids_json = '[]', project_path = '', routing_mode = 'revoked', \
                     status = ?2, updated_at = ?3, status_version = status_version + 1 WHERE id = ?1",
                    params![todo_id, next_status, now],
                )?;
            } else {
                // 若任务正在 detecting 且仍有剩余有效项目，将状态重置为 pending 并递增 status_version：
                // 旧分析被取消后因版本不匹配不会覆写状态，Worker 会立即用剩余有效项目重新分析，杜绝永久卡死在 detecting。
                let next_status = if status == "detecting" {
                    "pending"
                } else {
                    status.as_str()
                };
                tx.execute(
                    "UPDATE todos SET project_ids_json = ?2, project_path = ?3, status = ?4, updated_at = ?5, \
                     status_version = status_version + 1 WHERE id = ?1",
                    params![todo_id, next_pids_json, next_path, next_status, now],
                )?;
            }
        }
        tx.commit()?;
        Ok(to_cancel)
    }

    // ------------------------------------------------------------------ bindings (M:N, scoped by source)
    fn load_binding_projects(&self, binding_id: &str) -> Result<(Vec<String>, Vec<String>)> {
        let mut stmt = self
            .conn
            .prepare("SELECT project_id, source FROM binding_projects WHERE binding_id = ?1")?;
        let rows = stmt
            .query_map(params![binding_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut ids = Vec::new();
        let mut auto_ids = Vec::new();
        for (pid, source) in rows {
            if source == "auto" {
                auto_ids.push(pid.clone());
            }
            ids.push(pid);
        }
        Ok((ids, auto_ids))
    }

    pub fn list_bindings(&self) -> Result<Vec<Binding>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, source, kind, target_id, target_name, trigger_mode, hint, enabled, created_at, updated_at \
             FROM bindings ORDER BY updated_at DESC",
        )?;
        let raw: Vec<Binding> = stmt
            .query_map([], |row| {
                let kind: String = row.get(2)?;
                let trigger_mode = sanitize_stored_trigger_mode(&kind, row.get(5)?);
                Ok(Binding {
                    id: row.get(0)?,
                    source: row.get(1)?,
                    kind,
                    target_id: row.get(3)?,
                    target_name: row.get(4)?,
                    project_ids: Vec::new(),
                    auto_project_ids: Vec::new(),
                    trigger_mode,
                    hint: row.get(6)?,
                    enabled: row.get::<_, i64>(7)? != 0,
                    created_at: row.get(8)?,
                    updated_at: row.get(9)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);

        if raw.is_empty() {
            return Ok(raw);
        }

        let mut bp_stmt = self
            .conn
            .prepare("SELECT binding_id, project_id, source FROM binding_projects")?;
        let mut by_binding: HashMap<String, (Vec<String>, Vec<String>)> = HashMap::new();
        let bp_rows = bp_stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for row in bp_rows {
            let entry = by_binding.entry(row.0).or_default();
            if row.2 == "auto" {
                entry.1.push(row.1.clone());
            }
            entry.0.push(row.1);
        }
        drop(bp_stmt);

        let mut out = Vec::with_capacity(raw.len());
        for mut b in raw {
            if let Some((ids, auto_ids)) = by_binding.remove(&b.id) {
                b.project_ids = ids;
                b.auto_project_ids = auto_ids;
            }
            out.push(b);
        }
        Ok(out)
    }

    pub fn get_binding(&self, id: &str) -> Result<Option<Binding>> {
        let mut b: Option<Binding> = self
            .conn
            .query_row(
                "SELECT id, source, kind, target_id, target_name, trigger_mode, hint, enabled, created_at, updated_at \
                 FROM bindings WHERE id = ?1",
                params![id],
                |row| {
                    let kind: String = row.get(2)?;
                    let trigger_mode = sanitize_stored_trigger_mode(&kind, row.get(5)?);
                    Ok(Binding {
                        id: row.get(0)?,
                        source: row.get(1)?,
                        kind,
                        target_id: row.get(3)?,
                        target_name: row.get(4)?,
                        project_ids: Vec::new(),
                        auto_project_ids: Vec::new(),
                        trigger_mode,
                        hint: row.get(6)?,
                        enabled: row.get::<_, i64>(7)? != 0,
                        created_at: row.get(8)?,
                        updated_at: row.get(9)?,
                    })
                },
            )
            .optional()?;
        if let Some(ref mut item) = b {
            let (ids, auto_ids) = self.load_binding_projects(&item.id)?;
            item.project_ids = ids;
            item.auto_project_ids = auto_ids;
        }
        Ok(b)
    }

    pub fn save_binding(&self, input: &BindingInput) -> Result<Binding> {
        let kind = input.kind.trim();
        if kind != "group" && kind != "direct" {
            return Err(CoreError::msg("关联类型只能是 group 或 direct"));
        }
        let target_id = input.target_id.trim();
        if target_id.is_empty() {
            return Err(CoreError::msg("请选择或填写聊天会话"));
        }
        let explicit_source = input
            .source
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let hint = input.hint.trim().to_string();
        if hint.chars().count() > 4000 {
            return Err(CoreError::msg("会话专属说明过长（最多 4000 字）"));
        }
        let now = self.now();
        let existing = match input.id.as_deref() {
            Some(id) if !id.is_empty() => self.get_binding(id)?,
            _ => None,
        };

        let tx = self.begin_immediate()?;
        let id = if let Some(old) = existing {
            let source = explicit_source.unwrap_or(old.source.as_str());
            let conflict: Option<String> = tx
                .query_row(
                    "SELECT target_name FROM bindings WHERE source = ?1 AND kind = ?2 AND target_id = ?3 AND id != ?4 LIMIT 1",
                    params![source, kind, target_id, old.id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(conflict_name) = conflict {
                let label = conflict_name.trim();
                return Err(CoreError::msg(if label.is_empty() {
                    "目标会话已存在另一条关联规则，请直接编辑原规则或选择其他会话".to_string()
                } else {
                    format!("会话「{label}」已存在关联规则，请直接编辑原规则或选择其他会话")
                }));
            }
            let fallback_mode = if old.kind == "group" {
                old.trigger_mode.as_str()
            } else {
                "mention"
            };
            let trigger_mode =
                normalize_binding_trigger_mode(kind, input.trigger_mode.as_deref(), fallback_mode)?;
            tx.execute(
                "UPDATE bindings SET source=?2, kind=?3, target_id=?4, target_name=?5, trigger_mode=?6, hint=?7, enabled=?8, updated_at=?9 WHERE id=?1",
                params![
                    old.id,
                    source,
                    kind,
                    target_id,
                    input.target_name.trim(),
                    trigger_mode,
                    hint,
                    if input.enabled { 1 } else { 0 },
                    now
                ],
            )?;
            old.id
        } else {
            let source = explicit_source.unwrap_or(DEFAULT_DINGTALK_SOURCE_ID);
            // 若同 (source, kind, target_id) 已存在记录，执行平滑更新而非唯一约束报错
            let duplicate: Option<(String, String)> = tx
                .query_row(
                    "SELECT id, trigger_mode FROM bindings WHERE source = ?1 AND kind = ?2 AND target_id = ?3 LIMIT 1",
                    params![source, kind, target_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((dup_id, old_mode)) = duplicate {
                let trigger_mode =
                    normalize_binding_trigger_mode(kind, input.trigger_mode.as_deref(), &old_mode)?;
                tx.execute(
                    "UPDATE bindings SET target_name=?2, trigger_mode=?3, hint=?4, enabled=?5, updated_at=?6 WHERE id=?1",
                    params![
                        dup_id,
                        input.target_name.trim(),
                        trigger_mode,
                        hint,
                        if input.enabled { 1 } else { 0 },
                        now
                    ],
                )?;
                dup_id
            } else {
                let id = Uuid::new_v4().to_string();
                let trigger_mode =
                    normalize_binding_trigger_mode(kind, input.trigger_mode.as_deref(), "mention")?;
                tx.execute(
                    "INSERT INTO bindings (id, source, kind, target_id, target_name, trigger_mode, hint, enabled, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        id,
                        source,
                        kind,
                        target_id,
                        input.target_name.trim(),
                        trigger_mode,
                        hint,
                        if input.enabled { 1 } else { 0 },
                        now,
                        now
                    ],
                )?;
                id
            }
        };

        let existing_sources: HashMap<String, String> = {
            let mut stmt = tx
                .prepare("SELECT project_id, source FROM binding_projects WHERE binding_id = ?1")?;
            let pairs = stmt
                .query_map(params![id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            pairs.into_iter().collect()
        };
        tx.execute(
            "DELETE FROM binding_projects WHERE binding_id = ?1",
            params![id],
        )?;
        for pid in &input.project_ids {
            let pid = pid.trim();
            if !pid.is_empty() {
                let exists = tx
                    .query_row("SELECT 1 FROM projects WHERE id = ?1", params![pid], |_| {
                        Ok(())
                    })
                    .optional()?
                    .is_some();
                if exists {
                    let origin = existing_sources
                        .get(pid)
                        .map(String::as_str)
                        .unwrap_or("manual");
                    tx.execute(
                        "INSERT OR IGNORE INTO binding_projects (binding_id, project_id, source) \
                         VALUES (?1, ?2, ?3)",
                        params![id, pid, origin],
                    )?;
                }
            }
        }
        tx.commit()?;

        self.get_binding(&id)?
            .ok_or_else(|| CoreError::msg("保存关联失败"))
    }

    /// 将兜底 / 改派命中的项目自动沉淀到对应数据源的群聊或联系人关联中（source = auto，单事务原子提交）。
    pub fn add_auto_binding_projects(
        &self,
        source: &str,
        kind: &str,
        target_id: &str,
        target_name: &str,
        match_target_ids: &[String],
        project_ids: &[String],
    ) -> Result<Option<Binding>> {
        let tx = self.begin_immediate()?;
        let mut wanted: Vec<String> = Vec::new();
        for pid in project_ids {
            let pid = pid.trim();
            if pid.is_empty() || wanted.iter().any(|x| x == pid) {
                continue;
            }
            let exists = tx
                .query_row("SELECT 1 FROM projects WHERE id = ?1", params![pid], |_| {
                    Ok(())
                })
                .optional()?
                .is_some();
            if exists {
                wanted.push(pid.to_string());
            }
        }
        if wanted.is_empty() {
            return Ok(None);
        }

        let existing: Option<(String, String, bool)> = {
            let mut stmt = tx.prepare(
                "SELECT id, target_id, target_name, enabled FROM bindings \
                 WHERE source = ?1 AND kind = ?2 ORDER BY updated_at DESC",
            )?;
            let rows = stmt
                .query_map(params![source, kind], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)? != 0,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut found = None;
            for row in rows {
                let matches = row.1 == target_id || match_target_ids.iter().any(|m| m == &row.1);
                if matches {
                    found = Some((row.0, row.2, row.3));
                    break;
                }
            }
            found
        };

        let now = self.now();
        let binding_id = match existing {
            Some((id, existing_name, enabled)) => {
                if !enabled {
                    return Ok(None);
                }
                let mut added = false;
                for pid in &wanted {
                    let changed = tx.execute(
                        "INSERT OR IGNORE INTO binding_projects (binding_id, project_id, source) \
                         VALUES (?1, ?2, 'auto')",
                        params![id, pid],
                    )?;
                    if changed > 0 {
                        added = true;
                    }
                }
                if added || existing_name.trim().is_empty() {
                    tx.execute(
                        "UPDATE bindings SET target_name = CASE WHEN TRIM(target_name) = '' THEN ?2 ELSE target_name END, \
                         updated_at = ?3 WHERE id = ?1",
                        params![id, target_name.trim(), now],
                    )?;
                }
                id
            }
            None => {
                let id = Uuid::new_v4().to_string();
                let name = if target_name.trim().is_empty() {
                    target_id
                } else {
                    target_name.trim()
                };
                tx.execute(
                    "INSERT INTO bindings (id, source, kind, target_id, target_name, hint, enabled, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, '', 1, ?6, ?6)",
                    params![id, source, kind, target_id, name, now],
                )?;
                for pid in &wanted {
                    tx.execute(
                        "INSERT OR IGNORE INTO binding_projects (binding_id, project_id, source) \
                         VALUES (?1, ?2, 'auto')",
                        params![id, pid],
                    )?;
                }
                id
            }
        };
        tx.commit()?;
        self.get_binding(&binding_id)
    }

    pub fn delete_binding(&self, id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM bindings WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn set_binding_enabled(&self, id: &str, enabled: bool) -> Result<Binding> {
        let now = self.now();
        let changed = self.conn.execute(
            "UPDATE bindings SET enabled = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, if enabled { 1 } else { 0 }, now],
        )?;
        if changed == 0 {
            return Err(CoreError::msg("关联不存在"));
        }
        self.get_binding(id)?
            .ok_or_else(|| CoreError::msg("关联不存在"))
    }

    // ------------------------------------------------------------------ conversations (scoped by source)
    pub fn replace_conversations_for_source(
        &self,
        source: &str,
        list: &[ConversationInfo],
    ) -> Result<()> {
        let now = self.now();
        let tx = self.begin_immediate()?;
        tx.execute("DELETE FROM conversations WHERE source = ?1", params![source])?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO conversations (source, cid, type, title, nick_name, other_uid, member_count, last_modify, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            for c in list {
                stmt.execute(params![
                    source,
                    c.cid,
                    c.conv_type,
                    c.title,
                    c.nick_name,
                    c.other_uid,
                    c.member_count,
                    c.last_modify,
                    now
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_conversations(&self) -> Result<Vec<ConversationInfo>> {
        let mut stmt = self.conn.prepare(
            "SELECT source, cid, type, title, nick_name, other_uid, member_count, last_modify \
             FROM conversations ORDER BY last_modify DESC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(ConversationInfo {
                    source: row.get(0)?,
                    cid: row.get(1)?,
                    conv_type: row.get(2)?,
                    title: row.get(3)?,
                    nick_name: row.get(4)?,
                    other_uid: row.get(5)?,
                    member_count: row.get(6)?,
                    last_modify: row.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ------------------------------------------------------------------ task messages
    pub fn list_task_messages(&self, task_id: &str) -> Result<Vec<TaskMessage>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, task_id, source, cid, msg_id, msg_key, sender_id, sender_name, is_mine, \
             content, reply_body, msg_time, auto_merged, images_json \
             FROM task_messages WHERE task_id = ?1 ORDER BY msg_time ASC",
        )?;
        let rows = stmt
            .query_map(params![task_id], row_to_task_message)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn has_msg_ref(&self, msg_ref: &MsgRef) -> Result<bool> {
        let in_todos: bool = self
            .conn
            .query_row(
                "SELECT 1 FROM todos WHERE source = ?1 AND cid = ?2 AND msg_id = ?3",
                params![msg_ref.source, msg_ref.conv_id, msg_ref.msg_id],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if in_todos {
            return Ok(true);
        }
        let in_msgs: bool = self
            .conn
            .query_row(
                "SELECT 1 FROM task_messages WHERE source = ?1 AND cid = ?2 AND msg_id = ?3",
                params![msg_ref.source, msg_ref.conv_id, msg_ref.msg_id],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        Ok(in_msgs)
    }

    /// 触发消息的 `MsgRef` 对应的待办 ID（仅匹配 `todos` 表的初始消息）。
    pub fn todo_id_by_msg_ref(&self, msg_ref: &MsgRef) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM todos WHERE source = ?1 AND cid = ?2 AND msg_id = ?3",
                params![msg_ref.source, msg_ref.conv_id, msg_ref.msg_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// 触发消息的 `MsgRef` 对应的待办 `(id, status)`（用于前文回补时跳过 `ignored`/`voided` 终态任务）。
    pub fn todo_id_and_status_by_msg_ref(
        &self,
        msg_ref: &MsgRef,
    ) -> Result<Option<(String, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, status FROM todos WHERE source = ?1 AND cid = ?2 AND msg_id = ?3",
                params![msg_ref.source, msg_ref.conv_id, msg_ref.msg_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    pub fn has_self_message_before(&self, task_id: &str, before_ms: i64) -> Result<bool> {
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM task_messages WHERE task_id = ?1 AND is_mine = 1 AND msg_time < ?2 LIMIT 1",
                params![task_id, before_ms],
                |_| Ok(1),
            )
            .optional()?;
        Ok(found.is_some())
    }

    pub fn backfill_preceding_messages(
        &self,
        task_id: &str,
        messages: &[PrecedingMessage],
    ) -> Result<usize> {
        if messages.is_empty() {
            return Ok(0);
        }
        let tx = self.begin_immediate()?;
        let mut inserted = 0usize;
        for m in messages {
            let images_json = serde_json::to_string(&m.images)?;
            let changed = tx.execute(
                "INSERT OR IGNORE INTO task_messages \
                 (id, task_id, source, cid, msg_id, msg_key, sender_id, sender_name, is_mine, content, reply_body, msg_time, auto_merged, images_json) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9, ?10, ?11, 0, ?12)",
                params![
                    Uuid::new_v4().to_string(),
                    task_id,
                    m.msg_ref.source,
                    m.msg_ref.conv_id,
                    m.msg_ref.msg_id,
                    m.msg_ref.display_key(),
                    m.sender_id,
                    m.sender_name,
                    m.content,
                    m.reply_body,
                    m.msg_time,
                    images_json
                ],
            )?;
            inserted += changed;
        }
        tx.commit()?;
        Ok(inserted)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_task_message_with_images(
        &self,
        task_id: &str,
        msg_ref: &MsgRef,
        sender_id: &str,
        sender_name: &str,
        is_mine: bool,
        content: &str,
        reply_body: &str,
        msg_time: i64,
        auto_merged: bool,
        images: &[String],
    ) -> Result<bool> {
        let tx = self.begin_immediate()?;
        let id = Uuid::new_v4().to_string();
        let images_json = serde_json::to_string(images)?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO task_messages \
             (id, task_id, source, cid, msg_id, msg_key, sender_id, sender_name, is_mine, content, reply_body, msg_time, auto_merged, images_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                id,
                task_id,
                msg_ref.source,
                msg_ref.conv_id,
                msg_ref.msg_id,
                msg_ref.display_key(),
                sender_id,
                sender_name,
                if is_mine { 1 } else { 0 },
                content,
                reply_body,
                msg_time,
                if auto_merged { 1 } else { 0 },
                images_json
            ],
        )?;
        if inserted > 0 {
            let now = self.now();
            tx.execute(
                "UPDATE todos SET updated_at = CASE WHEN status IN ('done', 'voided', 'ignored') THEN updated_at ELSE ?2 END WHERE id = ?1",
                params![task_id, now],
            )?;
        }
        tx.commit()?;
        Ok(inserted > 0)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_task_message_silent_with_images(
        &self,
        task_id: &str,
        msg_ref: &MsgRef,
        sender_id: &str,
        sender_name: &str,
        is_mine: bool,
        content: &str,
        reply_body: &str,
        msg_time: i64,
        auto_merged: bool,
        images: &[String],
    ) -> Result<bool> {
        let id = Uuid::new_v4().to_string();
        let images_json = serde_json::to_string(images)?;
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO task_messages \
             (id, task_id, source, cid, msg_id, msg_key, sender_id, sender_name, is_mine, content, reply_body, msg_time, auto_merged, images_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                id,
                task_id,
                msg_ref.source,
                msg_ref.conv_id,
                msg_ref.msg_id,
                msg_ref.display_key(),
                sender_id,
                sender_name,
                if is_mine { 1 } else { 0 },
                content,
                reply_body,
                msg_time,
                if auto_merged { 1 } else { 0 },
                images_json
            ],
        )?;
        Ok(inserted > 0)
    }

    pub fn requeue_todo_for_followup(&self, task_id: &str) -> Result<bool> {
        let now = self.now();
        let changed = self.conn.execute(
            "UPDATE todos SET status = 'pending', error = NULL, updated_at = ?2, \
             status_version = status_version + 1 \
             WHERE id = ?1 \
               AND routing_mode != 'revoked' \
               AND ( \
                 status IN ('pending', 'detecting', 'reviewing', 'failed') \
                 OR (status = 'stopped' \
                     AND (trim(COALESCE(project_ids_json, '')) NOT IN ('', '[]') \
                          OR trim(COALESCE(project_path, '')) != '')) \
               )",
            params![task_id, now],
        )?;
        Ok(changed > 0)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_task_message_with_images(
        &self,
        task_id: &str,
        msg_ref: &MsgRef,
        sender_id: &str,
        sender_name: &str,
        is_mine: bool,
        content: &str,
        reply_body: &str,
        msg_time: i64,
        auto_merged: bool,
        requeue: bool,
        images: &[String],
    ) -> Result<Todo> {
        let tx = self.begin_immediate()?;
        let id = Uuid::new_v4().to_string();
        let images_json = serde_json::to_string(images)?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO task_messages \
             (id, task_id, source, cid, msg_id, msg_key, sender_id, sender_name, is_mine, content, reply_body, msg_time, auto_merged, images_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                id,
                task_id,
                msg_ref.source,
                msg_ref.conv_id,
                msg_ref.msg_id,
                msg_ref.display_key(),
                sender_id,
                sender_name,
                if is_mine { 1 } else { 0 },
                content,
                reply_body,
                msg_time,
                if auto_merged { 1 } else { 0 },
                images_json
            ],
        )?;
        if inserted > 0 {
            let now = self.now();
            tx.execute(
                "UPDATE todos SET updated_at = CASE WHEN status IN ('done', 'voided', 'ignored') THEN updated_at ELSE ?2 END WHERE id = ?1",
                params![task_id, now],
            )?;
            if requeue {
                tx.execute(
                    "UPDATE todos SET status = 'pending', error = NULL, updated_at = ?2, \
                     status_version = status_version + 1 \
                     WHERE id = ?1 \
                       AND routing_mode != 'revoked' \
                       AND ( \
                         status IN ('pending', 'detecting', 'reviewing', 'failed') \
                         OR (status = 'stopped' \
                             AND (trim(COALESCE(project_ids_json, '')) NOT IN ('', '[]') \
                                  OR trim(COALESCE(project_path, '')) != '')) \
                       )",
                    params![task_id, now],
                )?;
            }
        }
        tx.commit()?;
        self.require_todo(task_id)
    }

    /// 读取指定消息的自身图片路径、需预检的关联路径及父表一致性标记（纯 SQLite，零磁盘 I/O）。
    pub fn stored_image_state_for_ref(&self, msg_ref: &MsgRef) -> Result<StoredImageState> {
        let mut state = StoredImageState::default();
        let mut push_all = |paths: &[String]| {
            for p in paths {
                if !state.all_paths.iter().any(|x| x == p) {
                    state.all_paths.push(p.clone());
                }
            }
        };

        let task_msg: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT task_id, images_json FROM task_messages WHERE source = ?1 AND cid = ?2 AND msg_id = ?3 LIMIT 1",
                params![msg_ref.source, msg_ref.conv_id, msg_ref.msg_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let direct_todo: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT id, images_json FROM todos WHERE source = ?1 AND cid = ?2 AND msg_id = ?3 LIMIT 1",
                params![msg_ref.source, msg_ref.conv_id, msg_ref.msg_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        let direct_todo_images = direct_todo
            .as_ref()
            .map(|(_, json)| parse_clean_images_json(json));
        if let Some(ref todo_imgs) = direct_todo_images {
            push_all(todo_imgs);
        }

        if let Some((tm_task_id, tm_json)) = task_msg {
            let tm_imgs = parse_clean_images_json(&tm_json);
            push_all(&tm_imgs);
            if let Some(ref todo_imgs) = direct_todo_images {
                state.todo_out_of_sync =
                    !tm_imgs.is_empty() && !tm_imgs.iter().all(|p| todo_imgs.iter().any(|o| o == p));
            } else if let Some(parent_json) = self
                .conn
                .query_row(
                    "SELECT images_json FROM todos WHERE id = ?1",
                    params![tm_task_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
            {
                let parent_imgs = parse_clean_images_json(&parent_json);
                push_all(&parent_imgs);
            }
            state.msg_images = tm_imgs;
        } else if let Some(todo_imgs) = direct_todo_images {
            state.msg_images = todo_imgs;
        }
        Ok(state)
    }

    pub fn backfill_message_images_by_ref(
        &self,
        msg_ref: &MsgRef,
        images: &[String],
    ) -> Result<bool> {
        let existing = self.stored_image_state_for_ref(msg_ref)?;
        let sizes = stat_image_paths(
            existing
                .all_paths
                .iter()
                .map(String::as_str)
                .chain(images.iter().map(String::as_str)),
        );
        self.sync_message_images_with_sizes(msg_ref, images, &sizes, true)
    }

    /// 静默升级/补齐已有任务消息的图片路径（例如模糊预览图升级为高清缓存图），绝不触发 AI 重新分析。
    pub fn upgrade_message_images_silent(
        &self,
        msg_ref: &MsgRef,
        images: &[String],
    ) -> Result<bool> {
        let existing = self.stored_image_state_for_ref(msg_ref)?;
        let sizes = stat_image_paths(
            existing
                .all_paths
                .iter()
                .map(String::as_str)
                .chain(images.iter().map(String::as_str)),
        );
        self.sync_message_images_with_sizes(msg_ref, images, &sizes, false)
    }

    /// 单事务批量应用已在锁外完成磁盘 `stat_image_paths` 预检的图片补齐/升级（RAII `BEGIN IMMEDIATE`，锁内零磁盘 I/O）。
    pub fn sync_message_images_batch(
        &self,
        updates: &[(MsgRef, Vec<String>)],
        sizes: &HashMap<String, u64>,
        allow_requeue_on_initial: bool,
    ) -> Result<ImageSyncBatchResult> {
        if updates.is_empty() {
            return Ok(ImageSyncBatchResult::default());
        }
        let tx = self.begin_immediate()?;
        let mut res = ImageSyncBatchResult::default();
        for (msg_ref, images) in updates {
            let (changed, requeued_detecting_id) = self.sync_message_images_in_conn(
                &tx,
                msg_ref,
                images,
                sizes,
                allow_requeue_on_initial,
            )?;
            if changed {
                res.changed += 1;
            }
            if let Some(tid) = requeued_detecting_id {
                if !res.requeued_detecting_todo_ids.contains(&tid) {
                    res.requeued_detecting_todo_ids.push(tid);
                }
            }
        }
        tx.commit()?;
        Ok(res)
    }

    fn sync_message_images_with_sizes(
        &self,
        msg_ref: &MsgRef,
        images: &[String],
        sizes: &HashMap<String, u64>,
        allow_requeue_on_initial: bool,
    ) -> Result<bool> {
        let tx = self.begin_immediate()?;
        let (changed, _) = self.sync_message_images_in_conn(
            &tx,
            msg_ref,
            images,
            sizes,
            allow_requeue_on_initial,
        )?;
        tx.commit()?;
        Ok(changed)
    }

    fn sync_message_images_in_conn(
        &self,
        conn: &Connection,
        msg_ref: &MsgRef,
        images: &[String],
        sizes: &HashMap<String, u64>,
        allow_requeue_on_initial: bool,
    ) -> Result<(bool, Option<String>)> {
        let mut cleaned: Vec<String> = Vec::new();
        for s in images {
            let trimmed = s.trim();
            if !trimmed.is_empty() && !cleaned.iter().any(|x| x == trimmed) {
                cleaned.push(trimmed.to_string());
            }
        }
        if cleaned.is_empty() || image_slice_quality_with_sizes(&cleaned, sizes).0 == 0 {
            return Ok((false, None));
        }

        let direct_todo: Option<(String, String)> = conn
            .query_row(
                "SELECT id, images_json FROM todos WHERE source = ?1 AND cid = ?2 AND msg_id = ?3 LIMIT 1",
                params![msg_ref.source, msg_ref.conv_id, msg_ref.msg_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let task_msg: Option<(String, String, String)> = conn
            .query_row(
                "SELECT id, task_id, images_json FROM task_messages WHERE source = ?1 AND cid = ?2 AND msg_id = ?3 LIMIT 1",
                params![msg_ref.source, msg_ref.conv_id, msg_ref.msg_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;

        if direct_todo.is_none() && task_msg.is_none() {
            return Ok((false, None));
        }

        let mut any_changed = false;
        let mut initial_backfill = false;
        let mut old_msg_images: Vec<String> = Vec::new();
        let mut msg_upgraded = false;

        if let Some((tm_id, _, tm_images_json)) = &task_msg {
            let old_tm: Vec<String> = parse_clean_images_json(tm_images_json);
            if should_upgrade_images_with_sizes(&old_tm, &cleaned, sizes) {
                if old_tm.is_empty() {
                    initial_backfill = true;
                }
                let next_json = serde_json::to_string(&cleaned)?;
                let changed = conn.execute(
                    "UPDATE task_messages SET images_json = ?2 WHERE id = ?1",
                    params![tm_id, next_json],
                )?;
                if changed > 0 {
                    any_changed = true;
                    msg_upgraded = true;
                    old_msg_images = old_tm;
                }
            }
        }

        if let Some((todo_id, todo_images_json)) = &direct_todo {
            let old_todo: Vec<String> = parse_clean_images_json(todo_images_json);
            let candidate_todo = if old_todo.is_empty() {
                cleaned.clone()
            } else if let Some((tm_id, _, _)) = &task_msg {
                if msg_upgraded {
                    merge_replaced_images(&old_todo, &old_msg_images, &cleaned)
                } else if !cleaned.iter().all(|p| old_todo.iter().any(|o| o == p)) {
                    // 兜底修复：task_messages 已是新路径，但历史 todos.images_json 仍滞留在旧路径。
                    // 向上传播 SQLite 错误而非吞错，防止查询失败时误把兄弟消息图片视作陈旧路径清空。
                    let mut sibling_paths: HashSet<String> = HashSet::new();
                    let mut stmt = conn.prepare(
                        "SELECT images_json FROM task_messages \
                         WHERE task_id = ?1 AND id != ?2 AND images_json != '[]'",
                    )?;
                    let sibling_rows = stmt
                        .query_map(params![todo_id, tm_id], |r| r.get::<_, String>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    for raw in sibling_rows {
                        for p in parse_clean_images_json(&raw) {
                            sibling_paths.insert(p);
                        }
                    }
                    let stale_for_this_msg: Vec<String> = old_todo
                        .iter()
                        .filter(|p| !sibling_paths.contains(p.as_str()))
                        .cloned()
                        .collect();
                    merge_replaced_images(&old_todo, &stale_for_this_msg, &cleaned)
                } else {
                    old_todo.clone()
                }
            } else {
                cleaned.clone()
            };
            if should_upgrade_images_with_sizes(&old_todo, &candidate_todo, sizes) {
                if old_todo.is_empty() {
                    initial_backfill = true;
                }
                let next_json = serde_json::to_string(&candidate_todo)?;
                let changed = conn.execute(
                    "UPDATE todos SET images_json = ?2 WHERE id = ?1",
                    params![todo_id, next_json],
                )?;
                if changed > 0 {
                    any_changed = true;
                }
            }
        } else if msg_upgraded && !old_msg_images.is_empty() {
            if let Some((_, parent_task_id, _)) = &task_msg {
                if let Some(parent_json) = conn
                    .query_row(
                        "SELECT images_json FROM todos WHERE id = ?1",
                        params![parent_task_id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?
                {
                    let old_parent: Vec<String> = parse_clean_images_json(&parent_json);
                    if old_parent.iter().any(|p| old_msg_images.contains(p)) {
                        let next_parent =
                            merge_replaced_images(&old_parent, &old_msg_images, &cleaned);
                        if should_upgrade_images_with_sizes(&old_parent, &next_parent, sizes) {
                            let next_json = serde_json::to_string(&next_parent)?;
                            conn.execute(
                                "UPDATE todos SET images_json = ?2 WHERE id = ?1",
                                params![parent_task_id, next_json],
                            )?;
                        }
                    }
                }
            }
        }

        if !any_changed {
            return Ok((false, None));
        }

        // 仅当任务原本 0 张图首次补齐图片且允许重入队时，才触发重新分析（严格校验项目有效）；
        // 模糊预览图升级为高清缓存图时静默刷新路径，绝不额外消耗 Token。
        let mut requeued_detecting_id = None;
        if initial_backfill && allow_requeue_on_initial {
            let target_task_id = direct_todo
                .as_ref()
                .map(|(id, _)| id.as_str())
                .or_else(|| task_msg.as_ref().map(|(_, tid, _)| tid.as_str()));
            if let Some(task_id) = target_task_id {
                let was_detecting = conn
                    .query_row(
                        "SELECT status FROM todos WHERE id = ?1",
                        params![task_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                    .as_deref()
                    == Some("detecting");
                let now = self.now();
                let requeued = conn.execute(
                    "UPDATE todos SET status = 'pending', error = NULL, updated_at = ?2, \
                     status_version = status_version + 1 \
                     WHERE id = ?1 AND status IN ('reviewing', 'failed', 'detecting') \
                       AND (trim(COALESCE(project_ids_json, '')) NOT IN ('', '[]') \
                            OR trim(COALESCE(project_path, '')) != '')",
                    params![task_id, now],
                )?;
                if requeued > 0 && was_detecting {
                    requeued_detecting_id = Some(task_id.to_string());
                }
            }
        }
        Ok((true, requeued_detecting_id))
    }

    /// 列出近期非忽略任务中含有图片（或文本含 `[图片]`）的消息引用及其图片存储状态，
    /// 批量拉取 task_messages 与 todos 路径消除 N+1 逐条查询。
    pub fn list_recent_image_candidates(
        &self,
        source_id: &str,
        since_ms: i64,
        limit: usize,
    ) -> Result<Vec<(MsgRef, StoredImageState)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let lim = limit.min(i64::MAX as usize) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT cid, msg_id, tm_task_id, tm_images, todo_images, parent_images FROM ( \
                 SELECT m.cid AS cid, m.msg_id AS msg_id, m.task_id AS tm_task_id, \
                        m.images_json AS tm_images, NULL AS todo_images, td.images_json AS parent_images, \
                        m.msg_time AS t \
                 FROM task_messages m \
                 JOIN todos td ON td.id = m.task_id \
                 WHERE m.source = ?1 AND td.status != 'ignored' AND m.msg_time >= ?2 \
                   AND (m.images_json != '[]' OR m.content LIKE '%[图片]%') \
                 UNION ALL \
                 SELECT td.cid AS cid, td.msg_id AS msg_id, NULL AS tm_task_id, \
                        NULL AS tm_images, td.images_json AS todo_images, td.images_json AS parent_images, \
                        td.msg_time AS t \
                 FROM todos td \
                 WHERE td.source = ?1 AND td.status != 'ignored' AND td.msg_time >= ?2 \
                   AND (td.images_json != '[]' OR td.content LIKE '%[图片]%') \
             ) ORDER BY t DESC LIMIT ?3",
        )?;
        let raw_rows = stmt
            .query_map(params![source_id, since_ms, lim.saturating_mul(2)], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut order: Vec<(String, String)> = Vec::new();
        let mut tm_by_key: HashMap<(String, String), (String, Vec<String>)> = HashMap::new();
        let mut todo_by_key: HashMap<(String, String), Vec<String>> = HashMap::new();
        let mut parent_by_key: HashMap<(String, String), Vec<String>> = HashMap::new();

        for (cid, msg_id, tm_tid, tm_json, todo_json, parent_json) in raw_rows {
            if cid.is_empty() || msg_id.is_empty() {
                continue;
            }
            let key = (cid, msg_id);
            if !tm_by_key.contains_key(&key)
                && !todo_by_key.contains_key(&key)
                && order.len() < limit
            {
                order.push(key.clone());
            }
            if let (Some(tid), Some(raw)) = (tm_tid, tm_json) {
                tm_by_key
                    .entry(key.clone())
                    .or_insert_with(|| (tid, parse_clean_images_json(&raw)));
            }
            if let Some(raw) = todo_json {
                todo_by_key
                    .entry(key.clone())
                    .or_insert_with(|| parse_clean_images_json(&raw));
            }
            if let Some(raw) = parent_json {
                parent_by_key
                    .entry(key)
                    .or_insert_with(|| parse_clean_images_json(&raw));
            }
        }

        let mut out = Vec::with_capacity(order.len());
        for (cid, msg_id) in order {
            let key = (cid.clone(), msg_id.clone());
            let mut state = StoredImageState::default();
            let mut push_all = |paths: &[String]| {
                for p in paths {
                    if !state.all_paths.iter().any(|x| x == p) {
                        state.all_paths.push(p.clone());
                    }
                }
            };
            let direct_todo_imgs = todo_by_key.get(&key);
            if let Some(todo_imgs) = direct_todo_imgs {
                push_all(todo_imgs);
            }
            if let Some((_, tm_imgs)) = tm_by_key.get(&key) {
                push_all(tm_imgs);
                if let Some(todo_imgs) = direct_todo_imgs {
                    state.todo_out_of_sync = !tm_imgs.is_empty()
                        && !tm_imgs.iter().all(|p| todo_imgs.iter().any(|o| o == p));
                } else if let Some(parent_imgs) = parent_by_key.get(&key) {
                    push_all(parent_imgs);
                }
                state.msg_images = tm_imgs.clone();
            } else if let Some(todo_imgs) = direct_todo_imgs {
                state.msg_images = todo_imgs.clone();
            }
            out.push((MsgRef::new(source_id, cid, msg_id), state));
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_closed_task_message_with_images(
        &self,
        task_id: &str,
        msg_ref: &MsgRef,
        sender_id: &str,
        sender_name: &str,
        is_mine: bool,
        content: &str,
        reply_body: &str,
        msg_time: i64,
        images: &[String],
    ) -> Result<()> {
        let id = Uuid::new_v4().to_string();
        let images_json = serde_json::to_string(images)?;
        self.conn.execute(
            "INSERT OR IGNORE INTO task_messages \
             (id, task_id, source, cid, msg_id, msg_key, sender_id, sender_name, is_mine, content, reply_body, msg_time, auto_merged, images_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1, ?13)",
            params![
                id,
                task_id,
                msg_ref.source,
                msg_ref.conv_id,
                msg_ref.msg_id,
                msg_ref.display_key(),
                sender_id,
                sender_name,
                if is_mine { 1 } else { 0 },
                content,
                reply_body,
                msg_time,
                images_json
            ],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------ todos
    pub fn insert_todo_if_new(&self, todo: &NewTodo) -> Result<Option<Todo>> {
        self.insert_todo_with_first_message(todo, &todo.content, &todo.content, &todo.images)
    }

    pub fn insert_todo_with_first_message(
        &self,
        todo: &NewTodo,
        first_msg_content: &str,
        first_msg_reply_body: &str,
        first_msg_images: &[String],
    ) -> Result<Option<Todo>> {
        self.create_todo_atomic(&CreateTodoAtomicParams {
            todo,
            initial_status: "pending",
            first_msg_content,
            first_msg_reply_body,
            first_msg_images,
            preceding: &[],
            extra_messages: &[],
        })
    }

    /// 原子创建任务：在单个 `BEGIN IMMEDIATE` 事务中检查 `todos`/`task_messages` 是否已占用首条消息、
    /// 以目标初始状态落库 `todos`、写入首条消息、回补前文并写入合批剩余消息，所有错误完整传播，
    /// 彻底杜绝重复跨任务占有、伪造 `init-*` 消息及中途失败留下的误跑 `pending` 脏任务。
    pub fn create_todo_atomic(&self, p: &CreateTodoAtomicParams<'_>) -> Result<Option<Todo>> {
        let tx = self.begin_immediate()?;
        let todo = p.todo;
        let already_claimed: bool = tx
            .query_row(
                "SELECT EXISTS( \
                   SELECT 1 FROM todos WHERE source = ?1 AND cid = ?2 AND msg_id = ?3 \
                   UNION ALL \
                   SELECT 1 FROM task_messages WHERE source = ?1 AND cid = ?2 AND msg_id = ?3 \
                 )",
                params![todo.source, todo.cid, todo.msg_id],
                |r| Ok(r.get::<_, i64>(0)? != 0),
            )?;
        if already_claimed {
            return Ok(None);
        }

        let id = Uuid::new_v4().to_string();
        let project_ids_json = serde_json::to_string(&todo.project_ids)?;
        let images_json = serde_json::to_string(&todo.images)?;
        let first_images_json = serde_json::to_string(p.first_msg_images)?;
        let usage_json = todo
            .usage
            .as_ref()
            .filter(|u| u.is_positive())
            .and_then(|u| serde_json::to_string(u).ok());
        let changed = tx.execute(
            "INSERT OR IGNORE INTO todos (id, source, msg_key, msg_id, cid, conv_type, conv_title, sender_id, sender_name, \
                 project_path, content, msg_time, trigger, status, created_at, updated_at, custom_prompt, \
                 title, intent, project_ids_json, routing_mode, routing_reason, context_summary, recent_context, images_json, \
                 usage_json, usage_model) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26)",
            params![
                id,
                todo.source,
                todo.msg_key,
                todo.msg_id,
                todo.cid,
                todo.conv_type,
                todo.conv_title,
                todo.sender_id,
                todo.sender_name,
                todo.project_path,
                todo.content,
                todo.msg_time,
                todo.trigger,
                p.initial_status,
                todo.created_at,
                todo.custom_prompt,
                todo.title,
                todo.intent,
                project_ids_json,
                todo.routing_mode,
                todo.routing_reason,
                todo.context_summary,
                todo.recent_context,
                images_json,
                usage_json,
                todo.usage_model
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }

        tx.execute(
            "INSERT INTO task_messages \
             (id, task_id, source, cid, msg_id, msg_key, sender_id, sender_name, is_mine, content, reply_body, msg_time, auto_merged, images_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?10, ?11, 0, ?12)",
            params![
                Uuid::new_v4().to_string(),
                id,
                todo.source,
                todo.cid,
                todo.msg_id,
                todo.msg_key,
                todo.sender_id,
                todo.sender_name,
                p.first_msg_content,
                p.first_msg_reply_body,
                todo.msg_time,
                first_images_json
            ],
        )?;

        for m in p.preceding {
            let m_imgs = serde_json::to_string(&m.images)?;
            tx.execute(
                "INSERT OR IGNORE INTO task_messages \
                 (id, task_id, source, cid, msg_id, msg_key, sender_id, sender_name, is_mine, content, reply_body, msg_time, auto_merged, images_json) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9, ?10, ?11, 0, ?12)",
                params![
                    Uuid::new_v4().to_string(),
                    id,
                    m.msg_ref.source,
                    m.msg_ref.conv_id,
                    m.msg_ref.msg_id,
                    m.msg_ref.display_key(),
                    m.sender_id,
                    m.sender_name,
                    m.content,
                    m.reply_body,
                    m.msg_time,
                    m_imgs
                ],
            )?;
        }

        for extra in p.extra_messages {
            let e_imgs = serde_json::to_string(extra.images)?;
            tx.execute(
                "INSERT OR IGNORE INTO task_messages \
                 (id, task_id, source, cid, msg_id, msg_key, sender_id, sender_name, is_mine, content, reply_body, msg_time, auto_merged, images_json) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    Uuid::new_v4().to_string(),
                    id,
                    extra.msg_ref.source,
                    extra.msg_ref.conv_id,
                    extra.msg_ref.msg_id,
                    extra.msg_ref.display_key(),
                    extra.sender_id,
                    extra.sender_name,
                    if extra.is_mine { 1 } else { 0 },
                    extra.content,
                    extra.reply_body,
                    extra.msg_time,
                    if extra.auto_merged { 1 } else { 0 },
                    e_imgs
                ],
            )?;
        }

        tx.commit()?;
        self.get_todo(&id)
    }

    fn hydrate_todo(&self, mut todo: Todo) -> Result<Todo> {
        let msgs = self.list_task_messages(&todo.id)?;
        if msgs.is_empty() {
            todo.messages = vec![TaskMessage {
                id: format!("init-{}", todo.id),
                task_id: todo.id.clone(),
                source: todo.source.clone(),
                cid: todo.cid.clone(),
                msg_id: todo.msg_id.clone(),
                msg_key: todo.msg_key.clone(),
                sender_id: todo.sender_id.clone(),
                sender_name: todo.sender_name.clone(),
                is_mine: false,
                content: todo.content.clone(),
                reply_body: todo.content.clone(),
                images: todo.images.clone(),
                msg_time: todo.msg_time,
                auto_merged: false,
            }];
        } else {
            todo.messages = msgs;
        }
        Ok(todo)
    }

    fn hydrate_todos(&self, todos: Vec<Todo>) -> Result<Vec<Todo>> {
        if todos.is_empty() {
            return Ok(todos);
        }
        let mut by_task: HashMap<String, Vec<TaskMessage>> = HashMap::new();
        for chunk in todos.chunks(400) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT id, task_id, source, cid, msg_id, msg_key, sender_id, sender_name, is_mine, \
                 content, reply_body, msg_time, auto_merged, images_json \
                 FROM task_messages WHERE task_id IN ({placeholders}) ORDER BY msg_time ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let iter = chunk.iter().map(|todo| todo.id.as_str());
            let msgs = stmt
                .query_map(rusqlite::params_from_iter(iter), row_to_task_message)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for msg in msgs {
                by_task.entry(msg.task_id.clone()).or_default().push(msg);
            }
        }

        let mut out = Vec::with_capacity(todos.len());
        for mut todo in todos {
            let msgs = by_task.remove(&todo.id).unwrap_or_default();
            if msgs.is_empty() {
                todo.messages = vec![TaskMessage {
                    id: format!("init-{}", todo.id),
                    task_id: todo.id.clone(),
                    source: todo.source.clone(),
                    cid: todo.cid.clone(),
                    msg_id: todo.msg_id.clone(),
                    msg_key: todo.msg_key.clone(),
                    sender_id: todo.sender_id.clone(),
                    sender_name: todo.sender_name.clone(),
                    is_mine: false,
                    content: todo.content.clone(),
                    reply_body: todo.content.clone(),
                    images: todo.images.clone(),
                    msg_time: todo.msg_time,
                    auto_merged: false,
                }];
            } else {
                todo.messages = msgs;
            }
            out.push(todo);
        }
        Ok(out)
    }

    pub fn get_todo(&self, id: &str) -> Result<Option<Todo>> {
        let todo = self
            .conn
            .query_row(
                &format!("SELECT {TODO_COLS} FROM todos WHERE id = ?1"),
                params![id],
                row_to_todo,
            )
            .optional()?;
        match todo {
            Some(t) => Ok(Some(self.hydrate_todo(t)?)),
            None => Ok(None),
        }
    }

    fn require_todo(&self, id: &str) -> Result<Todo> {
        self.get_todo(id)?
            .ok_or_else(|| CoreError::msg("任务不存在"))
    }

    pub fn list_todos(&self) -> Result<Vec<Todo>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TODO_COLS} FROM todos ORDER BY updated_at DESC LIMIT 500"
        ))?;
        let raw: Vec<Todo> = stmt
            .query_map([], row_to_todo)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        self.hydrate_todos(raw)
    }

    pub fn list_unfinished_todos(&self) -> Result<Vec<Todo>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TODO_COLS} FROM todos \
             WHERE status IN ('captured', 'pending', 'detecting', 'reviewing', 'failed', 'stopped') \
             ORDER BY updated_at DESC LIMIT 500"
        ))?;
        let raw: Vec<Todo> = stmt
            .query_map([], row_to_todo)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        self.hydrate_todos(raw)
    }

    pub fn list_unfinished_todos_for_source(&self, source: &str) -> Result<Vec<Todo>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TODO_COLS} FROM todos \
             WHERE source = ?1 AND status IN ('captured', 'pending', 'detecting', 'reviewing', 'failed', 'stopped') \
             ORDER BY updated_at DESC LIMIT 500"
        ))?;
        let raw: Vec<Todo> = stmt
            .query_map(params![source], row_to_todo)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        self.hydrate_todos(raw)
    }

    /// 列出指定数据源下处于 `captured` / `pending` / `detecting` 状态的全部活跃任务（撤回联动专用）。
    pub fn list_active_todos_for_source(&self, source: &str) -> Result<Vec<Todo>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TODO_COLS} FROM todos \
             WHERE source = ?1 AND status IN ('captured', 'pending', 'detecting') \
             ORDER BY updated_at DESC"
        ))?;
        let raw: Vec<Todo> = stmt
            .query_map(params![source], row_to_todo)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        self.hydrate_todos(raw)
    }

    pub fn list_unfinished_todos_in_conv(
        &self,
        source: &str,
        cid: &str,
        limit: usize,
    ) -> Result<Vec<Todo>> {
        let lim = limit.min(i64::MAX as usize) as i64;
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TODO_COLS} FROM todos \
             WHERE source = ?1 AND cid = ?2 AND status IN ('captured', 'pending', 'detecting', 'reviewing', 'failed', 'stopped') \
             ORDER BY updated_at DESC LIMIT ?3"
        ))?;
        let raw: Vec<Todo> = stmt
            .query_map(params![source, cid, lim], row_to_todo)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        self.hydrate_todos(raw)
    }

    pub fn latest_unfinished_todo_in_conv(&self, source: &str, cid: &str) -> Result<Option<Todo>> {
        let todo = self
            .conn
            .query_row(
                &format!(
                    "SELECT {TODO_COLS} FROM todos \
                     WHERE source = ?1 AND cid = ?2 AND status IN ('captured', 'pending', 'detecting', 'reviewing', 'failed', 'stopped') \
                     ORDER BY updated_at DESC LIMIT 1"
                ),
                params![source, cid],
                row_to_todo,
            )
            .optional()?;
        match todo {
            Some(t) => Ok(Some(self.hydrate_todo(t)?)),
            None => Ok(None),
        }
    }

    pub fn recent_closed_todos_in_conv(
        &self,
        source: &str,
        cid: &str,
        since_ms: i64,
        limit: usize,
    ) -> Result<Vec<Todo>> {
        let lim = limit.min(i64::MAX as usize) as i64;
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TODO_COLS} FROM todos \
             WHERE source = ?1 AND cid = ?2 AND status IN ('done', 'voided') AND updated_at >= ?3 \
             ORDER BY updated_at DESC LIMIT ?4"
        ))?;
        let raw: Vec<Todo> = stmt
            .query_map(params![source, cid, since_ms, lim], row_to_todo)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        self.hydrate_todos(raw)
    }

    /// 通过三元组 `(source, cid, msg_id)` 精确查找对应任务（不再从字符串反解析 ID）。
    pub fn find_todo_by_msg_ref(
        &self,
        source: &str,
        cid: &str,
        msg_id: &str,
    ) -> Result<Option<Todo>> {
        let direct = self
            .conn
            .query_row(
                &format!(
                    "SELECT {TODO_COLS} FROM todos WHERE source = ?1 AND cid = ?2 AND msg_id = ?3 LIMIT 1"
                ),
                params![source, cid, msg_id],
                row_to_todo,
            )
            .optional()?;
        if let Some(t) = direct {
            return Ok(Some(self.hydrate_todo(t)?));
        }
        let task_id: Option<String> = self
            .conn
            .query_row(
                "SELECT task_id FROM task_messages WHERE source = ?1 AND cid = ?2 AND msg_id = ?3 LIMIT 1",
                params![source, cid, msg_id],
                |row| row.get(0),
            )
            .optional()?;
        match task_id {
            Some(id) => self.get_todo(&id),
            None => Ok(None),
        }
    }

    pub fn take_next_pending(&self) -> Result<Option<Todo>> {
        let tx = self.begin_immediate()?;
        let next_id: Option<String> = tx
            .query_row(
                "SELECT id FROM todos WHERE status = 'pending' ORDER BY updated_at ASC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let Some(todo_id) = next_id else {
            return Ok(None);
        };
        let now = self.now();
        let changed = tx.execute(
            "UPDATE todos SET status = 'detecting', error = NULL, updated_at = ?2, \
             status_version = status_version + 1 WHERE id = ?1 AND status = 'pending'",
            params![todo_id, now],
        )?;
        tx.commit()?;
        if changed == 0 {
            return Ok(None);
        }
        self.get_todo(&todo_id)
    }

    pub fn todo_status_version(&self, id: &str) -> Result<i64> {
        let version = self.conn.query_row(
            "SELECT status_version FROM todos WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )?;
        Ok(version)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_todo_routing(
        &self,
        id: &str,
        title: &str,
        intent: &str,
        project_path: &str,
        project_ids: &[String],
        routing_mode: &str,
        routing_reason: &str,
    ) -> Result<Todo> {
        let now = self.now();
        let project_ids_json = serde_json::to_string(project_ids)?;
        self.conn.execute(
            "UPDATE todos SET title=?2, intent=?3, project_path=?4, project_ids_json=?5, \
             routing_mode=?6, routing_reason=?7, updated_at=?8 WHERE id=?1",
            params![
                id,
                title,
                intent,
                project_path,
                project_ids_json,
                routing_mode,
                routing_reason,
                now
            ],
        )?;
        self.require_todo(id)
    }

    pub fn complete_todo(&self, id: &str) -> Result<Todo> {
        let now = self.now();
        self.conn.execute(
            "UPDATE todos SET status = 'done', completed_at = ?2, updated_at = ?2, error = NULL, \
             status_version = status_version + 1 WHERE id = ?1",
            params![id, now],
        )?;
        self.require_todo(id)
    }

    pub fn void_todo(&self, id: &str) -> Result<Todo> {
        let now = self.now();
        self.conn.execute(
            "UPDATE todos SET status = 'voided', completed_at = NULL, error = NULL, updated_at = ?2, \
             status_version = status_version + 1 WHERE id = ?1",
            params![id, now],
        )?;
        self.require_todo(id)
    }

    pub fn ignore_todo(&self, id: &str, reason: Option<&str>) -> Result<Todo> {
        let now = self.now();
        if let Some(r) = reason {
            self.conn.execute(
                "UPDATE todos SET status = 'ignored', intent = 'chitchat', routing_reason = ?2, \
                 completed_at = NULL, error = NULL, updated_at = ?3, \
                 status_version = status_version + 1 WHERE id = ?1",
                params![id, r, now],
            )?;
        } else {
            self.conn.execute(
                "UPDATE todos SET status = 'ignored', completed_at = NULL, error = NULL, updated_at = ?2, \
                 status_version = status_version + 1 WHERE id = ?1",
                params![id, now],
            )?;
        }
        self.require_todo(id)
    }

    pub fn ignore_todo_if_active(&self, id: &str, reason: &str) -> Result<bool> {
        let now = self.now();
        let changed = self.conn.execute(
            "UPDATE todos SET status = 'ignored', intent = 'chitchat', routing_reason = ?2, \
             error = NULL, updated_at = ?3, status_version = status_version + 1 \
             WHERE id = ?1 AND status IN ('captured', 'pending', 'detecting')",
            params![id, reason, now],
        )?;
        Ok(changed > 0)
    }

    pub fn restore_todo(&self, id: &str) -> Result<Todo> {
        self.restore_todo_with_analyze(id, true)
    }

    pub fn restore_todo_with_analyze(&self, id: &str, analyze_enabled: bool) -> Result<Todo> {
        let now = self.now();
        let fallback_status = if analyze_enabled { "pending" } else { "captured" };
        let changed = self.conn.execute(
            "UPDATE todos SET \
               status = CASE \
                 WHEN length(trim(COALESCE(report_md, ''))) > 0 THEN 'reviewing' \
                 WHEN routing_mode = 'revoked' THEN 'stopped' \
                 ELSE ?3 \
               END, \
               intent = CASE WHEN intent = 'chitchat' THEN 'general' ELSE intent END, \
               error = NULL, completed_at = NULL, updated_at = ?2, \
               status_version = status_version + 1 \
             WHERE id = ?1 AND status IN ('done', 'voided', 'ignored')",
            params![id, now, fallback_status],
        )?;
        if changed == 0 {
            return Err(CoreError::msg("仅已完成、已作废或已过滤的任务可以还原"));
        }
        self.require_todo(id)
    }

    pub fn recheck_todo(&self, id: &str) -> Result<Todo> {
        let now = self.now();
        let changed = self.conn.execute(
            "UPDATE todos SET \
               status = 'pending', \
               intent = CASE WHEN intent = 'chitchat' THEN 'general' ELSE intent END, \
               routing_mode = CASE WHEN routing_mode = 'revoked' THEN 'unassigned' ELSE routing_mode END, \
               error = NULL, report_md = NULL, reply_draft = NULL, \
               sql_snippet = NULL, tool_trace_json = '[]', dsh_duration_ms = NULL, copied_at = NULL, \
               completed_at = NULL, updated_at = ?2, status_version = status_version + 1 WHERE id = ?1",
            params![id, now],
        )?;
        if changed == 0 {
            return Err(CoreError::msg("任务不存在"));
        }
        self.require_todo(id)
    }

    pub fn stop_todo(&self, id: &str) -> Result<Todo> {
        let now = self.now();
        self.conn.execute(
            "UPDATE todos SET status = 'stopped', error = NULL, updated_at = ?2, \
             status_version = status_version + 1 \
             WHERE id = ?1 AND status IN ('pending', 'detecting')",
            params![id, now],
        )?;
        self.require_todo(id)
    }

    pub fn stop_todo_if_active(&self, id: &str, reason: Option<&str>) -> Result<bool> {
        let now = self.now();
        let changed = if let Some(r) = reason.map(str::trim).filter(|s| !s.is_empty()) {
            self.conn.execute(
                "UPDATE todos SET status = 'stopped', error = NULL, routing_reason = ?2, \
                 updated_at = ?3, status_version = status_version + 1 \
                 WHERE id = ?1 AND status IN ('captured', 'pending', 'detecting')",
                params![id, r, now],
            )?
        } else {
            self.conn.execute(
                "UPDATE todos SET status = 'stopped', error = NULL, updated_at = ?2, \
                 status_version = status_version + 1 \
                 WHERE id = ?1 AND status IN ('captured', 'pending', 'detecting')",
                params![id, now],
            )?
        };
        Ok(changed > 0)
    }

    pub fn stop_detection_if_active(&self, id: &str, expected_status_version: i64) -> Result<bool> {
        let now = self.now();
        let changed = self.conn.execute(
            "UPDATE todos SET status = 'stopped', error = NULL, updated_at = ?2, \
             status_version = status_version + 1 \
             WHERE id = ?1 AND status = 'detecting' AND status_version = ?3",
            params![id, now, expected_status_version],
        )?;
        Ok(changed > 0)
    }

    pub fn set_todo_projects(
        &self,
        id: &str,
        project_ids: &[String],
        project_path: &str,
        routing_mode: &str,
        routing_reason: &str,
    ) -> Result<Todo> {
        let now = self.now();
        let project_ids_json = serde_json::to_string(project_ids)?;
        self.conn.execute(
            "UPDATE todos SET project_ids_json = ?2, project_path = ?3, routing_mode = ?4, \
             routing_reason = ?5, \
             updated_at = CASE WHEN status IN ('done', 'voided', 'ignored') THEN updated_at ELSE ?6 END \
             WHERE id = ?1",
            params![
                id,
                project_ids_json,
                project_path,
                routing_mode,
                routing_reason,
                now
            ],
        )?;
        self.require_todo(id)
    }

    pub fn reassign_todo_projects(
        &self,
        id: &str,
        project_ids: &[String],
        project_path: &str,
        routing_mode: &str,
        routing_reason: &str,
    ) -> Result<Todo> {
        let now = self.now();
        let project_ids_json = serde_json::to_string(project_ids)?;
        self.conn.execute(
            "UPDATE todos SET project_ids_json = ?2, project_path = ?3, routing_mode = ?4, \
             routing_reason = ?5, status = 'stopped', error = NULL, report_md = NULL, \
             reply_draft = NULL, sql_snippet = NULL, tool_trace_json = '[]', \
             dsh_duration_ms = NULL, copied_at = NULL, completed_at = NULL, updated_at = ?6, \
             status_version = status_version + 1 \
             WHERE id = ?1",
            params![
                id,
                project_ids_json,
                project_path,
                routing_mode,
                routing_reason,
                now
            ],
        )?;
        self.require_todo(id)
    }

    pub fn finish_detection(
        &self,
        id: &str,
        report_md: &str,
        reply_draft: &str,
        sql_snippet: Option<&str>,
        tool_trace: &[ToolTraceEntry],
        duration_ms: i64,
    ) -> Result<Todo> {
        let now = self.now();
        let trace_json = serde_json::to_string(tool_trace)?;
        self.conn.execute(
            "UPDATE todos SET status = 'reviewing', error = NULL, report_md = ?2, reply_draft = ?3, \
             sql_snippet = ?4, tool_trace_json = ?5, dsh_duration_ms = ?6, updated_at = ?7, \
             status_version = status_version + 1 WHERE id = ?1",
            params![
                id,
                report_md,
                reply_draft,
                sql_snippet,
                trace_json,
                duration_ms,
                now
            ],
        )?;
        self.require_todo(id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish_detection_if_active(
        &self,
        id: &str,
        expected_status_version: i64,
        report_md: &str,
        reply_draft: &str,
        sql_snippet: Option<&str>,
        tool_trace: &[ToolTraceEntry],
        duration_ms: i64,
    ) -> Result<bool> {
        let now = self.now();
        let trace_json = serde_json::to_string(tool_trace)?;
        let changed = self.conn.execute(
            "UPDATE todos SET status = 'reviewing', error = NULL, report_md = ?2, reply_draft = ?3, \
             sql_snippet = ?4, tool_trace_json = ?5, dsh_duration_ms = ?6, updated_at = ?7, \
             status_version = status_version + 1 \
             WHERE id = ?1 AND status = 'detecting' AND status_version = ?8",
            params![
                id,
                report_md,
                reply_draft,
                sql_snippet,
                trace_json,
                duration_ms,
                now,
                expected_status_version
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn fail_detection(&self, id: &str, error: &str) -> Result<Todo> {
        let now = self.now();
        self.conn.execute(
            "UPDATE todos SET status = 'failed', error = ?2, updated_at = ?3, \
             status_version = status_version + 1 WHERE id = ?1",
            params![id, error, now],
        )?;
        self.require_todo(id)
    }

    pub fn fail_detection_if_active(
        &self,
        id: &str,
        expected_status_version: i64,
        error: &str,
    ) -> Result<bool> {
        let now = self.now();
        let changed = self.conn.execute(
            "UPDATE todos SET status = 'failed', error = ?2, updated_at = ?3, \
             status_version = status_version + 1 \
             WHERE id = ?1 AND status = 'detecting' AND status_version = ?4",
            params![id, error, now, expected_status_version],
        )?;
        Ok(changed > 0)
    }

    pub fn add_todo_usage(&self, id: &str, delta: &TokenUsage, model: &str) -> Result<bool> {
        if !delta.is_positive() {
            return Ok(false);
        }
        let tx = self.begin_immediate()?;
        let existing: Option<(Option<String>, String)> = tx
            .query_row(
                "SELECT usage_json, usage_model FROM todos WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((prev_json, prev_model)) = existing else {
            return Ok(false);
        };
        let prev = prev_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<TokenUsage>(s).ok());
        let merged = TokenUsage::merge(prev, Some(delta.clone()));
        let next_json = merged.as_ref().and_then(|u| serde_json::to_string(u).ok());
        let next_model = if !model.trim().is_empty() {
            model.trim().to_string()
        } else {
            prev_model
        };
        let changed = tx.execute(
            "UPDATE todos SET usage_json = ?2, usage_model = ?3 WHERE id = ?1",
            params![id, next_json, next_model],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn save_draft(&self, id: &str, reply: &str) -> Result<Todo> {
        let now = self.now();
        self.conn.execute(
            "UPDATE todos SET reply_draft = ?2, \
             updated_at = CASE WHEN status IN ('done', 'voided', 'ignored') THEN updated_at ELSE ?3 END \
             WHERE id = ?1",
            params![id, reply, now],
        )?;
        self.require_todo(id)
    }

    pub fn mark_copied(&self, id: &str) -> Result<Todo> {
        let now = self.now();
        self.conn.execute(
            "UPDATE todos SET copied_at = ?2, \
             updated_at = CASE WHEN status IN ('done', 'voided', 'ignored') THEN updated_at ELSE ?2 END \
             WHERE id = ?1",
            params![id, now],
        )?;
        self.require_todo(id)
    }

    pub fn delete_todo(&self, id: &str) -> Result<()> {
        let tx = self.begin_immediate()?;
        tx.execute("DELETE FROM detection_runs WHERE todo_id = ?1", params![id])?;
        tx.execute("DELETE FROM todos WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn todo_count(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM todos", [], |row| row.get(0))?)
    }

    // ------------------------------------------------------------------ 诊断审计日志与导出查询
    fn dedup_ids(ids: &[String]) -> Vec<&str> {
        let mut seen: HashSet<&str> = HashSet::new();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let s = id.as_str();
            if seen.insert(s) {
                out.push(s);
            }
        }
        out
    }

    pub fn list_todos_for_cids_since(&self, cids: &[String], since_ms: i64) -> Result<Vec<Todo>> {
        let unique = Self::dedup_ids(cids);
        if unique.is_empty() {
            return Ok(Vec::new());
        }
        const CHUNK: usize = 400;
        let mut raw: Vec<Todo> = Vec::new();
        for chunk in unique.chunks(CHUNK) {
            let placeholders = (0..chunk.len())
                .map(|i| format!("?{}", i + 2))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT {TODO_COLS} FROM todos \
                 WHERE cid IN ({placeholders}) AND (msg_time >= ?1 OR updated_at >= ?1) \
                 ORDER BY msg_time ASC, created_at ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let mut bind_vals: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 1);
            bind_vals.push(&since_ms);
            for cid in chunk {
                bind_vals.push(cid);
            }
            let batch = stmt
                .query_map(bind_vals.as_slice(), row_to_todo)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            raw.extend(batch);
        }
        raw.sort_by(|a, b| a.msg_time.cmp(&b.msg_time).then(a.created_at.cmp(&b.created_at)));
        self.hydrate_todos(raw)
    }

    pub fn list_todos_for_source_cids_since(
        &self,
        source: &str,
        cids: &[String],
        since_ms: i64,
    ) -> Result<Vec<Todo>> {
        let unique = Self::dedup_ids(cids);
        if unique.is_empty() {
            return Ok(Vec::new());
        }
        const CHUNK: usize = 400;
        let mut raw: Vec<Todo> = Vec::new();
        for chunk in unique.chunks(CHUNK) {
            let placeholders = (0..chunk.len())
                .map(|i| format!("?{}", i + 3))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT {TODO_COLS} FROM todos \
                 WHERE source = ?1 AND cid IN ({placeholders}) AND (msg_time >= ?2 OR updated_at >= ?2) \
                 ORDER BY msg_time ASC, created_at ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let mut bind_vals: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 2);
            bind_vals.push(&source);
            bind_vals.push(&since_ms);
            for cid in chunk {
                bind_vals.push(cid);
            }
            let batch = stmt
                .query_map(bind_vals.as_slice(), row_to_todo)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            raw.extend(batch);
        }
        raw.sort_by(|a, b| a.msg_time.cmp(&b.msg_time).then(a.created_at.cmp(&b.created_at)));
        self.hydrate_todos(raw)
    }

    pub fn count_todos_by_source_cid(&self, since_ms: i64) -> Result<HashMap<(String, String), i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT source, cid, COUNT(*) FROM todos WHERE msg_time >= ?1 OR updated_at >= ?1 GROUP BY source, cid",
        )?;
        let mut map = HashMap::new();
        let rows = stmt
            .query_map(params![since_ms], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (source, cid, cnt) in rows {
            map.insert((source, cid), cnt);
        }
        Ok(map)
    }

    pub fn insert_triage_log(&self, entry: &TriageLogEntry) -> Result<()> {
        let id = if entry.id.trim().is_empty() {
            Uuid::new_v4().to_string()
        } else {
            entry.id.clone()
        };
        let msg_keys_json = serde_json::to_string(&entry.msg_keys)?;
        let usage_json = entry
            .usage
            .as_ref()
            .filter(|u| u.is_positive())
            .and_then(|u| serde_json::to_string(u).ok());
        self.conn.execute(
            "INSERT INTO triage_logs \
             (id, source, cid, conv_type, conv_title, sender_id, sender_name, msg_keys_json, \
              first_msg_time, last_msg_time, content, image_count, mentions_me, mentions_all, \
              quote_mid, trigger, is_outbound_reply, stage, outcome, matched_rule, \
              target_todo_id, model, raw_response, decision_json, duration_ms, usage_json, created_at) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27)",
            params![
                id,
                entry.source,
                entry.cid,
                entry.conv_type,
                entry.conv_title,
                entry.sender_id,
                entry.sender_name,
                msg_keys_json,
                entry.first_msg_time,
                entry.last_msg_time,
                entry.content,
                entry.image_count,
                if entry.mentions_me { 1 } else { 0 },
                if entry.mentions_all { 1 } else { 0 },
                entry.quote_mid,
                entry.trigger,
                if entry.is_outbound_reply { 1 } else { 0 },
                entry.stage,
                entry.outcome,
                entry.matched_rule,
                entry.target_todo_id,
                entry.model,
                entry.raw_response,
                entry.decision_json,
                entry.duration_ms,
                usage_json,
                entry.created_at,
            ],
        )?;
        Ok(())
    }

    pub fn insert_detection_run(&self, entry: &DetectionRunEntry) -> Result<()> {
        let id = if entry.id.trim().is_empty() {
            Uuid::new_v4().to_string()
        } else {
            entry.id.clone()
        };
        let project_ids_json = serde_json::to_string(&entry.project_ids)?;
        let project_names_json = serde_json::to_string(&entry.project_names)?;
        let tool_trace_json = serde_json::to_string(&entry.tool_trace)?;
        let usage_json = entry
            .usage
            .as_ref()
            .filter(|u| u.is_positive())
            .and_then(|u| serde_json::to_string(u).ok());
        let tx = self.begin_immediate()?;
        let todo_exists: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM todos WHERE id = ?1)",
                params![entry.todo_id],
                |row| row.get::<_, i64>(0),
            )
            .map(|v| v != 0)?;
        if !todo_exists {
            return Ok(());
        }
        let next_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(run_seq), 0) + 1 FROM detection_runs WHERE todo_id = ?1",
            params![entry.todo_id],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO detection_runs \
             (id, todo_id, run_seq, model, thinking, project_ids_json, project_names_json, \
              allow_expand, expanded, rounds, finish_reason, status, duration_ms, usage_json, \
              tool_trace_json, raw_output, report_md, ai_reply_draft, sql_snippet, error, created_at) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)",
            params![
                id,
                entry.todo_id,
                next_seq,
                entry.model,
                entry.thinking,
                project_ids_json,
                project_names_json,
                if entry.allow_expand { 1 } else { 0 },
                if entry.expanded { 1 } else { 0 },
                entry.rounds,
                entry.finish_reason,
                entry.status,
                entry.duration_ms,
                usage_json,
                tool_trace_json,
                entry.raw_output,
                entry.report_md,
                entry.ai_reply_draft,
                entry.sql_snippet,
                entry.error,
                entry.created_at,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_triage_logs_for_cids(
        &self,
        cids: &[String],
        since_ms: i64,
        until_ms: i64,
    ) -> Result<Vec<TriageLogEntry>> {
        let unique = Self::dedup_ids(cids);
        if unique.is_empty() {
            return Ok(Vec::new());
        }
        const CHUNK: usize = 400;
        let mut rows: Vec<TriageLogEntry> = Vec::new();
        for chunk in unique.chunks(CHUNK) {
            let placeholders = (0..chunk.len())
                .map(|i| format!("?{}", i + 3))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT id, source, cid, conv_type, conv_title, sender_id, sender_name, msg_keys_json, \
                        first_msg_time, last_msg_time, content, image_count, mentions_me, mentions_all, \
                        quote_mid, trigger, is_outbound_reply, stage, outcome, matched_rule, \
                        target_todo_id, model, raw_response, decision_json, duration_ms, usage_json, created_at \
                 FROM triage_logs \
                 WHERE cid IN ({placeholders}) AND last_msg_time >= ?1 AND first_msg_time <= ?2 \
                 ORDER BY first_msg_time ASC, created_at ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let mut bind_vals: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 2);
            bind_vals.push(&since_ms);
            bind_vals.push(&until_ms);
            for cid in chunk {
                bind_vals.push(cid);
            }
            let batch = stmt
                .query_map(bind_vals.as_slice(), row_to_triage_log)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.extend(batch);
        }
        rows.sort_by(|a, b| {
            a.first_msg_time
                .cmp(&b.first_msg_time)
                .then(a.created_at.cmp(&b.created_at))
        });
        Ok(rows)
    }

    pub fn list_triage_logs_for_source_cids(
        &self,
        source: &str,
        cids: &[String],
        since_ms: i64,
        until_ms: i64,
    ) -> Result<Vec<TriageLogEntry>> {
        let unique = Self::dedup_ids(cids);
        if unique.is_empty() {
            return Ok(Vec::new());
        }
        const CHUNK: usize = 400;
        let mut rows: Vec<TriageLogEntry> = Vec::new();
        for chunk in unique.chunks(CHUNK) {
            let placeholders = (0..chunk.len())
                .map(|i| format!("?{}", i + 4))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT id, source, cid, conv_type, conv_title, sender_id, sender_name, msg_keys_json, \
                        first_msg_time, last_msg_time, content, image_count, mentions_me, mentions_all, \
                        quote_mid, trigger, is_outbound_reply, stage, outcome, matched_rule, \
                        target_todo_id, model, raw_response, decision_json, duration_ms, usage_json, created_at \
                 FROM triage_logs \
                 WHERE source = ?1 AND cid IN ({placeholders}) AND last_msg_time >= ?2 AND first_msg_time <= ?3 \
                 ORDER BY first_msg_time ASC, created_at ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let mut bind_vals: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 3);
            bind_vals.push(&source);
            bind_vals.push(&since_ms);
            bind_vals.push(&until_ms);
            for cid in chunk {
                bind_vals.push(cid);
            }
            let batch = stmt
                .query_map(bind_vals.as_slice(), row_to_triage_log)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.extend(batch);
        }
        rows.sort_by(|a, b| {
            a.first_msg_time
                .cmp(&b.first_msg_time)
                .then(a.created_at.cmp(&b.created_at))
        });
        Ok(rows)
    }

    pub fn list_triage_logs_for_todo(&self, todo_id: &str) -> Result<Vec<TriageLogEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, source, cid, conv_type, conv_title, sender_id, sender_name, msg_keys_json, \
                    first_msg_time, last_msg_time, content, image_count, mentions_me, mentions_all, \
                    quote_mid, trigger, is_outbound_reply, stage, outcome, matched_rule, \
                    target_todo_id, model, raw_response, decision_json, duration_ms, usage_json, created_at \
             FROM triage_logs WHERE target_todo_id = ?1 ORDER BY first_msg_time ASC, created_at ASC",
        )?;
        let rows = stmt
            .query_map(params![todo_id], row_to_triage_log)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn count_triage_logs_by_source_cid(
        &self,
        since_ms: i64,
    ) -> Result<HashMap<(String, String), i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT source, cid, COUNT(*) FROM triage_logs WHERE last_msg_time >= ?1 GROUP BY source, cid",
        )?;
        let mut map = HashMap::new();
        let rows = stmt
            .query_map(params![since_ms], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (source, cid, cnt) in rows {
            map.insert((source, cid), cnt);
        }
        Ok(map)
    }

    pub fn list_detection_runs_for_todo_ids(
        &self,
        todo_ids: &[String],
    ) -> Result<Vec<DetectionRunEntry>> {
        let unique = Self::dedup_ids(todo_ids);
        if unique.is_empty() {
            return Ok(Vec::new());
        }
        const CHUNK: usize = 400;
        let mut rows: Vec<DetectionRunEntry> = Vec::new();
        for chunk in unique.chunks(CHUNK) {
            let placeholders = (0..chunk.len())
                .map(|i| format!("?{}", i + 1))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT id, todo_id, run_seq, model, thinking, project_ids_json, project_names_json, \
                        allow_expand, expanded, rounds, finish_reason, status, duration_ms, usage_json, \
                        tool_trace_json, raw_output, report_md, ai_reply_draft, sql_snippet, error, created_at \
                 FROM detection_runs WHERE todo_id IN ({placeholders}) ORDER BY todo_id ASC, run_seq ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let bind_vals: Vec<&dyn rusqlite::ToSql> =
                chunk.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
            let batch = stmt
                .query_map(bind_vals.as_slice(), row_to_detection_run)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.extend(batch);
        }
        rows.sort_by(|a, b| a.todo_id.cmp(&b.todo_id).then(a.run_seq.cmp(&b.run_seq)));
        Ok(rows)
    }

    pub fn prune_audit_logs(&self, older_than_ms: i64) -> Result<()> {
        let tx = self.begin_immediate()?;
        tx.execute(
            "DELETE FROM triage_logs WHERE created_at < ?1",
            params![older_than_ms],
        )?;
        tx.execute(
            "DELETE FROM detection_runs WHERE created_at < ?1",
            params![older_than_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn clear_audit_logs(&self) -> Result<()> {
        let tx = self.begin_immediate()?;
        tx.execute("DELETE FROM triage_logs", [])?;
        tx.execute("DELETE FROM detection_runs", [])?;
        tx.commit()?;
        Ok(())
    }

    pub fn audit_stats(&self) -> Result<AuditStats> {
        let triage_log_count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM triage_logs", [], |row| row.get(0))?;
        let detection_run_count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM detection_runs", [], |row| row.get(0))?;
        Ok(AuditStats {
            triage_log_count,
            detection_run_count,
        })
    }

    // ------------------------------------------------------------------ 推送型数据源短保留缓存 (inbox_messages)
    pub fn upsert_inbox_message(&self, rec: &InboxMessageRecord) -> Result<()> {
        let quote_json = rec
            .msg
            .quote
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let images_json = serde_json::to_string(&rec.msg.images)?;
        let mentions_json = serde_json::to_string(&rec.msg.mentions)?;
        self.conn.execute(
            "INSERT INTO inbox_messages \
             (source, conv_id, msg_id, conv_type, conv_title, peer_id, sender_id, sender_name, \
              sender_is_bot, created_at, text, reply_body, quote_json, images_json, mentions_json, \
              is_mine, is_system, merge_bucket, recalled, received_at) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,0,?19) \
             ON CONFLICT(source, conv_id, msg_id) DO UPDATE SET \
               conv_type = excluded.conv_type, \
               conv_title = CASE WHEN TRIM(excluded.conv_title) != '' THEN excluded.conv_title ELSE inbox_messages.conv_title END, \
               peer_id = CASE WHEN TRIM(excluded.peer_id) != '' THEN excluded.peer_id ELSE inbox_messages.peer_id END, \
               sender_id = excluded.sender_id, \
               sender_name = CASE WHEN TRIM(excluded.sender_name) != '' THEN excluded.sender_name ELSE inbox_messages.sender_name END, \
               sender_is_bot = excluded.sender_is_bot, \
               created_at = excluded.created_at, \
               text = excluded.text, \
               reply_body = excluded.reply_body, \
               quote_json = excluded.quote_json, \
               images_json = excluded.images_json, \
               mentions_json = excluded.mentions_json, \
               is_mine = excluded.is_mine, \
               is_system = excluded.is_system, \
               merge_bucket = excluded.merge_bucket, \
               received_at = MAX(inbox_messages.received_at, excluded.received_at)",
            params![
                rec.msg.msg_ref.source,
                rec.msg.msg_ref.conv_id,
                rec.msg.msg_ref.msg_id,
                rec.conv_kind.as_str(),
                rec.conv_title,
                rec.peer_id,
                rec.msg.sender_id,
                rec.msg.sender_name,
                if rec.msg.sender_is_bot { 1 } else { 0 },
                rec.msg.created_at,
                rec.msg.text,
                rec.msg.reply_body,
                quote_json,
                images_json,
                mentions_json,
                if rec.msg.is_mine { 1 } else { 0 },
                if rec.msg.is_system { 1 } else { 0 },
                i64::from(rec.msg.merge_bucket),
                rec.received_at,
            ],
        )?;
        Ok(())
    }

    pub fn mark_inbox_recalled(&self, msg_ref: &MsgRef, at_ms: i64) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE inbox_messages SET recalled = 1, received_at = MAX(received_at, ?4) \
             WHERE source = ?1 AND conv_id = ?2 AND msg_id = ?3",
            params![msg_ref.source, msg_ref.conv_id, msg_ref.msg_id, at_ms],
        )?;
        Ok(changed > 0)
    }

    pub fn prune_inbox_messages(&self, source: &str, older_than_ms: i64) -> Result<usize> {
        let removed = self.conn.execute(
            "DELETE FROM inbox_messages WHERE source = ?1 AND received_at < ?2",
            params![source, older_than_ms],
        )?;
        Ok(removed)
    }

    pub fn prune_all_inbox_messages(&self, older_than_ms: i64) -> Result<usize> {
        let removed = self.conn.execute(
            "DELETE FROM inbox_messages WHERE received_at < ?1",
            params![older_than_ms],
        )?;
        Ok(removed)
    }

    pub fn inbox_watermark(&self, source: &str) -> Result<String> {
        let (cnt, max_recv, recalled_cnt): (i64, i64, i64) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(MAX(received_at), 0), COALESCE(SUM(recalled), 0) \
             FROM inbox_messages WHERE source = ?1",
            params![source],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        Ok(format!("{cnt}:{max_recv}:{recalled_cnt}"))
    }

    pub fn inbox_conversations(&self, source: &str) -> Result<Vec<ChatConversation>> {
        let mut stmt = self.conn.prepare(
            "SELECT conv_id, conv_type, conv_title, peer_id, MAX(created_at) AS last_active \
             FROM inbox_messages WHERE source = ?1 \
             GROUP BY conv_id ORDER BY last_active DESC",
        )?;
        let rows = stmt
            .query_map(params![source], |row| {
                let conv_id: String = row.get(0)?;
                let conv_type: String = row.get(1)?;
                let title: String = row.get(2)?;
                let peer_id: String = row.get(3)?;
                let last_active: i64 = row.get(4)?;
                Ok(ChatConversation {
                    source: source.to_string(),
                    conv_id: conv_id.clone(),
                    kind: ConvKind::from_str_lossy(&conv_type),
                    title: if title.trim().is_empty() {
                        conv_id
                    } else {
                        title
                    },
                    nick_name: String::new(),
                    peer_id,
                    member_count: 0,
                    last_active,
                    is_bot: false,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn inbox_conversation(&self, source: &str, conv_id: &str) -> Result<Option<ChatConversation>> {
        let row = self
            .conn
            .query_row(
                "SELECT conv_type, conv_title, peer_id, MAX(created_at) \
                 FROM inbox_messages WHERE source = ?1 AND conv_id = ?2 GROUP BY conv_id",
                params![source, conv_id],
                |row| {
                    let conv_type: String = row.get(0)?;
                    let title: String = row.get(1)?;
                    let peer_id: String = row.get(2)?;
                    let last_active: i64 = row.get(3)?;
                    Ok(ChatConversation {
                        source: source.to_string(),
                        conv_id: conv_id.to_string(),
                        kind: ConvKind::from_str_lossy(&conv_type),
                        title: if title.trim().is_empty() {
                            conv_id.to_string()
                        } else {
                            title
                        },
                        nick_name: String::new(),
                        peer_id,
                        member_count: 0,
                        last_active,
                        is_bot: false,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn inbox_fetch_since(
        &self,
        source: &str,
        cursor_ms: i64,
        limit: usize,
    ) -> Result<Vec<ChatMessage>> {
        let lim = (if limit == 0 { 1000 } else { limit }).min(i64::MAX as usize) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT source, conv_id, msg_id, sender_id, sender_name, sender_is_bot, created_at, \
                    text, reply_body, quote_json, images_json, mentions_json, is_mine, is_system, merge_bucket \
             FROM inbox_messages \
             WHERE source = ?1 AND created_at >= ?2 AND recalled = 0 \
             ORDER BY created_at ASC, msg_id ASC LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(params![source, cursor_ms, lim], row_to_inbox_chat_message)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn inbox_history(
        &self,
        source: &str,
        conv_id: &str,
        since_ms: i64,
        until_ms: i64,
        limit: usize,
    ) -> Result<Vec<ChatMessage>> {
        let mut out: Vec<ChatMessage> = if limit > 0 {
            let lim = limit.min(i64::MAX as usize) as i64;
            let mut stmt = self.conn.prepare(
                "SELECT source, conv_id, msg_id, sender_id, sender_name, sender_is_bot, created_at, \
                        text, reply_body, quote_json, images_json, mentions_json, is_mine, is_system, merge_bucket \
                 FROM inbox_messages \
                 WHERE source = ?1 AND conv_id = ?2 AND created_at >= ?3 AND created_at <= ?4 AND recalled = 0 \
                 ORDER BY created_at DESC, msg_id DESC LIMIT ?5",
            )?;
            let mut v = stmt
                .query_map(
                    params![source, conv_id, since_ms, until_ms, lim],
                    row_to_inbox_chat_message,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            v.reverse();
            v
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT source, conv_id, msg_id, sender_id, sender_name, sender_is_bot, created_at, \
                        text, reply_body, quote_json, images_json, mentions_json, is_mine, is_system, merge_bucket \
                 FROM inbox_messages \
                 WHERE source = ?1 AND conv_id = ?2 AND created_at >= ?3 AND created_at <= ?4 AND recalled = 0 \
                 ORDER BY created_at ASC, msg_id ASC",
            )?;
            stmt.query_map(
                params![source, conv_id, since_ms, until_ms],
                row_to_inbox_chat_message,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        out.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.msg_id().cmp(b.msg_id()))
        });
        Ok(out)
    }

    /// 查询指定会话在 `[before_or_at_ms - window_ms, before_or_at_ms]` 内的最近 `limit` 条非系统消息
    /// （直接在 SQL 层过滤系统通知与空消息，避免连续系统通知把真实上下文挤空）。
    pub fn inbox_recent_before(
        &self,
        source: &str,
        conv_id: &str,
        before_or_at_ms: i64,
        window_ms: i64,
        limit: usize,
    ) -> Result<Vec<ChatMessage>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let since_ms = before_or_at_ms.saturating_sub(window_ms);
        let lim = limit.min(i64::MAX as usize) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT source, conv_id, msg_id, sender_id, sender_name, sender_is_bot, created_at, \
                    text, reply_body, quote_json, images_json, mentions_json, is_mine, is_system, merge_bucket \
             FROM inbox_messages \
             WHERE source = ?1 AND conv_id = ?2 AND created_at >= ?3 AND created_at <= ?4 \
               AND recalled = 0 AND is_system = 0 AND (TRIM(text) != '' OR images_json != '[]') \
             ORDER BY created_at DESC, msg_id DESC LIMIT ?5",
        )?;
        let mut rows = stmt
            .query_map(
                params![source, conv_id, since_ms, before_or_at_ms, lim],
                row_to_inbox_chat_message,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.reverse();
        Ok(rows)
    }

    pub fn inbox_recalled(&self, source: &str, refs: &[MsgRef]) -> Result<HashSet<MsgRef>> {
        let mut out = HashSet::new();
        for r in refs.iter().filter(|r| r.source == source) {
            let is_recalled: bool = self
                .conn
                .query_row(
                    "SELECT recalled FROM inbox_messages WHERE source = ?1 AND conv_id = ?2 AND msg_id = ?3",
                    params![r.source, r.conv_id, r.msg_id],
                    |row| Ok(row.get::<_, i64>(0)? != 0),
                )
                .optional()?
                .unwrap_or(false);
            if is_recalled {
                out.insert(r.clone());
            }
        }
        Ok(out)
    }

    pub fn inbox_active_conversations_since(
        &self,
        source: &str,
        since_ms: i64,
        include_bots: bool,
    ) -> Result<Vec<SourceConvActivity>> {
        let bot_filter = if include_bots {
            ""
        } else {
            " AND sender_is_bot = 0"
        };
        let sql = format!(
            "SELECT conv_id, conv_type, conv_title, peer_id, COUNT(*), SUM(is_mine), MAX(created_at) \
             FROM inbox_messages \
             WHERE source = ?1 AND created_at >= ?2 AND recalled = 0 AND is_system = 0{bot_filter} \
             GROUP BY conv_id ORDER BY MAX(created_at) DESC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params![source, since_ms], |row| {
                let conv_id: String = row.get(0)?;
                let conv_type: String = row.get(1)?;
                let title: String = row.get(2)?;
                let peer_id: String = row.get(3)?;
                Ok(SourceConvActivity {
                    source: source.to_string(),
                    conv_id: conv_id.clone(),
                    kind: ConvKind::from_str_lossy(&conv_type),
                    title: if title.trim().is_empty() {
                        conv_id
                    } else {
                        title
                    },
                    peer_id,
                    message_count: row.get(4)?,
                    my_message_count: row.get(5)?,
                    last_message_at: row.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn inbox_messages_for_convs_in_range(
        &self,
        source: &str,
        conv_ids: &[String],
        since_ms: i64,
        until_ms: i64,
    ) -> Result<HashMap<String, Vec<ChatMessage>>> {
        let mut map: HashMap<String, Vec<ChatMessage>> = HashMap::new();
        for cid in conv_ids {
            let rows = self.inbox_history(source, cid, since_ms, until_ms, 0)?;
            if !rows.is_empty() {
                map.insert(cid.clone(), rows);
            }
        }
        Ok(map)
    }

    pub fn inbox_stats(&self, source: &str) -> Result<SourceStats> {
        let (message_count, latest_message_at): (i64, i64) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(MAX(created_at), 0) FROM inbox_messages WHERE source = ?1 AND recalled = 0",
            params![source],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(SourceStats {
            message_count,
            latest_message_at,
        })
    }
}

fn row_to_inbox_chat_message(row: &Row<'_>) -> rusqlite::Result<ChatMessage> {
    let source: String = row.get(0)?;
    let conv_id: String = row.get(1)?;
    let msg_id: String = row.get(2)?;
    let quote_json: Option<String> = row.get(9)?;
    let images_json: String = row.get(10)?;
    let mentions_json: String = row.get(11)?;
    Ok(ChatMessage {
        msg_ref: MsgRef::new(source, conv_id, msg_id),
        sender_id: row.get(3)?,
        sender_name: row.get(4)?,
        sender_is_bot: row.get::<_, i64>(5)? != 0,
        created_at: row.get(6)?,
        text: row.get(7)?,
        reply_body: row.get(8)?,
        quote: quote_json.and_then(|s| serde_json::from_str::<QuoteRef>(&s).ok()),
        images: serde_json::from_str(&images_json).unwrap_or_default(),
        mentions: serde_json::from_str::<Mentions>(&mentions_json).unwrap_or_default(),
        is_mine: row.get::<_, i64>(12)? != 0,
        is_system: row.get::<_, i64>(13)? != 0,
        merge_bucket: row.get::<_, i64>(14).unwrap_or(0).clamp(0, 255) as u8,
    })
}

fn row_to_triage_log(row: &Row<'_>) -> rusqlite::Result<TriageLogEntry> {
    let msg_keys_json: String = row.get(7)?;
    Ok(TriageLogEntry {
        id: row.get(0)?,
        source: row.get(1)?,
        cid: row.get(2)?,
        conv_type: row.get(3)?,
        conv_title: row.get(4)?,
        sender_id: row.get(5)?,
        sender_name: row.get(6)?,
        msg_keys: serde_json::from_str(&msg_keys_json).unwrap_or_default(),
        first_msg_time: row.get(8)?,
        last_msg_time: row.get(9)?,
        content: row.get(10)?,
        image_count: row.get(11)?,
        mentions_me: row.get::<_, i64>(12)? != 0,
        mentions_all: row.get::<_, i64>(13)? != 0,
        quote_mid: row.get(14)?,
        trigger: row.get(15)?,
        is_outbound_reply: row.get::<_, i64>(16)? != 0,
        stage: row.get(17)?,
        outcome: row.get(18)?,
        matched_rule: row.get(19)?,
        target_todo_id: row.get(20)?,
        model: row.get(21)?,
        raw_response: row.get(22)?,
        decision_json: row.get(23)?,
        duration_ms: row.get(24)?,
        usage: row
            .get::<_, Option<String>>(25)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<TokenUsage>(&s).ok())
            .filter(|u| u.is_positive()),
        created_at: row.get(26)?,
    })
}

fn row_to_detection_run(row: &Row<'_>) -> rusqlite::Result<DetectionRunEntry> {
    let project_ids_json: String = row.get(5)?;
    let project_names_json: String = row.get(6)?;
    let tool_trace_json: String = row.get(14)?;
    Ok(DetectionRunEntry {
        id: row.get(0)?,
        todo_id: row.get(1)?,
        run_seq: row.get(2)?,
        model: row.get(3)?,
        thinking: row.get(4)?,
        project_ids: serde_json::from_str(&project_ids_json).unwrap_or_default(),
        project_names: serde_json::from_str(&project_names_json).unwrap_or_default(),
        allow_expand: row.get::<_, i64>(7)? != 0,
        expanded: row.get::<_, i64>(8)? != 0,
        rounds: row.get(9)?,
        finish_reason: row.get(10)?,
        status: row.get(11)?,
        duration_ms: row.get(12)?,
        usage: row
            .get::<_, Option<String>>(13)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<TokenUsage>(&s).ok())
            .filter(|u| u.is_positive()),
        tool_trace: serde_json::from_str(&tool_trace_json).unwrap_or_default(),
        raw_output: row.get(15)?,
        report_md: row.get(16)?,
        ai_reply_draft: row.get(17)?,
        sql_snippet: row.get(18)?,
        error: row.get(19)?,
        created_at: row.get(20)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_temp() -> (tempfile::TempDir, AppStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = AppStore::open(&dir.path().join("app.db")).unwrap();
        (dir, store)
    }

    fn new_todo_base(cid: &str, msg_id: &str) -> NewTodo {
        let r = MsgRef::new(DEFAULT_DINGTALK_SOURCE_ID, cid, msg_id);
        NewTodo {
            source: r.source.clone(),
            msg_key: r.display_key(),
            msg_id: r.msg_id,
            cid: r.conv_id,
            conv_type: "group".into(),
            conv_title: "群".into(),
            sender_id: "42".into(),
            sender_name: "张三".into(),
            title: "接口报错排查".into(),
            intent: "bug".into(),
            project_path: "D:/repo".into(),
            project_ids: vec![],
            routing_mode: "bound".into(),
            images: Vec::new(),
            routing_reason: "命中关联".into(),
            content: "为什么报错".into(),
            msg_time: 1000,
            trigger: "mention".into(),
            created_at: 1000,
            custom_prompt: String::new(),
            context_summary: String::new(),
            recent_context: String::new(),
            usage: None,
            usage_model: String::new(),
        }
    }

    #[test]
    fn settings_roundtrip_and_clamp() {
        let (_dir, store) = open_temp();
        assert_eq!(store.get_settings().unwrap(), Settings::default());
        let mut s = store.get_settings().unwrap();
        s.poll_interval_secs = 9999;
        s.theme = "weird".into();
        s.accent = "purple".into();
        s.dingtalk_dir = "  /tmp/dt  ".into();
        s.uid = " 1000 ".into();
        let saved = store.save_settings(&s).unwrap();
        assert_eq!(saved.poll_interval_secs, 120);
        assert_eq!(saved.theme, "system");
        assert_eq!(saved.accent, "blue");
        assert_eq!(saved.sources[0].option_str("dir"), "/tmp/dt");
        assert_eq!(saved.sources[0].option_str("uid"), "1000");
        assert_eq!(store.get_settings().unwrap(), saved);

        // 旧版本默认 accent="jade" 直接从库中读取或保存时均应自动收敛到新默认 "blue" 且保留其余字段
        let mut legacy = saved.clone();
        legacy.accent = "jade".into();
        let legacy_json = serde_json::to_string(&legacy).unwrap();
        store
            .conn
            .execute(
                "INSERT INTO settings (key, value) VALUES ('app', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![legacy_json],
            )
            .unwrap();
        let loaded = store.get_settings().unwrap();
        assert_eq!(loaded.accent, "blue");
        assert_eq!(loaded.poll_interval_secs, saved.poll_interval_secs);
        assert_eq!(loaded.dingtalk_dir, saved.dingtalk_dir);
        assert_eq!(store.save_settings(&legacy).unwrap().accent, "blue");
    }

    #[test]
    fn legacy_v1_db_is_backed_up_and_recreated_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("v1.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            let _: String = conn
                .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
                .unwrap();
            conn.execute_batch(
                "CREATE TABLE todos (id TEXT PRIMARY KEY, msg_id INTEGER);
                 INSERT INTO todos VALUES ('old', 1);",
            )
            .unwrap();
        }
        let store = AppStore::open(&db_path).unwrap();
        assert_eq!(
            store.get_meta("schema_version").unwrap().as_deref(),
            Some(SCHEMA_VERSION)
        );
        assert!(store.list_todos().unwrap().is_empty());
        let bak_path = dir.path().join("v1.db.v1.bak");
        assert!(bak_path.exists());
        // 校验 v1 WAL 帧已 checkpoint 到 .v1.bak 主库中，无数据遗漏
        let bak_conn = Connection::open(&bak_path).unwrap();
        let cnt: i64 = bak_conn
            .query_row("SELECT COUNT(*) FROM todos WHERE id = 'old'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 1, "旧 v1 WAL 写入应在备份前完整 checkpoint 到 .v1.bak");

        // 并发只读连接与轻量连接不应误触发 v1 备份
        let ro = AppStore::open_readonly_with_clock(&db_path, Arc::new(SystemClock)).unwrap();
        assert_eq!(
            ro.get_meta("schema_version").unwrap().as_deref(),
            Some(SCHEMA_VERSION)
        );
        let rw = AppStore::open_existing_with_clock(&db_path, Arc::new(SystemClock)).unwrap();
        assert_eq!(
            rw.get_meta("schema_version").unwrap().as_deref(),
            Some(SCHEMA_VERSION)
        );
    }

    #[test]
    fn binding_update_without_source_preserves_original_source() {
        let (_dir, store) = open_temp();
        let p1 = store
            .save_project(&ProjectInput {
                id: None,
                name: "微信项目".into(),
                aliases: vec![],
                path: "D:/repo/wx".into(),
                notes: String::new(),
            })
            .unwrap();
        let created = store
            .save_binding(&BindingInput {
                id: None,
                source: Some("wechat:default".into()),
                kind: "group".into(),
                target_id: "wx_room".into(),
                target_name: "微信群".into(),
                project_ids: vec![p1.id.clone()],
                trigger_mode: None,
                hint: String::new(),
                enabled: true,
            })
            .unwrap();
        assert_eq!(created.source, "wechat:default");

        // 模拟旧前端编辑或移除自动关联项目（JSON 中省略 source）
        let updated = store
            .save_binding(&BindingInput {
                id: Some(created.id.clone()),
                source: None,
                kind: "group".into(),
                target_id: "wx_room".into(),
                target_name: "微信群（改名）".into(),
                project_ids: vec![p1.id],
                trigger_mode: None,
                hint: "补充说明".into(),
                enabled: true,
            })
            .unwrap();
        assert_eq!(
            updated.source, "wechat:default",
            "旧前端省略 source 编辑时不得覆盖原有非钉钉数据源"
        );
    }

    #[test]
    fn project_and_many_to_many_binding_crud() {
        let (_dir, store) = open_temp();
        let p1 = store
            .save_project(&ProjectInput {
                id: None,
                name: "订单中心".into(),
                aliases: vec!["OMS".into(), "结算".into()],
                path: "D:/repo/oms".into(),
                notes: "release/2.4".into(),
            })
            .unwrap();
        let p2 = store
            .save_project(&ProjectInput {
                id: None,
                name: "ERP 前端".into(),
                aliases: vec!["后台".into()],
                path: "D:/repo/erp-web".into(),
                notes: "".into(),
            })
            .unwrap();
        let b = store
            .save_binding(&BindingInput {
                id: None,
                source: Some(DEFAULT_DINGTALK_SOURCE_ID.into()),
                kind: "group".into(),
                target_id: "cid-1".into(),
                target_name: "华东实施群".into(),
                project_ids: vec![p1.id.clone(), p2.id.clone()],
                trigger_mode: None,
                hint: "优先看 release/2.4".into(),
                enabled: true,
            })
            .unwrap();
        assert_eq!(b.project_ids.len(), 2);

        store.delete_project(&p2.id).unwrap();
        let b_after = store.get_binding(&b.id).unwrap().unwrap();
        assert_eq!(b_after.project_ids, vec![p1.id]);
    }

    #[test]
    fn multi_source_same_cid_and_msg_id_do_not_collide() {
        let (_dir, store) = open_temp();
        let dt_todo = new_todo_base("room_1", "msg_1");
        let mut wx_todo = new_todo_base("room_1", "msg_1");
        wx_todo.source = "wechat:default".into();
        wx_todo.msg_key = MsgRef::new("wechat:default", "room_1", "msg_1").display_key();
        wx_todo.sender_id = "wxid_alice".into();

        let t1 = store.insert_todo_if_new(&dt_todo).unwrap().unwrap();
        let t2 = store.insert_todo_if_new(&wx_todo).unwrap().unwrap();
        assert_ne!(t1.id, t2.id);
        assert_eq!(
            store
                .find_todo_by_msg_ref("wechat:default", "room_1", "msg_1")
                .unwrap()
                .unwrap()
                .sender_id,
            "wxid_alice"
        );
    }

    #[test]
    fn todo_state_machine_and_messages() {
        let (_dir, store) = open_temp();
        let new = new_todo_base("cid", "2");
        let todo = store.insert_todo_if_new(&new).unwrap().unwrap();
        assert_eq!(todo.messages.len(), 1);
        let merged = store
            .append_task_message_with_images(
                &todo.id,
                &MsgRef::new(DEFAULT_DINGTALK_SOURCE_ID, "cid", "3"),
                "42",
                "张三",
                false,
                "补充日志",
                "补充日志",
                2000,
                true,
                false,
                &[],
            )
            .unwrap();
        assert_eq!(merged.messages.len(), 2);
        assert!(merged.messages[1].auto_merged);

        let voided = store.void_todo(&todo.id).unwrap();
        assert_eq!(voided.status, "voided");
    }

    #[test]
    fn finish_detection_if_active_does_not_overwrite_requeued_pending_task() {
        let (_dir, store) = open_temp();
        let todo = store
            .insert_todo_if_new(&new_todo_base("cid", "10"))
            .unwrap()
            .unwrap();
        let taken = store.take_next_pending().unwrap().unwrap();
        assert_eq!(taken.id, todo.id);
        assert_eq!(taken.status, "detecting");
        let version = store.todo_status_version(&todo.id).unwrap();

        let requeued = store
            .append_task_message_with_images(
                &todo.id,
                &MsgRef::new(DEFAULT_DINGTALK_SOURCE_ID, "cid", "11"),
                "42",
                "张三",
                false,
                "补充堆栈",
                "补充堆栈",
                2000,
                true,
                true,
                &[],
            )
            .unwrap();
        assert_eq!(requeued.status, "pending");

        let applied = store
            .finish_detection_if_active(&todo.id, version, "旧报告", "旧回复", None, &[], 500)
            .unwrap();
        assert!(!applied);
        let latest = store.get_todo(&todo.id).unwrap().unwrap();
        assert_eq!(latest.status, "pending");
        assert!(latest.report_md.is_none());
    }

    #[test]
    fn finish_detection_succeeds_when_only_timeline_or_draft_changes_during_detection() {
        let (_dir, store) = open_temp();
        let mut new = new_todo_base("cid", "30");
        new.conv_type = "single".into();
        let todo = store.insert_todo_if_new(&new).unwrap().unwrap();
        let taken = store.take_next_pending().unwrap().unwrap();
        let version = store.todo_status_version(&todo.id).unwrap();
        assert_eq!(taken.status, "detecting");

        store
            .append_task_message_with_images(
                &todo.id,
                &MsgRef::new(DEFAULT_DINGTALK_SOURCE_ID, "cid", "31"),
                "0",
                "我",
                true,
                "我先看下",
                "我先看下",
                1500,
                true,
                false,
                &[],
            )
            .unwrap();
        store.save_draft(&todo.id, "临时草稿").unwrap();

        let applied = store
            .finish_detection_if_active(
                &todo.id,
                version,
                "## 定位结论\n已定位",
                "建议回复",
                None,
                &[],
                500,
            )
            .unwrap();
        assert!(applied);
        let latest = store.get_todo(&todo.id).unwrap().unwrap();
        assert_eq!(latest.status, "reviewing");
        assert_eq!(latest.report_md.as_deref(), Some("## 定位结论\n已定位"));
        assert_eq!(latest.reply_draft.as_deref(), Some("建议回复"));
    }

    #[test]
    fn stop_and_reassign_projects_clears_stale_result_and_keeps_terminal_status() {
        let (_dir, store) = open_temp();
        let p1 = store
            .save_project(&ProjectInput {
                id: None,
                name: "项目 A".into(),
                aliases: vec![],
                path: "D:/repo/a".into(),
                notes: String::new(),
            })
            .unwrap();
        let p2 = store
            .save_project(&ProjectInput {
                id: None,
                name: "项目 B".into(),
                aliases: vec![],
                path: "D:/repo/b".into(),
                notes: String::new(),
            })
            .unwrap();
        let mut new = new_todo_base("cid", "20");
        new.project_path = p1.path.clone();
        new.project_ids = vec![p1.id.clone()];
        let todo = store.insert_todo_if_new(&new).unwrap().unwrap();

        let stopped = store.stop_todo(&todo.id).unwrap();
        assert_eq!(stopped.status, "stopped");
        assert!(store.take_next_pending().unwrap().is_none());

        store.recheck_todo(&todo.id).unwrap();
        let taken = store.take_next_pending().unwrap().unwrap();
        assert_eq!(taken.status, "detecting");
        store
            .finish_detection(&todo.id, "旧报告", "旧回复", Some("SELECT 1"), &[], 800)
            .unwrap();
        let reassigned = store
            .reassign_todo_projects(
                &todo.id,
                std::slice::from_ref(&p2.id),
                &p2.path,
                "manual",
                "已手动改派关联项目：项目 B",
            )
            .unwrap();
        assert_eq!(reassigned.status, "stopped");
        assert_eq!(reassigned.project_ids, vec![p2.id.clone()]);
        assert!(reassigned.report_md.is_none());

        store.recheck_todo(&todo.id).unwrap();
        let taken2 = store.take_next_pending().unwrap().unwrap();
        assert_eq!(taken2.status, "detecting");
        let version2 = store.todo_status_version(&todo.id).unwrap();
        let stopped2 = store.stop_todo(&todo.id).unwrap();
        assert_eq!(stopped2.status, "stopped");
        assert!(
            !store
                .finish_detection_if_active(&todo.id, version2, "旧报告", "旧回复", None, &[], 100)
                .unwrap()
        );

        let done = store.complete_todo(&todo.id).unwrap();
        let reassigned_done = store
            .set_todo_projects(
                &done.id,
                std::slice::from_ref(&p1.id),
                &p1.path,
                "manual",
                "x",
            )
            .unwrap();
        assert_eq!(reassigned_done.status, "done");
        assert_eq!(reassigned_done.project_ids, vec![p1.id.clone()]);
    }

    #[test]
    fn auto_binding_projects_merge_and_preserve_source() {
        let (_dir, store) = open_temp();
        let p1 = store
            .save_project(&ProjectInput {
                id: None,
                name: "项目 A".into(),
                aliases: vec![],
                path: "D:/repo/a".into(),
                notes: String::new(),
            })
            .unwrap();
        let p2 = store
            .save_project(&ProjectInput {
                id: None,
                name: "项目 B".into(),
                aliases: vec![],
                path: "D:/repo/b".into(),
                notes: String::new(),
            })
            .unwrap();
        let p3 = store
            .save_project(&ProjectInput {
                id: None,
                name: "项目 C".into(),
                aliases: vec![],
                path: "D:/repo/c".into(),
                notes: String::new(),
            })
            .unwrap();
        let targets = vec!["cid_g1".to_string()];

        let created = store
            .add_auto_binding_projects(
                DEFAULT_DINGTALK_SOURCE_ID,
                "group",
                "cid_g1",
                "研发群",
                &targets,
                std::slice::from_ref(&p1.id),
            )
            .unwrap()
            .unwrap();
        assert_eq!(created.project_ids, vec![p1.id.clone()]);
        assert_eq!(created.auto_project_ids, vec![p1.id.clone()]);

        let merged = store
            .add_auto_binding_projects(
                DEFAULT_DINGTALK_SOURCE_ID,
                "group",
                "cid_g1",
                "研发群",
                &targets,
                &[p1.id.clone(), p2.id.clone()],
            )
            .unwrap()
            .unwrap();
        assert_eq!(merged.id, created.id);
        assert_eq!(merged.project_ids.len(), 2);

        let saved = store
            .save_binding(&BindingInput {
                id: Some(merged.id.clone()),
                source: Some(DEFAULT_DINGTALK_SOURCE_ID.into()),
                kind: "group".into(),
                target_id: "cid_g1".into(),
                target_name: "研发群".into(),
                project_ids: vec![p1.id.clone(), p3.id.clone()],
                trigger_mode: None,
                hint: "优先 release/2.0".into(),
                enabled: true,
            })
            .unwrap();
        assert!(saved.auto_project_ids.contains(&p1.id));
        assert!(!saved.auto_project_ids.contains(&p3.id));

        store.set_binding_enabled(&saved.id, false).unwrap();
        let skipped = store
            .add_auto_binding_projects(
                DEFAULT_DINGTALK_SOURCE_ID,
                "group",
                "cid_g1",
                "研发群",
                &targets,
                std::slice::from_ref(&p2.id),
            )
            .unwrap();
        assert!(skipped.is_none());
    }

    #[test]
    fn restore_terminal_todos_keeps_results_or_requeues() {
        let (_dir, store) = open_temp();
        let new = new_todo_base("cid", "101");
        let todo = store.insert_todo_if_new(&new).unwrap().unwrap();
        assert!(store.restore_todo(&todo.id).is_err());
        store
            .finish_detection(&todo.id, "报告内容", "建议回复", None, &[], 100)
            .unwrap();
        store.complete_todo(&todo.id).unwrap();
        let restored = store.restore_todo(&todo.id).unwrap();
        assert_eq!(restored.status, "reviewing");
        assert!(restored.completed_at.is_none());

        store.void_todo(&todo.id).unwrap();
        assert_eq!(store.restore_todo(&todo.id).unwrap().status, "reviewing");

        let ignored_todo = store
            .insert_todo_if_new(&new_todo_base("cid", "102"))
            .unwrap()
            .unwrap();
        store
            .ignore_todo(&ignored_todo.id, Some("识别为闲聊"))
            .unwrap();
        let restored_ignored = store.restore_todo(&ignored_todo.id).unwrap();
        assert_eq!(restored_ignored.status, "pending");
        assert_ne!(restored_ignored.intent, "chitchat");
    }

    #[test]
    fn backfills_preceding_self_messages_into_timeline() {
        let (_dir, store) = open_temp();
        let mut new = new_todo_base("cid", "2");
        new.msg_time = 2000;
        let todo = store.insert_todo_if_new(&new).unwrap().unwrap();
        let trigger_ref = MsgRef::new(DEFAULT_DINGTALK_SOURCE_ID, "cid", "2");
        assert_eq!(
            store.todo_id_by_msg_ref(&trigger_ref).unwrap().as_deref(),
            Some(todo.id.as_str())
        );
        assert!(!store.has_self_message_before(&todo.id, 2000).unwrap());

        let prior = vec![
            PrecedingMessage {
                msg_ref: MsgRef::new(DEFAULT_DINGTALK_SOURCE_ID, "cid", "101"),
                sender_id: "1000".into(),
                sender_name: "我".into(),
                content: "菜单按公司环境配置了吗？".into(),
                reply_body: "菜单按公司环境配置了吗？".into(),
                msg_time: 1000,
                images: vec!["/tmp/a.png".into()],
            },
            PrecedingMessage {
                msg_ref: MsgRef::new(DEFAULT_DINGTALK_SOURCE_ID, "cid", "102"),
                sender_id: "1000".into(),
                sender_name: "我".into(),
                content: "现场环境也一起看下".into(),
                reply_body: "现场环境也一起看下".into(),
                msg_time: 1500,
                images: vec![],
            },
        ];
        assert_eq!(
            store.backfill_preceding_messages(&todo.id, &prior).unwrap(),
            2
        );
        assert_eq!(
            store.backfill_preceding_messages(&todo.id, &prior).unwrap(),
            0
        );

        let updated = store.get_todo(&todo.id).unwrap().unwrap();
        assert_eq!(updated.updated_at, todo.updated_at);
        assert_eq!(updated.messages.len(), 3);
        assert!(updated.messages[0].is_mine);
        assert_eq!(updated.messages[0].images, vec!["/tmp/a.png".to_string()]);
        assert_eq!(updated.messages[2].msg_id, "2");
        assert!(store.has_self_message_before(&todo.id, 2000).unwrap());
    }

    #[test]
    fn audit_chunked_queries_handle_over_1000_ids_and_delete_todo_cleans_detection_runs() {
        let (_dir, store) = open_temp();
        let todo = store
            .insert_todo_if_new(&new_todo_base("cid_500", "1"))
            .unwrap()
            .unwrap();
        store
            .insert_triage_log(&TriageLogEntry {
                id: String::new(),
                source: DEFAULT_DINGTALK_SOURCE_ID.into(),
                cid: "cid_500".into(),
                conv_type: "group".into(),
                conv_title: "大批量测试群".into(),
                sender_id: "42".into(),
                sender_name: "用户".into(),
                msg_keys: vec!["cid_500:1".into()],
                first_msg_time: 10_000,
                last_msg_time: 10_000,
                content: "测试".into(),
                image_count: 0,
                mentions_me: true,
                mentions_all: false,
                quote_mid: None,
                trigger: "mention".into(),
                is_outbound_reply: false,
                stage: "ai_triage".into(),
                outcome: "create".into(),
                matched_rule: "ai_bound".into(),
                target_todo_id: Some(todo.id.clone()),
                model: "m".into(),
                raw_response: String::new(),
                decision_json: String::new(),
                duration_ms: 10,
                usage: None,
                created_at: 10_000,
            })
            .unwrap();
        store
            .insert_detection_run(&DetectionRunEntry {
                id: String::new(),
                todo_id: todo.id.clone(),
                run_seq: 0,
                model: "m".into(),
                thinking: "default".into(),
                project_ids: vec![],
                project_names: vec![],
                allow_expand: false,
                expanded: false,
                rounds: 1,
                finish_reason: Some("stop".into()),
                status: "ok".into(),
                duration_ms: 20,
                usage: None,
                tool_trace: vec![],
                raw_output: String::new(),
                report_md: Some("r".into()),
                ai_reply_draft: Some("d".into()),
                sql_snippet: None,
                error: None,
                created_at: 10_000,
            })
            .unwrap();

        let many_cids: Vec<String> = (0..1050).map(|i| format!("cid_{i}")).collect();
        assert_eq!(store.list_todos_for_cids_since(&many_cids, 0).unwrap().len(), 1);
        assert_eq!(
            store
                .list_triage_logs_for_cids(&many_cids, 0, 20_000)
                .unwrap()
                .len(),
            1
        );

        let mut many_todo_ids: Vec<String> = (0..1050).map(|i| format!("tid_{i}")).collect();
        many_todo_ids[999] = todo.id.clone();
        assert_eq!(
            store
                .list_detection_runs_for_todo_ids(&many_todo_ids)
                .unwrap()
                .len(),
            1
        );

        assert_eq!(store.audit_stats().unwrap().detection_run_count, 1);
        store.delete_todo(&todo.id).unwrap();
        assert_eq!(store.audit_stats().unwrap().detection_run_count, 0);
    }

    #[test]
    fn duplicate_append_does_not_requeue_and_empty_project_stays_stopped() {
        let (_dir, store) = open_temp();
        let mut new = new_todo_base("cid_dup", "1");
        new.project_path = String::new();
        new.project_ids = vec![];
        let todo = store.insert_todo_if_new(&new).unwrap().unwrap();
        let reviewing = store
            .finish_detection(&todo.id, "report", "draft", None, &[], 10)
            .unwrap();
        assert_eq!(reviewing.status, "reviewing");

        let after_dup = store
            .append_task_message_with_images(
                &todo.id,
                &MsgRef::new(DEFAULT_DINGTALK_SOURCE_ID, "cid_dup", "1"),
                "42",
                "用户",
                false,
                "帮我看下",
                "帮我看下",
                10_000,
                true,
                true,
                &[],
            )
            .unwrap();
        assert_eq!(after_dup.status, "reviewing");

        assert_eq!(store.recheck_todo(&todo.id).unwrap().status, "pending");
        store.ignore_todo(&todo.id, None).unwrap();
        assert_eq!(store.restore_todo(&todo.id).unwrap().status, "pending");
        store.ignore_todo(&todo.id, None).unwrap();
        assert_eq!(
            store.restore_todo_with_analyze(&todo.id, false).unwrap().status,
            "captured"
        );
    }

    #[test]
    fn todo_usage_accumulates_without_mutating_timestamps_and_survives_recheck() {
        let (_dir, store) = open_temp();
        let u1 = TokenUsage {
            input_tokens: 1000,
            output_tokens: 200,
            total_tokens: 1200,
            cached_input_tokens: Some(400),
            reasoning_tokens: None,
        };
        let mut new = new_todo_base("cid_u", "1");
        new.project_ids = vec!["p1".into()];
        new.usage = Some(u1.clone());
        new.usage_model = "deepseek-flash".into();
        let todo = store.insert_todo_if_new(&new).unwrap().unwrap();
        assert_eq!(todo.usage, Some(u1));

        let v0 = store.todo_status_version(&todo.id).unwrap();
        let u2 = TokenUsage {
            input_tokens: 3000,
            output_tokens: 500,
            total_tokens: 3500,
            cached_input_tokens: Some(2000),
            reasoning_tokens: Some(300),
        };
        assert!(store.add_todo_usage(&todo.id, &u2, "deepseek-v4-pro").unwrap());
        let after = store.get_todo(&todo.id).unwrap().unwrap();
        assert_eq!(after.updated_at, todo.updated_at);
        assert_eq!(store.todo_status_version(&todo.id).unwrap(), v0);
        let usage = after.usage.unwrap();
        assert_eq!(usage.total_tokens, 4700);

        let rechecked = store.recheck_todo(&todo.id).unwrap();
        assert_eq!(rechecked.usage, Some(usage));
        assert_eq!(rechecked.usage_model, "deepseek-v4-pro");
    }

    #[test]
    fn requeue_guards_terminal_and_unassigned_and_detection_run_skips_deleted_todo() {
        let (_dir, store) = open_temp();
        let mut done_new = new_todo_base("cid_g", "1");
        done_new.project_ids = vec!["p1".into()];
        let t_done = store.insert_todo_if_new(&done_new).unwrap().unwrap();
        let completed = store.complete_todo(&t_done.id).unwrap();
        assert!(!store.requeue_todo_for_followup(&t_done.id).unwrap());
        let after_done = store.get_todo(&t_done.id).unwrap().unwrap();
        assert_eq!(after_done.status, "done");
        assert_eq!(after_done.completed_at, completed.completed_at);

        let done_ts = after_done.updated_at;
        assert_eq!(store.save_draft(&t_done.id, "补充备注").unwrap().updated_at, done_ts);
        assert_eq!(store.mark_copied(&t_done.id).unwrap().updated_at, done_ts);

        let mut unassigned = new_todo_base("cid_g", "2");
        unassigned.project_path = String::new();
        unassigned.project_ids = vec![];
        let t_unassigned = store.insert_todo_if_new(&unassigned).unwrap().unwrap();
        store.stop_todo(&t_unassigned.id).unwrap();
        assert!(!store.requeue_todo_for_followup(&t_unassigned.id).unwrap());

        store.delete_todo(&t_unassigned.id).unwrap();
        store
            .insert_detection_run(&DetectionRunEntry {
                id: String::new(),
                todo_id: t_unassigned.id.clone(),
                run_seq: 0,
                model: "deepseek-flash".into(),
                thinking: "default".into(),
                project_ids: vec![],
                project_names: vec![],
                allow_expand: false,
                expanded: false,
                rounds: 1,
                finish_reason: None,
                status: "cancelled".into(),
                duration_ms: 10,
                usage: None,
                tool_trace: vec![],
                raw_output: String::new(),
                report_md: None,
                ai_reply_draft: None,
                sql_snippet: None,
                error: Some("cancelled".into()),
                created_at: 3_000,
            })
            .unwrap();
        assert_eq!(store.audit_stats().unwrap().detection_run_count, 0);
    }

    #[test]
    fn inbox_messages_ttl_prune_and_queries() {
        let (_dir, store) = open_temp();
        let rec1 = InboxMessageRecord {
            msg: ChatMessage {
                msg_ref: MsgRef::new("wechat:main", "wx_room_1", "m1"),
                sender_id: "wxid_a".into(),
                sender_name: "Alice".into(),
                sender_is_bot: false,
                created_at: 10_000,
                text: "旧消息".into(),
                reply_body: "旧消息".into(),
                quote: None,
                images: vec![],
                mentions: Mentions {
                    me: true,
                    all: false,
                    others: false,
                },
                is_mine: false,
                is_system: false,
                merge_bucket: 0,
            },
            conv_kind: ConvKind::Group,
            conv_title: "微信测试群".into(),
            peer_id: String::new(),
            received_at: 10_000,
        };
        let rec2 = InboxMessageRecord {
            msg: ChatMessage {
                msg_ref: MsgRef::new("wechat:main", "wx_room_1", "m2"),
                sender_id: "wxid_a".into(),
                sender_name: "Alice".into(),
                sender_is_bot: false,
                created_at: 50_000,
                text: "新消息".into(),
                reply_body: "新消息".into(),
                quote: None,
                images: vec![],
                mentions: Mentions::default(),
                is_mine: false,
                is_system: false,
                merge_bucket: 0,
            },
            conv_kind: ConvKind::Group,
            conv_title: "微信测试群".into(),
            peer_id: String::new(),
            received_at: 50_000,
        };
        store.upsert_inbox_message(&rec1).unwrap();
        store.upsert_inbox_message(&rec2).unwrap();
        assert_eq!(store.inbox_fetch_since("wechat:main", 0, 100).unwrap().len(), 2);

        let pruned = store.prune_inbox_messages("wechat:main", 30_000).unwrap();
        assert_eq!(pruned, 1);
        let remain = store.inbox_fetch_since("wechat:main", 0, 100).unwrap();
        assert_eq!(remain.len(), 1);
        assert_eq!(remain[0].msg_id(), "m2");
    }

    #[test]
    fn image_sync_rejects_missing_files_on_empty_and_repairs_stale_parent_todo() {
        let (dir, store) = open_temp();
        let blurry = dir.path().join("blurry.png");
        let hd = dir.path().join("hd.png");
        let missing = dir.path().join("does_not_exist.png");
        fs::write(&blurry, b"\x89PNG\r\n\x1a\n1234").unwrap();
        fs::write(&hd, vec![b'x'; 2048]).unwrap();
        let blurry_s = blurry.to_string_lossy().to_string();
        let hd_s = hd.to_string_lossy().to_string();
        let missing_s = missing.to_string_lossy().to_string();

        // 1) 空列表时传入不存在或 0 字节路径，必须拒绝写入
        let empty_new = new_todo_base("cid_img", "10");
        let t1 = store.insert_todo_if_new(&empty_new).unwrap().unwrap();
        let r1 = MsgRef::new(DEFAULT_DINGTALK_SOURCE_ID, "cid_img", "10");
        assert!(!store.backfill_message_images_by_ref(&r1, &[missing_s]).unwrap());
        assert!(store.get_todo(&t1.id).unwrap().unwrap().images.is_empty());

        // 2) task_messages 已是高清路径但历史 todos.images_json 停留在旧模糊路径时，应兜底修复父表
        let mut stale_new = new_todo_base("cid_img", "11");
        stale_new.images = vec![blurry_s.clone()];
        let t2 = store
            .insert_todo_with_first_message(
                &stale_new,
                "截图",
                "截图",
                std::slice::from_ref(&hd_s),
            )
            .unwrap()
            .unwrap();
        assert_eq!(t2.images, vec![blurry_s.clone()]);
        assert_eq!(t2.messages[0].images, vec![hd_s.clone()]);

        let r2 = MsgRef::new(DEFAULT_DINGTALK_SOURCE_ID, "cid_img", "11");
        assert!(
            store
                .upgrade_message_images_silent(&r2, std::slice::from_ref(&hd_s))
                .unwrap()
        );
        let repaired = store.get_todo(&t2.id).unwrap().unwrap();
        assert_eq!(repaired.images, vec![hd_s.clone()]);
        assert_eq!(repaired.messages[0].images, vec![hd_s.clone()]);

        // 3) 多图合批场景：m1 已是高清路径、m2 持有 img2、父表滞留 [blurry, img2]（blurry 仍在磁盘），
        //    修复父表必须精准替换 blurry 为 hd，不能出现 [blurry, img2, hd] 新旧并存；
        //    且 m2 自身 msg_images 与 m1 隔离，不会混入父表的其他消息路径。
        let img2 = dir.path().join("img2.png");
        fs::write(&img2, vec![b'y'; 1024]).unwrap();
        let img2_s = img2.to_string_lossy().to_string();

        let mut coalesced = new_todo_base("cid_img", "12");
        coalesced.images = vec![blurry_s.clone(), img2_s.clone()];
        let t3 = store
            .insert_todo_with_first_message(
                &coalesced,
                "图1",
                "图1",
                std::slice::from_ref(&hd_s),
            )
            .unwrap()
            .unwrap();
        let r_m1 = MsgRef::new(DEFAULT_DINGTALK_SOURCE_ID, "cid_img", "12");
        let r_m2 = MsgRef::new(DEFAULT_DINGTALK_SOURCE_ID, "cid_img", "13");
        let r_m3 = MsgRef::new(DEFAULT_DINGTALK_SOURCE_ID, "cid_img", "14");
        store
            .insert_task_message_with_images(
                &t3.id,
                &r_m2,
                "2000",
                "张三",
                false,
                "图2",
                "图2",
                t3.msg_time + 1000,
                true,
                std::slice::from_ref(&img2_s),
            )
            .unwrap();
        store
            .insert_task_message_with_images(
                &t3.id,
                &r_m3,
                "2000",
                "张三",
                false,
                "[图片]",
                "[图片]",
                t3.msg_time + 2000,
                true,
                &[],
            )
            .unwrap();

        let st_m1 = store.stored_image_state_for_ref(&r_m1).unwrap();
        assert_eq!(st_m1.msg_images, vec![hd_s.clone()]);
        assert!(st_m1.todo_out_of_sync);
        let st_m2 = store.stored_image_state_for_ref(&r_m2).unwrap();
        assert_eq!(st_m2.msg_images, vec![img2_s.clone()]);
        assert!(!st_m2.todo_out_of_sync);
        let st_m3 = store.stored_image_state_for_ref(&r_m3).unwrap();
        assert!(
            st_m3.msg_images.is_empty(),
            "待补图的合批子消息 msg_images 不得混入父任务已有图片"
        );

        assert!(
            store
                .upgrade_message_images_silent(&r_m1, std::slice::from_ref(&hd_s))
                .unwrap()
        );
        let fixed_t3 = store.get_todo(&t3.id).unwrap().unwrap();
        assert_eq!(
            fixed_t3.images,
            vec![hd_s.clone(), img2_s],
            "多图合批父表修复后必须精准替换旧模糊图，不得新旧并存"
        );
        let st_m1_after = store.stored_image_state_for_ref(&r_m1).unwrap();
        assert_eq!(st_m1_after.msg_images, vec![hd_s]);
        assert!(!st_m1_after.todo_out_of_sync);
    }

    #[test]
    fn future_schema_version_refuses_downgrade_and_corrupt_settings_fail_closed() {
        // H11: 未来 v3 数据库绝不能被误判为 v1 备份清空
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("future.db");
        {
            let store = AppStore::open(&db_path).unwrap();
            store.set_meta("schema_version", "3").unwrap();
        }
        let err = AppStore::open(&db_path)
            .err()
            .expect("v3 数据库必须拒绝打开而非当作 v1 备份清空");
        assert!(err.to_string().contains("v3"));
        let bak_count = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".v1.bak"))
            .count();
        assert_eq!(bak_count, 0, "拒绝打开 v3 库时不得将其重命名为 .v1.bak");

        // H12: settings['model'] 或 settings['app'] JSON 损坏时必须 Fail-Closed 报错，绝不静默回落 DeepSeek
        let (_dir2, store) = open_temp();
        store
            .conn
            .execute(
                "INSERT INTO settings (key, value) VALUES ('model', '{corrupt-json')
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [],
            )
            .unwrap();
        assert!(
            store.get_model_settings().is_err(),
            "H12：损坏的模型配置 JSON 必须 Fail-Closed 报错而非静默回落 DeepSeek"
        );
        store
            .conn
            .execute(
                "INSERT INTO settings (key, value) VALUES ('app', '{corrupt-json')
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [],
            )
            .unwrap();
        assert!(
            store.get_settings().is_err(),
            "H12：损坏的应用配置 JSON 必须 Fail-Closed 报错而非静默清空"
        );
    }

    #[test]
    fn v2_extension_adds_nick_name_column_clears_fingerprint_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy_no_nick.db");
        {
            let store = AppStore::open(&db_path).unwrap();
            store
                .set_meta("source_fingerprint:dingtalk:main", "fp_old")
                .unwrap();
            store
                .conn
                .execute_batch(
                    "DROP TABLE conversations;
                     CREATE TABLE conversations (
                       source       TEXT NOT NULL DEFAULT 'dingtalk:main',
                       cid          TEXT NOT NULL,
                       type         TEXT NOT NULL,
                       title        TEXT NOT NULL DEFAULT '',
                       other_uid    TEXT NOT NULL DEFAULT '',
                       member_count INTEGER NOT NULL DEFAULT 0,
                       last_modify  INTEGER NOT NULL DEFAULT 0,
                       updated_at   INTEGER NOT NULL,
                       PRIMARY KEY (source, cid)
                     );
                     INSERT INTO conversations (source, cid, type, title, other_uid, member_count, last_modify, updated_at)
                     VALUES ('dingtalk:main', '10001:20002', 'single', '老联系人', '20002', 2, 1000, 1000);",
                )
                .unwrap();
        }

        let store = AppStore::open(&db_path).unwrap();
        assert_eq!(
            store.get_meta("source_fingerprint:dingtalk:main").unwrap(),
            None
        );
        let before = store.list_conversations().unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].cid, "10001:20002");
        assert_eq!(before[0].nick_name, "");

        store
            .replace_conversations_for_source(
                "dingtalk:main",
                &[
                    ConversationInfo {
                        source: "dingtalk:main".into(),
                        cid: "10001:20003".into(),
                        conv_type: "single".into(),
                        title: "陈明远".into(),
                        nick_name: "明远".into(),
                        other_uid: "20003".into(),
                        member_count: 2,
                        last_modify: 2000,
                    },
                    ConversationInfo {
                        source: "dingtalk:main".into(),
                        cid: "cid_impl_north".into(),
                        conv_type: "group".into(),
                        title: "华东交付群".into(),
                        nick_name: String::new(),
                        other_uid: String::new(),
                        member_count: 42,
                        last_modify: 3000,
                    },
                ],
            )
            .unwrap();

        let after = store.list_conversations().unwrap();
        assert_eq!(after.len(), 2);
        assert_eq!(after[0].cid, "cid_impl_north");
        assert_eq!(after[0].nick_name, "");
        assert_eq!(after[1].cid, "10001:20003");
        assert_eq!(after[1].nick_name, "明远");

        let parsed: ConversationInfo = serde_json::from_str(
            r#"{"cid":"10001:20002","type":"single","title":"张三","otherUid":"20002","memberCount":2,"lastModify":123}"#,
        )
        .unwrap();
        assert_eq!(parsed.nick_name, "");
    }

    #[test]
    fn save_binding_update_conflict_returns_friendly_error() {
        let (_dir, store) = open_temp();
        let p = store
            .save_project(&crate::model::ProjectInput {
                id: None,
                name: "WMS".into(),
                aliases: vec![],
                path: "/tmp/wms".into(),
                notes: String::new(),
            })
            .unwrap();
        let b1 = store
            .save_binding(&BindingInput {
                id: None,
                source: Some("dingtalk:main".into()),
                kind: "group".into(),
                target_id: "cid_a".into(),
                target_name: "群A".into(),
                project_ids: vec![p.id.clone()],
                trigger_mode: None,
                hint: String::new(),
                enabled: true,
            })
            .unwrap();
        let _b2 = store
            .save_binding(&BindingInput {
                id: None,
                source: Some("dingtalk:main".into()),
                kind: "group".into(),
                target_id: "cid_b".into(),
                target_name: "群B".into(),
                project_ids: vec![p.id.clone()],
                trigger_mode: None,
                hint: String::new(),
                enabled: true,
            })
            .unwrap();

        let err = store
            .save_binding(&BindingInput {
                id: Some(b1.id),
                source: Some("dingtalk:main".into()),
                kind: "group".into(),
                target_id: "cid_b".into(),
                target_name: "群B".into(),
                project_ids: vec![p.id],
                trigger_mode: None,
                hint: String::new(),
                enabled: true,
            })
            .expect_err("编辑冲突必须返回友好中文错误而非原始 UNIQUE 报错");
        let msg = err.to_string();
        assert!(msg.contains("群B") && msg.contains("已存在关联规则"), "msg={msg}");
    }

    #[test]
    fn binding_trigger_mode_crud_migration_and_zero_projects() {
        let (_dir, store) = open_temp();
        let p1 = store
            .save_project(&ProjectInput {
                id: None,
                name: "OMS".into(),
                aliases: vec![],
                path: "/tmp/oms".into(),
                notes: String::new(),
            })
            .unwrap();

        let created = store
            .save_binding(&BindingInput {
                id: None,
                source: Some(DEFAULT_DINGTALK_SOURCE_ID.into()),
                kind: "group".into(),
                target_id: "cid_vip_support".into(),
                target_name: "华东客户反馈群".into(),
                project_ids: vec![],
                trigger_mode: Some("all".into()),
                hint: "客户反馈全量跟进".into(),
                enabled: true,
            })
            .unwrap();
        assert_eq!(created.trigger_mode, "all");
        assert!(created.project_ids.is_empty());

        let preserved = store
            .save_binding(&BindingInput {
                id: Some(created.id.clone()),
                source: None,
                kind: "group".into(),
                target_id: "cid_vip_support".into(),
                target_name: "华东客户反馈群（改名）".into(),
                project_ids: vec![],
                trigger_mode: None,
                hint: "客户反馈全量跟进".into(),
                enabled: true,
            })
            .unwrap();
        assert_eq!(preserved.trigger_mode, "all");

        let auto_added = store
            .add_auto_binding_projects(
                DEFAULT_DINGTALK_SOURCE_ID,
                "group",
                "cid_vip_support",
                "华东客户反馈群",
                &[],
                std::slice::from_ref(&p1.id),
            )
            .unwrap()
            .unwrap();
        assert_eq!(auto_added.trigger_mode, "all");
        assert_eq!(auto_added.project_ids, vec![p1.id.clone()]);

        assert!(
            store
                .save_binding(&BindingInput {
                    id: Some(created.id.clone()),
                    source: None,
                    kind: "group".into(),
                    target_id: "cid_vip_support".into(),
                    target_name: "华东客户反馈群".into(),
                    project_ids: vec![],
                    trigger_mode: Some("invalid".into()),
                    hint: String::new(),
                    enabled: true,
                })
                .is_err()
        );

        let as_direct = store
            .save_binding(&BindingInput {
                id: Some(created.id.clone()),
                source: None,
                kind: "direct".into(),
                target_id: "30001".into(),
                target_name: "大客户联系人".into(),
                project_ids: vec![],
                trigger_mode: Some("all".into()),
                hint: String::new(),
                enabled: true,
            })
            .unwrap();
        assert_eq!(as_direct.trigger_mode, "mention");

        let mig_dir = tempfile::tempdir().unwrap();
        let legacy_path = mig_dir.path().join("legacy_v2.db");
        {
            let legacy_store = AppStore::open(&legacy_path).unwrap();
            legacy_store
                .conn
                .execute_batch(
                    "PRAGMA foreign_keys = OFF;
                     DROP TABLE bindings;
                     CREATE TABLE bindings (
                       id          TEXT PRIMARY KEY,
                       source      TEXT NOT NULL DEFAULT 'dingtalk:main',
                       kind        TEXT NOT NULL CHECK (kind IN ('group','direct')),
                       target_id   TEXT NOT NULL,
                       target_name TEXT NOT NULL DEFAULT '',
                       hint        TEXT NOT NULL DEFAULT '',
                       enabled     INTEGER NOT NULL DEFAULT 1,
                       created_at  INTEGER NOT NULL,
                       updated_at  INTEGER NOT NULL
                     );
                     INSERT INTO bindings (id, source, kind, target_id, target_name, hint, enabled, created_at, updated_at)
                     VALUES ('b_old', 'dingtalk:main', 'group', 'cid_old', '老群', '', 1, 1, 1);
                     PRAGMA foreign_keys = ON;",
                )
                .unwrap();
        }
        let migrated = AppStore::open(&legacy_path).unwrap();
        let b_old = migrated.get_binding("b_old").unwrap().unwrap();
        assert_eq!(b_old.trigger_mode, "mention");
    }
}
