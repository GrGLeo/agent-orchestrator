import json
import sqlite3
import uuid
from contextlib import closing
from datetime import timedelta
from enum import Enum
from pathlib import Path
from typing import Optional

import typer

from .db import DEFAULT_LEASE_SECONDS, connect, init_db, iso, utcnow


class Role(str, Enum):
    orchestrator = "orchestrator"
    developer = "developer"
    reviewer = "reviewer"
    architect = "architect"


class MessageType(str, Enum):
    assign = "assign"
    result = "result"
    question = "question"
    answer = "answer"
    review_request = "review.request"
    review_verdict = "review.verdict"
    escalate = "escalate"


class TaskStatus(str, Enum):
    open = "open"
    assigned = "assigned"
    in_progress = "in_progress"
    in_review = "in_review"
    done = "done"
    blocked = "blocked"


app = typer.Typer(
    help="SQLite-backed message-passing CLI for multi-agent orchestration.",
    no_args_is_help=True,
)
agent_app = typer.Typer(help="Manage agents", no_args_is_help=True)
task_app = typer.Typer(help="Manage tasks", no_args_is_help=True)
message_app = typer.Typer(help="Send and receive messages", no_args_is_help=True)
event_app = typer.Typer(help="Inspect the audit log", no_args_is_help=True)
app.add_typer(agent_app, name="agent")
app.add_typer(task_app, name="task")
app.add_typer(message_app, name="message")
app.add_typer(event_app, name="event")


def fail(message):
    typer.echo(f"error: {message}", err=True)
    raise typer.Exit(1)


def get_db(ctx: typer.Context) -> str:
    return ctx.obj["db"]


def get_conn(ctx: typer.Context) -> sqlite3.Connection:
    db = get_db(ctx)
    if not Path(db).exists():
        fail(f"database '{db}' does not exist; run 'orch --db {db} init' first")
    conn = connect(db)
    try:
        conn.execute("SELECT 1 FROM agents LIMIT 1").fetchone()
    except sqlite3.OperationalError:
        conn.close()
        fail(f"database '{db}' is not initialized; run 'orch --db {db} init' first")
    return conn


def read_text_arg(inline: Optional[str], file_path: Optional[Path]) -> str:
    if file_path:
        return file_path.read_text()
    return inline or ""


def require_agent(conn, agent_id):
    row = conn.execute("SELECT * FROM agents WHERE id = ?", (agent_id,)).fetchone()
    if row is None:
        fail(f"unknown agent '{agent_id}' (register it with 'orch agent register' first)")
    return row


def log_event(conn, actor, action, task_id=None, detail=""):
    conn.execute(
        "INSERT INTO events (task_id, actor, action, detail) VALUES (?, ?, ?, ?)",
        (task_id, actor, action, detail),
    )


@app.callback()
def main(
    ctx: typer.Context,
    db: str = typer.Option(
        "orchestrator.db",
        "--db",
        envvar="ORCH_DB",
        help="SQLite database path (default: $ORCH_DB or ./orchestrator.db)",
    ),
):
    ctx.ensure_object(dict)
    ctx.obj["db"] = db


@app.command()
def init(ctx: typer.Context):
    """Initialize the database schema."""
    init_db(get_db(ctx))
    typer.echo(f"initialized {get_db(ctx)}")


@agent_app.command()
def register(
    ctx: typer.Context,
    id: str = typer.Option(..., "--id", help="Unique agent id"),
    role: Role = typer.Option(..., "--role", help="Agent role"),
    workspace: Optional[str] = typer.Option(None, "--workspace"),
    pid: Optional[int] = typer.Option(None, "--pid"),
):
    """Register an agent."""
    with closing(get_conn(ctx)) as conn, conn:
        try:
            conn.execute(
                "INSERT INTO agents (id, role, workspace, pid, last_heartbeat)"
                " VALUES (?, ?, ?, ?, ?)",
                (id, role.value, workspace, pid, iso(utcnow())),
            )
        except sqlite3.IntegrityError:
            fail(f"agent '{id}' is already registered")
        log_event(conn, id, "agent.registered", detail=role.value)
    typer.echo(f"registered {role.value} '{id}'")


