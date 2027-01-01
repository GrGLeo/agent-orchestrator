"""Review routing: mark a task in_review and notify a reviewer."""

from .bus import emit_event


class ReviewError(RuntimeError):
    pass


def find_reviewer(conn, reviewer_id=None) -> str:
    if reviewer_id:
        row = conn.execute(
            "SELECT id FROM agents WHERE id = ? AND role = 'reviewer'",
            (reviewer_id,),
        ).fetchone()
        if row is None:
            raise ReviewError(f"reviewer '{reviewer_id}' not found")
        return row["id"]
    row = conn.execute(
        "SELECT id FROM agents WHERE role = 'reviewer' ORDER BY id LIMIT 1"
    ).fetchone()
    if row is None:
        raise ReviewError(
            "no reviewer agent registered; spawn one with"
            " 'orch spawn --agent rev-1 --role reviewer'"
        )
    return row["id"]


def request_review(conn, task_id, reviewer_id=None, requester="orchestrator",
                   body=None) -> dict:
    """Send a review.request message and move the task to in_review."""
    task = conn.execute(
        "SELECT * FROM tasks WHERE id = ?", (task_id,)
    ).fetchone()
    if task is None:
        raise ReviewError(f"task {task_id} not found")
    reviewer = find_reviewer(conn, reviewer_id)
    text = body or (
        f"Task {task_id} ({task['title']}) is implemented and ready for review"
        f" (assignee: {task['assignee'] or 'unknown'})."
    )
    cur = conn.execute(
        "INSERT INTO messages (thread_id, task_id, from_agent, to_agent,"
        " type, body) VALUES (?, ?, ?, ?, 'review.request', ?)",
        (f"task-{task_id}", task_id, requester, reviewer, text),
    )
    message_id = cur.lastrowid
    conn.execute(
        "UPDATE tasks SET status = 'in_review' WHERE id = ?", (task_id,)
    )
    conn.execute(
        "INSERT INTO events (task_id, actor, action, detail)"
        " VALUES (?, ?, 'task.review_requested', ?)",
        (task_id, requester, f"reviewer {reviewer} message {message_id}"),
    )
    conn.execute(
        "INSERT INTO events (task_id, actor, action, detail)"
        " VALUES (?, ?, 'task.status_changed', 'in_review')",
        (task_id, requester),
    )
    outbox_id = emit_event(
        conn,
        "review.requested",
        requester,
        {
            "reviewer_id": reviewer,
            "message_id": message_id,
            "from": task["status"],
            "to": "in_review",
        },
        task_id=task_id,
        thread_id=f"task-{task_id}",
    )
    return {
        "task_id": task_id,
        "reviewer_id": reviewer,
        "message_id": message_id,
        "status": "in_review",
        "outbox_id": outbox_id,
    }
