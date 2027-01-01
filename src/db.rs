use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use chrono::{Duration as ChronoDuration, Utc};
use rusqlite::{Connection, OptionalExtension};

use crate::model::{Agent, Task, Workspace};

pub const SCHEMA: &str = include_str!("../assets/schema.sql");
pub const DEFAULT_LEASE_SECONDS: i64 = 300;

const TASKS_TABLE_SQL: &str = r#"
CREATE TABLE tasks_new (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    gitlab_issue  TEXT,
    title         TEXT NOT NULL,
    spec          TEXT NOT NULL DEFAULT '',
    status        TEXT NOT NULL DEFAULT 'open'
                  CHECK (status IN ('open', 'assigned', 'in_progress', 'implemented', 'in_review', 'done', 'blocked')),
    assignee      TEXT REFERENCES agents(id),
    lease_expires TEXT,
    created_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
)
"#;

pub fn absolute_path(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

pub fn now() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

pub fn now_plus(seconds: i64) -> String {
    (Utc::now() + ChronoDuration::seconds(seconds))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

pub fn connect(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)
        .with_context(|| format!("could not open database {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(30))?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
    Ok(conn)
}

fn tasks_needs_status_migration(conn: &Connection) -> Result<bool> {
    let sql = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'tasks'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(sql.map(|sql| !sql.contains("implemented")).unwrap_or(false))
}

fn migrate_tasks_status(conn: &Connection) -> Result<()> {
    conn.execute_batch("PRAGMA foreign_keys=OFF; BEGIN;")?;
    let result = (|| -> Result<()> {
        conn.execute_batch(TASKS_TABLE_SQL)?;
        conn.execute(
            "INSERT INTO tasks_new (id, gitlab_issue, title, spec, status, assignee, lease_expires, created_at) \
             SELECT id, gitlab_issue, title, spec, status, assignee, lease_expires, created_at FROM tasks",
            [],
        )?;
        conn.execute("DROP TABLE tasks", [])?;
        conn.execute("ALTER TABLE tasks_new RENAME TO tasks", [])?;
        Ok(())
    })();
    match result {
        Ok(()) => {
            conn.execute_batch("COMMIT; PRAGMA foreign_keys=ON;")?;
            Ok(())
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK; PRAGMA foreign_keys=ON;");
            Err(e)
        }
    }
}

fn table_exists(conn: &Connection, table: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?",
            [table],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .is_some())
}

fn dedup_active_assignments(conn: &Connection) -> Result<()> {
    if !table_exists(conn, "messages")? {
        return Ok(());
    }
    conn.execute(
        "UPDATE messages SET status = 'done' \
         WHERE task_id IS NOT NULL AND type = 'assign' AND status IN ('pending', 'ack') \
         AND id NOT IN (\
             SELECT MAX(id) FROM messages \
             WHERE task_id IS NOT NULL AND type = 'assign' AND status IN ('pending', 'ack') \
             GROUP BY task_id\
         )",
        [],
    )?;
    Ok(())
}

fn ensure_task_base_commit_override_column(conn: &Connection) -> Result<()> {
    let present = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('tasks') WHERE name = 'base_commit_override'",
        [],
        |row| row.get::<_, i64>(0),
    )?;
    if present == 0 {
        conn.execute("ALTER TABLE tasks ADD COLUMN base_commit_override TEXT", [])?;
    }
    Ok(())
}

fn ensure_task_merge_columns(conn: &Connection) -> Result<()> {
    for (column, definition) in [("merged_commit", "TEXT"), ("merged_at", "TEXT")] {
        let present = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('tasks') WHERE name = ?",
            [column],
            |row| row.get::<_, i64>(0),
        )?;
        if present == 0 {
            conn.execute(
                &format!("ALTER TABLE tasks ADD COLUMN {column} {definition}"),
                [],
            )?;
        }
    }
    Ok(())
}

