import shlex
from datetime import datetime, timezone
from pathlib import Path

from .db import connect, init_db, iso
from .herdr import HerdrClient, HerdrError

TEMPLATES_DIR = Path(__file__).with_name("templates")
ROLES = ("orchestrator", "developer", "reviewer", "architect")
DEFAULT_AGENTS_DIR = Path.home() / ".vibe" / "agents"
DEFAULT_PROMPTS_DIR = Path.home() / ".vibe" / "prompts"


class InteractiveError(RuntimeError):
    pass


def _with_auto_approve(content: str) -> str:
    """Add a root-level key before the first TOML table header."""
    lines = content.splitlines()
    for index, line in enumerate(lines):
        if line.startswith("["):
            lines.insert(
                index,
                "bypass_tool_permissions = true"
                "  # added by install-templates --auto-approve",
            )
            return "\n".join(lines) + "\n"
    return content + (
        "\nbypass_tool_permissions = true"
        "  # added by install-templates --auto-approve\n"
    )


def install_templates(agents_dir: Path, prompts_dir: Path, force: bool = False,
                      auto_approve: bool = False) -> list[str]:
    """Copy role agent TOMLs and prompt Markdown files into vibe's dirs."""
    installed = []
    for role in ROLES:
        for src, dst_dir, suffix in (
            (TEMPLATES_DIR / "agents" / f"{role}.toml", agents_dir, ".toml"),
            (TEMPLATES_DIR / "prompts" / f"{role}.md", prompts_dir, ".md"),
        ):
            dst_dir.mkdir(parents=True, exist_ok=True)
            dst = dst_dir / f"{role}{suffix}"
            if dst.exists() and not force:
                installed.append(f"skipped {dst} (exists; use --force to overwrite)")
                continue
            content = src.read_text()
            if auto_approve and suffix == ".toml":
                content = _with_auto_approve(content)
            dst.write_text(content)
            installed.append(f"installed {dst}")
    return installed


def check_templates(agents_dir: Path, prompts_dir: Path, roles) -> None:
    missing = [
        str(dir_ / f"{role}{suffix}")
        for role in roles
        for dir_, suffix in ((agents_dir, ".toml"), (prompts_dir, ".md"))
        if not (dir_ / f"{role}{suffix}").is_file()
    ]
    if missing:
        raise InteractiveError(
            "missing vibe role templates: " + ", ".join(missing)
            + "; run 'orch agent install-templates' first"
        )


def default_bin_dir() -> Path:
    return Path(__file__).resolve().parent.parent / ".venv" / "bin"


def build_launch_command(db_path, agent_id, role, cwd, initial_prompt,
                         vibe_binary="vibe", bin_dir=None,
                         auto_approve=False) -> str:
    """Shell command that starts an interactive vibe TUI in a herdr pane.

    The pane shell gets ORCH_DB and the orch CLI on PATH so the agent can
    coordinate through SQLite from inside vibe. auto_approve adds vibe's
    --auto-approve flag (all tool calls approved without prompting).
    """
    bin_dir = Path(bin_dir) if bin_dir else default_bin_dir()
    db_path = str(Path(db_path).resolve())
    env = (
        f"export ORCH_DB={shlex.quote(db_path)}; "
        f"export PATH={shlex.quote(str(bin_dir))}:$PATH; "
    )
    vibe = (
        f"{shlex.quote(vibe_binary)} --agent {shlex.quote(role)}"
        f" --workdir {shlex.quote(str(cwd))} --trust"
        + (" --auto-approve" if auto_approve else "")
        + f" {shlex.quote(initial_prompt)}"
    )
    return env + vibe


def build_initial_prompt(agent_id, role, task_id=None, task_title=None,
                         task_body=None) -> str:
    """Initial vibe prompt. A spawned task is delivered HERE, once: the
    assign message is recorded as already delivered (ack), so neither the
    inbox nor the watcher repeats the notification."""
    if task_id is None:
        return (
            f"You are '{agent_id}', a {role} agent coordinated through the"
            f" orch CLI. Start by reading your inbox:"
            f" orch message inbox --agent {agent_id}"
        )
    lines = [
        f"You are '{agent_id}', a {role} agent coordinated through the orch CLI.",
        f"Task {task_id}{f' ({task_title})' if task_title else ''}"
        " has been assigned to you.",
    ]
    if task_body:
        lines += ["", "Ticket:", task_body]
    lines += [
        "",
        "Work on it in the current working directory. When the implementation"
        " is complete, run:"
        f" orch task set-status --id {task_id} --status implemented --actor {agent_id}"
        " and send a result message to the orchestrator. 'implemented' means"
        " code-complete and awaiting review; 'done' is only for approved work.",
        "For any other mail, check:"
        f" orch message inbox --agent {agent_id}",
    ]
    return "\n".join(lines)


