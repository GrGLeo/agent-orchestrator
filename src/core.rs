use std::path::Path;

use anyhow::{bail, Result};
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};

use crate::bus::{annotate_last_outbox, emit_event};
use crate::db::{
    agent_by_id, log_event, now, now_plus, require_agent, task_by_id, transaction_immediate,
};
use crate::model::{Event, Message, ReviewCandidate, Task, TaskWorkspace};
use crate::workflow::{
    self, ContractError, TransitionAction, TransitionContext, TransitionDecision,
};
use crate::workspace;

pub const MESSAGE_TYPES: &[&str] = &[
    "assign",
    "result",
    "question",
    "answer",
    "review.request",
    "review.verdict",
    "escalate",
];

fn contract_error(
    code: &'static str,
    message: impl Into<String>,
    actor: &str,
    task_id: Option<i64>,
    current: Option<&str>,
    requested: Option<&str>,
) -> anyhow::Error {
    ContractError::new(code, message, actor, task_id, current, requested).into()
}

fn validate_force(
    actor: &str,
    task_id: i64,
    current: &str,
    requested: &str,
    force: bool,
    reason: Option<&str>,
) -> Result<()> {
    if force && reason.map(str::trim).unwrap_or("").is_empty() {
        return Err(contract_error(
            "force_reason_required",
            "--force requires a non-empty --reason",
            actor,
            Some(task_id),
            Some(current),
            Some(requested),
        ));
    }
    if !force && reason.is_some() {
        return Err(contract_error(
            "reason_requires_force",
            "--reason is only valid together with --force",
            actor,
            Some(task_id),
            Some(current),
            Some(requested),
        ));
    }
    Ok(())
}

pub fn validate_status(status: &str) -> Result<()> {
    workflow::validate_status(status).map_err(Into::into)
}

fn actor_role(conn: &Connection, actor: &str) -> Result<String> {
    Ok(agent_by_id(conn, actor)?
        .ok_or_else(|| {
            contract_error(
                "unknown_actor",
                format!("unknown actor '{actor}'"),
                actor,
                None,
                None,
                None,
            )
        })?
        .role)
}

fn latest_message(
    conn: &Connection,
    task_id: i64,
    message_type: &str,
    to_agent: Option<&str>,
) -> Result<Option<Message>> {
    let mut sql = "SELECT * FROM messages WHERE task_id = ? AND type = ?".to_string();
    if to_agent.is_some() {
        sql.push_str(" AND to_agent = ?");
    }
    sql.push_str(" ORDER BY id DESC LIMIT 1");
    let mut statement = conn.prepare(&sql)?;
    let message = if let Some(to_agent) = to_agent {
        statement
            .query_row((task_id, message_type, to_agent), Message::from_row)
            .optional()?
    } else {
        statement
            .query_row((task_id, message_type), Message::from_row)
            .optional()?
    };
    Ok(message)
}

fn latest_assign_id(conn: &Connection, task_id: i64) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT id FROM messages WHERE task_id = ? AND type = 'assign' ORDER BY id DESC LIMIT 1",
            [task_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?)
}

fn annotate_task_event(conn: &Connection, actor: &str, origin: &str, task_id: i64) -> Result<i64> {
    let assignment_id = latest_assign_id(conn, task_id)?;
    annotate_last_outbox(conn, actor, origin, assignment_id)
}

pub(crate) struct NewMessage<'a> {
    pub thread_id: &'a str,
    pub task_id: Option<i64>,
    pub from_agent: &'a str,
    pub to_agent: &'a str,
    pub message_type: &'a str,
    pub body: &'a str,
    pub payload_json: &'a str,
    pub status: &'a str,
    pub idempotency_key: Option<&'a str>,
    pub origin: &'a str,
    pub assignment_id: Option<i64>,
}

pub(crate) fn insert_message_in_tx(conn: &Connection, message: &NewMessage<'_>) -> Result<i64> {
    conn.execute(
        "INSERT INTO messages (thread_id, task_id, from_agent, to_agent, type, body, status, payload_json, idempotency_key) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        (
            message.thread_id,
            message.task_id,
            message.from_agent,
            message.to_agent,
            message.message_type,
            message.body,
            message.status,
            message.payload_json,
            message.idempotency_key,
        ),
    )?;
    let message_id = conn.last_insert_rowid();
    let assignment_id = match message.assignment_id {
        Some(id) => Some(id),
        None if message.message_type == "assign" => Some(message_id),
        None => match message.task_id {
            Some(task_id) => latest_assign_id(conn, task_id)?,
            None => None,
        },
    };
    annotate_last_outbox(conn, message.from_agent, message.origin, assignment_id)?;
    Ok(message_id)
}

