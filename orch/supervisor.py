import sys
import time
from datetime import timedelta

from .db import connect, iso, utcnow
from .herdr import HerdrClient, HerdrError

DEFAULT_WORKER_COMMAND = (
    "{python} -m orch --db {db} worker run --agent {agent} --message {message}"
)


class SupervisorError(RuntimeError):
    pass


def supervisor_tick(db_path, agent_id, client, worker_command,
                    lease_seconds=300):
    """One supervisor iteration: heartbeat, then launch pending assign work.

    Returns the list of launched message ids.
    """
    conn = connect(db_path)
    try:
        with conn:
            agent = conn.execute(
                "SELECT * FROM agents WHERE id = ?", (agent_id,)
            ).fetchone()
            if agent is None:
                raise SupervisorError(f"unknown agent '{agent_id}'")
            conn.execute(
                "UPDATE agents SET last_heartbeat = ?, status = 'idle'"
                " WHERE id = ?",
                (iso(utcnow()), agent_id),
            )
            pending = conn.execute(
                "SELECT * FROM messages WHERE to_agent = ? AND type = 'assign'"
                " AND status = 'pending' ORDER BY id",
                (agent_id,),
            ).fetchall()

        launched = []
        for message in pending:
            workspace = conn.execute(
                "SELECT * FROM workspaces WHERE agent_id = ?", (agent_id,)
            ).fetchone()
            if workspace is None:
                raise SupervisorError(
                    f"no workspace for agent '{agent_id}';"
                    " run 'orch workspace create' first"
                )
            lease = iso(utcnow() + timedelta(seconds=lease_seconds))
            with conn:
                claimed = conn.execute(
                    "UPDATE messages SET status = 'ack'"
                    " WHERE id = ? AND status = 'pending' RETURNING id",
                    (message["id"],),
                ).fetchone()
                if claimed is None:
                    continue
                conn.execute(
                    "UPDATE tasks SET status = 'in_progress', assignee = ?,"
                    " lease_expires = ? WHERE id = ?",
                    (agent_id, lease, message["task_id"]),
                )
            command = worker_command.format(
                python=sys.executable,
                db=db_path,
                agent=agent_id,
                message=message["id"],
            )
            try:
                client.pane_run(workspace["pane_id"], command)
            except HerdrError as e:
                # A failed pane run does not prove the worker did not start.
                # Keep the lease running: if the worker is really dead, it
                # stops heartbeating and 'task requeue' relaunches the work.
                with conn:
                    conn.execute(
                        "INSERT INTO events (task_id, actor, action, detail)"
                        " VALUES (?, ?, 'supervisor.launch_failed', ?)",
                        (message["task_id"], agent_id,
                         f"{e}; lease recovery will requeue if worker is dead"),
                    )
                continue
            with conn:
                conn.execute(
                    "INSERT INTO events (task_id, actor, action, detail)"
                    " VALUES (?, ?, 'supervisor.launched', ?)",
                    (message["task_id"], agent_id,
                     f"message {message['id']} in pane {workspace['pane_id']}"),
                )
            launched.append(message["id"])
        return launched
    finally:
        conn.close()


def run_supervisor(db_path, agent_id, herdr_binary="herdr", poll_interval=5.0,
                   once=False, worker_command=DEFAULT_WORKER_COMMAND,
                   lease_seconds=300):
    client = HerdrClient(herdr_binary)
    while True:
        launched = supervisor_tick(
            db_path, agent_id, client, worker_command, lease_seconds
        )
        if once:
            return launched
        if launched:
            print(f"launched workers for messages: {launched}", flush=True)
        time.sleep(poll_interval)