def _upsert_workspace(conn, agent_id, workspace_id, tab_id, pane_id, cwd):
    conn.execute(
        "INSERT INTO workspaces (agent_id, workspace_id, tab_id, pane_id, cwd)"
        " VALUES (?, ?, ?, ?, ?)"
        " ON CONFLICT(agent_id) DO UPDATE SET"
        " workspace_id = excluded.workspace_id, tab_id = excluded.tab_id,"
        " pane_id = excluded.pane_id, cwd = excluded.cwd",
        (agent_id, workspace_id, tab_id, pane_id, cwd),
    )


def _log_event(conn, actor, action, task_id=None, detail=""):
    conn.execute(
        "INSERT INTO events (task_id, actor, action, detail) VALUES (?, ?, ?, ?)",
        (task_id, actor, action, detail),
    )


def spawn_agent(db_path, agent_id, role, task_id=None, prompt=None,
                cwd=None, focus=False, label=None, auto_approve=False,
                herdr_binary="herdr", vibe_binary="vibe", bin_dir=None,
                agents_dir=DEFAULT_AGENTS_DIR,
                prompts_dir=DEFAULT_PROMPTS_DIR) -> dict:
    """Open a new tab, register an agent, assign work, launch interactive vibe.

    If `prompt` is given without `task_id`, a task is created from it first,
    so a single call can create a dev and hand it a ticket.
    """
    if role not in ROLES:
        raise InteractiveError(f"unknown role '{role}'; expected one of {ROLES}")
    if role == "orchestrator":
        raise InteractiveError("the orchestrator is started with 'orch up'")
    check_templates(Path(agents_dir), Path(prompts_dir), [role])
    init_db(db_path)
    client = HerdrClient(herdr_binary)
    conn = connect(db_path)
    try:
        orch_ws = conn.execute(
            "SELECT * FROM workspaces WHERE agent_id = 'orchestrator'"
        ).fetchone()
        if orch_ws is None:
            raise InteractiveError("no orchestrator workspace; run 'orch up' first")
        with conn:
            existing = conn.execute(
                "SELECT role FROM agents WHERE id = ?", (agent_id,)
            ).fetchone()
            if existing and existing["role"] != role:
                raise InteractiveError(
                    f"agent '{agent_id}' is already registered as '{existing['role']}'"
                )
            conn.execute(
                "INSERT OR IGNORE INTO agents (id, role, last_heartbeat)"
                " VALUES (?, ?, ?)",
                (agent_id, role, iso(datetime.now(timezone.utc))),
            )
            conn.execute(
                "UPDATE agents SET status = 'idle', last_heartbeat = ?"
                " WHERE id = ?",
                (iso(datetime.now(timezone.utc)), agent_id),
            )
        if task_id is None and prompt:
            title = prompt.strip().splitlines()[0][:100] or "Untitled task"
            with conn:
                cur = conn.execute(
                    "INSERT INTO tasks (title, spec) VALUES (?, ?)",
                    (title, prompt),
                )
                task_id = cur.lastrowid
                _log_event(conn, "orchestrator", "task.created", task_id, title)
        pane_cwd = str(cwd) if cwd else orch_ws["cwd"]
        tab = client.tab_create(orch_ws["workspace_id"], cwd=pane_cwd,
                                label=label or agent_id, focus=focus)
        new_pane = tab["pane_id"]
        task_title = None
        task_body = None
        assign_message_id = None
        with conn:
            _upsert_workspace(conn, agent_id, orch_ws["workspace_id"],
                              tab["tab_id"], new_pane, pane_cwd)
            if task_id is not None:
                task_row = conn.execute(
                    "SELECT * FROM tasks WHERE id = ?", (task_id,)
                ).fetchone()
                if task_row is None:
                    raise InteractiveError(f"task {task_id} not found")
                task_title = task_row["title"]
                task_body = prompt or task_row["spec"] or task_row["title"]
                cur = conn.execute(
                    "INSERT INTO messages (thread_id, task_id, from_agent,"
                    " to_agent, type, body, status) VALUES (?, ?, 'orchestrator',"
                    " ?, 'assign', ?, 'ack')",
                    (f"task-{task_id}", task_id, agent_id, task_body),
                )
                assign_message_id = cur.lastrowid
                conn.execute(
                    "UPDATE tasks SET assignee = ? WHERE id = ?",
                    (agent_id, task_id),
                )
                _log_event(conn, agent_id, "task.assigned", task_id,
                           f"message {assign_message_id} (delivered in launch prompt)")
        command = build_launch_command(
            db_path, agent_id, role, pane_cwd,
            build_initial_prompt(agent_id, role, task_id, task_title, task_body),
            vibe_binary=vibe_binary, bin_dir=bin_dir,
            auto_approve=auto_approve,
        )
        client.pane_run(new_pane, command)
        return {
            "agent_id": agent_id,
            "role": role,
            "pane_id": new_pane,
            "tab_id": tab["tab_id"],
            "workspace_id": orch_ws["workspace_id"],
            "task_id": task_id,
            "assign_message_id": assign_message_id,
        }
    finally:
        conn.close()


