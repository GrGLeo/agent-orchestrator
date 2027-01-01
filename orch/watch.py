"""Autopilot watcher driven by the JSON outbox, with polling as fallback.

SQLite triggers write structured events to the outbox in the same transaction
as each mutation. A local Unix socket carries JSON wakeups for low latency;
this module consumes outbox rows in order and replays missed events. The
original polling reconciliation remains as a safety net and shares the same
watch_state/task_watch_state deduplication, so live events and polling never
double-notify.
"""

import select
import time

from .bus import (
    BusError,
    BusListener,
    bus_socket_path,
    decode_outbox_row,
)
from .db import connect, init_db, iso, utcnow
from .herdr import HerdrClient, HerdrError
from .review import ReviewError, request_review

TASK_EVENTS = {"task.created", "task.status_changed", "task.assignee_changed"}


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


def _reconcile_task(conn, client, task, orch_pane, auto_review,
                    nudge_orchestrator):
    """Reconcile one task against task_watch_state; return (change, review)."""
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
        return None, None
    if state["last_status"] == task["status"] and (
        state["last_assignee"] or None
    ) == (task["assignee"] or None):
        return None, None

    change = {
        "task_id": task_id,
        "from": state["last_status"],
        "to": task["status"],
        "assignee": task["assignee"],
    }
    with conn:
        conn.execute(
            "UPDATE task_watch_state SET last_status = ?,"
            " last_assignee = ?, updated_at = ? WHERE task_id = ?",
            (task["status"], task["assignee"], iso(utcnow()), task_id),
        )
        _log_event(conn, "watch", "watch.task_changed", task_id,
                   f"{change['from']} -> {change['to']}")

    review = None
    if (auto_review and task["status"] == "implemented"
            and change["from"] != "implemented"):
        try:
            review = request_review(conn, task_id)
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
    return change, review


def _process_task_changes(conn, client, orch_pane, auto_review,
                          nudge_orchestrator):
    """Fallback poll over all tasks, sharing outbox dedup state."""
    changes, reviews = [], []
    tasks = conn.execute("SELECT * FROM tasks ORDER BY id").fetchall()
    for task in tasks:
        change, review = _reconcile_task(
            conn, client, task, orch_pane, auto_review, nudge_orchestrator
        )
        if change is not None:
            changes.append(change)
        if review is not None:
            reviews.append(review)
    return changes, reviews


def _nudge_agent(conn, client, agent_id, pane_id, nudge_orchestrator=True):
    """Nudge an agent if it has pending mail newer than its last nudge."""
    if agent_id == "orchestrator" and not nudge_orchestrator:
        return False
    pending = conn.execute(
        "SELECT MAX(id) AS max_id, COUNT(*) AS n FROM messages"
        " WHERE to_agent = ? AND status = 'pending'",
        (agent_id,),
    ).fetchone()
    if pending["max_id"] is None:
        return False
    state = conn.execute(
        "SELECT last_nudged_message_id FROM watch_state WHERE agent_id = ?",
        (agent_id,),
    ).fetchone()
    last_nudged = state["last_nudged_message_id"] if state else 0
    if pending["max_id"] <= last_nudged:
        return False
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
        return False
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
    return True


