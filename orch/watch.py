"""Autopilot watcher: heartbeats interactive panes and nudges them on mail.

Interactive vibe TUIs only act when prompted, so this loop closes the loop:
when a new pending message arrives for an agent with a pane, the watcher
types a nudge into that pane (via `herdr pane run`, which submits text +
Enter). Each message id is nudged at most once; the agent acks messages
through the normal orch CLI/MCP flow.
"""

import time

from .db import connect, init_db, iso, utcnow
from .herdr import HerdrClient, HerdrError


class WatchError(RuntimeError):
    pass


def _log_event(conn, actor, action, task_id=None, detail=""):
    conn.execute(
        "INSERT INTO events (task_id, actor, action, detail) VALUES (?, ?, ?, ?)",
        (task_id, actor, action, detail),
    )


def watch_tick(db_path, client, only_agent_ids=None, nudge_orchestrator=True):
    """One watcher iteration. Returns {"nudged": [...], "offline": [...]}."""
    init_db(db_path)
    conn = connect(db_path)
    nudged, offline = [], []
    try:
        rows = conn.execute(
            "SELECT a.id, w.pane_id FROM agents a"
            " JOIN workspaces w ON w.agent_id = a.id ORDER BY a.id"
        ).fetchall()
        for row in rows:
            agent_id, pane_id = row["id"], row["pane_id"]
            if only_agent_ids and agent_id not in only_agent_ids:
                continue
            try:
                client.pane_get(pane_id)
            except HerdrError:
                with conn:
                    conn.execute(
                        "UPDATE agents SET status = 'offline' WHERE id = ?",
                        (agent_id,),
                    )
                    _log_event(conn, "watch", "watch.offline",
                               detail=f"{agent_id} pane {pane_id} not found")
                offline.append(agent_id)
                continue
            with conn:
                conn.execute(
                    "UPDATE agents SET last_heartbeat = ?,"
                    " status = CASE WHEN status = 'offline' THEN 'idle'"
                    " ELSE status END WHERE id = ?",
                    (iso(utcnow()), agent_id),
                )
            if agent_id == "orchestrator" and not nudge_orchestrator:
                continue
            pending = conn.execute(
                "SELECT MAX(id) AS max_id, COUNT(*) AS n FROM messages"
                " WHERE to_agent = ? AND status = 'pending'",
                (agent_id,),
            ).fetchone()
            if pending["max_id"] is None:
                continue
            state = conn.execute(
                "SELECT last_nudged_message_id FROM watch_state"
                " WHERE agent_id = ?",
                (agent_id,),
            ).fetchone()
            last_nudged = state["last_nudged_message_id"] if state else 0
            if pending["max_id"] <= last_nudged:
                continue
            text = (
                f"[orch-watch] {pending['n']} pending message(s) in your orch"
                f" inbox. Read them with: orch message inbox --agent {agent_id}"
                " (or MCP read_inbox), then act and ack them."
            )
            try:
                client.pane_run(pane_id, text)
            except HerdrError as e:
                with conn:
                    _log_event(conn, "watch", "watch.nudge_failed",
                               detail=f"{agent_id}: {e}")
                continue
            with conn:
                conn.execute(
                    "INSERT INTO watch_state (agent_id, last_nudged_message_id,"
                    " last_nudge_at) VALUES (?, ?, ?)"
                    " ON CONFLICT(agent_id) DO UPDATE SET"
                    " last_nudged_message_id = excluded.last_nudged_message_id,"
                    " last_nudge_at = excluded.last_nudge_at",
                    (agent_id, pending["max_id"], iso(utcnow())),
                )
                _log_event(conn, "watch", "watch.nudged",
                           detail=f"{agent_id} pane {pane_id}"
                                  f" message {pending['max_id']}")
            nudged.append(agent_id)
        return {"nudged": nudged, "offline": offline}
    finally:
        conn.close()


def run_watch(db_path, interval=5.0, once=False, herdr_binary="herdr",
              only_agent_ids=None, nudge_orchestrator=True):
    client = HerdrClient(herdr_binary)
    while True:
        result = watch_tick(db_path, client, only_agent_ids,
                            nudge_orchestrator)
        if once:
            return result
        if result["nudged"] or result["offline"]:
            print(result, flush=True)
        time.sleep(interval)
