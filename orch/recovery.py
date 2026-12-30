from .db import iso, utcnow


def requeue_expired(conn, now: str | None = None) -> list[int]:
    """Requeue tasks whose lease expired and reset their assign messages.

    Returns the list of requeued task ids. An expired lease means the worker
    is presumed dead (live workers heartbeat and extend their lease), so the
    assign message goes back to 'pending' for the supervisor to relaunch.
    """
    now = now or iso(utcnow())
    rows = conn.execute(
        "SELECT id FROM tasks WHERE status IN ('assigned', 'in_progress')"
        " AND lease_expires < ?",
        (now,),
    ).fetchall()
    task_ids = [r["id"] for r in rows]
    for task_id in task_ids:
        conn.execute(
            "UPDATE tasks SET status = 'open', assignee = NULL,"
            " lease_expires = NULL WHERE id = ?",
            (task_id,),
        )
        conn.execute(
            "UPDATE messages SET status = 'pending'"
            " WHERE task_id = ? AND type = 'assign' AND status = 'ack'",
            (task_id,),
        )
        conn.execute(
            "INSERT INTO events (task_id, actor, action, detail)"
            " VALUES (?, 'orchestrator', 'task.requeued', 'lease expired')",
            (task_id,),
        )
    return task_ids