def process_outbox(conn, client, live_panes, auto_review, nudge_orchestrator,
                   only_agent_ids=None, max_events=1000):
    """Consume structured outbox events in order, with replay and dedup.

    live_panes maps agent id to pane id for panes that passed the liveness
    check in this tick. Offline targets are left for the fallback poll.
    """
    processed = 0
    reviews = []
    errors = []
    nudged = []
    task_changes = []
    orch_pane = live_panes.get("orchestrator")
    while processed < max_events:
        state = conn.execute(
            "SELECT last_outbox_id FROM bus_state WHERE id = 1"
        ).fetchone()
        last_id = state["last_outbox_id"] if state else 0
        rows = conn.execute(
            "SELECT * FROM outbox WHERE id > ? ORDER BY id LIMIT 200",
            (last_id,),
        ).fetchall()
        if not rows:
            break
        for row in rows:
            try:
                event = decode_outbox_row(row)
                event_type = event["type"]
                data = event["data"]
                if event_type in TASK_EVENTS:
                    task = conn.execute(
                        "SELECT * FROM tasks WHERE id = ?",
                        (event.get("task_id"),),
                    ).fetchone()
                    if task is not None:
                        change, review = _reconcile_task(
                            conn, client, task, orch_pane, auto_review,
                            nudge_orchestrator,
                        )
                        if change is not None:
                            task_changes.append(change)
                        if review is not None:
                            reviews.append(review)
                elif event_type == "message.created":
                    target = data.get("to")
                    if data.get("status", "pending") != "pending":
                        pass  # delivered in a launch prompt; no inbox nudge
                    elif only_agent_ids and target not in only_agent_ids:
                        pass
                    elif target and target in live_panes:
                        if _nudge_agent(
                            conn, client, target, live_panes[target],
                            nudge_orchestrator,
                        ):
                            nudged.append(target)
                # review.requested and agent.* are informational; the
                # message/task events above perform the actual routing.
            except Exception as e:  # keep a poison event from blocking the bus
                errors.append({"id": row["id"], "error": str(e)})
                with conn:
                    _log_event(conn, "watch", "bus.event_failed",
                               detail=f"outbox {row['id']}: {e}")
            with conn:
                conn.execute(
                    "INSERT INTO bus_state (id, last_outbox_id) VALUES (1, ?)"
                    " ON CONFLICT(id) DO UPDATE SET"
                    " last_outbox_id = excluded.last_outbox_id",
                    (row["id"],),
                )
            processed += 1
            if processed >= max_events:
                break
        # Loop again even after a short batch: handlers such as auto-review
        # can append new events that must be drained in the same tick.
    return {
        "processed": processed,
        "reviews": reviews,
        "errors": errors,
        "nudged": nudged,
        "task_changes": task_changes,
    }


def watch_tick(db_path, client, only_agent_ids=None, nudge_orchestrator=True,
               auto_review=False):
    """One watcher iteration: liveness, outbox, then fallback reconciliation."""
    init_db(db_path)
    conn = connect(db_path)
    nudged, offline = [], []
    try:
        rows = conn.execute(
            "SELECT a.id, w.pane_id FROM agents a"
            " JOIN workspaces w ON w.agent_id = a.id ORDER BY a.id"
        ).fetchall()
        live_panes = {}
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
            live_panes[agent_id] = pane_id

        bus = process_outbox(
            conn, client, live_panes, auto_review, nudge_orchestrator,
            only_agent_ids,
        )
        orch_pane = live_panes.get("orchestrator")
        fallback_changes, fallback_reviews = _process_task_changes(
            conn, client, orch_pane, auto_review, nudge_orchestrator
        )
        for row in rows:
            agent_id, pane_id = row["id"], row["pane_id"]
            if agent_id not in live_panes:
                continue
            if _nudge_agent(conn, client, agent_id, pane_id,
                            nudge_orchestrator):
                nudged.append(agent_id)

        nudged = bus["nudged"] + [
            agent for agent in nudged if agent not in bus["nudged"]
        ]
        return {
            "nudged": nudged,
            "offline": offline,
            "task_changes": bus["task_changes"] + fallback_changes,
            "reviews_requested": bus["reviews"] + fallback_reviews,
            "bus_events": bus["processed"],
            "bus_errors": bus["errors"],
        }
    finally:
        conn.close()


def run_watch(db_path, interval=5.0, once=False, herdr_binary="herdr",
              only_agent_ids=None, nudge_orchestrator=True, auto_review=False,
              bus_sock=None, use_bus=True, stop_event=None):
    client = HerdrClient(herdr_binary)
    listener = None
    if use_bus and not once:
        try:
            listener = BusListener(bus_socket_path(db_path, bus_sock))
        except (BusError, OSError) as e:
            raise WatchError(str(e))
    try:
        while stop_event is None or not stop_event.is_set():
            result = watch_tick(
                db_path, client, only_agent_ids, nudge_orchestrator, auto_review
            )
            if once:
                return result
            if any(result.values()):
                print(result, flush=True)
            if listener is None:
                if stop_event is None:
                    time.sleep(interval)
                elif stop_event.wait(interval):
                    break
                continue
            timeout = interval if stop_event is None else min(interval, 0.1)
            readable, _, _ = select.select(
                [listener.socket], [], [], timeout
            )
            if readable:
                try:
                    listener.read_wakes()
                except BusError as e:
                    print(f"bus warning: {e}", flush=True)
    finally:
        if listener is not None:
            listener.close()