@agent_app.command()
def heartbeat(ctx: typer.Context, id: str = typer.Option(..., "--id")):
    """Record an agent heartbeat."""
    with closing(get_conn(ctx)) as conn, conn:
        require_agent(conn, id)
        conn.execute(
            "UPDATE agents SET last_heartbeat = ? WHERE id = ?",
            (iso(utcnow()), id),
        )
        log_event(conn, id, "agent.heartbeat")
    typer.echo(f"heartbeat recorded for '{id}'")


@task_app.command()
def create(
    ctx: typer.Context,
    title: str = typer.Option(..., "--title"),
    spec: Optional[str] = typer.Option(None, "--spec", help="Task specification (inline text)"),
    spec_file: Optional[Path] = typer.Option(None, "--spec-file", help="Read the specification from a file"),
    gitlab_issue: Optional[str] = typer.Option(None, "--gitlab-issue", help="GitLab issue URL this task comes from"),
    actor: str = typer.Option("orchestrator", "--actor", help="Agent creating the task"),
):
    """Create a task."""
    spec_text = read_text_arg(spec, spec_file)
    with closing(get_conn(ctx)) as conn, conn:
        cur = conn.execute(
            "INSERT INTO tasks (gitlab_issue, title, spec) VALUES (?, ?, ?)",
            (gitlab_issue, title, spec_text),
        )
        task_id = cur.lastrowid
        log_event(conn, actor, "task.created", task_id, title)
    typer.echo(f"created task {task_id}: {title}")


@task_app.command("list")
def list_tasks(
    ctx: typer.Context,
    status: Optional[TaskStatus] = typer.Option(None, "--status"),
):
    """List tasks."""
    query = "SELECT * FROM tasks"
    params = ()
    if status:
        query += " WHERE status = ?"
        params = (status.value,)
    query += " ORDER BY id"
    with closing(get_conn(ctx)) as conn:
        rows = conn.execute(query, params).fetchall()
    if not rows:
        typer.echo("no tasks")
        return
    for r in rows:
        typer.echo(
            f"[{r['id']}] {r['status']:<12} {r['title']}"
            f" (assignee: {r['assignee'] or '-'}, lease: {r['lease_expires'] or '-'})"
        )


@task_app.command()
def claim(
    ctx: typer.Context,
    agent: str = typer.Option(..., "--agent", help="Agent claiming the task"),
    orchestrator: str = typer.Option(
        "orchestrator", "--orchestrator",
        help="Agent id that sends the assign message",
    ),
    lease: int = typer.Option(
        DEFAULT_LEASE_SECONDS, "--lease",
        help="Lease duration in seconds before the task is requeued",
    ),
):
    """Atomically claim the oldest open task."""
    conn = get_conn(ctx)
    try:
        conn.execute("BEGIN IMMEDIATE")
        require_agent(conn, agent)
        require_agent(conn, orchestrator)
        now = iso(utcnow())
        conn.execute(
            "UPDATE tasks SET status = 'open', assignee = NULL, lease_expires = NULL"
            " WHERE status = 'assigned' AND lease_expires < ?",
            (now,),
        )
        row = conn.execute(
            "SELECT * FROM tasks WHERE status = 'open' ORDER BY id LIMIT 1"
        ).fetchone()
        if row is None:
            conn.rollback()
            typer.echo("no open tasks")
            return
        lease_expires = iso(utcnow() + timedelta(seconds=lease))
        task = conn.execute(
            "UPDATE tasks SET status = 'assigned', assignee = ?, lease_expires = ?"
            " WHERE id = ? AND status = 'open' RETURNING *",
            (agent, lease_expires, row["id"]),
        ).fetchone()
        if task is None:
            conn.rollback()
            fail("lost a claim race; retry")
        conn.execute(
            "INSERT INTO messages (thread_id, task_id, from_agent, to_agent, type, body)"
            " VALUES (?, ?, ?, ?, 'assign', ?)",
            (
                f"task-{task['id']}",
                task["id"],
                orchestrator,
                agent,
                task["spec"] or task["title"],
            ),
        )
        log_event(conn, agent, "task.claimed", task["id"], task["title"])
        conn.commit()
    finally:
        conn.close()
    typer.echo(f"claimed task {task['id']}: {task['title']} (lease {lease}s)")


