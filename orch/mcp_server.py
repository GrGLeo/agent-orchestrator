"""MCP server exposing orchestrator tools to vibe agents.

Runs over stdio (`orch mcp serve`). Register it with vibe using
`orch mcp install`, which writes a [[mcp_servers]] block into vibe's
config.toml. Tools let the orchestrator create agent panes and send them
prompts/tickets, and let any agent read its inbox and reply.
"""

import json
import os
import re
import tomllib
import uuid
from pathlib import Path
from typing import Optional

from mcp.server.fastmcp import FastMCP

from .bus import send_wake
from .db import connect, init_db, iso, utcnow
from .interactive import (
    DEFAULT_AGENTS_DIR,
    DEFAULT_PROMPTS_DIR,
    InteractiveError,
    default_bin_dir,
    spawn_agent as _spawn_agent,
    stop_agent as _stop_agent,
)
from .review import ReviewError, request_review as _request_review

MESSAGE_TYPES = (
    "assign", "result", "question", "answer",
    "review.request", "review.verdict", "escalate",
)
TASK_STATUSES = ("open", "assigned", "in_progress", "implemented",
                 "in_review", "done", "blocked")

mcp = FastMCP("agent-orchestrator")

CONFIG_BEGIN = "# BEGIN agent-orchestrator MCP"
CONFIG_END = "# END agent-orchestrator MCP"


def _db_path() -> str:
    return os.environ.get("ORCH_DB", "orchestrator.db")


def _connect():
    db = _db_path()
    init_db(db)
    return connect(db)


@mcp.tool()
def spawn_agent(
    agent_id: str,
    role: str = "developer",
    task_id: Optional[int] = None,
    prompt: Optional[str] = None,
    label: Optional[str] = None,
    focus: bool = False,
    auto_approve: bool = False,
    herdr_binary: str = "herdr",
    vibe_binary: str = "vibe",
    agents_dir: Optional[str] = None,
    prompts_dir: Optional[str] = None,
) -> dict:
    """Open an interactive vibe agent tab and optionally hand it a ticket.

    Creates a herdr tab, registers the agent, launches `vibe --agent <role>`
    interactively, and sends an assign message. If `prompt` is given without
    `task_id`, a task is created from the prompt first — one call creates a
    dev and sends it the ticket. Roles: developer, reviewer, architect.
    """
    result = _spawn_agent(
        _db_path(), agent_id, role, task_id=task_id, prompt=prompt,
        label=label, focus=focus, auto_approve=auto_approve,
        herdr_binary=herdr_binary,
        vibe_binary=vibe_binary,
        agents_dir=Path(agents_dir) if agents_dir else DEFAULT_AGENTS_DIR,
        prompts_dir=Path(prompts_dir) if prompts_dir else DEFAULT_PROMPTS_DIR,
    )
    send_wake(_db_path(), "mcp:spawn_agent")
    return result


@mcp.tool()
def stop_agent(agent_id: str, force: bool = False,
               herdr_binary: str = "herdr") -> dict:
    """Close an agent's herdr tab and mark it stopped to free resources.

    The same agent id can be spawned again later. Agents with active tasks
    refuse to stop unless force=true, which requeues those tasks.
    """
    try:
        result = _stop_agent(_db_path(), agent_id, herdr_binary, force)
    except InteractiveError as e:
        raise ValueError(str(e))
    send_wake(_db_path(), "mcp:stop_agent")
    return result


@mcp.tool()
def create_task(title: str, spec: str = "",
                gitlab_issue: Optional[str] = None) -> dict:
    """Create a task in the shared queue."""
    conn = _connect()
    try:
        with conn:
            cur = conn.execute(
                "INSERT INTO tasks (gitlab_issue, title, spec) VALUES (?, ?, ?)",
                (gitlab_issue, title, spec),
            )
            task_id = cur.lastrowid
            conn.execute(
                "INSERT INTO events (task_id, actor, action, detail)"
                " VALUES (?, 'orchestrator', 'task.created', ?)",
                (task_id, title),
            )
        send_wake(_db_path(), "mcp:create_task")
        return {"task_id": task_id, "title": title, "status": "open"}
    finally:
        conn.close()


