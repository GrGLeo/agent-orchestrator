import json
import subprocess
import time
from datetime import timedelta
from pathlib import Path

from .db import connect, iso, utcnow

RESULT_BODY_LIMIT = 4000


class WorkerError(RuntimeError):
    pass


def heartbeat(conn, agent_id, task_id=None, lease_seconds=300, status="busy"):
    now = utcnow()
    with conn:
        conn.execute(
            "UPDATE agents SET last_heartbeat = ?, status = ? WHERE id = ?",
            (iso(now), status, agent_id),
        )
        if task_id is not None:
            conn.execute(
                "UPDATE tasks SET lease_expires = ? WHERE id = ?",
                (iso(now + timedelta(seconds=lease_seconds)), task_id),
            )


def build_prompt(task, message) -> str:
    parts = [f"Task: {task['title']}", "", task["spec"] or "No spec provided.", ""]
    if message["body"]:
        parts += ["Request:", message["body"], ""]
    parts += [
        "Implement the task in the current workspace.",
        "When done, summarize the changes you made and any open questions.",
    ]
    return "\n".join(parts)


def run_worker(db_path, agent_id, message_id, vibe_binary="vibe",
               lease_seconds=300, heartbeat_interval=10.0, max_turns=None,
               auto_approve=False):
    conn = connect(db_path)
    try:
        message = conn.execute(
            "SELECT * FROM messages WHERE id = ?", (message_id,)
        ).fetchone()
        if message is None:
            raise WorkerError(f"message {message_id} not found")
        if message["to_agent"] != agent_id:
            raise WorkerError(
                f"message {message_id} is addressed to '{message['to_agent']}',"
                f" not '{agent_id}'"
            )
        if message["type"] != "assign":
            raise WorkerError(
                f"message {message_id} has type '{message['type']}';"
                " workers only execute 'assign' messages"
            )
        task = conn.execute(
            "SELECT * FROM tasks WHERE id = ?", (message["task_id"],)
        ).fetchone()
        if task is None:
            raise WorkerError(f"task {message['task_id']} not found")
        workspace = conn.execute(
            "SELECT * FROM workspaces WHERE agent_id = ?", (agent_id,)
        ).fetchone()
        if workspace is None:
            raise WorkerError(
                f"no workspace for agent '{agent_id}';"
                " run 'orch workspace create' first"
            )

        cwd = workspace["cwd"]
        task_id = task["id"]
        heartbeat(conn, agent_id, task_id, lease_seconds)

        log_dir = Path(cwd) / ".orch"
        log_dir.mkdir(parents=True, exist_ok=True)
        log_path = log_dir / f"task-{task_id}-message-{message_id}.log"
        prompt = build_prompt(task, message)
        cmd = [
            vibe_binary, "-p", prompt,
            "--workdir", cwd, "--trust", "--output", "json",
        ]
        if auto_approve:
            cmd.append("--auto-approve")
        if max_turns:
            cmd += ["--max-turns", str(max_turns)]

        with log_path.open("w") as log:
            proc = subprocess.Popen(
                cmd, stdout=log, stderr=subprocess.STDOUT, cwd=cwd
            )
            while proc.poll() is None:
                time.sleep(heartbeat_interval)
                heartbeat(conn, agent_id, task_id, lease_seconds)
        exit_code = proc.returncode

        body = log_path.read_text()[-RESULT_BODY_LIMIT:]
        status = "implemented" if exit_code == 0 else "blocked"
        with conn:
            cur = conn.execute(
                "INSERT INTO messages (thread_id, task_id, from_agent, to_agent,"
                " type, body, payload_json) VALUES (?, ?, ?, ?, 'result', ?, ?)",
                (
                    message["thread_id"],
                    task_id,
                    agent_id,
                    message["from_agent"],
                    body,
                    json.dumps({"exit_code": exit_code, "log": str(log_path)}),
                ),
            )
            result_id = cur.lastrowid
            conn.execute(
                "UPDATE messages SET status = 'done' WHERE id = ?", (message_id,)
            )
            conn.execute(
                "UPDATE tasks SET status = ? WHERE id = ?", (status, task_id)
            )
            conn.execute(
                "INSERT INTO artifacts (task_id, kind, ref, created_by)"
                " VALUES (?, 'result', ?, ?)",
                (task_id, str(log_path), agent_id),
            )
            conn.execute(
                "INSERT INTO events (task_id, actor, action, detail)"
                " VALUES (?, ?, 'worker.finished', ?)",
                (task_id, agent_id, f"message {message_id} -> result {result_id},"
                 f" exit {exit_code}, task {status}"),
            )
        heartbeat(conn, agent_id, None, lease_seconds, status="idle")
        return {"result_id": result_id, "exit_code": exit_code, "status": status,
                "log": str(log_path)}
    finally:
        conn.close()