def stop_agent(db_path, agent_id, herdr_binary="herdr", force=False) -> dict:
    """Close an agent's herdr tab and mark it stopped.

    Agents with active (assigned/in_progress) tasks refuse to stop unless
    force=True, in which case those tasks are requeued. The workspaces row
    is removed so the watcher stops polling the closed pane; the agent
    registration remains and the same id can be spawned again later.
    """
    if agent_id == "orchestrator":
        raise InteractiveError(
            "the orchestrator tab is not stopped with this command;"
            " close its workspace from herdr instead"
        )
    init_db(db_path)
    conn = connect(db_path)
    try:
        agent = conn.execute(
            "SELECT * FROM agents WHERE id = ?", (agent_id,)
        ).fetchone()
        if agent is None:
            raise InteractiveError(f"unknown agent '{agent_id}'")
        workspace = conn.execute(
            "SELECT * FROM workspaces WHERE agent_id = ?", (agent_id,)
        ).fetchone()
        if workspace is None:
            raise InteractiveError(
                f"agent '{agent_id}' has no open tab (already stopped?)"
            )
        active = conn.execute(
            "SELECT id, title FROM tasks WHERE assignee = ?"
            " AND status IN ('assigned', 'in_progress') ORDER BY id",
            (agent_id,),
        ).fetchall()
        if active and not force:
            ids = [r["id"] for r in active]
            raise InteractiveError(
                f"agent '{agent_id}' has active tasks {ids}; stop anyway"
                " and requeue them with --force"
            )
        client = HerdrClient(herdr_binary)
        try:
            client.tab_close(workspace["tab_id"])
        except HerdrError:
            if not force:
                raise
        requeued = []
        with conn:
            if force:
                for task in active:
                    conn.execute(
                        "UPDATE tasks SET status = 'open', assignee = NULL,"
                        " lease_expires = NULL WHERE id = ?",
                        (task["id"],),
                    )
                    requeued.append(task["id"])
                    _log_event(conn, agent_id, "task.requeued", task["id"],
                               f"agent {agent_id} stopped")
            conn.execute(
                "UPDATE tasks SET assignee = NULL WHERE assignee = ?"
                " AND status = 'open'",
                (agent_id,),
            )
            conn.execute(
                "UPDATE agents SET status = 'stopped' WHERE id = ?",
                (agent_id,),
            )
            conn.execute(
                "DELETE FROM workspaces WHERE agent_id = ?", (agent_id,)
            )
            _log_event(conn, agent_id, "agent.stopped",
                       detail=f"tab {workspace['tab_id']} closed")
        return {
            "agent_id": agent_id,
            "tab_id": workspace["tab_id"],
            "status": "stopped",
            "requeued_tasks": requeued,
        }
    finally:
        conn.close()