@message_app.command()
def send(
    ctx: typer.Context,
    from_agent: str = typer.Option(..., "--from"),
    to: str = typer.Option(..., "--to"),
    type: MessageType = typer.Option(..., "--type"),
    task: Optional[int] = typer.Option(None, "--task", help="Related task id"),
    thread: Optional[str] = typer.Option(None, "--thread", help="Thread id (default: task-<id> or a random id)"),
    body: Optional[str] = typer.Option(None, "--body", help="Message body (inline text)"),
    body_file: Optional[Path] = typer.Option(None, "--body-file", help="Read the message body from a file"),
    payload: Optional[str] = typer.Option(None, "--payload", help="JSON payload string"),
    idempotency_key: Optional[str] = typer.Option(None, "--idempotency-key", help="Deduplicate retries with this key"),
):
    """Send a message to an agent."""
    body_text = read_text_arg(body, body_file)
    payload_text = payload or "{}"
    try:
        json.loads(payload_text)
    except json.JSONDecodeError as e:
        fail(f"invalid --payload JSON: {e}")
    thread_id = thread or (f"task-{task}" if task else uuid.uuid4().hex)
    with closing(get_conn(ctx)) as conn, conn:
        require_agent(conn, from_agent)
        require_agent(conn, to)
        if idempotency_key:
            existing = conn.execute(
                "SELECT id FROM messages WHERE idempotency_key = ?",
                (idempotency_key,),
            ).fetchone()
            if existing:
                typer.echo(
                    f"duplicate suppressed: message {existing['id']}"
                    f" already exists for key '{idempotency_key}'"
                )
                return
        try:
            cur = conn.execute(
                "INSERT INTO messages (thread_id, task_id, from_agent, to_agent,"
                " type, body, payload_json, idempotency_key)"
                " VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    thread_id,
                    task,
                    from_agent,
                    to,
                    type.value,
                    body_text,
                    payload_text,
                    idempotency_key,
                ),
            )
        except sqlite3.IntegrityError as e:
            fail(f"could not send message: {e}")
        log_event(
            conn, from_agent, "message.sent", task,
            f"{type.value} -> {to} (message {cur.lastrowid})",
        )
    typer.echo(f"sent message {cur.lastrowid} ({type.value}) to '{to}' on thread {thread_id}")


@message_app.command()
def inbox(
    ctx: typer.Context,
    agent: str = typer.Option(..., "--agent"),
    show_all: bool = typer.Option(False, "--all", help="Include acked/done messages"),
):
    """List messages sent to an agent."""
    query = "SELECT * FROM messages WHERE to_agent = ?"
    if not show_all:
        query += " AND status = 'pending'"
    query += " ORDER BY id"
    with closing(get_conn(ctx)) as conn:
        rows = conn.execute(query, (agent,)).fetchall()
    if not rows:
        typer.echo("inbox empty")
        return
    for r in rows:
        typer.echo(
            f"[{r['id']}] {r['status']} {r['type']}"
            f" {r['from_agent']} -> {r['to_agent']}"
            f" (task {r['task_id'] or '-'}, thread {r['thread_id']})"
        )
        if r["body"]:
            typer.echo(f"    {r['body']}")


@message_app.command()
def ack(
    ctx: typer.Context,
    id: int = typer.Option(..., "--id"),
    done: bool = typer.Option(False, "--done", help="Mark as done instead of just acknowledged"),
):
    """Acknowledge a message."""
    status = "done" if done else "ack"
    with closing(get_conn(ctx)) as conn, conn:
        row = conn.execute(
            "UPDATE messages SET status = ? WHERE id = ? RETURNING *",
            (status, id),
        ).fetchone()
        if row is None:
            fail(f"message {id} not found")
        log_event(
            conn, row["to_agent"], f"message.{status}", row["task_id"],
            f"message {id} ({row['type']})",
        )
    typer.echo(f"message {id} marked {status}")


@event_app.command("list")
def list_events(
    ctx: typer.Context,
    task: Optional[int] = typer.Option(None, "--task", help="Filter by task id"),
):
    """List events."""
    query = "SELECT * FROM events"
    params = ()
    if task:
        query += " WHERE task_id = ?"
        params = (task,)
    query += " ORDER BY id"
    with closing(get_conn(ctx)) as conn:
        rows = conn.execute(query, params).fetchall()
    if not rows:
        typer.echo("no events")
        return
    for r in rows:
        typer.echo(
            f"[{r['id']}] {r['created_at']} {r['actor']} {r['action']}"
            f" (task {r['task_id'] or '-'}) {r['detail']}"
        )
