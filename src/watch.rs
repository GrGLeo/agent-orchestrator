use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};

use crate::agents;
use crate::bus::{bind_listener, bus_socket_path, decode_outbox_row};
use crate::core::{request_review, ReviewResult};
use crate::db::{connect, init_db, log_event, now, task_by_id, transaction, workspace_by_agent};
use crate::herdr::HerdrClient;
use crate::model::Task;
use crate::workflow;

const TASK_EVENTS: &[&str] = &[
    "task.created",
    "task.status_changed",
    "task.assignee_changed",
];

#[derive(Clone)]
pub struct WatchOptions {
    pub only_agent_ids: Option<Vec<String>>,
    pub nudge_orchestrator: bool,
    pub auto_review: bool,
}

impl Default for WatchOptions {
    fn default() -> Self {
        Self {
            only_agent_ids: None,
            nudge_orchestrator: true,
            auto_review: false,
        }
    }
}

impl WatchOptions {
    fn allows(&self, agent_id: &str) -> bool {
        self.only_agent_ids
            .as_ref()
            .map(|ids| ids.iter().any(|id| id == agent_id))
            .unwrap_or(true)
    }
}

#[derive(Debug, Serialize)]
pub struct WatchResult {
    pub nudged: Vec<String>,
    pub offline: Vec<String>,
    pub task_changes: Vec<Value>,
    pub reviews_requested: Vec<ReviewResult>,
    pub bus_events: usize,
    pub bus_errors: Vec<Value>,
    pub stopped_agents: Vec<String>,
    pub lifecycle_errors: Vec<Value>,
}

impl WatchResult {
    fn has_activity(&self) -> bool {
        !self.nudged.is_empty()
            || !self.offline.is_empty()
            || !self.task_changes.is_empty()
            || !self.reviews_requested.is_empty()
            || self.bus_events > 0
            || !self.bus_errors.is_empty()
            || !self.stopped_agents.is_empty()
            || !self.lifecycle_errors.is_empty()
    }
}

fn task_nudge_text(change: &Value) -> String {
    let base = format!(
        "[orch-watch] Task {} changed: {} -> {} (assignee: {}).",
        change["task_id"],
        change["from"].as_str().unwrap_or(""),
        change["to"].as_str().unwrap_or(""),
        change["assignee"].as_str().unwrap_or("unknown")
    );
    if let Some(review) = change.get("review") {
        return format!(
            "{base} Review requested from {} (message {}).",
            review["reviewer_id"].as_str().unwrap_or(""),
            review["message_id"]
        );
    }
    if let Some(error) = change.get("review_error") {
        return format!(
            "{base} Auto-review failed: {}",
            error.as_str().unwrap_or("")
        );
    }
    format!(
        "{base} Inspect with: orch task list / orch event list --task {} — then act (e.g. orch task request-review --id {}).",
        change["task_id"], change["task_id"]
    )
}

