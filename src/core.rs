use anyhow::{bail, Result};
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use serde_json::json;

use crate::bus::emit_event;
use crate::db::{log_event, now, now_plus, require_agent, task_by_id, transaction};
use crate::model::{Event, Message, Task};

pub const MESSAGE_TYPES: &[&str] = &[
    "assign",
    "result",
    "question",
    "answer",
    "review.request",
    "review.verdict",
    "escalate",
];
pub const TASK_STATUSES: &[&str] = &[
    "open",
    "assigned",
    "in_progress",
    "implemented",
    "in_review",
    "done",
    "blocked",
];

pub fn validate_status(status: &str) -> Result<()> {
    if !TASK_STATUSES.contains(&status) {
        bail!("invalid status '{status}'; expected one of {TASK_STATUSES:?}");
    }
    Ok(())
}

pub fn create_task(
    conn: &Connection,
    title: &str,
    spec: &str,
    gitlab_issue: Option<&str>,
    actor: &str,
) -> Result<i64> {
    transaction(conn, || {
        conn.execute(
            "INSERT INTO tasks (gitlab_issue, title, spec) VALUES (?, ?, ?)",
            (gitlab_issue, title, spec),
        )?;
        let task_id = conn.last_insert_rowid();
        log_event(conn, actor, "task.created", Some(task_id), title)?;
        Ok(task_id)
    })
}