@mcp.tool()
def send_message(from_agent: str, to_agent: str, type: str, body: str,
                 task_id: Optional[int] = None,
                 idempotency_key: Optional[str] = None) -> dict:
    """Send a message to another agent (assign, result, question, answer,
    review.request, review.verdict, escalate)."""
    if type not in MESSAGE_TYPES:
        raise ValueError(f"invalid type '{type}'; expected one of {MESSAGE_TYPES}")
    thread = f"task-{task_id}" if task_id is not None else uuid.uuid4().hex
    conn = _connect()
    try:
        with conn:
            if idempotency_key:
                existing = conn.execute(
                    "SELECT id FROM messages WHERE idempotency_key = ?",
                    (idempotency_key,),
                ).fetchone()
                if existing:
                    return {"message_id": existing["id"], "duplicate": True}
            cur = conn.execute(
                "INSERT INTO messages (thread_id, task_id, from_agent, to_agent,"
                " type, body, idempotency_key) VALUES (?, ?, ?, ?, ?, ?, ?)",
                (thread, task_id, from_agent, to_agent, type, body,
                 idempotency_key),
            )
            message_id = cur.lastrowid
            conn.execute(
                "INSERT INTO events (task_id, actor, action, detail)"
                " VALUES (?, ?, 'message.sent', ?)",
                (task_id, from_agent, f"{type} -> {to_agent} (message {message_id})"),
            )
        send_wake(_db_path(), "mcp:send_message")
        return {"message_id": message_id, "thread_id": thread, "duplicate": False}
    finally:
        conn.close()


@mcp.tool()
def read_inbox(agent_id: str, include_all: bool = False) -> dict:
    """List messages sent to an agent (pending only by default)."""
    conn = _connect()
    try:
        query = "SELECT * FROM messages WHERE to_agent = ?"
        if not include_all:
            query += " AND status = 'pending'"
        query += " ORDER BY id"
        rows = conn.execute(query, (agent_id,)).fetchall()
        return {"messages": [dict(r) for r in rows]}
    finally:
        conn.close()


@mcp.tool()
def ack_message(message_id: int, done: bool = False) -> str:
    """Acknowledge a message (mark done=True when fully handled)."""
    status = "done" if done else "ack"
    conn = _connect()
    try:
        with conn:
            row = conn.execute(
                "UPDATE messages SET status = ? WHERE id = ? RETURNING id",
                (status, message_id),
            ).fetchone()
            if row is None:
                raise ValueError(f"message {message_id} not found")
        send_wake(_db_path(), "mcp:ack_message")
        return f"message {message_id} marked {status}"
    finally:
        conn.close()


@mcp.tool()
def list_tasks(status: Optional[str] = None) -> dict:
    """List tasks, optionally filtered by status."""
    if status and status not in TASK_STATUSES:
        raise ValueError(f"invalid status '{status}'; expected one of {TASK_STATUSES}")
    conn = _connect()
    try:
        query = "SELECT * FROM tasks"
        params = ()
        if status:
            query += " WHERE status = ?"
            params = (status,)
        query += " ORDER BY id"
        rows = conn.execute(query, params).fetchall()
        return {"tasks": [dict(r) for r in rows]}
    finally:
        conn.close()


@mcp.tool()
def set_task_status(task_id: int, status: str,
                    actor: str = "orchestrator") -> str:
    """Set a task status (open, assigned, in_progress, implemented, in_review, done, blocked)."""
    if status not in TASK_STATUSES:
        raise ValueError(f"invalid status '{status}'; expected one of {TASK_STATUSES}")
    conn = _connect()
    try:
        with conn:
            row = conn.execute(
                "UPDATE tasks SET status = ? WHERE id = ? RETURNING id",
                (status, task_id),
            ).fetchone()
            if row is None:
                raise ValueError(f"task {task_id} not found")
            conn.execute(
                "INSERT INTO events (task_id, actor, action, detail)"
                " VALUES (?, ?, 'task.status_changed', ?)",
                (task_id, actor, status),
            )
        send_wake(_db_path(), "mcp:set_task_status")
        return f"task {task_id} -> {status}"
    finally:
        conn.close()


@mcp.tool()
def request_review(task_id: int, reviewer_id: Optional[str] = None,
                   body: Optional[str] = None) -> dict:
    """Send an implemented task to review: marks it in_review and sends a
    review.request message to a reviewer (auto-selected if omitted)."""
    conn = _connect()
    try:
        with conn:
            result = _request_review(conn, task_id, reviewer_id=reviewer_id,
                                     body=body)
        send_wake(_db_path(), "mcp:request_review")
        return result
    except ReviewError as e:
        raise ValueError(str(e))
    finally:
        conn.close()