fn verdict_wakeup_sent(
    conn: &Connection,
    task_id: i64,
    actor: &str,
    to_status: &str,
) -> Result<bool> {
    let role = conn
        .query_row("SELECT role FROM agents WHERE id = ?", [actor], |row| {
            row.get::<_, String>(0)
        })
        .optional()?;
    if role.as_deref() != Some("reviewer") {
        return Ok(false);
    }
    let verdict_id = conn
        .query_row(
            "SELECT m.id FROM messages m JOIN tasks t ON t.id = m.task_id \
             WHERE m.task_id = ? AND m.from_agent = ? AND m.type = 'review.verdict' \
             AND (m.to_agent = 'orchestrator' OR m.to_agent = t.assignee) \
             ORDER BY m.id DESC LIMIT 1",
            (task_id, actor),
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    let Some(verdict_id) = verdict_id else {
        return Ok(false);
    };
    let delivered_status = conn
        .query_row(
            "SELECT task_status FROM notification_receipts \
             WHERE agent_id = 'orchestrator' AND message_id = ?",
            [verdict_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?;
    Ok(delivered_status.flatten().as_deref() == Some(to_status))
}

fn reconcile_task(
    conn: &Connection,
    client: &HerdrClient,
    task: &Task,
    orch_pane: Option<&str>,
    options: &WatchOptions,
    event: Option<(&Value, i64)>,
) -> Result<(Option<Value>, Option<ReviewResult>)> {
    let event_id = event.map(|(_, id)| id);
    let state = conn
        .query_row(
            "SELECT last_status, last_assignee, last_event_id FROM task_watch_state WHERE task_id = ?",
            [task.id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((last_status, last_assignee, last_event_id)) = state else {
        transaction(conn, || {
            conn.execute(
                "INSERT INTO task_watch_state (task_id, last_status, last_assignee, last_event_id, updated_at) \
                 VALUES (?, ?, ?, ?, ?)",
                (
                    task.id,
                    &task.status,
                    &task.assignee,
                    event_id.unwrap_or(0),
                    now(),
                ),
            )?;
            Ok(())
        })?;
        return Ok((None, None));
    };
    if let Some((event, id)) = event {
        if last_event_id >= id {
            return Ok((None, None));
        }
        if event["type"].as_str() == Some("task.created") {
            transaction(conn, || {
                conn.execute(
                    "UPDATE task_watch_state SET last_status = ?, last_assignee = ?, \
                     last_event_id = ?, updated_at = ? WHERE task_id = ?",
                    (&task.status, &task.assignee, id, now(), task.id),
                )?;
                Ok(())
            })?;
            return Ok((None, None));
        }
    }

    let (from, to, assignee, actor, origin) = if let Some((event, _)) = event {
        let data = &event["data"];
        let from = event["from"]
            .as_str()
            .or_else(|| data["from"].as_str())
            .unwrap_or(&last_status)
            .to_string();
        let to = event["to"]
            .as_str()
            .or_else(|| data["to"].as_str())
            .unwrap_or(&task.status)
            .to_string();
        let assignee = if data["assignee"].is_null() {
            None
        } else {
            data["assignee"]
                .as_str()
                .map(str::to_string)
                .or_else(|| task.assignee.clone())
        };
        let actor = event["actor"]
            .as_str()
            .or_else(|| event["source"].as_str())
            .unwrap_or(workflow::origin::LEGACY)
            .to_string();
        let origin = event["origin"]
            .as_str()
            .unwrap_or(workflow::origin::LEGACY)
            .to_string();
        (from, to, assignee, actor, origin)
    } else {
        if last_status == task.status && last_assignee == task.assignee {
            return Ok((None, None));
        }
        (
            last_status.clone(),
            task.status.clone(),
            task.assignee.clone(),
            workflow::origin::LEGACY.to_string(),
            workflow::origin::POLL.to_string(),
        )
    };
    if last_status == to && last_assignee == assignee {
        if let Some(id) = event_id {
            transaction(conn, || {
                conn.execute(
                    "UPDATE task_watch_state SET last_event_id = ?, updated_at = ? WHERE task_id = ?",
                    (id, now(), task.id),
                )?;
                Ok(())
            })?;
        }
        return Ok((None, None));
    }
    let mut change = json!({
        "task_id": task.id,
        "from": from,
        "to": to,
        "assignee": assignee,
        "actor": actor,
        "origin": origin,
        "event_id": event_id,
    });
    transaction(conn, || {
        conn.execute(
            "UPDATE task_watch_state SET last_status = ?, last_assignee = ?, \
             last_event_id = ?, updated_at = ? WHERE task_id = ?",
            (
                change["to"].as_str().unwrap_or(""),
                change["assignee"].as_str(),
                event_id.unwrap_or(last_event_id),
                now(),
                task.id,
            ),
        )?;
        log_event(
            conn,
            "watch",
            "watch.task_changed",
            Some(task.id),
            &format!(
                "{} -> {} (event {:?}, actor {}, origin {})",
                change["from"].as_str().unwrap_or(""),
                change["to"].as_str().unwrap_or(""),
                event_id,
                change["actor"].as_str().unwrap_or(""),
                change["origin"].as_str().unwrap_or("")
            ),
        )?;
        Ok(())
    })?;

    let mut review_result = None;
    if options.auto_review
        && task.status == "implemented"
        && change["to"].as_str() == Some("implemented")
        && change["from"].as_str() != Some("implemented")
    {
        match request_review(
            conn,
            task.id,
            None,
            "orchestrator",
            None,
            workflow::origin::WATCH,
            false,
            None,
        ) {
            Ok(review) => {
                change["review"] = serde_json::to_value(&review)?;
                review_result = Some(review);
            }
            Err(error) => {
                change["review_error"] = json!(error.to_string());
            }
        }
    }
    let actor = change["actor"].as_str().unwrap_or("");
    let notify_orchestrator = options.nudge_orchestrator
        && workflow::task_notification_recipient(actor) == Some("orchestrator");
    let verdict_already_sent = notify_orchestrator
        && verdict_wakeup_sent(conn, task.id, actor, change["to"].as_str().unwrap_or(""))?;
    if notify_orchestrator && !verdict_already_sent {
        if let Some(pane) = orch_pane {
            if let Err(error) = client.pane_run(pane, &task_nudge_text(&change)) {
                transaction(conn, || {
                    log_event(
                        conn,
                        "watch",
                        "watch.nudge_failed",
                        Some(task.id),
                        &error.to_string(),
                    )?;
                    Ok(())
                })?;
            }
        }
    }
    Ok((Some(change), review_result))
}

fn process_task_changes(
    conn: &Connection,
    client: &HerdrClient,
    orch_pane: Option<&str>,
    options: &WatchOptions,
) -> Result<(Vec<Value>, Vec<ReviewResult>)> {
    let mut statement = conn.prepare("SELECT * FROM tasks ORDER BY id")?;
    let tasks = statement
        .query_map([], Task::from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let mut changes = Vec::new();
    let mut reviews = Vec::new();
    for task in tasks {
        let (change, review) = reconcile_task(conn, client, &task, orch_pane, options, None)?;
        if let Some(change) = change {
            changes.push(change);
        }
        if let Some(review) = review {
            reviews.push(review);
        }
    }
    Ok((changes, reviews))
}

fn nudge_agent(
    conn: &Connection,
    client: &HerdrClient,
    agent_id: &str,
    pane_id: &str,
    nudge_orchestrator: bool,
) -> Result<bool> {
    if agent_id == "orchestrator" && !nudge_orchestrator {
        return Ok(false);
    }
    let (max_id, count) = conn.query_row(
        "SELECT MAX(id), COUNT(*) FROM messages \
         WHERE to_agent = ? AND from_agent != ? AND status = 'pending' \
         AND NOT (type = 'result' AND to_agent = 'orchestrator')",
        (agent_id, agent_id),
        |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, i64>(1)?)),
    )?;
    let Some(max_id) = max_id else {
        return Ok(false);
    };
    let last_nudged = conn
        .query_row(
            "SELECT last_nudged_message_id FROM watch_state WHERE agent_id = ?",
            [agent_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0);
    if max_id <= last_nudged {
        return Ok(false);
    }
    let text = format!(
        "[orch-watch] {count} pending message(s) in your orch inbox. Read them with: \
         orch message inbox --agent {agent_id} (or MCP read_inbox), then act and ack them."
    );
    if let Err(error) = client.pane_run(pane_id, &text) {
        transaction(conn, || {
            log_event(
                conn,
                "watch",
                "watch.nudge_failed",
                None,
                &format!("{agent_id}: {error}"),
            )?;
            Ok(())
        })?;
        return Ok(false);
    }
    transaction(conn, || {
        conn.execute(
            "INSERT INTO watch_state (agent_id, last_nudged_message_id, last_nudge_at) \
             VALUES (?, ?, ?) ON CONFLICT(agent_id) DO UPDATE SET \
             last_nudged_message_id = excluded.last_nudged_message_id, \
             last_nudge_at = excluded.last_nudge_at",
            (agent_id, max_id, now()),
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO notification_receipts \
             (agent_id, message_id, notified_at, task_status) \
             SELECT ?, m.id, ?, t.status FROM messages m \
             LEFT JOIN tasks t ON t.id = m.task_id \
             WHERE m.to_agent = ? AND m.from_agent != ? AND m.status = 'pending' AND m.id <= ? \
             AND NOT (m.type = 'result' AND m.to_agent = 'orchestrator')",
            (agent_id, now(), agent_id, agent_id, max_id),
        )?;
        log_event(
            conn,
            "watch",
            "watch.nudged",
            None,
            &format!("{agent_id} pane {pane_id} message {max_id}"),
        )?;
        Ok(())
    })?;
    Ok(true)
}

fn nudge_routed_event(
    conn: &Connection,
    client: &HerdrClient,
    agent_id: &str,
    pane_id: &str,
    event: &Value,
    nudge_orchestrator: bool,
) -> Result<bool> {
    if agent_id == "orchestrator" && !nudge_orchestrator {
        return Ok(false);
    }
    let data = &event["data"];
    let message_id = data["message_id"].as_i64().unwrap_or(0);
    let last_nudged = conn
        .query_row(
            "SELECT last_nudged_message_id FROM watch_state WHERE agent_id = ?",
            [agent_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0);
    if message_id == 0 || message_id <= last_nudged {
        return Ok(false);
    }
    let current_status = conn
        .query_row(
            "SELECT status FROM messages WHERE id = ?",
            [message_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    if current_status.as_deref() != Some("pending") {
        return Ok(false);
    }
    let task_id = event["task_id"]
        .as_i64()
        .or_else(|| data["task_id"].as_i64())
        .unwrap_or(0);
    let text = format!(
        "[orch-watch] Routed {} message {} from {} for task {}. Inspect with: \
         orch event list --task {} / orch task list.",
        data["message_type"].as_str().unwrap_or("message"),
        message_id,
        data["from"].as_str().unwrap_or("unknown"),
        task_id,
        task_id
    );
    if let Err(error) = client.pane_run(pane_id, &text) {
        transaction(conn, || {
            log_event(
                conn,
                "watch",
                "watch.nudge_failed",
                None,
                &format!("{agent_id}: {error}"),
            )?;
            Ok(())
        })?;
        return Ok(false);
    }
    transaction(conn, || {
        conn.execute(
            "INSERT INTO watch_state (agent_id, last_nudged_message_id, last_nudge_at) \
             VALUES (?, ?, ?) ON CONFLICT(agent_id) DO UPDATE SET \
             last_nudged_message_id = excluded.last_nudged_message_id, \
             last_nudge_at = excluded.last_nudge_at",
            (agent_id, message_id, now()),
        )?;
        let task_status = if task_id == 0 {
            None
        } else {
            task_by_id(conn, task_id)?.map(|task| task.status)
        };
        conn.execute(
            "INSERT OR IGNORE INTO notification_receipts \
             (agent_id, message_id, notified_at, task_status) VALUES (?, ?, ?, ?)",
            (agent_id, message_id, now(), task_status),
        )?;
        log_event(
            conn,
            "watch",
            "watch.nudged",
            None,
            &format!("{agent_id} pane {pane_id} routed message {message_id}"),
        )?;
        Ok(())
    })?;
    Ok(true)
}

#[derive(Default)]
struct BusOutcome {
    processed: usize,
    reviews: Vec<ReviewResult>,
    errors: Vec<Value>,
    nudged: Vec<String>,
    task_changes: Vec<Value>,
}

fn process_outbox(
    conn: &Connection,
    client: &HerdrClient,
    live_panes: &HashMap<String, String>,
    options: &WatchOptions,
) -> Result<BusOutcome> {
    let mut outcome = BusOutcome::default();
    while outcome.processed < 1000 {
        let last_id = conn
            .query_row(
                "SELECT last_outbox_id FROM bus_state WHERE id = 1",
                [],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0);
        let mut statement = conn.prepare(
            "SELECT id, event_type, payload_json FROM outbox WHERE id > ? ORDER BY id LIMIT 200",
        )?;
        let rows = statement
            .query_map([last_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        if rows.is_empty() {
            break;
        }
        for (id, event_type, payload) in rows {
            let handled = (|| -> Result<()> {
                let event = decode_outbox_row(id, &event_type, &payload)?;
                let kind = event["type"].as_str().unwrap_or("");
                if TASK_EVENTS.contains(&kind) {
                    if let Some(task_id) = event["task_id"].as_i64() {
                        if let Some(task) = task_by_id(conn, task_id)? {
                            let (change, review) = reconcile_task(
                                conn,
                                client,
                                &task,
                                live_panes.get("orchestrator").map(String::as_str),
                                options,
                                Some((&event, id)),
                            )?;
                            if let Some(change) = change {
                                outcome.task_changes.push(change);
                            }
                            if let Some(review) = review {
                                outcome.reviews.push(review);
                            }
                        }
                    }
                } else if kind == "message.created" {
                    let data = &event["data"];
                    let status = data["status"].as_str().unwrap_or("pending");
                    let from = data["from"].as_str().unwrap_or("");
                    let to = data["to"].as_str().unwrap_or("");
                    let message_type = data["message_type"].as_str().unwrap_or("");
                    if status == "pending" {
                        let mut recipients =
                            workflow::message_notification_recipients(message_type, from, to);
                        if message_type == "review.verdict" && from != to {
                            if let Some(task_id) = event["task_id"].as_i64() {
                                if let Some(assignee) =
                                    task_by_id(conn, task_id)?.and_then(|task| task.assignee)
                                {
                                    if assignee != from && !recipients.contains(&assignee) {
                                        recipients.push(assignee);
                                    }
                                }
                            }
                        }
                        for target in recipients {
                            if !options.allows(&target) {
                                continue;
                            }
                            if let Some(pane) = live_panes.get(&target) {
                                let nudged = if target == to {
                                    nudge_agent(
                                        conn,
                                        client,
                                        &target,
                                        pane,
                                        options.nudge_orchestrator,
                                    )?
                                } else {
                                    nudge_routed_event(
                                        conn,
                                        client,
                                        &target,
                                        pane,
                                        &event,
                                        options.nudge_orchestrator,
                                    )?
                                };
                                if nudged {
                                    outcome.nudged.push(target);
                                }
                            }
                        }
                    }
                }
                Ok(())
            })();
            if let Err(error) = handled {
                outcome
                    .errors
                    .push(json!({"id": id, "error": error.to_string()}));
                transaction(conn, || {
                    log_event(
                        conn,
                        "watch",
                        "bus.event_failed",
                        None,
                        &format!("outbox {id}: {error}"),
                    )?;
                    Ok(())
                })?;
            }
            transaction(conn, || {
                conn.execute(
                    "INSERT INTO bus_state (id, last_outbox_id) VALUES (1, ?) \
                     ON CONFLICT(id) DO UPDATE SET last_outbox_id = excluded.last_outbox_id",
                    [id],
                )?;
                Ok(())
            })?;
            outcome.processed += 1;
            if outcome.processed >= 1000 {
                break;
            }
        }
    }
    Ok(outcome)
}

#[derive(Debug)]
struct DoneAgentCandidate {
    task_id: i64,
    agent_id: String,
    worktree_path: String,
}

fn done_agent_candidates(conn: &Connection) -> Result<Vec<DoneAgentCandidate>> {
    let mut statement = conn.prepare(
        "SELECT t.id, t.assignee, tw.worktree_path FROM tasks t \
         JOIN task_workspaces tw ON tw.task_id = t.id \
         WHERE t.status = 'done' ORDER BY t.id",
    )?;
    let tasks = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);

    let mut candidates = Vec::new();
    for (task_id, assignee, worktree_path) in tasks {
        if let Some(agent_id) = assignee {
            candidates.push(DoneAgentCandidate {
                task_id,
                agent_id,
                worktree_path: worktree_path.clone(),
            });
        }
        let reviewer = conn
            .query_row(
                "SELECT reviewer_id FROM review_candidates \
                 WHERE task_id = ? AND state = 'approved' \
                 ORDER BY review_message_id DESC LIMIT 1",
                [task_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(agent_id) = reviewer {
            if !candidates.iter().any(|candidate: &DoneAgentCandidate| {
                candidate.task_id == task_id && candidate.agent_id == agent_id
            }) {
                candidates.push(DoneAgentCandidate {
                    task_id,
                    agent_id,
                    worktree_path,
                });
            }
        }
    }
    Ok(candidates)
}

fn stop_done_agents(
    db_path: &Path,
    client: &HerdrClient,
    conn: &Connection,
    options: &WatchOptions,
) -> Result<(Vec<String>, Vec<Value>)> {
    let candidates = done_agent_candidates(conn)?;
    let mut stopped = Vec::new();
    let mut errors = Vec::new();
    for candidate in candidates {
        if !options.allows(&candidate.agent_id) {
            continue;
        }
        let Some(workspace) = workspace_by_agent(conn, &candidate.agent_id)? else {
            continue;
        };
        let matches = match (
            fs::canonicalize(&workspace.cwd),
            fs::canonicalize(&candidate.worktree_path),
        ) {
            (Ok(actual), Ok(expected)) => actual == expected,
            _ => false,
        };
        if !matches {
            continue;
        }
        match agents::stop_agent(
            db_path,
            &candidate.agent_id,
            client.binary(),
            false,
            workflow::origin::WATCH,
            None,
        ) {
            Ok(_) => {
                if !stopped.contains(&candidate.agent_id) {
                    stopped.push(candidate.agent_id);
                }
            }
            Err(error) => errors.push(json!({
                "task_id": candidate.task_id,
                "agent_id": candidate.agent_id,
                "error": error.to_string(),
            })),
        }
    }
    Ok((stopped, errors))
}

pub fn watch_tick(
    db_path: &Path,
    client: &HerdrClient,
    options: &WatchOptions,
) -> Result<WatchResult> {
    init_db(db_path)?;
    let conn = connect(db_path)?;
    let mut statement = conn.prepare(
        "SELECT a.id, w.pane_id FROM agents a JOIN workspaces w ON w.agent_id = a.id ORDER BY a.id",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);

    let mut offline = Vec::new();
    let mut live_panes = HashMap::new();
    for (agent_id, pane_id) in &rows {
        if !options.allows(agent_id) {
            continue;
        }
        if client.pane_get(pane_id).is_err() {
            transaction(&conn, || {
                conn.execute(
                    "UPDATE agents SET status = 'offline' WHERE id = ?",
                    [agent_id],
                )?;
                log_event(
                    &conn,
                    "watch",
                    "watch.offline",
                    None,
                    &format!("{agent_id} pane {pane_id} not found"),
                )?;
                Ok(())
            })?;
            offline.push(agent_id.clone());
            continue;
        }
        transaction(&conn, || {
            conn.execute(
                "UPDATE agents SET last_heartbeat = ?, status = CASE \
                 WHEN status = 'offline' THEN 'idle' ELSE status END WHERE id = ?",
                (now(), agent_id),
            )?;
            Ok(())
        })?;
        live_panes.insert(agent_id.clone(), pane_id.clone());
    }

    let bus = process_outbox(&conn, client, &live_panes, options)?;
    let orch_pane = live_panes.get("orchestrator").map(String::as_str);
    let (fallback_changes, fallback_reviews) =
        process_task_changes(&conn, client, orch_pane, options)?;
    let mut fallback_nudged = Vec::new();
    for (agent_id, pane_id) in &rows {
        if !live_panes.contains_key(agent_id) {
            continue;
        }
        if nudge_agent(&conn, client, agent_id, pane_id, options.nudge_orchestrator)? {
            fallback_nudged.push(agent_id.clone());
        }
    }
    let mut nudged = bus.nudged;
    for agent in fallback_nudged {
        if !nudged.contains(&agent) {
            nudged.push(agent);
        }
    }
    let mut task_changes = bus.task_changes;
    task_changes.extend(fallback_changes);
    let mut reviews = bus.reviews;
    reviews.extend(fallback_reviews);
    let (stopped_agents, lifecycle_errors) = stop_done_agents(db_path, client, &conn, options)?;
    Ok(WatchResult {
        nudged,
        offline,
        task_changes,
        reviews_requested: reviews,
        bus_events: bus.processed,
        bus_errors: bus.errors,
        stopped_agents,
        lifecycle_errors,
    })
}

struct SocketGuard(PathBuf);

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_watch(
    db_path: &Path,
    interval: f64,
    once: bool,
    herdr_binary: &str,
    options: &WatchOptions,
    bus_sock: Option<&Path>,
    use_bus: bool,
) -> Result<WatchResult> {
    let client = HerdrClient::new(herdr_binary);
    let mut receiver = None;
    let mut _guard = None;
    #[cfg(unix)]
    if use_bus && !once {
        let path = bus_socket_path(db_path, bus_sock);
        let listener = bind_listener(&path)?;
        let (sender, rx) = mpsc::channel();
        receiver = Some(rx);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                for line in BufReader::new(stream).lines() {
                    let Ok(line) = line else { break };
                    if line.trim().is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<Value>(&line) {
                        Ok(_) => {
                            if sender.send(()).is_err() {
                                return;
                            }
                        }
                        Err(error) => eprintln!("bus warning: invalid wakeup JSON: {error}"),
                    }
                }
            }
        });
        _guard = Some(SocketGuard(path));
    }
    loop {
        let result = watch_tick(db_path, &client, options)?;
        if once {
            return Ok(result);
        }
        if result.has_activity() {
            println!("{}", serde_json::to_string(&result)?);
        }
        let timeout = Duration::from_secs_f64(interval.max(0.05));
        if let Some(rx) = &receiver {
            match rx.recv_timeout(timeout) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => thread::sleep(timeout),
            }
        } else {
            thread::sleep(timeout);
        }
    }
}