pub fn list_tasks(conn: &Connection, status: Option<&str>) -> Result<Vec<Task>> {
    if let Some(status) = status {
        validate_status(status)?;
    }
    let mut statement = if status.is_some() {
        conn.prepare("SELECT * FROM tasks WHERE status = ? ORDER BY id")?
    } else {
        conn.prepare("SELECT * FROM tasks ORDER BY id")?
    };
    let rows = if let Some(status) = status {
        statement
            .query_map([status], Task::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        statement
            .query_map([], Task::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    Ok(rows)
}

pub fn mark_task_seen(conn: &Connection, task_id: i64) -> Result<()> {
    let task =
        task_by_id(conn, task_id)?.ok_or_else(|| anyhow::anyhow!("task {task_id} not found"))?;
    conn.execute(
        "INSERT INTO task_watch_state (task_id, last_status, last_assignee, updated_at) \
         VALUES (?, ?, ?, ?) ON CONFLICT(task_id) DO UPDATE SET \
         last_status = excluded.last_status, last_assignee = excluded.last_assignee, \
         updated_at = excluded.updated_at",
        (task.id, &task.status, &task.assignee, now()),
    )?;
    Ok(())
}

pub fn set_task_status(conn: &Connection, task_id: i64, status: &str, actor: &str) -> Result<()> {
    validate_status(status)?;
    transaction(conn, || {
        let updated = conn.execute(
            "UPDATE tasks SET status = ? WHERE id = ?",
            (status, task_id),
        )?;
        if updated == 0 {
            bail!("task {task_id} not found");
        }
        log_event(conn, actor, "task.status_changed", Some(task_id), status)?;
        if actor == "orchestrator" && status != "implemented" {
            mark_task_seen(conn, task_id)?;
        }
        Ok(())
    })
}

pub fn requeue_expired(conn: &Connection, at: Option<&str>) -> Result<Vec<i64>> {
    let at = at.map(str::to_string).unwrap_or_else(now);
    let mut statement = conn.prepare(
        "SELECT id FROM tasks WHERE status IN ('assigned', 'in_progress') \
         AND lease_expires < ?",
    )?;
    let task_ids = statement
        .query_map([at], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for task_id in &task_ids {
        conn.execute(
            "UPDATE tasks SET status = 'open', assignee = NULL, lease_expires = NULL \
             WHERE id = ?",
            [task_id],
        )?;
        conn.execute(
            "UPDATE messages SET status = 'pending' \
             WHERE task_id = ? AND type = 'assign' AND status = 'ack'",
            [task_id],
        )?;
        log_event(
            conn,
            "orchestrator",
            "task.requeued",
            Some(*task_id),
            "lease expired",
        )?;
    }
    Ok(task_ids)
}

pub fn requeue_expired_tx(conn: &Connection) -> Result<Vec<i64>> {
    transaction(conn, || requeue_expired(conn, None))
}

pub fn claim_task(
    conn: &Connection,
    agent: &str,
    orchestrator: &str,
    lease_seconds: i64,
) -> Result<Option<Task>> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<Option<Task>> {
        require_agent(conn, agent)?;
        require_agent(conn, orchestrator)?;
        requeue_expired(conn, None)?;
        let task = conn
            .query_row(
                "SELECT * FROM tasks WHERE status = 'open' ORDER BY id LIMIT 1",
                [],
                Task::from_row,
            )
            .optional()?;
        let Some(task) = task else {
            return Ok(None);
        };
        let lease = now_plus(lease_seconds);
        let claimed = conn
            .query_row(
                "UPDATE tasks SET status = 'assigned', assignee = ?, lease_expires = ? \
                 WHERE id = ? AND status = 'open' RETURNING *",
                (agent, &lease, task.id),
                Task::from_row,
            )
            .optional()?;
        let Some(claimed) = claimed else {
            bail!("lost a claim race; retry");
        };
        conn.execute(
            "INSERT INTO messages (thread_id, task_id, from_agent, to_agent, type, body) \
             VALUES (?, ?, ?, ?, 'assign', ?)",
            (
                format!("task-{}", claimed.id),
                claimed.id,
                orchestrator,
                agent,
                if claimed.spec.is_empty() {
                    &claimed.title
                } else {
                    &claimed.spec
                },
            ),
        )?;
        log_event(
            conn,
            agent,
            "task.claimed",
            Some(claimed.id),
            &claimed.title,
        )?;
        Ok(Some(claimed))
    })();
    match result {
        Ok(Some(task)) => {
            conn.execute_batch("COMMIT")?;
            Ok(Some(task))
        }
        Ok(None) => {
            conn.execute_batch("ROLLBACK")?;
            Ok(None)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

#[derive(Debug, Serialize)]
pub struct SendOutcome {
    pub message_id: i64,
    pub thread_id: String,
    pub duplicate: bool,
}

pub fn active_assign(conn: &Connection, task_id: i64, to_agent: &str) -> Result<Option<Message>> {
    Ok(conn
        .query_row(
            "SELECT * FROM messages WHERE task_id = ? AND to_agent = ? \
             AND type = 'assign' AND status IN ('pending', 'ack') \
             ORDER BY id DESC LIMIT 1",
            (task_id, to_agent),
            Message::from_row,
        )
        .optional()?)
}

#[allow(clippy::too_many_arguments)]
pub fn send_message(
    conn: &Connection,
    from_agent: &str,
    to_agent: &str,
    message_type: &str,
    body: &str,
    task_id: Option<i64>,
    thread_id: Option<&str>,
    payload_json: &str,
    idempotency_key: Option<&str>,
    force: bool,
) -> Result<SendOutcome> {
    if !MESSAGE_TYPES.contains(&message_type) {
        bail!("invalid type '{message_type}'; expected one of {MESSAGE_TYPES:?}");
    }
    let _: serde_json::Value = serde_json::from_str(payload_json)?;
    let thread = thread_id.map(str::to_string).unwrap_or_else(|| {
        task_id
            .map(|id| format!("task-{id}"))
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string())
    });
    transaction(conn, || {
        require_agent(conn, from_agent)?;
        require_agent(conn, to_agent)?;
        if let Some(key) = idempotency_key {
            let existing = conn
                .query_row(
                    "SELECT id FROM messages WHERE idempotency_key = ?",
                    [key],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?;
            if let Some(message_id) = existing {
                return Ok(SendOutcome {
                    message_id,
                    thread_id: thread.clone(),
                    duplicate: true,
                });
            }
        }
        if message_type == "assign" {
            if let Some(task_id) = task_id {
                if let Some(existing) = active_assign(conn, task_id, to_agent)? {
                    if !force {
                        return Ok(SendOutcome {
                            message_id: existing.id,
                            thread_id: existing.thread_id,
                            duplicate: true,
                        });
                    }
                    conn.execute(
                        "UPDATE messages SET status = 'done' WHERE task_id = ? \
                         AND to_agent = ? AND type = 'assign' \
                         AND status IN ('pending', 'ack')",
                        (task_id, to_agent),
                    )?;
                }
            }
        }
        conn.execute(
            "INSERT INTO messages (thread_id, task_id, from_agent, to_agent, type, body, \
             payload_json, idempotency_key) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            (
                &thread,
                task_id,
                from_agent,
                to_agent,
                message_type,
                body,
                payload_json,
                idempotency_key,
            ),
        )?;
        let message_id = conn.last_insert_rowid();
        log_event(
            conn,
            from_agent,
            "message.sent",
            task_id,
            &format!("{message_type} -> {to_agent} (message {message_id})"),
        )?;
        Ok(SendOutcome {
            message_id,
            thread_id: thread.clone(),
            duplicate: false,
        })
    })
}

pub fn list_messages(conn: &Connection, agent_id: &str, include_all: bool) -> Result<Vec<Message>> {
    let mut statement = if include_all {
        conn.prepare("SELECT * FROM messages WHERE to_agent = ? ORDER BY id")?
    } else {
        conn.prepare(
            "SELECT * FROM messages WHERE to_agent = ? AND status = 'pending' ORDER BY id",
        )?
    };
    let rows = statement
        .query_map([agent_id], Message::from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn ack_message(conn: &Connection, message_id: i64, done: bool) -> Result<Message> {
    let status = if done { "done" } else { "ack" };
    transaction(conn, || {
        let message = conn
            .query_row(
                "UPDATE messages SET status = ? WHERE id = ? RETURNING *",
                (status, message_id),
                Message::from_row,
            )
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("message {message_id} not found"))?;
        log_event(
            conn,
            &message.to_agent,
            &format!("message.{status}"),
            message.task_id,
            &format!("message {message_id} ({})", message.message_type),
        )?;
        Ok(message)
    })
}

pub fn list_events(conn: &Connection, task_id: Option<i64>) -> Result<Vec<Event>> {
    let mut statement = if task_id.is_some() {
        conn.prepare("SELECT * FROM events WHERE task_id = ? ORDER BY id")?
    } else {
        conn.prepare("SELECT * FROM events ORDER BY id")?
    };
    let rows = if let Some(task_id) = task_id {
        statement
            .query_map([task_id], Event::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        statement
            .query_map([], Event::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    Ok(rows)
}

#[derive(Debug, Clone, Serialize)]
pub struct ReviewResult {
    pub task_id: i64,
    pub reviewer_id: String,
    pub message_id: i64,
    pub status: String,
    pub outbox_id: i64,
}

pub fn find_reviewer(conn: &Connection, reviewer_id: Option<&str>) -> Result<String> {
    if let Some(reviewer_id) = reviewer_id {
        let found = conn
            .query_row(
                "SELECT id FROM agents WHERE id = ? AND role = 'reviewer'",
                [reviewer_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        return found.ok_or_else(|| anyhow::anyhow!("reviewer '{reviewer_id}' not found"));
    }
    conn.query_row(
        "SELECT id FROM agents WHERE role = 'reviewer' ORDER BY id LIMIT 1",
        [],
        |row| row.get::<_, String>(0),
    )
    .optional()?
    .ok_or_else(|| {
        anyhow::anyhow!(
            "no reviewer agent registered; spawn one with 'orch spawn --agent rev-1 --role reviewer'"
        )
    })
}

pub fn request_review(
    conn: &Connection,
    task_id: i64,
    reviewer_id: Option<&str>,
    requester: &str,
    body: Option<&str>,
) -> Result<ReviewResult> {
    transaction(conn, || {
        let task = task_by_id(conn, task_id)?
            .ok_or_else(|| anyhow::anyhow!("task {task_id} not found"))?;
        let reviewer = find_reviewer(conn, reviewer_id)?;
        let text = body.map(str::to_string).unwrap_or_else(|| {
            format!(
                "Task {task_id} ({}) is implemented and ready for review (assignee: {}).",
                task.title,
                task.assignee.as_deref().unwrap_or("unknown")
            )
        });
        conn.execute(
            "INSERT INTO messages (thread_id, task_id, from_agent, to_agent, type, body) \
             VALUES (?, ?, ?, ?, 'review.request', ?)",
            (
                format!("task-{task_id}"),
                task_id,
                requester,
                &reviewer,
                &text,
            ),
        )?;
        let message_id = conn.last_insert_rowid();
        conn.execute(
            "UPDATE tasks SET status = 'in_review' WHERE id = ?",
            [task_id],
        )?;
        log_event(
            conn,
            requester,
            "task.review_requested",
            Some(task_id),
            &format!("reviewer {reviewer} message {message_id}"),
        )?;
        log_event(
            conn,
            requester,
            "task.status_changed",
            Some(task_id),
            "in_review",
        )?;
        let outbox_id = emit_event(
            conn,
            "review.requested",
            requester,
            json!({
                "reviewer_id": reviewer,
                "message_id": message_id,
                "from": task.status,
                "to": "in_review",
            }),
            Some(task_id),
            Some(&format!("task-{task_id}")),
        )?;
        if requester == "orchestrator" {
            mark_task_seen(conn, task_id)?;
        }
        Ok(ReviewResult {
            task_id,
            reviewer_id: reviewer,
            message_id,
            status: "in_review".into(),
            outbox_id,
        })
    })
}
