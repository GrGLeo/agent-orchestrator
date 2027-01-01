use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use serde_json::json;

use crate::agents::{shell_quote, supports_approval_policy};
use crate::core::{ensure_agent_capacity, insert_message_in_tx, set_task_status_in_tx, NewMessage};
use crate::db::{
    connect, log_event, now, now_plus, transaction, transaction_immediate, workspace_by_agent,
};
use crate::herdr::HerdrClient;
use crate::model::{Message, Task};
use crate::workflow::{self, TransitionAction};
use crate::workspace;

pub const RESULT_BODY_LIMIT: usize = 4000;
pub const DEFAULT_WORKER_COMMAND: &str =
    "{orch} --db {db} worker run --agent {agent} --message {message}";

pub fn heartbeat(
    conn: &Connection,
    agent_id: &str,
    task_id: Option<i64>,
    lease_seconds: i64,
    status: &str,
) -> Result<()> {
    transaction(conn, || {
        conn.execute(
            "UPDATE agents SET last_heartbeat = ?, status = ? WHERE id = ?",
            (now(), status, agent_id),
        )?;
        if let Some(task_id) = task_id {
            conn.execute(
                "UPDATE tasks SET lease_expires = ? WHERE id = ?",
                (now_plus(lease_seconds), task_id),
            )?;
        }
        Ok(())
    })
}

pub fn build_prompt(task: &Task, message: &Message) -> String {
    let mut parts = vec![
        format!("Task: {}", task.title),
        String::new(),
        if task.spec.is_empty() {
            "No spec provided.".into()
        } else {
            task.spec.clone()
        },
        String::new(),
    ];
    if !message.body.is_empty() {
        parts.extend(["Request:".into(), message.body.clone(), String::new()]);
    }
    parts.extend([
        "Implement the task in the current task worktree.".into(),
        "Commit all intended changes on the task branch and leave the worktree clean. Do not push."
            .into(),
        "When done, summarize the changes you made and any open questions.".into(),
    ]);
    parts.join("\n")
}

#[derive(Debug, Serialize)]
pub struct WorkerResult {
    pub result_id: i64,
    pub exit_code: i32,
    pub status: String,
    pub log: String,
}

#[allow(clippy::too_many_arguments)]
pub fn run_worker(
    db_path: &Path,
    agent_id: &str,
    message_id: i64,
    vibe_binary: &str,
    lease_seconds: i64,
    heartbeat_interval: f64,
    max_turns: Option<u32>,
    auto_approve: bool,
) -> Result<WorkerResult> {
    let conn = connect(db_path)?;
    let message = conn
        .query_row(
            "SELECT * FROM messages WHERE id = ?",
            [message_id],
            Message::from_row,
        )
        .optional()?
        .ok_or_else(|| anyhow::anyhow!("message {message_id} not found"))?;
    if message.to_agent != agent_id {
        bail!(
            "message {message_id} is addressed to '{}', not '{agent_id}'",
            message.to_agent
        );
    }
    if message.message_type != "assign" {
        bail!(
            "message {message_id} has type '{}'; workers only execute 'assign' messages",
            message.message_type
        );
    }
    let task_id = message
        .task_id
        .ok_or_else(|| anyhow::anyhow!("message {message_id} has no task"))?;
    let task = conn
        .query_row(
            "SELECT * FROM tasks WHERE id = ?",
            [task_id],
            Task::from_row,
        )
        .optional()?
        .ok_or_else(|| anyhow::anyhow!("task {task_id} not found"))?;
    let task_workspace = workspace::require_task_workspace(&conn, task_id, agent_id)?;
    let cwd = PathBuf::from(&task_workspace.worktree_path);
    heartbeat(&conn, agent_id, Some(task_id), lease_seconds, "busy")?;

    let log_dir = cwd
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("task-{task_id}-logs"));
    fs::create_dir_all(&log_dir)?;
    let log_path = log_dir.join(format!("task-{task_id}-message-{message_id}.log"));
    let prompt = build_prompt(&task, &message);
    let mut command = Command::new(vibe_binary);
    command
        .arg("-p")
        .arg(&prompt)
        .arg("--workdir")
        .arg(&cwd)
        .arg("--trust")
        .arg("--output")
        .arg("json")
        .current_dir(&cwd);
    if auto_approve {
        command.arg("--auto-approve");
    } else if supports_approval_policy(vibe_binary) {
        command.arg("--approval-policy").arg("accept-edits");
    }
    if let Some(max_turns) = max_turns {
        command.arg("--max-turns").arg(max_turns.to_string());
    }
    let log_file = File::create(&log_path)?;
    let error_file = log_file.try_clone()?;
    let mut child = command
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(error_file))
        .spawn()
        .with_context(|| format!("could not start vibe binary '{vibe_binary}'"))?;
    let exit_code = loop {
        if let Some(status) = child.try_wait()? {
            break status.code().unwrap_or(-1);
        }
        thread::sleep(Duration::from_secs_f64(heartbeat_interval.max(0.05)));
        heartbeat(&conn, agent_id, Some(task_id), lease_seconds, "busy")?;
    };

    let bytes = fs::read(&log_path)?;
    let text = String::from_utf8_lossy(&bytes);
    let body = text
        .chars()
        .rev()
        .take(RESULT_BODY_LIMIT)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<String>();
    let status = if exit_code == 0 {
        "implemented"
    } else {
        "blocked"
    };
    let result_id = transaction_immediate(&conn, || {
        set_task_status_in_tx(
            &conn,
            task_id,
            status,
            agent_id,
            workflow::origin::WORKER,
            false,
            None,
            TransitionAction::SetStatus,
        )?;
        let payload =
            json!({"exit_code": exit_code, "log": log_path.to_string_lossy()}).to_string();
        let result_id = insert_message_in_tx(
            &conn,
            &NewMessage {
                thread_id: &message.thread_id,
                task_id: Some(task_id),
                from_agent: agent_id,
                to_agent: &message.from_agent,
                message_type: "result",
                body: &body,
                payload_json: &payload,
                status: "pending",
                idempotency_key: None,
                origin: workflow::origin::WORKER,
                assignment_id: Some(message_id),
            },
        )?;
        conn.execute(
            "UPDATE messages SET status = 'done' WHERE id = ?",
            [message_id],
        )?;
        conn.execute(
            "INSERT INTO artifacts (task_id, kind, ref, created_by) VALUES (?, 'result', ?, ?)",
            (task_id, log_path.to_string_lossy(), agent_id),
        )?;
        log_event(
            &conn,
            agent_id,
            "worker.finished",
            Some(task_id),
            &format!("message {message_id} -> result {result_id}, exit {exit_code}, task {status}"),
        )?;
        Ok(result_id)
    })?;
    heartbeat(&conn, agent_id, None, lease_seconds, "idle")?;
    Ok(WorkerResult {
        result_id,
        exit_code,
        status: status.into(),
        log: log_path.to_string_lossy().into_owned(),
    })
}