fn add_dependency_in_tx(
    conn: &Connection,
    task_id: i64,
    depends_on_task_id: i64,
    actor: &str,
    origin: &str,
) -> Result<bool> {
    if task_id == depends_on_task_id {
        return Err(contract_error(
            "dependency_cycle",
            "a task cannot depend on itself",
            actor,
            Some(task_id),
            None,
            Some("dependency"),
        ));
    }
    task_by_id(conn, task_id)?.ok_or_else(|| {
        contract_error(
            "task_not_found",
            format!("task {task_id} not found"),
            actor,
            Some(task_id),
            None,
            Some("dependency"),
        )
    })?;
    task_by_id(conn, depends_on_task_id)?.ok_or_else(|| {
        contract_error(
            "dependency_not_found",
            format!("dependency task {depends_on_task_id} not found"),
            actor,
            Some(task_id),
            None,
            Some("dependency"),
        )
    })?;
    let existing = conn
        .query_row(
            "SELECT 1 FROM task_dependencies WHERE task_id = ? AND depends_on_task_id = ?",
            (task_id, depends_on_task_id),
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    if existing.is_some() {
        return Ok(false);
    }
    let workspace = conn
        .query_row(
            "SELECT 1 FROM task_workspaces WHERE task_id = ?",
            [task_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    if workspace.is_some() {
        return Err(contract_error(
            "dependency_worktree_exists",
            "dependencies cannot change after worktree creation; create a follow-up task instead",
            actor,
            Some(task_id),
            None,
            Some("dependency"),
        ));
    }
    let cycle = conn
        .query_row(
            "WITH RECURSIVE reachable(id) AS ( \
                 SELECT depends_on_task_id FROM task_dependencies WHERE task_id = ? \
                 UNION \
                 SELECT td.depends_on_task_id FROM task_dependencies td \
                 JOIN reachable r ON td.task_id = r.id \
             ) \
             SELECT 1 FROM reachable WHERE id = ? LIMIT 1",
            (depends_on_task_id, task_id),
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    if cycle.is_some() {
        return Err(contract_error(
            "dependency_cycle",
            format!("task {task_id} already depends transitively on task {depends_on_task_id}"),
            actor,
            Some(task_id),
            None,
            Some("dependency"),
        ));
    }
    conn.execute(
        "INSERT INTO task_dependencies (task_id, depends_on_task_id) VALUES (?, ?)",
        (task_id, depends_on_task_id),
    )?;
    log_event(
        conn,
        actor,
        "task.dependency_added",
        Some(task_id),
        &json!({"depends_on_task_id": depends_on_task_id, "origin": origin}).to_string(),
    )?;
    Ok(true)
}

pub fn add_task_dependency(
    conn: &Connection,
    task_id: i64,
    depends_on_task_id: i64,
    actor: &str,
    origin: &str,
) -> Result<bool> {
    transaction_immediate(conn, || {
        if actor_role(conn, actor)? != "orchestrator" {
            return Err(contract_error(
                "role_forbidden",
                "only the orchestrator may change task dependencies",
                actor,
                Some(task_id),
                None,
                Some("dependency"),
            ));
        }
        add_dependency_in_tx(conn, task_id, depends_on_task_id, actor, origin)
    })
}

pub fn task_dependency_ids(conn: &Connection, task_id: i64) -> Result<Vec<i64>> {
    let mut statement = conn.prepare(
        "SELECT depends_on_task_id FROM task_dependencies WHERE task_id = ? ORDER BY depends_on_task_id",
    )?;
    let dependencies = statement
        .query_map([task_id], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(dependencies)
}

pub fn set_task_base(
    conn: &Connection,
    task_id: i64,
    reference: &str,
    actor: &str,
    origin: &str,
) -> Result<String> {
    transaction_immediate(conn, || {
        if actor_role(conn, actor)? != "orchestrator" {
            return Err(contract_error(
                "role_forbidden",
                "only the orchestrator may change a task base",
                actor,
                Some(task_id),
                None,
                Some("base"),
            ));
        }
        task_by_id(conn, task_id)?.ok_or_else(|| {
            contract_error(
                "task_not_found",
                format!("task {task_id} not found"),
                actor,
                Some(task_id),
                None,
                Some("base"),
            )
        })?;
        let workspace = conn
            .query_row(
                "SELECT 1 FROM task_workspaces WHERE task_id = ?",
                [task_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        if workspace.is_some() {
            return Err(contract_error(
                "base_change_after_workspace",
                "the base cannot change after worktree creation; create a follow-up task instead",
                actor,
                Some(task_id),
                None,
                Some("base"),
            ));
        }
        let primary = workspace::primary_checkout(conn, actor)?;
        let resolved = workspace::resolve_commit(&primary, reference).map_err(|cause| {
            contract_error(
                "invalid_base_commit",
                format!("could not resolve task base '{reference}': {cause:#}"),
                actor,
                Some(task_id),
                None,
                Some("base"),
            )
        })?;
        conn.execute(
            "UPDATE tasks SET base_commit_override = ? WHERE id = ?",
            (&resolved, task_id),
        )?;
        log_event(
            conn,
            actor,
            "task.base_changed",
            Some(task_id),
            &json!({"base_commit": resolved, "origin": origin}).to_string(),
        )?;
        Ok(resolved)
    })
}

pub struct TaskDraft<'a> {
    pub title: &'a str,
    pub spec: &'a str,
    pub gitlab_issue: Option<&'a str>,
    pub base_commit_override: Option<&'a str>,
    pub dependencies: &'a [i64],
}

pub fn create_task(
    conn: &Connection,
    draft: TaskDraft<'_>,
    actor: &str,
    origin: &str,
) -> Result<i64> {
    transaction_immediate(conn, || {
        require_agent(conn, actor)?;
        if actor_role(conn, actor)? != "orchestrator" {
            return Err(contract_error(
                "role_forbidden",
                "only the orchestrator may create tasks",
                actor,
                None,
                Some("open"),
                Some("open"),
            ));
        }
        conn.execute(
            "INSERT INTO tasks (gitlab_issue, title, spec, base_commit_override) \
             VALUES (?, ?, ?, ?)",
            (
                draft.gitlab_issue,
                draft.title,
                draft.spec,
                draft.base_commit_override,
            ),
        )?;
        let task_id = conn.last_insert_rowid();
        annotate_last_outbox(conn, actor, origin, None)?;
        log_event(conn, actor, "task.created", Some(task_id), draft.title)?;
        for dependency in draft.dependencies {
            add_dependency_in_tx(conn, task_id, *dependency, actor, origin)?;
        }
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

fn latest_review_request(conn: &Connection, task_id: i64) -> Result<Option<Message>> {
    latest_message(conn, task_id, "review.request", None)
}

fn reviewer_verdict(conn: &Connection, task_id: i64, reviewer: &str) -> Result<Option<Message>> {
    let mut statement = conn.prepare(
        "SELECT * FROM messages WHERE task_id = ? AND type = 'review.verdict' \
         AND from_agent = ? ORDER BY id DESC LIMIT 1",
    )?;
    Ok(statement
        .query_row((task_id, reviewer), Message::from_row)
        .optional()?)
}

fn active_review_candidate(
    conn: &Connection,
    task_id: i64,
    reviewer: Option<&str>,
    actor: &str,
) -> Result<ReviewCandidate> {
    let mut sql = "SELECT c.* FROM review_candidates c \
         JOIN messages m ON m.id = c.review_message_id \
         WHERE c.task_id = ? AND c.state = 'in_review'"
        .to_string();
    if reviewer.is_some() {
        sql.push_str(" AND m.to_agent = ?");
    }
    sql.push_str(" ORDER BY c.review_message_id DESC LIMIT 1");
    let mut statement = conn.prepare(&sql)?;
    let candidate = if let Some(reviewer) = reviewer {
        statement
            .query_row((task_id, reviewer), ReviewCandidate::from_row)
            .optional()?
    } else {
        statement
            .query_row([task_id], ReviewCandidate::from_row)
            .optional()?
    };
    candidate.ok_or_else(|| {
        contract_error(
            "review_candidate_required",
            format!("task {task_id} has no active immutable review candidate"),
            actor,
            Some(task_id),
            Some("in_review"),
            Some("done"),
        )
    })
}

fn verify_review_candidate(
    conn: &Connection,
    task_id: i64,
    reviewer: Option<&str>,
    actor: &str,
) -> Result<ReviewCandidate> {
    let candidate = active_review_candidate(conn, task_id, reviewer, actor)?;
    let workspace = workspace::verify_head(conn, task_id, &candidate.head_commit, actor)?;
    if workspace.base_commit != candidate.base_commit {
        return Err(contract_error(
            "review_candidate_changed",
            "task worktree base no longer matches the review candidate",
            actor,
            Some(task_id),
            Some("in_review"),
            Some("done"),
        ));
    }
    if let Some(reviewer) = reviewer {
        if !workspace::reviewer_workspace_matches(conn, reviewer, &workspace)? {
            return Err(contract_error(
                "reviewer_workspace_mismatch",
                format!("reviewer '{reviewer}' is no longer in the task worktree"),
                actor,
                Some(task_id),
                Some("in_review"),
                Some("done"),
            ));
        }
    }
    Ok(candidate)
}

fn set_review_candidate_state(conn: &Connection, message_id: i64, state: &str) -> Result<()> {
    conn.execute(
        "UPDATE review_candidates SET state = ? WHERE review_message_id = ?",
        (state, message_id),
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn record_forced_transition(
    conn: &Connection,
    task_id: i64,
    actor: &str,
    origin: &str,
    from: &str,
    to: &str,
    reason: &str,
    assignment_id: Option<i64>,
) -> Result<()> {
    let detail = json!({"from": from, "to": to, "reason": reason, "origin": origin}).to_string();
    log_event(conn, actor, "task.force_transition", Some(task_id), &detail)?;
    emit_event(
        conn,
        "task.force_transition",
        actor,
        json!({"from": from, "to": to, "reason": reason}),
        Some(task_id),
        Some(&format!("task-{task_id}")),
        origin,
        assignment_id,
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn set_task_status_in_tx(
    conn: &Connection,
    task_id: i64,
    status: &str,
    actor: &str,
    origin: &str,
    force: bool,
    reason: Option<&str>,
    action: TransitionAction,
) -> Result<bool> {
    let task = task_by_id(conn, task_id)?.ok_or_else(|| {
        contract_error(
            "task_not_found",
            format!("task {task_id} not found"),
            actor,
            Some(task_id),
            None,
            Some(status),
        )
    })?;
    let role = actor_role(conn, actor)?;
    let review_request = latest_review_request(conn, task_id)?;
    let reviewer_matches = review_request
        .as_ref()
        .map(|message| message.to_agent == actor)
        .unwrap_or(false);
    let review_request_id = review_request.as_ref().map(|message| message.id);
    let verdict = if role == "reviewer" {
        reviewer_verdict(conn, task_id, actor)?.filter(|message| {
            (message.to_agent == "orchestrator"
                || Some(message.to_agent.as_str()) == task.assignee.as_deref())
                && review_request_id
                    .map(|request_id| message.id > request_id)
                    .unwrap_or(false)
        })
    } else {
        None
    };
    let context = TransitionContext {
        actor,
        actor_role: &role,
        task_id,
        action,
        assignee_matches: task.assignee.as_deref() == Some(actor),
        reviewer_matches,
        verdict_message_id: verdict.as_ref().map(|message| message.id),
        force,
        reason,
    };
    let decision = workflow::check_transition(&task.status, status, &context)?;
    if decision == TransitionDecision::Noop {
        return Ok(false);
    }
    if status == "done" && task.status != "in_review" {
        return Err(contract_error(
            "review_candidate_required",
            "done requires an active in_review candidate; force cannot bypass review",
            actor,
            Some(task_id),
            Some(&task.status),
            Some(status),
        ));
    }
    let mut approved_candidate = None;
    let mut approved_verdict_id = None;
    if status == "implemented" && task.status != "in_review" {
        let (_, head) = workspace::capture_head(conn, task_id, actor)?;
        workspace::update_workspace_state(conn, task_id, "implemented", Some(&head))?;
    } else if action == TransitionAction::RequestReview {
        let task_workspace = workspace::require_task_workspace(conn, task_id, actor)?;
        let expected = task_workspace.head_commit.as_deref().ok_or_else(|| {
            contract_error(
                "review_candidate_required",
                "task has no recorded implementation head",
                actor,
                Some(task_id),
                Some(&task.status),
                Some(status),
            )
        })?;
        workspace::verify_head(conn, task_id, expected, actor)?;
    }
    if task.status == "in_review" && matches!(status, "done" | "implemented") {
        let candidate =
            verify_review_candidate(conn, task_id, (role == "reviewer").then_some(actor), actor)?;
        if status == "done" {
            let approved_verdict = reviewer_verdict(conn, task_id, &candidate.reviewer_id)?
                .filter(|message| {
                    (message.to_agent == "orchestrator"
                        || Some(message.to_agent.as_str()) == task.assignee.as_deref())
                        && message.id > candidate.review_message_id
                })
                .ok_or_else(|| {
                    contract_error(
                        "review_verdict_required",
                        "done requires a verdict newer than the exact review candidate; force cannot bypass it",
                        actor,
                        Some(task_id),
                        Some(&task.status),
                        Some(status),
                    )
                })?;
            approved_verdict_id = Some(approved_verdict.id);
            approved_candidate = Some(candidate);
        }
    }
    let assignment_id = latest_assign_id(conn, task_id)?;
    if decision == TransitionDecision::Forced {
        record_forced_transition(
            conn,
            task_id,
            actor,
            origin,
            &task.status,
            status,
            reason.unwrap_or(""),
            assignment_id,
        )?;
    }
    if task.status == "in_review" && status != "in_review" {
        conn.execute(
            "UPDATE messages SET status = 'done' WHERE task_id = ? AND type = 'review.request' \
             AND status IN ('pending', 'ack')",
            [task_id],
        )?;
    }
    if status == "done" {
        conn.execute(
            "UPDATE messages SET status = 'done' WHERE task_id = ? AND type = 'assign' \
             AND status IN ('pending', 'ack')",
            [task_id],
        )?;
    }
    let updated = conn.execute(
        "UPDATE tasks SET status = ?, \
         lease_expires = CASE WHEN ? = 'done' THEN NULL ELSE lease_expires END \
         WHERE id = ? AND status = ? AND assignee IS ?",
        (&status, &status, task_id, &task.status, &task.assignee),
    )?;
    if updated != 1 {
        return Err(contract_error(
            "concurrent_modification",
            "task changed while the transition was being applied; retry",
            actor,
            Some(task_id),
            Some(&task.status),
            Some(status),
        ));
    }
    if task.status == "in_review" && status != "in_review" {
        let candidate = match approved_candidate.as_ref() {
            Some(candidate) => candidate.clone(),
            None => active_review_candidate(
                conn,
                task_id,
                (role == "reviewer").then_some(actor),
                actor,
            )?,
        };
        let candidate_state = match status {
            "done" => "approved",
            "blocked" => "blocked",
            _ => "returned",
        };
        set_review_candidate_state(conn, candidate.review_message_id, candidate_state)?;
    }
    workspace::update_workspace_state(conn, task_id, status, None)?;
    if let Some(candidate) = approved_candidate.as_ref() {
        log_event(
            conn,
            actor,
            "task.review_approved",
            Some(task_id),
            &json!({
                "review_message_id": candidate.review_message_id,
                "verdict_message_id": approved_verdict_id,
                "base_commit": candidate.base_commit,
                "head_commit": candidate.head_commit,
                "origin": origin,
            })
            .to_string(),
        )?;
    }
    annotate_task_event(conn, actor, origin, task_id)?;
    log_event(
        conn,
        actor,
        "task.status_changed",
        Some(task_id),
        &json!({"from": &task.status, "to": status, "origin": origin, "forced": decision == TransitionDecision::Forced, "reason": reason}).to_string(),
    )?;
    if status == "blocked" {
        if let Some(reason) = reason {
            emit_event(
                conn,
                "task.blocked",
                actor,
                json!({"from": &task.status, "to": status, "reason": reason}),
                Some(task_id),
                Some(&format!("task-{task_id}")),
                origin,
                assignment_id,
            )?;
        }
    }
    if actor == "orchestrator" && status != "implemented" {
        mark_task_seen(conn, task_id)?;
    }
    if role == "reviewer" {
        if let Some(verdict) = verdict {
            log_event(
                conn,
                actor,
                "task.review_verdict_applied",
                Some(task_id),
                &format!(
                    "verdict message {} -> {} (head {})",
                    verdict.id,
                    status,
                    approved_candidate
                        .as_ref()
                        .map(|candidate| candidate.head_commit.as_str())
                        .unwrap_or("unknown")
                ),
            )?;
        }
    }
    Ok(true)
}

pub fn set_task_status(
    conn: &Connection,
    task_id: i64,
    status: &str,
    actor: &str,
    origin: &str,
    force: bool,
    reason: Option<&str>,
) -> Result<bool> {
    transaction_immediate(conn, || {
        set_task_status_in_tx(
            conn,
            task_id,
            status,
            actor,
            origin,
            force,
            reason,
            TransitionAction::SetStatus,
        )
    })
}

pub(crate) fn requeue_task_in_tx(
    conn: &Connection,
    task_id: i64,
    actor: &str,
    origin: &str,
    force: bool,
    reason: Option<&str>,
) -> Result<bool> {
    let task = task_by_id(conn, task_id)?.ok_or_else(|| {
        contract_error(
            "task_not_found",
            format!("task {task_id} not found"),
            actor,
            Some(task_id),
            None,
            Some("open"),
        )
    })?;
    let role = actor_role(conn, actor)?;
    let context = TransitionContext {
        actor,
        actor_role: &role,
        task_id,
        action: TransitionAction::Requeue,
        assignee_matches: task.assignee.as_deref() == Some(actor),
        reviewer_matches: false,
        verdict_message_id: None,
        force,
        reason,
    };
    let decision = workflow::check_transition(&task.status, "open", &context)?;
    let event_changed = task.status != "open" || task.assignee.is_some();
    let changed = event_changed || task.lease_expires.is_some();
    if !changed {
        conn.execute(
            "UPDATE messages SET status = 'done' WHERE task_id = ? AND type IN ('assign', 'review.request') \
             AND status IN ('pending', 'ack')",
            [task_id],
        )?;
        return Ok(false);
    }
    let assignment_id = latest_assign_id(conn, task_id)?;
    if decision == TransitionDecision::Forced {
        record_forced_transition(
            conn,
            task_id,
            actor,
            origin,
            &task.status,
            "open",
            reason.unwrap_or(""),
            assignment_id,
        )?;
    }
    conn.execute(
        "UPDATE messages SET status = 'done' WHERE task_id = ? AND type IN ('assign', 'review.request') \
         AND status IN ('pending', 'ack')",
        [task_id],
    )?;
    let updated = conn.execute(
        "UPDATE tasks SET status = 'open', assignee = NULL, lease_expires = NULL \
         WHERE id = ? AND status = ? AND assignee IS ?",
        (task_id, &task.status, &task.assignee),
    )?;
    if updated != 1 {
        return Err(contract_error(
            "concurrent_modification",
            "task changed while it was being requeued; retry",
            actor,
            Some(task_id),
            Some(&task.status),
            Some("open"),
        ));
    }
    if event_changed {
        annotate_task_event(conn, actor, origin, task_id)?;
        log_event(
            conn,
            actor,
            "task.requeued",
            Some(task_id),
            &json!({"from": task.status, "origin": origin, "forced": decision == TransitionDecision::Forced}).to_string(),
        )?;
    }
    if actor == "orchestrator" && changed {
        mark_task_seen(conn, task_id)?;
    }
    Ok(changed)
}

pub fn requeue_expired(conn: &Connection, at: Option<&str>, origin: &str) -> Result<Vec<i64>> {
    let at = at.map(str::to_string).unwrap_or_else(now);
    let mut statement = conn.prepare(
        "SELECT id FROM tasks WHERE status IN ('assigned', 'in_progress') \
         AND lease_expires < ? ORDER BY id",
    )?;
    let task_ids = statement
        .query_map([at], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let mut requeued = Vec::new();
    for task_id in task_ids {
        if requeue_task_in_tx(conn, task_id, "orchestrator", origin, false, None)? {
            requeued.push(task_id);
        }
    }
    Ok(requeued)
}

pub fn requeue_expired_tx(conn: &Connection, origin: &str) -> Result<Vec<i64>> {
    transaction_immediate(conn, || requeue_expired(conn, None, origin))
}

pub(crate) fn active_task_ids_for_agent(conn: &Connection, agent_id: &str) -> Result<Vec<i64>> {
    let mut statement = conn.prepare(
        "SELECT DISTINCT task_id FROM (\
             SELECT id AS task_id FROM tasks WHERE assignee = ? AND status != 'done' \
             UNION \
             SELECT m.task_id FROM messages m JOIN tasks t ON t.id = m.task_id \
             WHERE m.to_agent = ? AND m.type = 'assign' \
               AND m.status IN ('pending', 'ack') AND t.status != 'done' \
             UNION \
             SELECT m.task_id FROM messages m JOIN tasks t ON t.id = m.task_id \
             WHERE m.to_agent = ? AND m.type = 'review.request' AND t.status = 'in_review' \
               AND m.id = (\
                   SELECT MAX(m2.id) FROM messages m2 \
                   WHERE m2.task_id = m.task_id AND m2.type = 'review.request'\
               )\
         ) ORDER BY task_id",
    )?;
    let ids = statement
        .query_map([agent_id, agent_id, agent_id], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids)
}

pub(crate) fn ensure_agent_capacity(
    conn: &Connection,
    agent_id: &str,
    task_id: i64,
    actor: &str,
) -> Result<()> {
    let active = active_task_ids_for_agent(conn, agent_id)?
        .into_iter()
        .filter(|id| *id != task_id)
        .collect::<Vec<_>>();
    if active.is_empty() {
        return Ok(());
    }
    Err(contract_error(
        "agent_capacity_conflict",
        format!("agent '{agent_id}' already has active tasks {active:?}; finish, requeue, or reassign them first"),
        actor,
        Some(task_id),
        None,
        Some("assigned"),
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AssignmentDelivery {
    Inbox,
    LaunchPrompt,
}

impl AssignmentDelivery {
    fn as_str(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::LaunchPrompt => "launch_prompt",
        }
    }

    fn message_status(self) -> &'static str {
        match self {
            Self::Inbox => "pending",
            Self::LaunchPrompt => "ack",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct AssignRequest<'a> {
    pub task_id: i64,
    pub agent_id: &'a str,
    pub actor: &'a str,
    pub thread_id: &'a str,
    pub body: &'a str,
    pub payload_json: &'a str,
    pub idempotency_key: Option<&'a str>,
    pub force: bool,
    pub reason: Option<&'a str>,
    pub origin: &'a str,
    pub delivery: AssignmentDelivery,
    pub lease_expires: Option<&'a str>,
    pub worktree_root: Option<&'a Path>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SendOutcome {
    pub message_id: i64,
    pub thread_id: String,
    pub duplicate: bool,
}

fn active_assign_for_task(conn: &Connection, task_id: i64) -> Result<Option<Message>> {
    Ok(conn
        .query_row(
            "SELECT * FROM messages WHERE task_id = ? AND type = 'assign' \
             AND status IN ('pending', 'ack') ORDER BY id DESC LIMIT 1",
            [task_id],
            Message::from_row,
        )
        .optional()?)
}

fn assignment_payload(payload_json: &str, delivery: AssignmentDelivery) -> Result<String> {
    let mut payload = serde_json::from_str::<Value>(payload_json)?;
    let object = payload
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("assignment payload must be a JSON object"))?;
    object.insert("delivery".into(), json!(delivery.as_str()));
    Ok(Value::Object(object.clone()).to_string())
}

fn update_assignment_in_tx(
    conn: &Connection,
    task: &Task,
    request: &AssignRequest<'_>,
    message_id: i64,
) -> Result<()> {
    let new_status = if matches!(task.status.as_str(), "open" | "blocked") {
        "assigned"
    } else {
        &task.status
    };
    let event_changed =
        new_status != task.status || task.assignee.as_deref() != Some(request.agent_id);
    let changed = event_changed || task.lease_expires.as_deref() != request.lease_expires;
    if !changed {
        return Ok(());
    }
    if new_status != task.status {
        let role = actor_role(conn, request.actor)?;
        let context = TransitionContext {
            actor: request.actor,
            actor_role: &role,
            task_id: task.id,
            action: TransitionAction::Assign,
            assignee_matches: false,
            reviewer_matches: false,
            verdict_message_id: None,
            force: request.force,
            reason: request.reason,
        };
        let decision = workflow::check_transition(&task.status, new_status, &context)?;
        if decision == TransitionDecision::Forced {
            record_forced_transition(
                conn,
                task.id,
                request.actor,
                request.origin,
                &task.status,
                new_status,
                request.reason.unwrap_or(""),
                Some(message_id),
            )?;
        }
    }
    let updated = conn.execute(
        "UPDATE tasks SET status = ?, assignee = ?, lease_expires = ? \
         WHERE id = ? AND status = ? AND assignee IS ? AND lease_expires IS ?",
        (
            new_status,
            request.agent_id,
            request.lease_expires,
            task.id,
            &task.status,
            &task.assignee,
            &task.lease_expires,
        ),
    )?;
    if updated != 1 {
        return Err(contract_error(
            "concurrent_modification",
            "task changed while assignment was being applied; retry",
            request.actor,
            Some(task.id),
            Some(&task.status),
            Some(new_status),
        ));
    }
    if event_changed {
        annotate_last_outbox(conn, request.actor, request.origin, Some(message_id))?;
    }
    Ok(())
}

pub(crate) fn assign_task_in_tx(
    conn: &Connection,
    request: &AssignRequest<'_>,
) -> Result<SendOutcome> {
    let role = actor_role(conn, request.actor)?;
    if role != "orchestrator" {
        return Err(contract_error(
            "role_forbidden",
            "only the orchestrator may assign tasks",
            request.actor,
            Some(request.task_id),
            None,
            Some("assigned"),
        ));
    }
    let target = agent_by_id(conn, request.agent_id)?.ok_or_else(|| {
        contract_error(
            "unknown_actor",
            format!("unknown agent '{}'", request.agent_id),
            request.actor,
            Some(request.task_id),
            None,
            Some("assigned"),
        )
    })?;
    if target.role == "orchestrator" {
        return Err(contract_error(
            "role_forbidden",
            "the orchestrator cannot be assigned a task",
            request.actor,
            Some(request.task_id),
            None,
            Some("assigned"),
        ));
    }
    let task = task_by_id(conn, request.task_id)?.ok_or_else(|| {
        contract_error(
            "task_not_found",
            format!("task {} not found", request.task_id),
            request.actor,
            Some(request.task_id),
            None,
            Some("assigned"),
        )
    })?;
    validate_force(
        request.actor,
        task.id,
        &task.status,
        "assigned",
        request.force,
        request.reason,
    )?;
    if let Some(key) = request.idempotency_key {
        if let Some(existing) = conn
            .query_row(
                "SELECT id, thread_id FROM messages WHERE idempotency_key = ?",
                [key],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
        {
            return Ok(SendOutcome {
                message_id: existing.0,
                thread_id: existing.1,
                duplicate: true,
            });
        }
    }
    if task.status == "done" {
        return Err(contract_error(
            "invalid_transition",
            "done tasks must be reopened before assignment",
            request.actor,
            Some(task.id),
            Some(&task.status),
            Some("assigned"),
        ));
    }

    let active = active_assign_for_task(conn, task.id)?;
    if let Some(existing) = active.as_ref() {
        if existing.to_agent == request.agent_id && !request.force {
            ensure_agent_capacity(conn, request.agent_id, task.id, request.actor)?;
            workspace::ensure_task_workspace(
                conn,
                &task,
                request.actor,
                request.origin,
                request.worktree_root,
            )?;
            if request.delivery == AssignmentDelivery::LaunchPrompt {
                let payload = assignment_payload(request.payload_json, request.delivery)?;
                conn.execute(
                    "UPDATE messages SET status = 'ack', body = ?, payload_json = ? WHERE id = ?",
                    (&request.body, &payload, existing.id),
                )?;
                update_assignment_in_tx(conn, &task, request, existing.id)?;
            }
            return Ok(SendOutcome {
                message_id: existing.id,
                thread_id: existing.thread_id.clone(),
                duplicate: true,
            });
        }
        if existing.to_agent != request.agent_id && !request.force {
            return Err(contract_error(
                "reassignment_requires_force",
                format!(
                    "task {} is actively assigned to '{}'; use --force with --reason to reassign",
                    task.id, existing.to_agent
                ),
                request.actor,
                Some(task.id),
                Some(&task.status),
                Some("assigned"),
            ));
        }
    }
    if task.assignee.as_deref().is_some()
        && task.assignee.as_deref() != Some(request.agent_id)
        && !request.force
    {
        return Err(contract_error(
            "reassignment_requires_force",
            format!(
                "task {} belongs to '{}'; use --force with --reason to reassign",
                task.id,
                task.assignee.as_deref().unwrap_or("")
            ),
            request.actor,
            Some(task.id),
            Some(&task.status),
            Some("assigned"),
        ));
    }
    if active.is_none() && !request.force {
        if let Some(existing) = latest_message(conn, task.id, "assign", Some(request.agent_id))? {
            if task.assignee.as_deref() == Some(request.agent_id) {
                ensure_agent_capacity(conn, request.agent_id, task.id, request.actor)?;
                workspace::ensure_task_workspace(
                    conn,
                    &task,
                    request.actor,
                    request.origin,
                    request.worktree_root,
                )?;
                if request.delivery == AssignmentDelivery::LaunchPrompt {
                    let payload = assignment_payload(request.payload_json, request.delivery)?;
                    conn.execute(
                        "UPDATE messages SET status = 'ack', body = ?, payload_json = ? WHERE id = ?",
                        (&request.body, &payload, existing.id),
                    )?;
                    update_assignment_in_tx(conn, &task, request, existing.id)?;
                }
                return Ok(SendOutcome {
                    message_id: existing.id,
                    thread_id: existing.thread_id,
                    duplicate: true,
                });
            }
        }
    }

    ensure_agent_capacity(conn, request.agent_id, task.id, request.actor)?;
    workspace::ensure_task_workspace(
        conn,
        &task,
        request.actor,
        request.origin,
        request.worktree_root,
    )?;
    conn.execute(
        "UPDATE messages SET status = 'done' WHERE task_id = ? AND type = 'assign' \
         AND status IN ('pending', 'ack')",
        [task.id],
    )?;
    let payload = assignment_payload(request.payload_json, request.delivery)?;
    let message_id = insert_message_in_tx(
        conn,
        &NewMessage {
            thread_id: request.thread_id,
            task_id: Some(task.id),
            from_agent: request.actor,
            to_agent: request.agent_id,
            message_type: "assign",
            body: request.body,
            payload_json: &payload,
            status: request.delivery.message_status(),
            idempotency_key: request.idempotency_key,
            origin: request.origin,
            assignment_id: None,
        },
    )?;
    update_assignment_in_tx(conn, &task, request, message_id)?;
    if request.force {
        let detail = json!({
            "message_id": message_id,
            "previous_assignee": task.assignee,
            "assignee": request.agent_id,
            "reason": request.reason.unwrap_or(""),
            "origin": request.origin,
        })
        .to_string();
        log_event(
            conn,
            request.actor,
            "task.assignment_forced",
            Some(task.id),
            &detail,
        )?;
        emit_event(
            conn,
            "task.assignment_forced",
            request.actor,
            serde_json::from_str(&detail)?,
            Some(task.id),
            Some(&format!("task-{}", task.id)),
            request.origin,
            Some(message_id),
        )?;
    }
    log_event(
        conn,
        request.actor,
        "task.assigned",
        Some(task.id),
        &format!(
            "message {} to {} (delivered {})",
            message_id,
            request.agent_id,
            request.delivery.as_str()
        ),
    )?;
    if request.actor == "orchestrator" {
        mark_task_seen(conn, task.id)?;
    }
    Ok(SendOutcome {
        message_id,
        thread_id: request.thread_id.into(),
        duplicate: false,
    })
}

pub fn claim_task(
    conn: &Connection,
    agent: &str,
    orchestrator: &str,
    lease_seconds: i64,
    worktree_root: Option<&Path>,
) -> Result<Option<Task>> {
    transaction_immediate(conn, || {
        require_agent(conn, agent)?;
        require_agent(conn, orchestrator)?;
        requeue_expired(conn, None, workflow::origin::CLI)?;
        ensure_agent_capacity(conn, agent, 0, orchestrator)?;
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
        let body = if task.spec.is_empty() {
            task.title.clone()
        } else {
            task.spec.clone()
        };
        let thread = format!("task-{}", task.id);
        assign_task_in_tx(
            conn,
            &AssignRequest {
                task_id: task.id,
                agent_id: agent,
                actor: orchestrator,
                thread_id: &thread,
                body: &body,
                payload_json: "{}",
                idempotency_key: None,
                force: false,
                reason: None,
                origin: workflow::origin::CLI,
                delivery: AssignmentDelivery::Inbox,
                lease_expires: Some(&lease),
                worktree_root,
            },
        )?;
        log_event(conn, agent, "task.claimed", Some(task.id), &task.title)?;
        task_by_id(conn, task.id)
    })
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
    reason: Option<&str>,
    origin: &str,
    worktree_root: Option<&Path>,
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
    transaction_immediate(conn, || {
        require_agent(conn, from_agent)?;
        require_agent(conn, to_agent)?;
        if message_type == "assign" {
            let task_id = task_id.ok_or_else(|| {
                contract_error(
                    "assignment_task_required",
                    "assign messages require --task",
                    from_agent,
                    None,
                    None,
                    Some("assigned"),
                )
            })?;
            return assign_task_in_tx(
                conn,
                &AssignRequest {
                    task_id,
                    agent_id: to_agent,
                    actor: from_agent,
                    thread_id: &thread,
                    body,
                    payload_json,
                    idempotency_key,
                    force,
                    reason,
                    origin,
                    delivery: AssignmentDelivery::Inbox,
                    lease_expires: None,
                    worktree_root,
                },
            );
        }
        if force || reason.is_some() {
            return Err(contract_error(
                "force_not_supported",
                "--force and --reason are only supported for assign messages",
                from_agent,
                task_id,
                None,
                Some(message_type),
            ));
        }
        if let Some(key) = idempotency_key {
            let existing = conn
                .query_row(
                    "SELECT id, thread_id FROM messages WHERE idempotency_key = ?",
                    [key],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?;
            if let Some((message_id, thread_id)) = existing {
                return Ok(SendOutcome {
                    message_id,
                    thread_id,
                    duplicate: true,
                });
            }
        }
        if message_type == "review.verdict" {
            let verdict_task_id = task_id.ok_or_else(|| {
                contract_error(
                    "review_candidate_required",
                    "review verdicts require --task and an active review candidate",
                    from_agent,
                    None,
                    None,
                    Some(message_type),
                )
            })?;
            let verdict_task = task_by_id(conn, verdict_task_id)?.ok_or_else(|| {
                contract_error(
                    "task_not_found",
                    format!("task {verdict_task_id} not found"),
                    from_agent,
                    Some(verdict_task_id),
                    None,
                    Some(message_type),
                )
            })?;
            if verdict_task.status != "in_review" {
                return Err(contract_error(
                    "review_candidate_required",
                    "review verdicts require an active in_review candidate",
                    from_agent,
                    Some(verdict_task_id),
                    Some(&verdict_task.status),
                    Some(message_type),
                ));
            }
            verify_review_candidate(conn, verdict_task_id, Some(from_agent), from_agent)?;
        }
        let message_id = insert_message_in_tx(
            conn,
            &NewMessage {
                thread_id: &thread,
                task_id,
                from_agent,
                to_agent,
                message_type,
                body,
                payload_json,
                status: "pending",
                idempotency_key,
                origin,
                assignment_id: None,
            },
        )?;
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
    transaction_immediate(conn, || {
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
    pub duplicate: bool,
    pub worktree_path: String,
    pub base_commit: String,
    pub head_commit: String,
}

fn message_outbox_id(conn: &Connection, message_id: i64) -> Result<i64> {
    Ok(conn
        .query_row(
            "SELECT MAX(id) FROM outbox WHERE event_type = 'message.created' \
             AND json_extract(payload_json, '$.data.message_id') = ?",
            [message_id],
            |row| row.get::<_, Option<i64>>(0),
        )?
        .unwrap_or(0))
}

fn find_reviewer(
    conn: &Connection,
    reviewer_id: Option<&str>,
    task_id: i64,
    requester: &str,
    task_workspace: &TaskWorkspace,
) -> Result<String> {
    if let Some(reviewer_id) = reviewer_id {
        let found = conn
            .query_row(
                "SELECT id FROM agents WHERE id = ? AND role = 'reviewer'",
                [reviewer_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if found.is_none() {
            bail!("reviewer '{reviewer_id}' not found");
        }
        ensure_agent_capacity(conn, reviewer_id, task_id, requester)?;
        if !workspace::reviewer_workspace_matches(conn, reviewer_id, task_workspace)? {
            return Err(contract_error(
                "reviewer_workspace_mismatch",
                format!(
                    "reviewer '{reviewer_id}' is not in task worktree {}; stop and respawn with 'orch spawn --agent {reviewer_id} --role reviewer --task {task_id}'",
                    task_workspace.worktree_path
                ),
                requester,
                Some(task_id),
                Some("implemented"),
                Some("in_review"),
            ));
        }
        return Ok(reviewer_id.into());
    }
    let mut statement =
        conn.prepare("SELECT id FROM agents WHERE role = 'reviewer' ORDER BY id")?;
    let reviewers = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    for reviewer in reviewers {
        let busy = active_task_ids_for_agent(conn, &reviewer)?
            .into_iter()
            .any(|id| id != task_id);
        if !busy && workspace::reviewer_workspace_matches(conn, &reviewer, task_workspace)? {
            return Ok(reviewer);
        }
    }
    bail!("no reviewer agent with capacity in the task worktree; spawn one with 'orch spawn --agent rev-1 --role reviewer --task {task_id}'")
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewDelivery {
    Inbox,
    LaunchPrompt,
}

impl ReviewDelivery {
    fn as_str(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::LaunchPrompt => "launch_prompt",
        }
    }

    fn message_status(self) -> &'static str {
        match self {
            Self::Inbox => "pending",
            Self::LaunchPrompt => "ack",
        }
    }
}

fn review_delivery_payload(payload_json: &str, delivery: ReviewDelivery) -> Result<String> {
    let mut payload = serde_json::from_str::<Value>(payload_json)?;
    let object = payload
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("review payload must be a JSON object"))?;
    object.insert("delivery".into(), json!(delivery.as_str()));
    Ok(Value::Object(object.clone()).to_string())
}

#[allow(clippy::too_many_arguments)]
pub fn request_review(
    conn: &Connection,
    task_id: i64,
    reviewer_id: Option<&str>,
    requester: &str,
    body: Option<&str>,
    origin: &str,
    force: bool,
    reason: Option<&str>,
) -> Result<ReviewResult> {
    request_review_with_delivery(
        conn,
        task_id,
        reviewer_id,
        requester,
        body,
        origin,
        ReviewDelivery::Inbox,
        force,
        reason,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn request_review_with_delivery(
    conn: &Connection,
    task_id: i64,
    reviewer_id: Option<&str>,
    requester: &str,
    body: Option<&str>,
    origin: &str,
    delivery: ReviewDelivery,
    force: bool,
    reason: Option<&str>,
) -> Result<ReviewResult> {
    transaction_immediate(conn, || {
        let task = task_by_id(conn, task_id)?.ok_or_else(|| {
            contract_error(
                "task_not_found",
                format!("task {task_id} not found"),
                requester,
                Some(task_id),
                None,
                Some("in_review"),
            )
        })?;
        let role = actor_role(conn, requester)?;
        if role != "orchestrator" {
            return Err(contract_error(
                "role_forbidden",
                "only the orchestrator may request review",
                requester,
                Some(task_id),
                Some(&task.status),
                Some("in_review"),
            ));
        }
        validate_force(requester, task_id, &task.status, "in_review", force, reason)?;
        let existing = latest_review_request(conn, task_id)?;
        if task.status == "in_review" {
            let task_workspace = workspace::require_task_workspace(conn, task_id, requester)?;
            if let Some(existing) = existing {
                let same_reviewer = reviewer_id
                    .map(|id| id == existing.to_agent)
                    .unwrap_or(true);
                if same_reviewer && !force {
                    let candidate = verify_review_candidate(
                        conn,
                        task_id,
                        Some(&existing.to_agent),
                        requester,
                    )?;
                    if delivery == ReviewDelivery::LaunchPrompt {
                        let payload = review_delivery_payload(&existing.payload_json, delivery)?;
                        conn.execute(
                            "UPDATE messages SET status = 'ack', payload_json = ? WHERE id = ?",
                            (&payload, existing.id),
                        )?;
                    }
                    let outbox_id = message_outbox_id(conn, existing.id)?;
                    return Ok(ReviewResult {
                        task_id,
                        reviewer_id: existing.to_agent,
                        message_id: existing.id,
                        status: "in_review".into(),
                        outbox_id,
                        duplicate: true,
                        worktree_path: task_workspace.worktree_path.clone(),
                        base_commit: candidate.base_commit,
                        head_commit: candidate.head_commit,
                    });
                }
            }
            return Err(contract_error(
                "invalid_transition",
                "request_review requires implemented; return the task to implemented before another review",
                requester,
                Some(task_id),
                Some(&task.status),
                Some("in_review"),
            ));
        }
        if task.status != "implemented" {
            return Err(contract_error(
                "invalid_transition",
                "request_review requires implemented status",
                requester,
                Some(task_id),
                Some(&task.status),
                Some("in_review"),
            ));
        }
        let task_workspace = workspace::require_task_workspace(conn, task_id, requester)?;
        let head_commit = task_workspace.head_commit.clone().ok_or_else(|| {
            contract_error(
                "review_candidate_required",
                "task has no recorded implementation head",
                requester,
                Some(task_id),
                Some(&task.status),
                Some("in_review"),
            )
        })?;
        workspace::verify_head(conn, task_id, &head_commit, requester)?;
        let reviewer = find_reviewer(conn, reviewer_id, task_id, requester, &task_workspace)?;
        if let Some(previous) = existing {
            conn.execute(
                "UPDATE messages SET status = 'done' WHERE id = ? AND status IN ('pending', 'ack')",
                [previous.id],
            )?;
        }
        let text = body.map(str::to_string).unwrap_or_else(|| {
            format!(
                "Task {task_id} ({}) is implemented and ready for review (assignee: {}).",
                task.title,
                task.assignee.as_deref().unwrap_or("unknown")
            )
        });
        let thread = format!("task-{task_id}");
        let assignment_id = latest_assign_id(conn, task_id)?;
        let payload = json!({
            "worktree_path": &task_workspace.worktree_path,
            "branch": &task_workspace.branch,
            "base_commit": &task_workspace.base_commit,
            "head_commit": &head_commit,
            "delivery": delivery.as_str(),
        })
        .to_string();
        let message_id = insert_message_in_tx(
            conn,
            &NewMessage {
                thread_id: &thread,
                task_id: Some(task_id),
                from_agent: requester,
                to_agent: &reviewer,
                message_type: "review.request",
                body: &text,
                payload_json: &payload,
                status: delivery.message_status(),
                idempotency_key: None,
                origin,
                assignment_id,
            },
        )?;
        conn.execute(
            "INSERT INTO review_candidates \
             (review_message_id, task_id, reviewer_id, base_commit, head_commit, state) \
             VALUES (?, ?, ?, ?, ?, 'in_review')",
            (
                message_id,
                task_id,
                &reviewer,
                &task_workspace.base_commit,
                &head_commit,
            ),
        )?;
        set_task_status_in_tx(
            conn,
            task_id,
            "in_review",
            requester,
            origin,
            force,
            reason,
            TransitionAction::RequestReview,
        )?;
        log_event(
            conn,
            requester,
            "task.review_requested",
            Some(task_id),
            &format!("reviewer {reviewer} message {message_id}"),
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
                "delivery": delivery.as_str(),
                "worktree_path": &task_workspace.worktree_path,
                "base_commit": &task_workspace.base_commit,
                "head_commit": &head_commit,
            }),
            Some(task_id),
            Some(&thread),
            origin,
            assignment_id,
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
            duplicate: false,
            worktree_path: task_workspace.worktree_path,
            base_commit: task_workspace.base_commit,
            head_commit,
        })
    })
}
