//! 应用自身的 SQLite 存储：设置、元数据、项目资产库、群/人多对多关联、会话缓存、待办与讨论时间线。

use std::{collections::HashMap, path::Path};

use rusqlite::{Connection, OptionalExtension, Row, params};
use uuid::Uuid;

use crate::{
    error::{CoreError, Result},
    model::{
        AuditStats, Binding, BindingInput, ConversationInfo, DetectionRunEntry, ModelSettings,
        NewTodo, Project, ProjectInput, Settings, TaskMessage, Todo, TokenUsage, ToolTraceEntry,
        TriageLogEntry, now_ms,
    },
};

const SCHEMA: &str = r#"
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
  id          TEXT PRIMARY KEY,
  kind        TEXT NOT NULL CHECK (kind IN ('group','direct')),
  target_id   TEXT NOT NULL,
  target_name TEXT NOT NULL DEFAULT '',
  hint        TEXT NOT NULL DEFAULT '',
  enabled     INTEGER NOT NULL DEFAULT 1,
  created_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS binding_projects (
  binding_id TEXT NOT NULL REFERENCES bindings(id) ON DELETE CASCADE,
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  PRIMARY KEY (binding_id, project_id)
);

CREATE TABLE IF NOT EXISTS conversations (
  cid          TEXT PRIMARY KEY,
  type         TEXT NOT NULL,
  title        TEXT NOT NULL DEFAULT '',
  other_uid    TEXT NOT NULL DEFAULT '',
  member_count INTEGER NOT NULL DEFAULT 0,
  last_modify  INTEGER NOT NULL DEFAULT 0,
  updated_at   INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS todos (
  id               TEXT PRIMARY KEY,
  msg_key          TEXT NOT NULL UNIQUE,
  msg_id           INTEGER NOT NULL,
  cid              TEXT NOT NULL,
  conv_type        TEXT NOT NULL,
  conv_title       TEXT NOT NULL DEFAULT '',
  sender_id        INTEGER NOT NULL,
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
  status_version   INTEGER NOT NULL DEFAULT 0,
  images_json      TEXT NOT NULL DEFAULT '[]',
  usage_json       TEXT,
  usage_model      TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS task_messages (
  id          TEXT PRIMARY KEY,
  task_id     TEXT NOT NULL REFERENCES todos(id) ON DELETE CASCADE,
  msg_key     TEXT NOT NULL UNIQUE,
  sender_id   INTEGER NOT NULL DEFAULT 0,
  sender_name TEXT NOT NULL DEFAULT '',
  is_mine     INTEGER NOT NULL DEFAULT 0,
  content     TEXT NOT NULL,
  msg_time    INTEGER NOT NULL,
  auto_merged INTEGER NOT NULL DEFAULT 0,
  images_json TEXT NOT NULL DEFAULT '[]'
);

CREATE TABLE IF NOT EXISTS triage_logs (
  id                TEXT PRIMARY KEY,
  cid               TEXT NOT NULL,
  conv_type         TEXT NOT NULL DEFAULT '',
  conv_title        TEXT NOT NULL DEFAULT '',
  sender_id         INTEGER NOT NULL DEFAULT 0,
  sender_name       TEXT NOT NULL DEFAULT '',
  msg_keys_json     TEXT NOT NULL DEFAULT '[]',
  first_msg_time    INTEGER NOT NULL,
  last_msg_time     INTEGER NOT NULL,
  content           TEXT NOT NULL DEFAULT '',
  image_count       INTEGER NOT NULL DEFAULT 0,
  mentions_me       INTEGER NOT NULL DEFAULT 0,
  mentions_all      INTEGER NOT NULL DEFAULT 0,
  quote_mid         INTEGER,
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
  id                TEXT PRIMARY KEY,
  todo_id           TEXT NOT NULL,
  run_seq           INTEGER NOT NULL DEFAULT 1,
  model             TEXT NOT NULL DEFAULT '',
  thinking          TEXT NOT NULL DEFAULT '',
  project_ids_json  TEXT NOT NULL DEFAULT '[]',
  project_names_json TEXT NOT NULL DEFAULT '[]',
  allow_expand      INTEGER NOT NULL DEFAULT 0,
  expanded          INTEGER NOT NULL DEFAULT 0,
  rounds            INTEGER NOT NULL DEFAULT 0,
  finish_reason     TEXT,
  status            TEXT NOT NULL DEFAULT 'ok',
  duration_ms       INTEGER NOT NULL DEFAULT 0,
  usage_json        TEXT,
  tool_trace_json   TEXT NOT NULL DEFAULT '[]',
  raw_output        TEXT NOT NULL DEFAULT '',
  report_md         TEXT,
  ai_reply_draft    TEXT,
  sql_snippet       TEXT,
  error             TEXT,
  created_at        INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_todos_status ON todos(status, created_at);
CREATE INDEX IF NOT EXISTS idx_todos_status_updated ON todos(status, updated_at ASC);
CREATE INDEX IF NOT EXISTS idx_todos_created ON todos(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_todos_cid ON todos(cid, status);
CREATE INDEX IF NOT EXISTS idx_todos_cid_status_updated ON todos(cid, status, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_task_messages_task ON task_messages(task_id, msg_time ASC);
CREATE INDEX IF NOT EXISTS idx_triage_logs_cid_time ON triage_logs(cid, first_msg_time ASC);
CREATE INDEX IF NOT EXISTS idx_triage_logs_todo ON triage_logs(target_todo_id);
CREATE INDEX IF NOT EXISTS idx_triage_logs_created ON triage_logs(created_at);
CREATE INDEX IF NOT EXISTS idx_detection_runs_todo ON detection_runs(todo_id, run_seq ASC);
CREATE INDEX IF NOT EXISTS idx_detection_runs_created ON detection_runs(created_at);
"#;

const TODO_COLS: &str = "id, msg_key, msg_id, cid, conv_type, conv_title, sender_id, sender_name, project_path, \
                          content, msg_time, trigger, status, error, report_md, reply_draft, dsh_duration_ms, \
                          created_at, updated_at, copied_at, completed_at, custom_prompt, title, intent, \
                          project_ids_json, routing_mode, routing_reason, sql_snippet, tool_trace_json, \
                          context_summary, images_json, usage_json, usage_model";

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let exists = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .flatten()
        .any(|name| name == column);
    Ok(exists)
}

fn ensure_column(conn: &Connection, table: &str, column: &str, ddl: &str) -> Result<()> {
    if !column_exists(conn, table, column)? {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {ddl}"))?;
    }
    Ok(())
}

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1",
        params![table],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

fn row_to_todo(row: &Row<'_>) -> rusqlite::Result<Todo> {
    let content: String = row.get(9)?;
    let raw_title: String = row.get(22)?;
    let title = if raw_title.trim().is_empty() {
        content.chars().take(36).collect()
    } else {
        raw_title
    };
    let project_ids_json: String = row.get(24)?;
    let tool_trace_json: String = row.get(28)?;
    Ok(Todo {
        id: row.get(0)?,
        msg_key: row.get(1)?,
        msg_id: row.get(2)?,
        cid: row.get(3)?,
        conv_type: row.get(4)?,
        conv_title: row.get(5)?,
        sender_id: row.get(6)?,
        sender_name: row.get(7)?,
        project_path: row.get(8)?,
        content,
        msg_time: row.get(10)?,
        trigger: row.get(11)?,
        status: row.get(12)?,
        error: row.get(13)?,
        report_md: row.get(14)?,
        reply_draft: row.get(15)?,
        duration_ms: row.get(16)?,
        created_at: row.get(17)?,
        updated_at: row.get(18)?,
        copied_at: row.get(19)?,
        completed_at: row.get(20)?,
        custom_prompt: row.get(21)?,
        title,
        intent: row.get(23)?,
        project_ids: serde_json::from_str(&project_ids_json).unwrap_or_default(),
        routing_mode: row.get(25)?,
        routing_reason: row.get(26)?,
        sql_snippet: row.get(27)?,
        tool_trace: serde_json::from_str(&tool_trace_json).unwrap_or_default(),
        context_summary: row.get(29)?,
        images: row
            .get::<_, String>(30)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default(),
        usage: row
            .get::<_, Option<String>>(31)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<TokenUsage>(&s).ok())
            .filter(|u| u.is_positive()),
        usage_model: row.get::<_, String>(32).unwrap_or_default(),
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
    let images_json: String = row.get(9)?;
    Ok(TaskMessage {
        id: row.get(0)?,
        task_id: row.get(1)?,
        msg_key: row.get(2)?,
        sender_id: row.get(3)?,
        sender_name: row.get(4)?,
        is_mine: row.get::<_, i64>(5)? != 0,
        content: row.get(6)?,
        images: serde_json::from_str(&images_json).unwrap_or_default(),
        msg_time: row.get(7)?,
        auto_merged: row.get::<_, i64>(8)? != 0,
    })
}

/// 新建任务时，作为「我方主动发起」前文并入任务时间线的消息。
#[derive(Debug, Clone, PartialEq)]
pub struct PrecedingMessage {
    pub msg_key: String,
    pub sender_id: i64,
    pub sender_name: String,
    pub content: String,
    pub msg_time: i64,
    pub images: Vec<String>,
}

pub struct AppStore {
    conn: Connection,
}

impl AppStore {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON;")?;
        let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        conn.execute_batch(SCHEMA)?;

        // 兼容升级 v1/v2 todos 表
        ensure_column(
            &conn,
            "todos",
            "custom_prompt",
            "custom_prompt TEXT NOT NULL DEFAULT ''",
        )?;
        ensure_column(&conn, "todos", "title", "title TEXT NOT NULL DEFAULT ''")?;
        ensure_column(
            &conn,
            "todos",
            "intent",
            "intent TEXT NOT NULL DEFAULT 'general'",
        )?;
        ensure_column(
            &conn,
            "todos",
            "project_ids_json",
            "project_ids_json TEXT NOT NULL DEFAULT '[]'",
        )?;
        ensure_column(
            &conn,
            "todos",
            "routing_mode",
            "routing_mode TEXT NOT NULL DEFAULT 'bound'",
        )?;
        ensure_column(
            &conn,
            "todos",
            "routing_reason",
            "routing_reason TEXT NOT NULL DEFAULT ''",
        )?;
        ensure_column(&conn, "todos", "sql_snippet", "sql_snippet TEXT")?;
        ensure_column(
            &conn,
            "todos",
            "tool_trace_json",
            "tool_trace_json TEXT NOT NULL DEFAULT '[]'",
        )?;
        // 关联项目来源：manual（手动勾选）/ auto（完成或复制答案时自动沉淀）
        ensure_column(
            &conn,
            "binding_projects",
            "source",
            "source TEXT NOT NULL DEFAULT 'manual'",
        )?;
        // 分诊上下文摘要（供分析阶段理解前文指代）
        ensure_column(
            &conn,
            "todos",
            "context_summary",
            "context_summary TEXT NOT NULL DEFAULT ''",
        )?;
        // 状态乐观锁版本号：仅状态转换时自增，避免分析期间追加时间线/保存草稿刷新 updated_at
        // 导致完成写回被误判为过期而丢弃。
        ensure_column(
            &conn,
            "todos",
            "status_version",
            "status_version INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            &conn,
            "todos",
            "images_json",
            "images_json TEXT NOT NULL DEFAULT '[]'",
        )?;
        ensure_column(
            &conn,
            "task_messages",
            "images_json",
            "images_json TEXT NOT NULL DEFAULT '[]'",
        )?;
        ensure_column(&conn, "todos", "usage_json", "usage_json TEXT")?;
        ensure_column(
            &conn,
            "todos",
            "usage_model",
            "usage_model TEXT NOT NULL DEFAULT ''",
        )?;
        ensure_column(&conn, "triage_logs", "usage_json", "usage_json TEXT")?;
        ensure_column(&conn, "detection_runs", "usage_json", "usage_json TEXT")?;

        let store = Self { conn };
        store.migrate_legacy_rules_if_needed()?;
        let _ = store.conn.pragma_update(None, "user_version", 3);
        Ok(store)
    }

    /// 如果老版本存在 `rules` 表，自动无损迁移为多对多结构并移除旧表，避免删空后复活旧数据。
    fn migrate_legacy_rules_if_needed(&self) -> Result<()> {
        if !table_exists(&self.conn, "rules") {
            return Ok(());
        }
        let proj_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM projects", [], |r| r.get(0))?;
        let bind_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM bindings", [], |r| r.get(0))?;
        type LegacyRuleRow = (
            String,
            String,
            String,
            String,
            String,
            i64,
            i64,
            i64,
            String,
        );
        let rows: Vec<LegacyRuleRow> = if proj_count == 0 && bind_count == 0 {
            let has_prompt = column_exists(&self.conn, "rules", "prompt")?;
            let sql = if has_prompt {
                "SELECT id, kind, target_id, target_name, project_path, enabled, created_at, updated_at, COALESCE(prompt, '') FROM rules"
            } else {
                "SELECT id, kind, target_id, target_name, project_path, enabled, created_at, updated_at, '' FROM rules"
            };
            let mut stmt = self.conn.prepare(sql)?;
            stmt.query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            })?
            .flatten()
            .collect()
        } else {
            Vec::new()
        };

        let tx = self.conn.unchecked_transaction()?;
        if !rows.is_empty() {
            let mut path_to_proj: HashMap<String, String> = HashMap::new();
            for (
                _rid,
                kind,
                target_id,
                target_name,
                project_path,
                enabled,
                created_at,
                updated_at,
                prompt,
            ) in rows
            {
                let norm = project_path.trim().to_string();
                if norm.is_empty() {
                    continue;
                }
                let proj_id = if let Some(existing) = path_to_proj.get(&norm) {
                    existing.clone()
                } else {
                    let pid = Uuid::new_v4().to_string();
                    let name = Path::new(&norm)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&norm)
                        .to_string();
                    tx.execute(
                        "INSERT INTO projects (id, name, aliases_json, path, notes, created_at, updated_at) \
                         VALUES (?1, ?2, '[]', ?3, '', ?4, ?5)",
                        params![pid, name, norm, created_at, updated_at],
                    )?;
                    path_to_proj.insert(norm, pid.clone());
                    pid
                };
                let bid = Uuid::new_v4().to_string();
                tx.execute(
                    "INSERT INTO bindings (id, kind, target_id, target_name, hint, enabled, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![bid, kind, target_id, target_name, prompt, enabled, created_at, updated_at],
                )?;
                tx.execute(
                    "INSERT OR IGNORE INTO binding_projects (binding_id, project_id) VALUES (?1, ?2)",
                    params![bid, proj_id],
                )?;
            }
        }
        tx.execute_batch("DROP TABLE IF EXISTS rules;")?;
        tx.commit()?;
        Ok(())
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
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
            Some(text) => serde_json::from_str::<Settings>(&text).unwrap_or_default(),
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
            Some(text) => serde_json::from_str::<ModelSettings>(&text).unwrap_or_default(),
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

    // ------------------------------------------------------------------ projects
    pub fn list_projects(&self) -> Result<Vec<Project>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, aliases_json, path, notes, created_at, updated_at \
             FROM projects ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], row_to_project)?;
        Ok(rows.flatten().collect())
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
        let now = now_ms();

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
        self.conn
            .execute("DELETE FROM projects WHERE id = ?1", params![id])?;
        Ok(())
    }

    // ------------------------------------------------------------------ bindings (M:N)
    fn load_binding_projects(&self, binding_id: &str) -> Result<(Vec<String>, Vec<String>)> {
        let mut stmt = self
            .conn
            .prepare("SELECT project_id, source FROM binding_projects WHERE binding_id = ?1")?;
        let rows = stmt.query_map(params![binding_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut ids = Vec::new();
        let mut auto_ids = Vec::new();
        for (pid, source) in rows.flatten() {
            if source == "auto" {
                auto_ids.push(pid.clone());
            }
            ids.push(pid);
        }
        Ok((ids, auto_ids))
    }

    pub fn list_bindings(&self) -> Result<Vec<Binding>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, target_id, target_name, hint, enabled, created_at, updated_at \
             FROM bindings ORDER BY updated_at DESC",
        )?;
        let raw: Vec<Binding> = stmt
            .query_map([], |row| {
                Ok(Binding {
                    id: row.get(0)?,
                    kind: row.get(1)?,
                    target_id: row.get(2)?,
                    target_name: row.get(3)?,
                    project_ids: Vec::new(),
                    auto_project_ids: Vec::new(),
                    hint: row.get(4)?,
                    enabled: row.get::<_, i64>(5)? != 0,
                    created_at: row.get(6)?,
                    updated_at: row.get(7)?,
                })
            })?
            .flatten()
            .collect();
        drop(stmt);

        if raw.is_empty() {
            return Ok(raw);
        }

        let mut bp_stmt = self
            .conn
            .prepare("SELECT binding_id, project_id, source FROM binding_projects")?;
        let mut by_binding: HashMap<String, (Vec<String>, Vec<String>)> = HashMap::new();
        for row in bp_stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .flatten()
        {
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
                "SELECT id, kind, target_id, target_name, hint, enabled, created_at, updated_at \
                 FROM bindings WHERE id = ?1",
                params![id],
                |row| {
                    Ok(Binding {
                        id: row.get(0)?,
                        kind: row.get(1)?,
                        target_id: row.get(2)?,
                        target_name: row.get(3)?,
                        project_ids: Vec::new(),
                        auto_project_ids: Vec::new(),
                        hint: row.get(4)?,
                        enabled: row.get::<_, i64>(5)? != 0,
                        created_at: row.get(6)?,
                        updated_at: row.get(7)?,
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
            return Err(CoreError::msg("请选择或填写钉钉会话"));
        }
        let hint = input.hint.trim().to_string();
        if hint.chars().count() > 4000 {
            return Err(CoreError::msg("会话专属说明过长（最多 4000 字）"));
        }
        let now = now_ms();
        let existing = match input.id.as_deref() {
            Some(id) if !id.is_empty() => self.get_binding(id)?,
            _ => None,
        };

        let tx = self.conn.unchecked_transaction()?;
        let id = if let Some(old) = existing {
            tx.execute(
                "UPDATE bindings SET kind=?2, target_id=?3, target_name=?4, hint=?5, enabled=?6, updated_at=?7 WHERE id=?1",
                params![
                    old.id,
                    kind,
                    target_id,
                    input.target_name.trim(),
                    hint,
                    if input.enabled { 1 } else { 0 },
                    now
                ],
            )?;
            old.id
        } else {
            let id = Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO bindings (id, kind, target_id, target_name, hint, enabled, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    id,
                    kind,
                    target_id,
                    input.target_name.trim(),
                    hint,
                    if input.enabled { 1 } else { 0 },
                    now,
                    now
                ],
            )?;
            id
        };

        // 编辑保存时保留已有项目的来源标记（auto 项目继续可识别），新勾选的项目记为 manual
        let existing_sources: HashMap<String, String> = {
            let mut stmt = tx
                .prepare("SELECT project_id, source FROM binding_projects WHERE binding_id = ?1")?;
            stmt.query_map(params![id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .flatten()
            .collect()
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
                    let source = existing_sources
                        .get(pid)
                        .map(String::as_str)
                        .unwrap_or("manual");
                    tx.execute(
                        "INSERT OR IGNORE INTO binding_projects (binding_id, project_id, source) \
                         VALUES (?1, ?2, ?3)",
                        params![id, pid, source],
                    )?;
                }
            }
        }
        tx.commit()?;

        self.get_binding(&id)?
            .ok_or_else(|| CoreError::msg("保存关联失败"))
    }

    /// 将兜底 / 改派命中的项目自动沉淀到对应群聊或联系人的关联中（source = auto）。
    /// 已有启用关联则合并（不覆盖 hint）；已有但被禁用则尊重用户选择，不自动启用。
    pub fn add_auto_binding_projects(
        &self,
        kind: &str,
        target_id: &str,
        target_name: &str,
        match_target_ids: &[String],
        project_ids: &[String],
    ) -> Result<Option<Binding>> {
        let mut wanted: Vec<String> = Vec::new();
        for pid in project_ids {
            let pid = pid.trim();
            if pid.is_empty() || wanted.iter().any(|x| x == pid) {
                continue;
            }
            let exists = self
                .conn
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
            let mut stmt = self.conn.prepare(
                "SELECT id, target_id, target_name, enabled FROM bindings \
                 WHERE kind = ?1 ORDER BY updated_at DESC",
            )?;
            let rows = stmt.query_map(params![kind], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)? != 0,
                ))
            })?;
            let mut found = None;
            for row in rows.flatten() {
                let matches = row.1 == target_id || match_target_ids.iter().any(|m| m == &row.1);
                if matches {
                    found = Some((row.0, row.2, row.3));
                    break;
                }
            }
            found
        };

        let now = now_ms();
        let binding_id = match existing {
            Some((id, existing_name, enabled)) => {
                if !enabled {
                    return Ok(None);
                }
                let mut added = false;
                for pid in &wanted {
                    let changed = self.conn.execute(
                        "INSERT OR IGNORE INTO binding_projects (binding_id, project_id, source) \
                         VALUES (?1, ?2, 'auto')",
                        params![id, pid],
                    )?;
                    if changed > 0 {
                        added = true;
                    }
                }
                if added || existing_name.trim().is_empty() {
                    self.conn.execute(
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
                self.conn.execute(
                    "INSERT INTO bindings (id, kind, target_id, target_name, hint, enabled, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, '', 1, ?5, ?5)",
                    params![id, kind, target_id, name, now],
                )?;
                for pid in &wanted {
                    self.conn.execute(
                        "INSERT OR IGNORE INTO binding_projects (binding_id, project_id, source) \
                         VALUES (?1, ?2, 'auto')",
                        params![id, pid],
                    )?;
                }
                id
            }
        };
        self.get_binding(&binding_id)
    }

    pub fn delete_binding(&self, id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM bindings WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn set_binding_enabled(&self, id: &str, enabled: bool) -> Result<Binding> {
        let now = now_ms();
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

    // ------------------------------------------------------------------ conversations
    pub fn replace_conversations(&self, list: &[ConversationInfo]) -> Result<()> {
        let now = now_ms();
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM conversations", [])?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO conversations (cid, type, title, other_uid, member_count, last_modify, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for c in list {
                stmt.execute(params![
                    c.cid,
                    c.conv_type,
                    c.title,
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
            "SELECT cid, type, title, other_uid, member_count, last_modify FROM conversations ORDER BY last_modify DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ConversationInfo {
                cid: row.get(0)?,
                conv_type: row.get(1)?,
                title: row.get(2)?,
                other_uid: row.get(3)?,
                member_count: row.get(4)?,
                last_modify: row.get(5)?,
            })
        })?;
        Ok(rows.flatten().collect())
    }

    // ------------------------------------------------------------------ task messages
    pub fn list_task_messages(&self, task_id: &str) -> Result<Vec<TaskMessage>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, task_id, msg_key, sender_id, sender_name, is_mine, content, msg_time, auto_merged, \
             images_json FROM task_messages WHERE task_id = ?1 ORDER BY msg_time ASC",
        )?;
        let rows = stmt.query_map(params![task_id], row_to_task_message)?;
        Ok(rows.flatten().collect())
    }

    pub fn has_msg_key(&self, msg_key: &str) -> Result<bool> {
        let in_todos: bool = self
            .conn
            .query_row(
                "SELECT 1 FROM todos WHERE msg_key = ?1",
                params![msg_key],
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
                "SELECT 1 FROM task_messages WHERE msg_key = ?1",
                params![msg_key],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        Ok(in_msgs)
    }

    /// 触发消息的 msg_key 对应的待办 ID（仅匹配 todos 表的初始消息）。
    pub fn todo_id_by_msg_key(&self, msg_key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM todos WHERE msg_key = ?1",
                params![msg_key],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// 任务时间线里是否已经存在指定时间之前的本人消息（用于避免重复回补发起前文）。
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

    /// 把触发消息之前由本人连续发送的消息并入任务时间线。
    /// 只补历史上下文：不改任务状态与 updated_at；已存在于其他任务时间线的 msg_key 由唯一约束跳过。
    pub fn backfill_preceding_messages(
        &self,
        task_id: &str,
        messages: &[PrecedingMessage],
    ) -> Result<usize> {
        let mut inserted = 0usize;
        for m in messages {
            let images_json = serde_json::to_string(&m.images)?;
            let changed = self.conn.execute(
                "INSERT OR IGNORE INTO task_messages \
                 (id, task_id, msg_key, sender_id, sender_name, is_mine, content, msg_time, auto_merged, images_json) \
                 VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7, 0, ?8)",
                params![
                    Uuid::new_v4().to_string(),
                    task_id,
                    m.msg_key,
                    m.sender_id,
                    m.sender_name,
                    m.content,
                    m.msg_time,
                    images_json
                ],
            )?;
            inserted += changed;
        }
        Ok(inserted)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_task_message(
        &self,
        task_id: &str,
        msg_key: &str,
        sender_id: i64,
        sender_name: &str,
        is_mine: bool,
        content: &str,
        msg_time: i64,
        auto_merged: bool,
        requeue: bool,
    ) -> Result<Todo> {
        self.append_task_message_with_images(
            task_id,
            msg_key,
            sender_id,
            sender_name,
            is_mine,
            content,
            msg_time,
            auto_merged,
            requeue,
            &[],
        )
    }

    /// 仅插入一条任务消息（`INSERT OR IGNORE` 去重）；若确实插入新行则刷新 `updated_at` 并返回 `true`。
    #[allow(clippy::too_many_arguments)]
    pub fn insert_task_message_with_images(
        &self,
        task_id: &str,
        msg_key: &str,
        sender_id: i64,
        sender_name: &str,
        is_mine: bool,
        content: &str,
        msg_time: i64,
        auto_merged: bool,
        images: &[String],
    ) -> Result<bool> {
        let id = Uuid::new_v4().to_string();
        let images_json = serde_json::to_string(images)?;
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO task_messages \
             (id, task_id, msg_key, sender_id, sender_name, is_mine, content, msg_time, auto_merged, images_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                id,
                task_id,
                msg_key,
                sender_id,
                sender_name,
                if is_mine { 1 } else { 0 },
                content,
                msg_time,
                if auto_merged { 1 } else { 0 },
                images_json
            ],
        )?;
        if inserted > 0 {
            let now = now_ms();
            self.conn.execute(
                "UPDATE todos SET updated_at = ?2 WHERE id = ?1",
                params![task_id, now],
            )?;
            return Ok(true);
        }
        Ok(false)
    }

    /// 静默插入一条任务消息（`INSERT OR IGNORE` 去重），不刷新 `todos.updated_at` 与 `status_version`，
    /// 用于纯确认/旁白消息归档，避免把陈旧未完成任务顶回列表顶部。
    #[allow(clippy::too_many_arguments)]
    pub fn insert_task_message_silent_with_images(
        &self,
        task_id: &str,
        msg_key: &str,
        sender_id: i64,
        sender_name: &str,
        is_mine: bool,
        content: &str,
        msg_time: i64,
        auto_merged: bool,
        images: &[String],
    ) -> Result<bool> {
        let id = Uuid::new_v4().to_string();
        let images_json = serde_json::to_string(images)?;
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO task_messages \
             (id, task_id, msg_key, sender_id, sender_name, is_mine, content, msg_time, auto_merged, images_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                id,
                task_id,
                msg_key,
                sender_id,
                sender_name,
                if is_mine { 1 } else { 0 },
                content,
                msg_time,
                if auto_merged { 1 } else { 0 },
                images_json
            ],
        )?;
        Ok(inserted > 0)
    }

    /// 将收到新追问消息的任务重新置为 `pending` 并递增 `status_version`，返回是否命中记录。
    /// 严格守卫：
    /// 1) 绝不复活 `done` / `voided` / `ignored` 终态任务；
    /// 2) 未绑定任何项目（`project_ids_json` 与 `project_path` 均为空）的 `stopped` 任务保持 `stopped` 避免空跑报错。
    pub fn requeue_todo_for_followup(&self, task_id: &str) -> Result<bool> {
        let now = now_ms();
        let changed = self.conn.execute(
            "UPDATE todos SET status = 'pending', error = NULL, updated_at = ?2, \
             status_version = status_version + 1 \
             WHERE id = ?1 \
               AND status IN ('pending', 'detecting', 'reviewing', 'failed', 'stopped') \
               AND (trim(COALESCE(project_ids_json, '')) NOT IN ('', '[]') \
                    OR trim(COALESCE(project_path, '')) != '')",
            params![task_id, now],
        )?;
        Ok(changed > 0)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_task_message_with_images(
        &self,
        task_id: &str,
        msg_key: &str,
        sender_id: i64,
        sender_name: &str,
        is_mine: bool,
        content: &str,
        msg_time: i64,
        auto_merged: bool,
        requeue: bool,
        images: &[String],
    ) -> Result<Todo> {
        let inserted = self.insert_task_message_with_images(
            task_id,
            msg_key,
            sender_id,
            sender_name,
            is_mine,
            content,
            msg_time,
            auto_merged,
            images,
        )?;
        if inserted && requeue {
            self.requeue_todo_for_followup(task_id)?;
        }
        self.require_todo(task_id)
    }

    /// 兼容升级：旧版本入库的消息没有保存图片路径。重扫到同一消息时补齐，
    /// 若补齐的是尚未完成分析的待办，则自动回到 pending 用截图重新分析。
    pub fn backfill_message_images(&self, msg_key: &str, images: &[String]) -> Result<bool> {
        if images.is_empty() {
            return Ok(false);
        }
        let images_json = serde_json::to_string(images)?;
        let todo_id: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM todos WHERE msg_key = ?1",
                params![msg_key],
                |row| row.get(0),
            )
            .optional()?;
        let msg_task_id: Option<String> = self
            .conn
            .query_row(
                "SELECT task_id FROM task_messages WHERE msg_key = ?1",
                params![msg_key],
                |row| row.get(0),
            )
            .optional()?;
        let todo_changed = self.conn.execute(
            "UPDATE todos SET images_json = ?2 WHERE msg_key = ?1 AND images_json = '[]'",
            params![msg_key, images_json],
        )?;
        let msg_changed = self.conn.execute(
            "UPDATE task_messages SET images_json = ?2 WHERE msg_key = ?1 AND images_json = '[]'",
            params![msg_key, images_json],
        )?;
        if todo_changed == 0 && msg_changed == 0 {
            return Ok(false);
        }
        if let Some(task_id) = todo_id.or(msg_task_id) {
            let now = now_ms();
            let _ = self.conn.execute(
                "UPDATE todos SET status = 'pending', error = NULL, updated_at = ?2, \
                 status_version = status_version + 1 \
                 WHERE id = ?1 AND status IN ('reviewing', 'failed')",
                params![task_id, now],
            );
        }
        Ok(true)
    }

    /// 向已完结任务静默追加收尾消息：不改状态、不重入队、不刷新 updated_at（避免无限延长冷却窗）。
    #[allow(clippy::too_many_arguments)]
    pub fn append_closed_task_message(
        &self,
        task_id: &str,
        msg_key: &str,
        sender_id: i64,
        sender_name: &str,
        is_mine: bool,
        content: &str,
        msg_time: i64,
    ) -> Result<()> {
        self.append_closed_task_message_with_images(
            task_id,
            msg_key,
            sender_id,
            sender_name,
            is_mine,
            content,
            msg_time,
            &[],
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_closed_task_message_with_images(
        &self,
        task_id: &str,
        msg_key: &str,
        sender_id: i64,
        sender_name: &str,
        is_mine: bool,
        content: &str,
        msg_time: i64,
        images: &[String],
    ) -> Result<()> {
        let id = Uuid::new_v4().to_string();
        let images_json = serde_json::to_string(images)?;
        self.conn.execute(
            "INSERT OR IGNORE INTO task_messages \
             (id, task_id, msg_key, sender_id, sender_name, is_mine, content, msg_time, auto_merged, images_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9)",
            params![
                id,
                task_id,
                msg_key,
                sender_id,
                sender_name,
                if is_mine { 1 } else { 0 },
                content,
                msg_time,
                images_json
            ],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------ todos
    pub fn insert_todo_if_new(&self, todo: &NewTodo) -> Result<Option<Todo>> {
        self.insert_todo_with_first_message(todo, &todo.content, &todo.images)
    }

    /// 新建待办并单独指定首条 `task_messages` 的原始单条文本与图片（避免合批任务在时间线重复拼接后续消息）。
    pub fn insert_todo_with_first_message(
        &self,
        todo: &NewTodo,
        first_msg_content: &str,
        first_msg_images: &[String],
    ) -> Result<Option<Todo>> {
        let id = Uuid::new_v4().to_string();
        let project_ids_json = serde_json::to_string(&todo.project_ids)?;
        let images_json = serde_json::to_string(&todo.images)?;
        let first_images_json = serde_json::to_string(first_msg_images)?;
        let usage_json = todo
            .usage
            .as_ref()
            .filter(|u| u.is_positive())
            .and_then(|u| serde_json::to_string(u).ok());
        let changed = self.conn.execute(
            "INSERT OR IGNORE INTO todos (id, msg_key, msg_id, cid, conv_type, conv_title, sender_id, sender_name, \
                 project_path, content, msg_time, trigger, status, created_at, updated_at, custom_prompt, \
                 title, intent, project_ids_json, routing_mode, routing_reason, context_summary, images_json, \
                 usage_json, usage_model) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'pending', ?13, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)",
            params![
                id,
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
                todo.created_at,
                todo.custom_prompt,
                todo.title,
                todo.intent,
                project_ids_json,
                todo.routing_mode,
                todo.routing_reason,
                todo.context_summary,
                images_json,
                usage_json,
                todo.usage_model
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        // 同步写入首条时间线消息（保留单条原文与图片）
        let _ = self.conn.execute(
            "INSERT OR IGNORE INTO task_messages \
             (id, task_id, msg_key, sender_id, sender_name, is_mine, content, msg_time, auto_merged, images_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?7, 0, ?8)",
            params![
                Uuid::new_v4().to_string(),
                id,
                todo.msg_key,
                todo.sender_id,
                todo.sender_name,
                first_msg_content,
                todo.msg_time,
                first_images_json
            ],
        );
        self.get_todo(&id)
    }

    fn hydrate_todo(&self, mut todo: Todo) -> Result<Todo> {
        let msgs = self.list_task_messages(&todo.id)?;
        if msgs.is_empty() {
            todo.messages = vec![TaskMessage {
                id: format!("init-{}", todo.id),
                task_id: todo.id.clone(),
                msg_key: todo.msg_key.clone(),
                sender_id: todo.sender_id,
                sender_name: todo.sender_name.clone(),
                is_mine: false,
                content: todo.content.clone(),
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
        // 只加载本次返回任务的时间线（按批 IN 查询），避免时间线增长后每次列表读取全表扫描。
        for chunk in todos.chunks(400) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT id, task_id, msg_key, sender_id, sender_name, is_mine, content, msg_time, auto_merged, \
                 images_json FROM task_messages WHERE task_id IN ({placeholders}) ORDER BY msg_time ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let iter = chunk.iter().map(|todo| todo.id.as_str());
            for msg in stmt
                .query_map(rusqlite::params_from_iter(iter), row_to_task_message)?
                .flatten()
            {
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
                    msg_key: todo.msg_key.clone(),
                    sender_id: todo.sender_id,
                    sender_name: todo.sender_name.clone(),
                    is_mine: false,
                    content: todo.content.clone(),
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
        let raw: Vec<Todo> = stmt.query_map([], row_to_todo)?.flatten().collect();
        drop(stmt);
        self.hydrate_todos(raw)
    }

    /// 列出所有未完成任务（用于 AI 研判后续讨论是否归并）。
    pub fn list_unfinished_todos(&self) -> Result<Vec<Todo>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TODO_COLS} FROM todos \
             WHERE status IN ('pending', 'detecting', 'reviewing', 'failed', 'stopped') \
             ORDER BY updated_at DESC LIMIT 40"
        ))?;
        let raw: Vec<Todo> = stmt.query_map([], row_to_todo)?.flatten().collect();
        drop(stmt);
        self.hydrate_todos(raw)
    }

    /// 按会话 cid 查找最近一条未完成任务。
    pub fn latest_unfinished_todo_in_conv(&self, cid: &str) -> Result<Option<Todo>> {
        let todo = self
            .conn
            .query_row(
                &format!(
                    "SELECT {TODO_COLS} FROM todos \
                     WHERE cid = ?1 AND status IN ('pending', 'detecting', 'reviewing', 'failed', 'stopped') \
                     ORDER BY updated_at DESC LIMIT 1"
                ),
                params![cid],
                row_to_todo,
            )
            .optional()?;
        match todo {
            Some(t) => Ok(Some(self.hydrate_todo(t)?)),
            None => Ok(None),
        }
    }

    /// 按会话 cid 查找近 `since_ms` 以来已完成/作废的任务（最多 `limit` 条，按更新时间倒序）。
    pub fn recent_closed_todos_in_conv(
        &self,
        cid: &str,
        since_ms: i64,
        limit: usize,
    ) -> Result<Vec<Todo>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TODO_COLS} FROM todos \
             WHERE cid = ?1 AND status IN ('done', 'voided') AND updated_at >= ?2 \
             ORDER BY updated_at DESC LIMIT ?3"
        ))?;
        let raw: Vec<Todo> = stmt
            .query_map(params![cid, since_ms, limit as i64], row_to_todo)?
            .flatten()
            .collect();
        drop(stmt);
        self.hydrate_todos(raw)
    }

    /// 通过会话 cid + 消息 mid 查找对应的任务（优先走 `msg_key` 唯一索引，用于钉钉引用回复强绑定）。
    pub fn find_todo_by_msg_id(&self, cid: &str, mid: i64) -> Result<Option<Todo>> {
        let msg_key = format!("{cid}:{mid}");
        let direct = self
            .conn
            .query_row(
                &format!("SELECT {TODO_COLS} FROM todos WHERE msg_key = ?1 LIMIT 1"),
                params![msg_key],
                row_to_todo,
            )
            .optional()?;
        if let Some(t) = direct {
            return Ok(Some(self.hydrate_todo(t)?));
        }
        let task_id: Option<String> = self
            .conn
            .query_row(
                "SELECT task_id FROM task_messages WHERE msg_key = ?1 LIMIT 1",
                params![msg_key],
                |row| row.get(0),
            )
            .optional()?;
        match task_id {
            Some(id) => self.get_todo(&id),
            None => Ok(None),
        }
    }

    /// 取最早的一条 pending 并原子地置为 detecting。
    pub fn take_next_pending(&self) -> Result<Option<Todo>> {
        let next: Option<Todo> = self
            .conn
            .query_row(
                &format!("SELECT {TODO_COLS} FROM todos WHERE status = 'pending' ORDER BY updated_at ASC LIMIT 1"),
                [],
                row_to_todo,
            )
            .optional()?;
        let Some(todo) = next else {
            return Ok(None);
        };
        let now = now_ms();
        let changed = self.conn.execute(
            "UPDATE todos SET status = 'detecting', error = NULL, updated_at = ?2, \
             status_version = status_version + 1 WHERE id = ?1 AND status = 'pending'",
            params![todo.id, now],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        self.get_todo(&todo.id)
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
        let now = now_ms();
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
        let now = now_ms();
        self.conn.execute(
            "UPDATE todos SET status = 'done', completed_at = ?2, updated_at = ?2, error = NULL, \
             status_version = status_version + 1 WHERE id = ?1",
            params![id, now],
        )?;
        self.require_todo(id)
    }

    pub fn void_todo(&self, id: &str) -> Result<Todo> {
        let now = now_ms();
        self.conn.execute(
            "UPDATE todos SET status = 'voided', updated_at = ?2, \
             status_version = status_version + 1 WHERE id = ?1",
            params![id, now],
        )?;
        self.require_todo(id)
    }

    pub fn ignore_todo(&self, id: &str, reason: Option<&str>) -> Result<Todo> {
        let now = now_ms();
        if let Some(r) = reason {
            self.conn.execute(
                "UPDATE todos SET status = 'ignored', intent = 'chitchat', routing_reason = ?2, updated_at = ?3, \
                 status_version = status_version + 1 WHERE id = ?1",
                params![id, r, now],
            )?;
        } else {
            self.conn.execute(
                "UPDATE todos SET status = 'ignored', updated_at = ?2, \
                 status_version = status_version + 1 WHERE id = ?1",
                params![id, now],
            )?;
        }
        self.require_todo(id)
    }

    /// 原子条件过滤：仅当任务仍处于 `pending` / `detecting` 时置为 `ignored`（避免撤回联动覆盖已完成的任务）。
    pub fn ignore_todo_if_active(&self, id: &str, reason: &str) -> Result<bool> {
        let now = now_ms();
        let changed = self.conn.execute(
            "UPDATE todos SET status = 'ignored', intent = 'chitchat', routing_reason = ?2, \
             error = NULL, updated_at = ?3, status_version = status_version + 1 \
             WHERE id = ?1 AND status IN ('pending', 'detecting')",
            params![id, reason, now],
        )?;
        Ok(changed > 0)
    }

    /// 还原已完成/已作废/已过滤任务：有分析结果的回到待回复（保留报告与草稿），
    /// 尚无结果且已有关联项目的回到待分析队列，未关联项目的置为 stopped 等待人工选择项目；
    /// 同时撤销过滤时写入的 chitchat 意图。
    pub fn restore_todo(&self, id: &str) -> Result<Todo> {
        let now = now_ms();
        let changed = self.conn.execute(
            "UPDATE todos SET \
               status = CASE \
                 WHEN length(trim(COALESCE(report_md, ''))) > 0 THEN 'reviewing' \
                 WHEN (trim(COALESCE(project_ids_json, '')) IN ('', '[]')) AND trim(COALESCE(project_path, '')) = '' THEN 'stopped' \
                 ELSE 'pending' \
               END, \
               intent = CASE WHEN intent = 'chitchat' THEN 'general' ELSE intent END, \
               error = NULL, completed_at = NULL, updated_at = ?2, \
               status_version = status_version + 1 \
             WHERE id = ?1 AND status IN ('done', 'voided', 'ignored')",
            params![id, now],
        )?;
        if changed == 0 {
            return Err(CoreError::msg("仅已完成、已作废或已过滤的任务可以还原"));
        }
        self.require_todo(id)
    }

    /// 重新检测：清空上一次结果与错误；若已关联项目则回到 pending，未关联项目则置为 stopped 避免空跑失败。
    pub fn recheck_todo(&self, id: &str) -> Result<Todo> {
        let existing = self.require_todo(id)?;
        let has_project = !existing.project_ids.is_empty() || !existing.project_path.trim().is_empty();
        let next_status = if has_project { "pending" } else { "stopped" };
        let now = now_ms();
        self.conn.execute(
            "UPDATE todos SET status = ?3, error = NULL, report_md = NULL, reply_draft = NULL, \
             sql_snippet = NULL, tool_trace_json = '[]', dsh_duration_ms = NULL, copied_at = NULL, \
             completed_at = NULL, updated_at = ?2, status_version = status_version + 1 WHERE id = ?1",
            params![id, now, next_status],
        )?;
        self.require_todo(id)
    }

    /// 用户主动停止分析：pending / detecting → stopped（保留关联项目与时间线）。
    pub fn stop_todo(&self, id: &str) -> Result<Todo> {
        let now = now_ms();
        self.conn.execute(
            "UPDATE todos SET status = 'stopped', error = NULL, updated_at = ?2, \
             status_version = status_version + 1 \
             WHERE id = ?1 AND status IN ('pending', 'detecting')",
            params![id, now],
        )?;
        self.require_todo(id)
    }

    /// 原子条件停止并记录原因（如人工接管自动刹车或对方已自行解决）：仅在 `pending` / `detecting` 时生效。
    pub fn stop_todo_if_active(&self, id: &str, reason: Option<&str>) -> Result<bool> {
        let now = now_ms();
        let changed = if let Some(r) = reason.map(str::trim).filter(|s| !s.is_empty()) {
            self.conn.execute(
                "UPDATE todos SET status = 'stopped', error = NULL, routing_reason = ?2, \
                 updated_at = ?3, status_version = status_version + 1 \
                 WHERE id = ?1 AND status IN ('pending', 'detecting')",
                params![id, r, now],
            )?
        } else {
            self.conn.execute(
                "UPDATE todos SET status = 'stopped', error = NULL, updated_at = ?2, \
                 status_version = status_version + 1 \
                 WHERE id = ?1 AND status IN ('pending', 'detecting')",
                params![id, now],
            )?
        };
        Ok(changed > 0)
    }

    /// 取消竞态兜底：仅当任务仍在 detecting 且状态版本未变化时置为 stopped。
    pub fn stop_detection_if_active(&self, id: &str, expected_status_version: i64) -> Result<bool> {
        let now = now_ms();
        let changed = self.conn.execute(
            "UPDATE todos SET status = 'stopped', error = NULL, updated_at = ?2, \
             status_version = status_version + 1 \
             WHERE id = ?1 AND status = 'detecting' AND status_version = ?3",
            params![id, now, expected_status_version],
        )?;
        Ok(changed > 0)
    }

    /// 手动改派关联项目（仅更新路由元数据，不改状态与分析结果；终态任务不刷新 `updated_at` 避免重启冷却窗）。
    pub fn set_todo_projects(
        &self,
        id: &str,
        project_ids: &[String],
        project_path: &str,
        routing_mode: &str,
        routing_reason: &str,
    ) -> Result<Todo> {
        let now = now_ms();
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

    /// 改派关联项目并清空旧分析结果，状态置为 stopped，等待用户手动点击「重新分析」。
    pub fn reassign_todo_projects(
        &self,
        id: &str,
        project_ids: &[String],
        project_path: &str,
        routing_mode: &str,
        routing_reason: &str,
    ) -> Result<Todo> {
        let now = now_ms();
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
        let now = now_ms();
        let trace_json = serde_json::to_string(tool_trace)?;
        self.conn.execute(
            "UPDATE todos SET status = 'reviewing', error = NULL, report_md = ?2, reply_draft = ?3, \
             sql_snippet = ?4, tool_trace_json = ?5, dsh_duration_ms = ?6, updated_at = ?7, \
             status_version = status_version + 1 WHERE id = ?1",
            params![id, report_md, reply_draft, sql_snippet, trace_json, duration_ms, now],
        )?;
        self.require_todo(id)
    }

    /// 仅当任务仍处于 `detecting` 且状态版本未变化时才写回检测结果，
    /// 避免检测期间追加的新追问（已重新置为 `pending`）或人工完成/作废状态被旧结果覆盖。
    /// 时间线追加（含本人回复）和保存草稿不会改变状态版本，因此不会误伤写回。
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
        let now = now_ms();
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
        let now = now_ms();
        self.conn.execute(
            "UPDATE todos SET status = 'failed', error = ?2, updated_at = ?3 WHERE id = ?1",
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
        let now = now_ms();
        let changed = self.conn.execute(
            "UPDATE todos SET status = 'failed', error = ?2, updated_at = ?3, \
             status_version = status_version + 1 \
             WHERE id = ?1 AND status = 'detecting' AND status_version = ?4",
            params![id, error, now, expected_status_version],
        )?;
        Ok(changed > 0)
    }

    /// 累加任务累计消耗的模型 Token 用量（事务内原子读改写，不刷新 `updated_at`、不改动 `status` 或 `status_version`，
    /// 避免在分析中实时写入用量时影响冷却窗或乐观锁）。
    pub fn add_todo_usage(&self, id: &str, delta: &TokenUsage, model: &str) -> Result<bool> {
        if !delta.is_positive() {
            return Ok(false);
        }
        let tx = self.conn.unchecked_transaction()?;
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
        let now = now_ms();
        self.conn.execute(
            "UPDATE todos SET reply_draft = ?2, \
             updated_at = CASE WHEN status IN ('done', 'voided', 'ignored') THEN updated_at ELSE ?3 END \
             WHERE id = ?1",
            params![id, reply, now],
        )?;
        self.require_todo(id)
    }

    pub fn mark_copied(&self, id: &str) -> Result<Todo> {
        let now = now_ms();
        self.conn.execute(
            "UPDATE todos SET copied_at = ?2, \
             updated_at = CASE WHEN status IN ('done', 'voided', 'ignored') THEN updated_at ELSE ?2 END \
             WHERE id = ?1",
            params![id, now],
        )?;
        self.require_todo(id)
    }

    pub fn delete_todo(&self, id: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM detection_runs WHERE todo_id = ?1",
            params![id],
        )?;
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

    /// 列出指定会话列表在 `since_ms` 之后有活动（消息时间或更新时间 >= since_ms）的全部任务（不受列表 500 条限制）。
    pub fn list_todos_for_cids_since(&self, cids: &[String], since_ms: i64) -> Result<Vec<Todo>> {
        if cids.is_empty() {
            return Ok(Vec::new());
        }
        const CHUNK: usize = 400;
        let mut raw: Vec<Todo> = Vec::new();
        for chunk in cids.chunks(CHUNK) {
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
            raw.extend(stmt.query_map(bind_vals.as_slice(), row_to_todo)?.flatten());
        }
        raw.sort_by(|a, b| a.msg_time.cmp(&b.msg_time).then(a.created_at.cmp(&b.created_at)));
        self.hydrate_todos(raw)
    }

    /// 统计近 `since_ms` 以来各会话涉及的任务数。
    pub fn count_todos_by_cid(&self, since_ms: i64) -> Result<HashMap<String, i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT cid, COUNT(*) FROM todos WHERE msg_time >= ?1 OR updated_at >= ?1 GROUP BY cid",
        )?;
        let mut map = HashMap::new();
        let rows = stmt.query_map(params![since_ms], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for (cid, cnt) in rows.flatten() {
            map.insert(cid, cnt);
        }
        Ok(map)
    }

    /// 写入一条规则判定 / AI 分诊审计流水。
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
             (id, cid, conv_type, conv_title, sender_id, sender_name, msg_keys_json, \
              first_msg_time, last_msg_time, content, image_count, mentions_me, mentions_all, \
              quote_mid, trigger, is_outbound_reply, stage, outcome, matched_rule, \
              target_todo_id, model, raw_response, decision_json, duration_ms, usage_json, created_at) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26)",
            params![
                id,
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

    /// 写入一次 AI 只读分析运行快照（事务内先核验父任务仍存在，防止删除分析中任务时产生孤儿记录，并自动递增 run_seq）。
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
        let tx = self.conn.unchecked_transaction()?;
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
        if cids.is_empty() {
            return Ok(Vec::new());
        }
        const CHUNK: usize = 400;
        let mut rows: Vec<TriageLogEntry> = Vec::new();
        for chunk in cids.chunks(CHUNK) {
            let placeholders = (0..chunk.len())
                .map(|i| format!("?{}", i + 3))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT id, cid, conv_type, conv_title, sender_id, sender_name, msg_keys_json, \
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
            rows.extend(
                stmt.query_map(bind_vals.as_slice(), row_to_triage_log)?
                    .flatten(),
            );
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
            "SELECT id, cid, conv_type, conv_title, sender_id, sender_name, msg_keys_json, \
                    first_msg_time, last_msg_time, content, image_count, mentions_me, mentions_all, \
                    quote_mid, trigger, is_outbound_reply, stage, outcome, matched_rule, \
                    target_todo_id, model, raw_response, decision_json, duration_ms, usage_json, created_at \
             FROM triage_logs WHERE target_todo_id = ?1 ORDER BY first_msg_time ASC, created_at ASC",
        )?;
        let rows = stmt
            .query_map(params![todo_id], row_to_triage_log)?
            .flatten()
            .collect();
        Ok(rows)
    }

    pub fn count_triage_logs_by_cid(&self, since_ms: i64) -> Result<HashMap<String, i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT cid, COUNT(*) FROM triage_logs WHERE last_msg_time >= ?1 GROUP BY cid",
        )?;
        let mut map = HashMap::new();
        let rows = stmt.query_map(params![since_ms], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for (cid, cnt) in rows.flatten() {
            map.insert(cid, cnt);
        }
        Ok(map)
    }

    pub fn list_detection_runs_for_todo_ids(
        &self,
        todo_ids: &[String],
    ) -> Result<Vec<DetectionRunEntry>> {
        if todo_ids.is_empty() {
            return Ok(Vec::new());
        }
        const CHUNK: usize = 400;
        let mut rows: Vec<DetectionRunEntry> = Vec::new();
        for chunk in todo_ids.chunks(CHUNK) {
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
            rows.extend(
                stmt.query_map(bind_vals.as_slice(), row_to_detection_run)?
                    .flatten(),
            );
        }
        rows.sort_by(|a, b| a.todo_id.cmp(&b.todo_id).then(a.run_seq.cmp(&b.run_seq)));
        Ok(rows)
    }

    pub fn prune_audit_logs(&self, older_than_ms: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM triage_logs WHERE created_at < ?1",
            params![older_than_ms],
        )?;
        self.conn.execute(
            "DELETE FROM detection_runs WHERE created_at < ?1",
            params![older_than_ms],
        )?;
        Ok(())
    }

    pub fn clear_audit_logs(&self) -> Result<()> {
        self.conn.execute("DELETE FROM triage_logs", [])?;
        self.conn.execute("DELETE FROM detection_runs", [])?;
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
}

fn row_to_triage_log(row: &Row<'_>) -> rusqlite::Result<TriageLogEntry> {
    let msg_keys_json: String = row.get(6)?;
    Ok(TriageLogEntry {
        id: row.get(0)?,
        cid: row.get(1)?,
        conv_type: row.get(2)?,
        conv_title: row.get(3)?,
        sender_id: row.get(4)?,
        sender_name: row.get(5)?,
        msg_keys: serde_json::from_str(&msg_keys_json).unwrap_or_default(),
        first_msg_time: row.get(7)?,
        last_msg_time: row.get(8)?,
        content: row.get(9)?,
        image_count: row.get(10)?,
        mentions_me: row.get::<_, i64>(11)? != 0,
        mentions_all: row.get::<_, i64>(12)? != 0,
        quote_mid: row.get(13)?,
        trigger: row.get(14)?,
        is_outbound_reply: row.get::<_, i64>(15)? != 0,
        stage: row.get(16)?,
        outcome: row.get(17)?,
        matched_rule: row.get(18)?,
        target_todo_id: row.get(19)?,
        model: row.get(20)?,
        raw_response: row.get(21)?,
        decision_json: row.get(22)?,
        duration_ms: row.get(23)?,
        usage: row
            .get::<_, Option<String>>(24)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<TokenUsage>(&s).ok())
            .filter(|u| u.is_positive()),
        created_at: row.get(25)?,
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

    #[test]
    fn settings_roundtrip_and_clamp() {
        let (_dir, store) = open_temp();
        assert_eq!(store.get_settings().unwrap(), Settings::default());
        let mut s = store.get_settings().unwrap();
        s.poll_interval_secs = 9999;
        s.theme = "weird".into();
        s.accent = "purple".into();
        let saved = store.save_settings(&s).unwrap();
        assert_eq!(saved.poll_interval_secs, 120);
        assert_eq!(saved.theme, "system");
        assert_eq!(saved.accent, "jade");
        assert_eq!(store.get_settings().unwrap(), saved);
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
                kind: "group".into(),
                target_id: "cid-1".into(),
                target_name: "华东实施群".into(),
                project_ids: vec![p1.id.clone(), p2.id.clone()],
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
    fn todo_state_machine_and_messages() {
        let (_dir, store) = open_temp();
        let new = NewTodo {
            msg_key: "cid:2".into(),
            msg_id: 2,
            cid: "cid".into(),
            conv_type: "group".into(),
            conv_title: "群".into(),
            sender_id: 42,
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
            usage: None,
            usage_model: String::new(),
        };
        let todo = store.insert_todo_if_new(&new).unwrap().unwrap();
        assert_eq!(todo.messages.len(), 1);
        let merged = store
            .append_task_message(
                &todo.id,
                "cid:3",
                42,
                "张三",
                false,
                "补充日志",
                2000,
                true,
                false,
            )
            .unwrap();
        assert_eq!(merged.messages.len(), 2);
        assert!(merged.messages[1].auto_merged);

        let voided = store.void_todo(&todo.id).unwrap();
        assert_eq!(voided.status, "voided");
    }

    #[test]
    fn migrates_v1_rules_without_prompt_column_and_drops_table() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("v1.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE rules (
                  id TEXT PRIMARY KEY, kind TEXT NOT NULL, target_id TEXT NOT NULL,
                  target_name TEXT NOT NULL, project_path TEXT NOT NULL,
                  enabled INTEGER NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
                );
                INSERT INTO rules VALUES ('r1', 'group', 'g1', '研发群', '/repo/oms', 1, 100, 100);",
            )
            .unwrap();
        }
        let store = AppStore::open(&db_path).unwrap();
        assert_eq!(store.list_projects().unwrap().len(), 1);
        assert_eq!(store.list_bindings().unwrap().len(), 1);
        assert!(!table_exists(store.conn(), "rules"));

        for b in store.list_bindings().unwrap() {
            store.delete_binding(&b.id).unwrap();
        }
        for p in store.list_projects().unwrap() {
            store.delete_project(&p.id).unwrap();
        }
        drop(store);

        let store2 = AppStore::open(&db_path).unwrap();
        assert!(store2.list_projects().unwrap().is_empty());
        assert!(store2.list_bindings().unwrap().is_empty());
    }

    #[test]
    fn finish_detection_if_active_does_not_overwrite_requeued_pending_task() {
        let (_dir, store) = open_temp();
        let new = NewTodo {
            msg_key: "cid:10".into(),
            msg_id: 10,
            cid: "cid".into(),
            conv_type: "group".into(),
            conv_title: "群".into(),
            sender_id: 42,
            sender_name: "张三".into(),
            title: "下单报错".into(),
            intent: "bug".into(),
            project_path: "D:/repo".into(),
            project_ids: vec![],
            routing_mode: "bound".into(),
            images: Vec::new(),
            routing_reason: "命中关联".into(),
            content: "下单报错了".into(),
            msg_time: 1000,
            trigger: "mention".into(),
            created_at: 1000,
            custom_prompt: String::new(),
            context_summary: String::new(),
            usage: None,
            usage_model: String::new(),
        };
        let todo = store.insert_todo_if_new(&new).unwrap().unwrap();
        let taken = store.take_next_pending().unwrap().unwrap();
        assert_eq!(taken.id, todo.id);
        assert_eq!(taken.status, "detecting");
        let version = store.todo_status_version(&todo.id).unwrap();

        // 模拟检测期间有新追问归并，将任务重新置回 pending
        let requeued = store
            .append_task_message(
                &todo.id,
                "cid:11",
                42,
                "张三",
                false,
                "补充堆栈",
                2000,
                true,
                true,
            )
            .unwrap();
        assert_eq!(requeued.status, "pending");

        // 旧快照检测完成，不应覆盖 pending 状态
        let applied = store
            .finish_detection_if_active(
                &todo.id,
                version,
                "旧报告",
                "旧回复",
                None,
                &[],
                500,
            )
            .unwrap();
        assert!(!applied);
        let latest = store.get_todo(&todo.id).unwrap().unwrap();
        assert_eq!(latest.status, "pending");
        assert!(latest.report_md.is_none());
    }

    #[test]
    fn finish_detection_succeeds_when_only_timeline_or_draft_changes_during_detection() {
        let (_dir, store) = open_temp();
        let new = NewTodo {
            msg_key: "cid:30".into(),
            msg_id: 30,
            cid: "cid".into(),
            conv_type: "single".into(),
            conv_title: "张三".into(),
            sender_id: 42,
            sender_name: "张三".into(),
            title: "字段口径".into(),
            intent: "field".into(),
            project_path: "D:/repo".into(),
            project_ids: vec![],
            routing_mode: "bound".into(),
            images: Vec::new(),
            routing_reason: "命中关联".into(),
            content: "这个字段什么口径".into(),
            msg_time: 1000,
            trigger: "direct".into(),
            created_at: 1000,
            custom_prompt: String::new(),
            context_summary: String::new(),
            usage: None,
            usage_model: String::new(),
        };
        let todo = store.insert_todo_if_new(&new).unwrap().unwrap();
        let taken = store.take_next_pending().unwrap().unwrap();
        let version = store.todo_status_version(&todo.id).unwrap();
        assert_eq!(taken.status, "detecting");

        // 分析期间追加了本人的回复（requeue=false，仅刷新 updated_at，不改状态）
        store
            .append_task_message(
                &todo.id,
                "cid:31",
                0,
                "我",
                true,
                "我先看下",
                1500,
                true,
                false,
            )
            .unwrap();
        // 或前端保存草稿（同样只刷新 updated_at）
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
        let new = NewTodo {
            msg_key: "cid:20".into(),
            msg_id: 20,
            cid: "cid".into(),
            conv_type: "group".into(),
            conv_title: "群".into(),
            sender_id: 42,
            sender_name: "张三".into(),
            title: "库存问题".into(),
            intent: "general".into(),
            project_path: p1.path.clone(),
            project_ids: vec![p1.id.clone()],
            routing_mode: "bound".into(),
            images: Vec::new(),
            routing_reason: "命中关联".into(),
            content: "帮忙看下库存问题".into(),
            msg_time: 1000,
            trigger: "mention".into(),
            created_at: 1000,
            custom_prompt: String::new(),
            context_summary: String::new(),
            usage: None,
            usage_model: String::new(),
        };
        let todo = store.insert_todo_if_new(&new).unwrap().unwrap();

        // pending → stopped，不会进入自动分析队列
        let stopped = store.stop_todo(&todo.id).unwrap();
        assert_eq!(stopped.status, "stopped");
        assert!(store.take_next_pending().unwrap().is_none());

        // 改派项目：清空旧结果、置为 stopped、写入 manual 路由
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
        assert_eq!(reassigned.project_path, p2.path);
        assert_eq!(reassigned.routing_mode, "manual");
        assert!(reassigned.report_md.is_none());
        assert!(reassigned.reply_draft.is_none());
        assert!(reassigned.sql_snippet.is_none());
        assert!(reassigned.tool_trace.is_empty());
        assert!(reassigned.duration_ms.is_none());

        // 重新发起 → 进入 detecting 后被终止，旧结果不会写回
        store.recheck_todo(&todo.id).unwrap();
        let taken2 = store.take_next_pending().unwrap().unwrap();
        assert_eq!(taken2.status, "detecting");
        let version2 = store.todo_status_version(&todo.id).unwrap();
        let stopped2 = store.stop_todo(&todo.id).unwrap();
        assert_eq!(stopped2.status, "stopped");
        let applied = store
            .finish_detection_if_active(
                &todo.id,
                version2,
                "旧报告",
                "旧回复",
                None,
                &[],
                100,
            )
            .unwrap();
        assert!(!applied);
        assert_eq!(store.get_todo(&todo.id).unwrap().unwrap().status, "stopped");

        // 终态任务仅更新项目，不改状态
        let done = store.complete_todo(&todo.id).unwrap();
        let reassigned_done = store
            .set_todo_projects(&done.id, std::slice::from_ref(&p1.id), &p1.path, "manual", "x")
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

        // 无关联时新建自动关联
        let created = store
            .add_auto_binding_projects("group", "cid_g1", "研发群", &targets, std::slice::from_ref(&p1.id))
            .unwrap()
            .unwrap();
        assert_eq!(created.kind, "group");
        assert_eq!(created.target_id, "cid_g1");
        assert_eq!(created.project_ids, vec![p1.id.clone()]);
        assert_eq!(created.auto_project_ids, vec![p1.id.clone()]);

        // 合并新项目，保留已有项目来源
        let merged = store
            .add_auto_binding_projects(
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
        assert!(merged.auto_project_ids.contains(&p1.id));
        assert!(merged.auto_project_ids.contains(&p2.id));

        // 手动编辑保存保留 auto 来源，新勾选项目记为 manual
        let saved = store
            .save_binding(&BindingInput {
                id: Some(merged.id.clone()),
                kind: "group".into(),
                target_id: "cid_g1".into(),
                target_name: "研发群".into(),
                project_ids: vec![p1.id.clone(), p3.id.clone()],
                hint: "优先 release/2.0".into(),
                enabled: true,
            })
            .unwrap();
        assert!(saved.auto_project_ids.contains(&p1.id));
        assert!(!saved.auto_project_ids.contains(&p3.id));

        // 禁用后尊重用户选择，不再自动写入
        store.set_binding_enabled(&saved.id, false).unwrap();
        let skipped = store
            .add_auto_binding_projects("group", "cid_g1", "研发群", &targets, std::slice::from_ref(&p2.id))
            .unwrap();
        assert!(skipped.is_none());
        let after = store.get_binding(&saved.id).unwrap().unwrap();
        assert!(!after.project_ids.contains(&p2.id));
    }

    #[test]
    fn restore_terminal_todos_keeps_results_or_requeues() {
        let (_dir, store) = open_temp();
        let new = NewTodo {
            msg_key: "cid:r1".into(),
            msg_id: 101,
            cid: "cid".into(),
            conv_type: "single".into(),
            conv_title: "张三".into(),
            sender_id: 42,
            sender_name: "张三".into(),
            title: "报表问题".into(),
            intent: "field".into(),
            project_path: "D:/repo".into(),
            project_ids: vec![],
            routing_mode: "bound".into(),
            images: Vec::new(),
            routing_reason: "命中关联".into(),
            content: "这个字段什么口径".into(),
            msg_time: 1000,
            trigger: "direct".into(),
            created_at: 1000,
            custom_prompt: String::new(),
            context_summary: String::new(),
            usage: None,
            usage_model: String::new(),
        };
        let todo = store.insert_todo_if_new(&new).unwrap().unwrap();
        assert!(store.restore_todo(&todo.id).is_err());
        store
            .finish_detection(&todo.id, "报告内容", "建议回复", None, &[], 100)
            .unwrap();
        store.complete_todo(&todo.id).unwrap();
        let restored = store.restore_todo(&todo.id).unwrap();
        assert_eq!(restored.status, "reviewing");
        assert_eq!(restored.report_md.as_deref(), Some("报告内容"));
        assert!(restored.completed_at.is_none());

        store.void_todo(&todo.id).unwrap();
        let restored_void = store.restore_todo(&todo.id).unwrap();
        assert_eq!(restored_void.status, "reviewing");

        let new_ignored = NewTodo {
            msg_key: "cid:r2".into(),
            msg_id: 102,
            title: "闲聊".into(),
            intent: "general".into(),
            content: "[傻笑]".into(),
            created_at: 2000,
            ..new
        };
        let ignored_todo = store.insert_todo_if_new(&new_ignored).unwrap().unwrap();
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
        let new = NewTodo {
            msg_key: "cid:2".into(),
            msg_id: 2,
            cid: "cid".into(),
            conv_type: "single".into(),
            conv_title: "李四".into(),
            sender_id: 42,
            sender_name: "李四".into(),
            title: "菜单配置确认".into(),
            intent: "general".into(),
            project_path: "D:/repo".into(),
            project_ids: vec![],
            routing_mode: "bound".into(),
            images: Vec::new(),
            routing_reason: "单聊".into(),
            content: "目前还没有。。。".into(),
            msg_time: 2000,
            trigger: "direct".into(),
            created_at: 1000,
            custom_prompt: String::new(),
            context_summary: String::new(),
            usage: None,
            usage_model: String::new(),
        };
        let todo = store.insert_todo_if_new(&new).unwrap().unwrap();
        assert_eq!(
            store.todo_id_by_msg_key("cid:2").unwrap().as_deref(),
            Some(todo.id.as_str())
        );
        assert!(!store.has_self_message_before(&todo.id, 2000).unwrap());

        let prior = vec![
            PrecedingMessage {
                msg_key: "cid:101".into(),
                sender_id: 1000,
                sender_name: "我".into(),
                content: "菜单按公司环境配置了吗？".into(),
                msg_time: 1000,
                images: vec!["/tmp/a.png".into()],
            },
            PrecedingMessage {
                msg_key: "cid:102".into(),
                sender_id: 1000,
                sender_name: "我".into(),
                content: "现场环境也一起看下".into(),
                msg_time: 1500,
                images: vec![],
            },
        ];
        assert_eq!(
            store
                .backfill_preceding_messages(&todo.id, &prior)
                .unwrap(),
            2
        );
        // 幂等：重复回补不产生重复消息
        assert_eq!(
            store
                .backfill_preceding_messages(&todo.id, &prior)
                .unwrap(),
            0
        );

        let updated = store.get_todo(&todo.id).unwrap().unwrap();
        assert_eq!(
            updated.updated_at, todo.updated_at,
            "回补前文不应刷新任务更新时间"
        );
        assert_eq!(updated.messages.len(), 3);
        assert!(updated.messages[0].is_mine);
        assert_eq!(updated.messages[0].content, "菜单按公司环境配置了吗？");
        assert_eq!(updated.messages[0].images, vec!["/tmp/a.png".to_string()]);
        assert!(updated.messages[1].is_mine);
        assert_eq!(updated.messages[2].msg_key, "cid:2");
        assert!(!updated.messages[2].is_mine);
        assert!(store.has_self_message_before(&todo.id, 2000).unwrap());
        assert!(!store.has_self_message_before(&todo.id, 1000).unwrap());
    }

    #[test]
    fn audit_chunked_queries_handle_over_1000_ids_and_delete_todo_cleans_detection_runs() {
        let (_dir, store) = open_temp();
        let todo = store
            .insert_todo_with_first_message(
                &NewTodo {
                    msg_key: "cid_500:1".into(),
                    msg_id: 1,
                    cid: "cid_500".into(),
                    conv_type: "group".into(),
                    conv_title: "大批量测试群".into(),
                    sender_id: 42,
                    sender_name: "用户".into(),
                    title: "分块查询校验".into(),
                    intent: "bug".into(),
                    project_path: String::new(),
                    project_ids: vec![],
                    routing_mode: "bound".into(),
                    routing_reason: String::new(),
                    content: "测试".into(),
                    images: vec![],
                    msg_time: 10_000,
                    trigger: "mention".into(),
                    created_at: 10_000,
                    custom_prompt: String::new(),
                    context_summary: String::new(),
                    usage: None,
                    usage_model: String::new(),
                },
                "测试",
                &[],
            )
            .unwrap()
            .unwrap();
        store
            .insert_triage_log(&TriageLogEntry {
                id: String::new(),
                cid: "cid_500".into(),
                conv_type: "group".into(),
                conv_title: "大批量测试群".into(),
                sender_id: 42,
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
        let todos = store.list_todos_for_cids_since(&many_cids, 0).unwrap();
        assert_eq!(todos.len(), 1);
        let logs = store
            .list_triage_logs_for_cids(&many_cids, 0, 20_000)
            .unwrap();
        assert_eq!(logs.len(), 1);

        let mut many_todo_ids: Vec<String> = (0..1050).map(|i| format!("tid_{i}")).collect();
        many_todo_ids[999] = todo.id.clone();
        let runs = store
            .list_detection_runs_for_todo_ids(&many_todo_ids)
            .unwrap();
        assert_eq!(runs.len(), 1);

        assert_eq!(store.audit_stats().unwrap().detection_run_count, 1);
        store.delete_todo(&todo.id).unwrap();
        assert_eq!(
            store.audit_stats().unwrap().detection_run_count,
            0,
            "删除任务时应同步清理对应 detection_runs，避免残留孤儿计数"
        );
    }

    #[test]
    fn duplicate_append_does_not_requeue_and_empty_project_stays_stopped() {
        let (_dir, store) = open_temp();
        let todo = store
            .insert_todo_with_first_message(
                &NewTodo {
                    msg_key: "cid_dup:1".into(),
                    msg_id: 1,
                    cid: "cid_dup".into(),
                    conv_type: "single".into(),
                    conv_title: "用户".into(),
                    sender_id: 42,
                    sender_name: "用户".into(),
                    title: "无项目任务".into(),
                    intent: "general".into(),
                    project_path: String::new(),
                    project_ids: vec![],
                    routing_mode: "unassigned".into(),
                    routing_reason: String::new(),
                    content: "帮我看下".into(),
                    images: vec![],
                    msg_time: 10_000,
                    trigger: "direct".into(),
                    created_at: 10_000,
                    custom_prompt: String::new(),
                    context_summary: String::new(),
                    usage: None,
                    usage_model: String::new(),
                },
                "帮我看下",
                &[],
            )
            .unwrap()
            .unwrap();
        // 先置为 reviewing，再重复追加已存在的 msg_key（requeue=true），不应把状态重回 pending
        let reviewing = store
            .finish_detection(&todo.id, "report", "draft", None, &[], 10)
            .unwrap();
        assert_eq!(reviewing.status, "reviewing");
        let after_dup = store
            .append_task_message_with_images(
                &todo.id,
                "cid_dup:1",
                42,
                "用户",
                false,
                "帮我看下",
                10_000,
                true,
                true,
                &[],
            )
            .unwrap();
        assert_eq!(after_dup.status, "reviewing", "重复消息未插入时不应重入队");

        // 无关联项目时 recheck / restore（无报告）应停在 stopped 而非进入 pending 导致空跑失败
        let rechecked = store.recheck_todo(&todo.id).unwrap();
        assert_eq!(rechecked.status, "stopped");
        let ignored = store.ignore_todo(&todo.id, None).unwrap();
        assert_eq!(ignored.status, "ignored");
        let restored = store.restore_todo(&todo.id).unwrap();
        assert_eq!(restored.status, "stopped");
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
        let todo = store
            .insert_todo_if_new(&NewTodo {
                msg_key: "cid_u:1".into(),
                msg_id: 1,
                cid: "cid_u".into(),
                conv_type: "single".into(),
                conv_title: "张三".into(),
                sender_id: 42,
                sender_name: "张三".into(),
                title: "用量测试".into(),
                intent: "bug".into(),
                project_path: "D:/repo".into(),
                project_ids: vec!["p1".into()],
                routing_mode: "bound".into(),
                routing_reason: String::new(),
                content: "报错".into(),
                images: vec![],
                msg_time: 10_000,
                trigger: "direct".into(),
                created_at: 10_000,
                custom_prompt: String::new(),
                context_summary: String::new(),
                usage: Some(u1.clone()),
                usage_model: "deepseek-flash".into(),
            })
            .unwrap()
            .unwrap();
        assert_eq!(todo.usage, Some(u1));
        assert_eq!(todo.usage_model, "deepseek-flash");

        let v0 = store.todo_status_version(&todo.id).unwrap();
        let u2 = TokenUsage {
            input_tokens: 3000,
            output_tokens: 500,
            total_tokens: 3500,
            cached_input_tokens: Some(2000),
            reasoning_tokens: Some(300),
        };
        assert!(
            store
                .add_todo_usage(&todo.id, &u2, "deepseek-v4-pro")
                .unwrap()
        );
        let after = store.get_todo(&todo.id).unwrap().unwrap();
        assert_eq!(after.updated_at, todo.updated_at, "累加用量不应刷新 updated_at");
        assert_eq!(store.todo_status_version(&todo.id).unwrap(), v0);
        assert_eq!(after.usage_model, "deepseek-v4-pro");
        let usage = after.usage.unwrap();
        assert_eq!(usage.input_tokens, 4000);
        assert_eq!(usage.output_tokens, 700);
        assert_eq!(usage.total_tokens, 4700);
        assert_eq!(usage.cached_input_tokens, Some(2400));
        assert_eq!(usage.reasoning_tokens, Some(300));

        // 重新分析后累计用量与模型名应保留
        let rechecked = store.recheck_todo(&todo.id).unwrap();
        assert_eq!(rechecked.usage, Some(usage));
        assert_eq!(rechecked.usage_model, "deepseek-v4-pro");
    }

    #[test]
    fn requeue_guards_terminal_and_unassigned_and_detection_run_skips_deleted_todo() {
        let (_dir, store) = open_temp();
        // 1) 终态任务不能被 requeue_todo_for_followup 复活
        let t_done = store
            .insert_todo_if_new(&NewTodo {
                msg_key: "cid_g:1".into(),
                msg_id: 1,
                cid: "cid_g".into(),
                conv_type: "single".into(),
                conv_title: "张三".into(),
                sender_id: 42,
                sender_name: "张三".into(),
                title: "已完结任务".into(),
                intent: "bug".into(),
                project_path: "D:/repo/a".into(),
                project_ids: vec!["p1".into()],
                routing_mode: "bound".into(),
                routing_reason: String::new(),
                content: "问题".into(),
                images: vec![],
                msg_time: 1_000,
                trigger: "direct".into(),
                created_at: 1_000,
                custom_prompt: String::new(),
                context_summary: String::new(),
                usage: None,
                usage_model: String::new(),
            })
            .unwrap()
            .unwrap();
        let completed = store.complete_todo(&t_done.id).unwrap();
        assert!(!store.requeue_todo_for_followup(&t_done.id).unwrap());
        let after_done = store.get_todo(&t_done.id).unwrap().unwrap();
        assert_eq!(after_done.status, "done");
        assert_eq!(after_done.completed_at, completed.completed_at);

        // 2) 终态任务 save_draft / mark_copied 不刷新 updated_at，避免延长冷却窗
        let done_ts = after_done.updated_at;
        let drafted = store.save_draft(&t_done.id, "补充备注").unwrap();
        assert_eq!(drafted.updated_at, done_ts);
        let copied = store.mark_copied(&t_done.id).unwrap();
        assert_eq!(copied.updated_at, done_ts);

        // 3) 无关联项目的 stopped 任务不能被 requeue 翻回 pending
        let t_unassigned = store
            .insert_todo_if_new(&NewTodo {
                msg_key: "cid_g:2".into(),
                msg_id: 2,
                cid: "cid_g".into(),
                conv_type: "single".into(),
                conv_title: "张三".into(),
                sender_id: 42,
                sender_name: "张三".into(),
                title: "未匹配项目任务".into(),
                intent: "bug".into(),
                project_path: String::new(),
                project_ids: vec![],
                routing_mode: "unassigned".into(),
                routing_reason: String::new(),
                content: "问题".into(),
                images: vec![],
                msg_time: 2_000,
                trigger: "direct".into(),
                created_at: 2_000,
                custom_prompt: String::new(),
                context_summary: String::new(),
                usage: None,
                usage_model: String::new(),
            })
            .unwrap()
            .unwrap();
        store.stop_todo(&t_unassigned.id).unwrap();
        assert!(!store.requeue_todo_for_followup(&t_unassigned.id).unwrap());
        assert_eq!(
            store.get_todo(&t_unassigned.id).unwrap().unwrap().status,
            "stopped"
        );

        // 4) 已删除的 todo 不允许写入孤儿 detection_run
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
}