pub fn supervisor_tick(
    db_path: &Path,
    agent_id: &str,
    client: &HerdrClient,
    worker_command: &str,
    lease_seconds: i64,
) -> Result<Vec<i64>> {
    let conn = connect(db_path)?;
    transaction(&conn, || {
        let exists = conn
            .query_row("SELECT 1 FROM agents WHERE id = ?", [agent_id], |row| {
                row.get::<_, i64>(0)
            })
            .optional()?
            .is_some();
        if !exists {
            bail!("unknown agent '{agent_id}'");
        }
        conn.execute(
            "UPDATE agents SET last_heartbeat = ?, status = 'idle' WHERE id = ?",
            (now(), agent_id),
        )?;
        Ok(())
    })?;
    let mut statement = conn.prepare(
        "SELECT * FROM messages WHERE to_agent = ? AND type = 'assign' \
         AND status = 'pending' ORDER BY id LIMIT 1",
    )?;
    let pending = statement
        .query_map([agent_id], Message::from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut launched = Vec::new();
    for message in pending {
        let workspace = workspace_by_agent(&conn, agent_id)?.ok_or_else(|| {
            anyhow::anyhow!(
                "no workspace for agent '{agent_id}'; run 'orch workspace create' first"
            )
        })?;
        let task_id = message.task_id.unwrap_or(0);
        let task_workspace = workspace::require_task_workspace(&conn, task_id, agent_id)?;
        let claimed = transaction_immediate(&conn, || {
            ensure_agent_capacity(&conn, agent_id, task_id, "orchestrator")?;
            let claimed = conn
                .query_row(
                    "UPDATE messages SET status = 'ack' WHERE id = ? AND status = 'pending' RETURNING id",
                    [message.id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?;
            if claimed.is_some() {
                set_task_status_in_tx(
                    &conn,
                    task_id,
                    "in_progress",
                    agent_id,
                    workflow::origin::SUPERVISOR,
                    false,
                    None,
                    TransitionAction::SetStatus,
                )?;
                conn.execute(
                    "UPDATE tasks SET lease_expires = ? WHERE id = ?",
                    (now_plus(lease_seconds), task_id),
                )?;
            }
            Ok(claimed)
        })?;
        if claimed.is_none() {
            continue;
        }
        let executable = std::env::current_exe()?;
        let command = worker_command
            .replace("{orch}", &shell_quote(&executable.to_string_lossy()))
            .replace("{python}", &shell_quote(&executable.to_string_lossy()))
            .replace("{db}", &shell_quote(&db_path.to_string_lossy()))
            .replace("{agent}", &shell_quote(agent_id))
            .replace("{message}", &message.id.to_string());
        if let Err(error) = client.pane_run(&workspace.pane_id, &command) {
            transaction(&conn, || {
                log_event(
                    &conn,
                    agent_id,
                    "supervisor.launch_failed",
                    Some(task_id),
                    &format!("{error}; lease recovery will requeue if worker is dead"),
                )?;
                Ok(())
            })?;
            continue;
        }
        transaction(&conn, || {
            log_event(
                &conn,
                agent_id,
                "supervisor.launched",
                Some(task_id),
                &format!(
                    "message {} in pane {} (worktree {})",
                    message.id, workspace.pane_id, task_workspace.worktree_path
                ),
            )?;
            Ok(())
        })?;
        launched.push(message.id);
    }
    Ok(launched)
}

pub fn run_supervisor(
    db_path: &Path,
    agent_id: &str,
    herdr_binary: &str,
    poll_interval: f64,
    once: bool,
    worker_command: &str,
    lease_seconds: i64,
) -> Result<Vec<i64>> {
    let client = HerdrClient::new(herdr_binary);
    loop {
        let launched = supervisor_tick(db_path, agent_id, &client, worker_command, lease_seconds)?;
        if once {
            return Ok(launched);
        }
        if !launched.is_empty() {
            println!("launched workers for messages: {launched:?}");
        }
        thread::sleep(Duration::from_secs_f64(poll_interval.max(0.05)));
    }
}
