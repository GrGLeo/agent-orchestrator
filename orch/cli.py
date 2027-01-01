import json
import sqlite3
import uuid
from contextlib import closing
from datetime import timedelta
from enum import Enum
from pathlib import Path
from typing import Optional

import typer

from .bus import send_wake
from .db import DEFAULT_LEASE_SECONDS, connect, init_db, iso, utcnow
from .herdr import HerdrClient, HerdrError
from .interactive import (
    DEFAULT_AGENTS_DIR,
    DEFAULT_PROMPTS_DIR,
    InteractiveError,
    build_initial_prompt,
    build_launch_command,
    check_templates,
    install_templates,
    spawn_agent,
    stop_agent,
)
from .recovery import requeue_expired
from .supervisor import (
    DEFAULT_WORKER_COMMAND,
    SupervisorError,
    run_supervisor,
)
from .worker import WorkerError, run_worker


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
    implemented = "implemented"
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
workspace_app = typer.Typer(help="Manage herdr workspaces", no_args_is_help=True)
supervisor_app = typer.Typer(help="Run agent supervisors", no_args_is_help=True)
worker_app = typer.Typer(help="Run workers inside workspaces", no_args_is_help=True)
mcp_app = typer.Typer(help="MCP server for vibe agents", no_args_is_help=True)
app.add_typer(agent_app, name="agent")
app.add_typer(task_app, name="task")
app.add_typer(message_app, name="message")
app.add_typer(event_app, name="event")
app.add_typer(workspace_app, name="workspace")
app.add_typer(supervisor_app, name="supervisor")
app.add_typer(worker_app, name="worker")
app.add_typer(mcp_app, name="mcp")


def fail(message):
    typer.echo(f"error: {message}", err=True)
    raise typer.Exit(1)


def get_db(ctx: typer.Context) -> str:
    return ctx.obj["db"]


def get_conn(ctx: typer.Context) -> sqlite3.Connection:
    db = get_db(ctx)
    if not Path(db).exists():
        fail(f"database '{db}' does not exist; run 'orch --db {db} init' first")
    init_db(db)  # idempotent: creates the schema or migrates an existing db
    return connect(db)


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