fn ensure_watch_event_column(conn: &Connection) -> Result<()> {
    let present = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('task_watch_state') WHERE name = 'last_event_id'",
        [],
        |row| row.get::<_, i64>(0),
    )?;
    if present == 0 {
        conn.execute(
            "ALTER TABLE task_watch_state ADD COLUMN last_event_id INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    Ok(())
}

fn ensure_receipt_status_column(conn: &Connection) -> Result<()> {
    let present = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('notification_receipts') WHERE name = 'task_status'",
        [],
        |row| row.get::<_, i64>(0),
    )?;
    if present == 0 {
        conn.execute(
            "ALTER TABLE notification_receipts ADD COLUMN task_status TEXT",
            [],
        )?;
    }
    Ok(())
}

pub fn init_db(path: &Path) -> Result<()> {
    let conn = connect(path)?;
    if tasks_needs_status_migration(&conn)? {
        migrate_tasks_status(&conn)?;
    }
    dedup_active_assignments(&conn)?;
    conn.execute_batch(SCHEMA)?;
    ensure_task_base_commit_override_column(&conn)?;
    ensure_task_merge_columns(&conn)?;
    ensure_watch_event_column(&conn)?;
    ensure_receipt_status_column(&conn)?;
    Ok(())
}

pub fn transaction<T>(conn: &Connection, f: impl FnOnce() -> Result<T>) -> Result<T> {
    conn.execute_batch("BEGIN")?;
    match f() {
        Ok(value) => {
            conn.execute_batch("COMMIT")?;
            Ok(value)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

pub fn transaction_immediate<T>(conn: &Connection, f: impl FnOnce() -> Result<T>) -> Result<T> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    match f() {
        Ok(value) => {
            conn.execute_batch("COMMIT")?;
            Ok(value)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

pub fn log_event(
    conn: &Connection,
    actor: &str,
    action: &str,
    task_id: Option<i64>,
    detail: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO events (task_id, actor, action, detail) VALUES (?, ?, ?, ?)",
        (task_id, actor, action, detail),
    )?;
    Ok(())
}

pub fn require_agent(conn: &Connection, agent_id: &str) -> Result<()> {
    let exists = conn
        .query_row("SELECT 1 FROM agents WHERE id = ?", [agent_id], |row| {
            row.get::<_, i64>(0)
        })
        .optional()?
        .is_some();
    if !exists {
        bail!("unknown agent '{agent_id}'");
    }
    Ok(())
}

pub fn task_by_id(conn: &Connection, task_id: i64) -> Result<Option<Task>> {
    Ok(conn
        .query_row(
            "SELECT * FROM tasks WHERE id = ?",
            [task_id],
            Task::from_row,
        )
        .optional()?)
}

pub fn agent_by_id(conn: &Connection, agent_id: &str) -> Result<Option<Agent>> {
    Ok(conn
        .query_row(
            "SELECT * FROM agents WHERE id = ?",
            [agent_id],
            Agent::from_row,
        )
        .optional()?)
}

pub fn workspace_by_agent(conn: &Connection, agent_id: &str) -> Result<Option<Workspace>> {
    Ok(conn
        .query_row(
            "SELECT * FROM workspaces WHERE agent_id = ?",
            [agent_id],
            Workspace::from_row,
        )
        .optional()?)
}

pub fn upsert_workspace(
    conn: &Connection,
    agent_id: &str,
    workspace_id: &str,
    tab_id: &str,
    pane_id: &str,
    cwd: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO workspaces (agent_id, workspace_id, tab_id, pane_id, cwd) \
         VALUES (?, ?, ?, ?, ?) ON CONFLICT(agent_id) DO UPDATE SET \
         workspace_id = excluded.workspace_id, tab_id = excluded.tab_id, \
         pane_id = excluded.pane_id, cwd = excluded.cwd",
        (agent_id, workspace_id, tab_id, pane_id, cwd),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::absolute_path;
    use std::path::Path;

    #[test]
    fn absolute_path_normalizes_without_requiring_the_file_to_exist() {
        let path = absolute_path(Path::new("target/missing/../new.db"));
        assert!(path.is_absolute());
        assert!(path.ends_with("target/new.db"));
    }
}
