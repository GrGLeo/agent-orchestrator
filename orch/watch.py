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
from .review import ReviewError, request_review


class WatchError(RuntimeError):
    pass


def _log_event(conn, actor, action, task_id=None, detail=""):
    conn.execute(
        "INSERT INTO events (task_id, actor, action, detail) VALUES (?, ?, ?, ?)",
        (task_id, actor, action, detail),
    )


def _task_nudge_text(change) -> str:
    base = (
        f"[orch-watch] Task {change['task_id']} changed:"
        f" {change['from']} -> {change['to']}"
        f" (assignee: {change['assignee'] or 'unknown'})."
    )
    if change.get("review"):
        review = change["review"]
        return (
            base + f" Review requested from {review['reviewer_id']}"
            f" (message {review['message_id']})."
        )
    if change.get("review_error"):
        return base + f" Auto-review failed: {change['review_error']}"
    return base + (
        f" Inspect with: orch task list / orch event list --task"
        f" {change['task_id']} — then act (e.g. orch task request-review"
        f" --id {change['task_id']})."
    )


def _process_task_changes(conn, client, orch_pane, auto_review,
                          nudge_orchestrator):
    """Detect task status/assignee changes since the previous tick.

    First sight of a task only records a baseline (no notification), so
    starting the watcher on an existing database doesn't spam. Returns
    (changes, reviews_requested).
    """
    changes, reviews = [], []
    tasks = conn.execute("SELECT * FROM tasks ORDER BY id").fetchall()
    for task in tasks:
        task_id = task["id"]
        state = conn.execute(
            "SELECT * FROM task_watch_state WHERE task_id = ?", (task_id,)
        ).fetchone()
        if state is None:
            with conn:
                conn.execute(
                    "INSERT INTO task_watch_state (task_id, last_status,"
                    " last_assignee, updated_at) VALUES (?, ?, ?, ?)",
                    (task_id, task["status"], task["assignee"], iso(utcnow())),
                )
            continue
        if state["last_status"] == task["status"] and (
            state["last_assignee"] or None
        ) == (task["assignee"] or None):
            continue
        change = {
            "task_id": task_id,
            "from": state["last_status"],
            "to": task["status"],
            "assignee": task["assignee"],
        }
        changes.append(change)
        with conn:
            conn.execute(
                "UPDATE task_watch_state SET last_status = ?,"
                " last_assignee = ?, updated_at = ? WHERE task_id = ?",
                (task["status"], task["assignee"], iso(utcnow()), task_id),
            )
            _log_event(conn, "watch", "watch.task_changed", task_id,
                       f"{change['from']} -> {change['to']}")
        if (auto_review and task["status"] == "implemented"
                and change["from"] != "implemented"):
            try:
                review = request_review(conn, task_id)
                reviews.append(review)
                change["review"] = review
                with conn:
                    conn.execute(
                        "UPDATE task_watch_state SET last_status = 'in_review',"
                        " updated_at = ? WHERE task_id = ?",
                        (iso(utcnow()), task_id),
                    )
            except ReviewError as e:
                change["review_error"] = str(e)
        if nudge_orchestrator and orch_pane:
            try:
                client.pane_run(orch_pane, _task_nudge_text(change))
            except HerdrError as e:
                with conn:
                    _log_event(conn, "watch", "watch.nudge_failed",
                               task_id, str(e))
    return changes, reviews


def watch_tick(db_path, client, only_agent_ids=None, nudge_orchestrator=True,
               auto_review=False):
    """One watcher iteration.

    Returns {"nudged": [...], "offline": [...], "task_changes": [...],
    "reviews_requested": [...]}.
    """
    init_db(db_path)
    conn = connect(db_path)
    nudged, offline = [], []
    try:
        rows = conn.execute(
            "SELECT a.id, w.pane_id FROM agents a"
            " JOIN workspaces w ON w.agent_id = a.id ORDER BY a.id"
        ).fetchall()
        orch_pane = next(
            (r["pane_id"] for r in rows if r["id"] == "orchestrator"), None
        )
        task_changes, reviews = _process_task_changes(
            conn, client, orch_pane, auto_review, nudge_orchestrator
        )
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
        return {
            "nudged": nudged,
            "offline": offline,
            "task_changes": task_changes,
            "reviews_requested": reviews,
        }
    finally:
        conn.close()


def run_watch(db_path, interval=5.0, once=False, herdr_binary="herdr",
              only_agent_ids=None, nudge_orchestrator=True, auto_review=False):
    client = HerdrClient(herdr_binary)
    while True:
        result = watch_tick(db_path, client, only_agent_ids,
                            nudge_orchestrator, auto_review)
        if once:
            return result
        if any(result.values()):
            print(result, flush=True)
        time.sleep(interval)