def upsert_workspace(conn, agent_id, workspace_id, tab_id, pane_id, cwd):
    conn.execute(
        "INSERT INTO workspaces (agent_id, workspace_id, tab_id, pane_id, cwd)"
        " VALUES (?, ?, ?, ?, ?)"
        " ON CONFLICT(agent_id) DO UPDATE SET"
        " workspace_id = excluded.workspace_id, tab_id = excluded.tab_id,"
        " pane_id = excluded.pane_id, cwd = excluded.cwd",
        (agent_id, workspace_id, tab_id, pane_id, cwd),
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
    send_wake(get_db(ctx), "cli:task.create")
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
        requeue_expired(conn)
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
    send_wake(get_db(ctx), "cli:task.claim")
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
    send_wake(get_db(ctx), "cli:message.send")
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
    send_wake(get_db(ctx), "cli:message.ack")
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


@task_app.command("requeue")
def requeue_tasks(ctx: typer.Context):
    """Requeue tasks whose lease expired (e.g. crashed workers)."""
    with closing(get_conn(ctx)) as conn, conn:
        task_ids = requeue_expired(conn)
    send_wake(get_db(ctx), "cli:task.requeue")
    if task_ids:
        typer.echo(f"requeued tasks: {task_ids}")
    else:
        typer.echo("no expired tasks")


@workspace_app.command("create")
def workspace_create(
    ctx: typer.Context,
    agent: str = typer.Option(..., "--agent", help="Agent that owns the workspace"),
    cwd: Path = typer.Option(..., "--cwd", help="Project directory for the workspace"),
    label: Optional[str] = typer.Option(None, "--label"),
    env: Optional[list[str]] = typer.Option(None, "--env", help="KEY=VALUE, repeatable"),
    herdr_binary: str = typer.Option("herdr", "--herdr-binary"),
):
    """Create a herdr workspace for an agent and remember its pane."""
    env_dict = {}
    for item in env or []:
        if "=" not in item:
            fail(f"invalid --env '{item}'; expected KEY=VALUE")
        key, value = item.split("=", 1)
        env_dict[key] = value
    try:
        ids = HerdrClient(herdr_binary).workspace_create(
            str(cwd), label=label, env=env_dict
        )
    except HerdrError as e:
        fail(str(e))
    with closing(get_conn(ctx)) as conn, conn:
        require_agent(conn, agent)
        conn.execute(
            "INSERT INTO workspaces (agent_id, workspace_id, tab_id, pane_id, cwd)"
            " VALUES (?, ?, ?, ?, ?)"
            " ON CONFLICT(agent_id) DO UPDATE SET"
            " workspace_id = excluded.workspace_id, tab_id = excluded.tab_id,"
            " pane_id = excluded.pane_id, cwd = excluded.cwd",
            (agent, ids["workspace_id"], ids["tab_id"], ids["pane_id"], str(cwd)),
        )
        log_event(conn, agent, "workspace.created", detail=ids["workspace_id"])
    send_wake(get_db(ctx), "cli:workspace.create")
    typer.echo(
        f"workspace {ids['workspace_id']} registered for '{agent}'"
        f" (pane {ids['pane_id']}, cwd {cwd})"
    )


@supervisor_app.command("run")
def supervisor_run(
    ctx: typer.Context,
    agent: str = typer.Option(..., "--agent"),
    poll_interval: float = typer.Option(5.0, "--poll-interval"),
    once: bool = typer.Option(False, "--once", help="Run one iteration and exit"),
    herdr_binary: str = typer.Option("herdr", "--herdr-binary"),
    worker_command: str = typer.Option(
        DEFAULT_WORKER_COMMAND, "--worker-command",
        help="Template with {python} {db} {agent} {message} placeholders",
    ),
    lease: int = typer.Option(DEFAULT_LEASE_SECONDS, "--lease"),
):
    """Run the supervisor loop: heartbeat + launch workers in the herdr pane."""
    try:
        launched = run_supervisor(
            get_db(ctx), agent,
            herdr_binary=herdr_binary,
            poll_interval=poll_interval,
            once=once,
            worker_command=worker_command,
            lease_seconds=lease,
        )
    except (SupervisorError, HerdrError) as e:
        fail(str(e))
    if once:
        typer.echo(f"launched: {launched}" if launched else "nothing to launch")


@worker_app.command("run")
def worker_run(
    ctx: typer.Context,
    agent: str = typer.Option(..., "--agent"),
    message: int = typer.Option(..., "--message", help="Assign message id to execute"),
    vibe_binary: str = typer.Option("vibe", "--vibe-binary"),
    lease: int = typer.Option(DEFAULT_LEASE_SECONDS, "--lease"),
    heartbeat_interval: float = typer.Option(10.0, "--heartbeat-interval"),
    max_turns: Optional[int] = typer.Option(None, "--max-turns"),
    auto_approve: bool = typer.Option(
        False, "--auto-approve",
        help="Run vibe with --auto-approve (no tool approval prompts)",
    ),
):
    """Execute an assign message with vibe (runs inside the workspace pane)."""
    try:
        result = run_worker(
            get_db(ctx), agent, message,
            vibe_binary=vibe_binary,
            lease_seconds=lease,
            heartbeat_interval=heartbeat_interval,
            max_turns=max_turns,
            auto_approve=auto_approve,
        )
    except WorkerError as e:
        fail(str(e))
    send_wake(get_db(ctx), "cli:worker.run")
    typer.echo(
        f"worker finished: result {result['result_id']},"
        f" exit {result['exit_code']}, task {result['status']}"
    )


@agent_app.command("install-templates")
def agent_install_templates(
    agents_dir: Path = typer.Option(DEFAULT_AGENTS_DIR, "--agents-dir"),
    prompts_dir: Path = typer.Option(DEFAULT_PROMPTS_DIR, "--prompts-dir"),
    force: bool = typer.Option(False, "--force", help="Overwrite existing files"),
    auto_approve: bool = typer.Option(
        False, "--auto-approve",
        help="Add bypass_tool_permissions=true to role TOMLs (agents run tools without asking)",
    ),
):
    """Install vibe role templates into ~/.vibe/agents and ~/.vibe/prompts."""
    for line in install_templates(agents_dir, prompts_dir, force, auto_approve):
        typer.echo(line)


@agent_app.command("stop")
def agent_stop(
    ctx: typer.Context,
    agent: str = typer.Option(..., "--agent"),
    force: bool = typer.Option(
        False, "--force", help="Stop despite active tasks and requeue them",
    ),
    herdr_binary: str = typer.Option("herdr", "--herdr-binary"),
):
    """Close an agent's tab and mark it stopped (respawnable later)."""
    try:
        result = stop_agent(get_db(ctx), agent, herdr_binary, force)
    except (InteractiveError, HerdrError) as e:
        fail(str(e))
    send_wake(get_db(ctx), "cli:agent.stop")
    typer.echo(
        f"agent '{agent}' stopped (tab {result['tab_id']} closed)"
        + (f"; requeued tasks {result['requeued_tasks']}"
           if result["requeued_tasks"] else "")
    )


@agent_app.command("list")
def agent_list(ctx: typer.Context):
    """List registered agents and their tabs."""
    with closing(get_conn(ctx)) as conn:
        rows = conn.execute(
            "SELECT a.id, a.role, a.status, w.tab_id, w.pane_id"
            " FROM agents a LEFT JOIN workspaces w ON w.agent_id = a.id"
            " ORDER BY a.id"
        ).fetchall()
    if not rows:
        typer.echo("no agents")
        return
    for r in rows:
        typer.echo(
            f"{r['id']:<20} {r['role']:<12} {r['status']:<10}"
            f" tab={r['tab_id'] or '-'} pane={r['pane_id'] or '-'}"
        )


@task_app.command("set-status")
def task_set_status(
    ctx: typer.Context,
    id: int = typer.Option(..., "--id"),
    status: TaskStatus = typer.Option(..., "--status"),
    actor: str = typer.Option("orchestrator", "--actor"),
):
    """Set a task status (used by interactive agents)."""
    with closing(get_conn(ctx)) as conn, conn:
        row = conn.execute(
            "UPDATE tasks SET status = ? WHERE id = ? RETURNING id",
            (status.value, id),
        ).fetchone()
        if row is None:
            fail(f"task {id} not found")
        log_event(conn, actor, "task.status_changed", id, status.value)
    send_wake(get_db(ctx), "cli:task.set-status")
    typer.echo(f"task {id} -> {status.value}")


@app.command()
def up(
    ctx: typer.Context,
    cwd: Path = typer.Option(Path.cwd(), "--cwd", help="Project directory for the workspace"),
    label: str = typer.Option("orchestrator", "--label"),
    focus: bool = typer.Option(False, "--focus", help="Focus the new workspace"),
    auto_approve: bool = typer.Option(
        False, "--auto-approve",
        help="Launch vibe with --auto-approve (no tool approval prompts)",
    ),
    herdr_binary: str = typer.Option("herdr", "--herdr-binary"),
    vibe_binary: str = typer.Option("vibe", "--vibe-binary"),
    bin_dir: Optional[Path] = typer.Option(None, "--bin-dir", help="Directory containing the orch CLI"),
    agents_dir: Path = typer.Option(DEFAULT_AGENTS_DIR, "--agents-dir"),
    prompts_dir: Path = typer.Option(DEFAULT_PROMPTS_DIR, "--prompts-dir"),
):
    """Create the herdr workspace and start the interactive orchestrator TUI."""
    try:
        check_templates(agents_dir, prompts_dir, ["orchestrator"])
    except InteractiveError as e:
        fail(str(e))
    init_db(get_db(ctx))
    client = HerdrClient(herdr_binary)
    conn = get_conn(ctx)
    try:
        with conn:
            conn.execute(
                "INSERT OR IGNORE INTO agents (id, role, last_heartbeat)"
                " VALUES ('orchestrator', 'orchestrator', ?)",
                (iso(utcnow()),),
            )
        try:
            ids = client.workspace_create(str(cwd), label=label, focus=focus)
        except HerdrError as e:
            fail(str(e))
        with conn:
            upsert_workspace(conn, "orchestrator", ids["workspace_id"],
                             ids["tab_id"], ids["pane_id"], str(cwd))
            log_event(conn, "orchestrator", "workspace.created",
                      detail=ids["workspace_id"])
        command = build_launch_command(
            get_db(ctx), "orchestrator", "orchestrator", cwd,
            build_initial_prompt("orchestrator", "orchestrator"),
            vibe_binary=vibe_binary, bin_dir=bin_dir,
            auto_approve=auto_approve,
        )
        try:
            client.pane_run(ids["pane_id"], command)
        except HerdrError as e:
            fail(str(e))
    finally:
        conn.close()
    send_wake(get_db(ctx), "cli:up")
    typer.echo(
        f"workspace {ids['workspace_id']} ready; orchestrator starting"
        f" in pane {ids['pane_id']}"
    )
    typer.echo("Attach to it with: herdr")


@app.command()
def spawn(
    ctx: typer.Context,
    agent: str = typer.Option(..., "--agent", help="New agent id"),
    role: Role = typer.Option(..., "--role"),
    task: Optional[int] = typer.Option(None, "--task", help="Task to assign on spawn"),
    prompt: Optional[str] = typer.Option(None, "--prompt", help="Ticket text; creates a task if --task is omitted"),
    label: Optional[str] = typer.Option(None, "--label", help="Tab label (default: agent id)"),
    cwd: Optional[Path] = typer.Option(None, "--cwd", help="cwd for the new tab (default: orchestrator cwd)"),
    focus: bool = typer.Option(False, "--focus", help="Focus the new tab"),
    auto_approve: bool = typer.Option(
        False, "--auto-approve",
        help="Launch vibe with --auto-approve (no tool approval prompts)",
    ),
    herdr_binary: str = typer.Option("herdr", "--herdr-binary"),
    vibe_binary: str = typer.Option("vibe", "--vibe-binary"),
    bin_dir: Optional[Path] = typer.Option(None, "--bin-dir"),
    agents_dir: Path = typer.Option(DEFAULT_AGENTS_DIR, "--agents-dir"),
    prompts_dir: Path = typer.Option(DEFAULT_PROMPTS_DIR, "--prompts-dir"),
):
    """Open a new tab and start an interactive vibe agent for a role."""
    try:
        result = spawn_agent(
            get_db(ctx), agent, role.value, task_id=task, prompt=prompt,
            cwd=cwd, focus=focus, label=label, auto_approve=auto_approve,
            herdr_binary=herdr_binary, vibe_binary=vibe_binary,
            bin_dir=bin_dir, agents_dir=agents_dir, prompts_dir=prompts_dir,
        )
    except (InteractiveError, HerdrError) as e:
        fail(str(e))
    send_wake(get_db(ctx), "cli:spawn")
    typer.echo(
        f"agent '{result['agent_id']}' ({result['role']}) started in tab"
        f" {result['tab_id']} (pane {result['pane_id']})"
        + (f" with task {result['task_id']}" if result["task_id"] is not None else "")
    )


@task_app.command("request-review")
def task_request_review(
    ctx: typer.Context,
    id: int = typer.Option(..., "--id"),
    reviewer: Optional[str] = typer.Option(None, "--reviewer"),
    body: Optional[str] = typer.Option(None, "--body"),
):
    """Mark a task in_review and send a review.request to a reviewer."""
    from .review import ReviewError, request_review

    conn = get_conn(ctx)
    try:
        with conn:
            result = request_review(conn, id, reviewer_id=reviewer, body=body)
    except ReviewError as e:
        fail(str(e))
    finally:
        conn.close()
    send_wake(get_db(ctx), "cli:task.request-review")
    typer.echo(
        f"task {id} -> in_review; review requested from"
        f" {result['reviewer_id']} (message {result['message_id']})"
    )


@mcp_app.command("serve")
def mcp_serve():
    """Run the MCP server over stdio (used by vibe's [[mcp_servers]])."""
    from .mcp_server import main as mcp_main

    mcp_main()


@mcp_app.command("install")
def mcp_install(
    ctx: typer.Context,
    config_file: Path = typer.Option(
        Path.home() / ".vibe" / "config.toml", "--config-file",
        help="vibe config file to update",
    ),
    bin_dir: Optional[Path] = typer.Option(None, "--bin-dir"),
):
    """Register the agent-orchestrator MCP server in vibe's config.toml."""
    from .mcp_server import install_mcp_config

    try:
        block, notes = install_mcp_config(config_file, get_db(ctx), bin_dir)
    except ValueError as e:
        fail(str(e))
    for note in notes:
        typer.echo(f"note: {note}")
    typer.echo(f"wrote MCP config to {config_file}:\n{block}")
    typer.echo("Restart vibe to load the agent-orchestrator MCP tools.")


@app.command()
def watch(
    ctx: typer.Context,
    interval: float = typer.Option(5.0, "--interval"),
    once: bool = typer.Option(False, "--once", help="Run one iteration and exit"),
    herdr_binary: str = typer.Option("herdr", "--herdr-binary"),
    agents: Optional[str] = typer.Option(
        None, "--agents", help="Comma-separated agent ids to watch (default: all with panes)",
    ),
    no_nudge_orchestrator: bool = typer.Option(
        False, "--no-nudge-orchestrator",
        help="Heartbeat the orchestrator pane but don't nudge it",
    ),
    auto_review: bool = typer.Option(
        False, "--auto-review",
        help="Automatically send implemented tasks to a reviewer (in_review + review.request)",
    ),
    bus_sock: Optional[str] = typer.Option(
        None, "--bus-sock",
        help="Unix socket for JSON wakeups (default: ORCH_BUS_SOCK or ~/.orch/bus-<db>.sock)",
    ),
    no_bus: bool = typer.Option(
        False, "--no-bus", help="Disable socket wakeups; poll the outbox only",
    ),
):
    """Autopilot: JSON outbox/socket wakeups plus fallback polling."""
    import json as jsonlib

    from .watch import WatchError, run_watch

    agent_ids = [a.strip() for a in agents.split(",") if a.strip()] if agents else None
    try:
        result = run_watch(
            get_db(ctx), interval=interval, once=once,
            herdr_binary=herdr_binary, only_agent_ids=agent_ids,
            nudge_orchestrator=not no_nudge_orchestrator,
            auto_review=auto_review,
            bus_sock=bus_sock,
            use_bus=not no_bus,
        )
    except WatchError as e:
        fail(str(e))
    if once:
        typer.echo(jsonlib.dumps(result))