@mcp.tool()
def list_agents() -> dict:
    """List registered agents and their workspaces/panes."""
    conn = _connect()
    try:
        rows = conn.execute(
            "SELECT a.id, a.role, a.status, a.last_heartbeat,"
            " w.workspace_id, w.pane_id, w.cwd"
            " FROM agents a LEFT JOIN workspaces w ON w.agent_id = a.id"
            " ORDER BY a.id"
        ).fetchall()
        return {"agents": [dict(r) for r in rows]}
    finally:
        conn.close()


def mcp_config_block(db_path: str, bin_dir: Optional[Path] = None) -> str:
    bin_dir = Path(bin_dir) if bin_dir else default_bin_dir()
    orch = bin_dir / "orch"
    db_path = str(Path(db_path).resolve())
    return (
        f"{CONFIG_BEGIN}\n"
        "[[mcp_servers]]\n"
        'name = "agent-orchestrator"\n'
        'transport = "stdio"\n'
        f"command = {json.dumps(str(orch))}\n"
        'args = ["mcp", "serve"]\n'
        f"env = {{ ORCH_DB = {json.dumps(db_path)} }}\n"
        f"{CONFIG_END}\n"
    )


def install_mcp_config(config_path: Path, db_path: str,
                       bin_dir: Optional[Path] = None) -> tuple[str, list[str]]:
    """Write or replace the managed [[mcp_servers]] block in vibe's config.

    Returns (block, notes). An empty inline 'mcp_servers = []' key is
    removed automatically (with a note); other conflicting formats are
    refused. The result is validated with tomllib before writing, and the
    original file is left untouched on any error.
    """
    original = config_path.read_text() if config_path.exists() else ""
    text = re.sub(
        rf"\n?{re.escape(CONFIG_BEGIN)}\n.*?{re.escape(CONFIG_END)}\n?",
        "\n", original, flags=re.S,
    )
    notes = []
    if re.search(r"(?m)^\s*mcp_servers\s*=", text):
        try:
            inline_data = tomllib.loads(text)
        except tomllib.TOMLDecodeError as e:
            raise ValueError(
                f"existing config {config_path} is invalid TOML: {e}"
            )
        if inline_data.get("mcp_servers") == []:
            # An empty inline key conflicts with [[mcp_servers]] blocks;
            # dropping it is safe because it defines no servers.
            text = re.sub(r"(?m)^\s*mcp_servers\s*=\s*\[\]\s*\n?", "", text)
            notes.append(
                "removed empty inline 'mcp_servers = []' key (TOML forbids"
                " combining it with [[mcp_servers]] blocks)"
            )
        else:
            raise ValueError(
                f"{config_path} defines 'mcp_servers' as a non-empty inline"
                " key. TOML forbids combining that with [[mcp_servers]]"
                " blocks, so nothing was written. Merge your servers into"
                " array-of-tables form manually and re-run the installer."
            )
    if re.search(r"(?m)^\s*\[mcp_servers\]", text):
        raise ValueError(
            f"{config_path} defines '[mcp_servers]' as a table, not an"
            " array of tables ([[mcp_servers]]). Nothing was written;"
            " adjust that section manually and re-run the installer."
        )
    if text.strip():
        try:
            existing = tomllib.loads(text)
        except tomllib.TOMLDecodeError as e:
            raise ValueError(
                f"existing config {config_path} is invalid TOML: {e}"
            )
        servers = existing.get("mcp_servers")
        if servers is not None and not isinstance(servers, list):
            raise ValueError(
                f"{config_path} defines 'mcp_servers' in an unsupported"
                " format. Nothing was written."
            )
    block = mcp_config_block(db_path, bin_dir)
    separator = "\n\n" if text.strip() else ""
    new_text = text.rstrip() + separator + block
    try:
        tomllib.loads(new_text)
    except tomllib.TOMLDecodeError as e:
        raise ValueError(
            f"refusing to write an invalid config to {config_path}: {e}"
            "; original file left unchanged"
        )
    config_path.parent.mkdir(parents=True, exist_ok=True)
    config_path.write_text(new_text)
    return block, notes


def main():
    mcp.run(transport="stdio")
