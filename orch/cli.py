import argparse
import json
import os
import sqlite3
import sys
import uuid
from contextlib import closing
from datetime import timedelta
from pathlib import Path

from .db import DEFAULT_LEASE_SECONDS, connect, init_db, iso, utcnow

ROLES = ("orchestrator", "developer", "reviewer", "architect")
MESSAGE_TYPES = (
    "assign",
    "result",
    "question",
    "answer",
    "review.request",
    "review.verdict",
    "escalate",
)


def fail(message):
    print(f"error: {message}", file=sys.stderr)
    raise SystemExit(1)


def read_text_arg(inline, file_path):
    if file_path:
        return Path(file_path).read_text()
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


def cmd_init(args):
    init_db(args.db)
    print(f"initialized {args.db}")


def cmd_agent_register(args):
    with closing(connect(args.db)) as conn, conn:
        try:
            conn.execute(
                "INSERT INTO agents (id, role, workspace, pid, last_heartbeat)"
                " VALUES (?, ?, ?, ?, ?)",
                (args.id, args.role, args.workspace, args.pid, iso(utcnow())),
            )
        except sqlite3.IntegrityError:
            fail(f"agent '{args.id}' is already registered")
        log_event(conn, args.id, "agent.registered", detail=args.role)
    print(f"registered {args.role} '{args.id}'")


def cmd_agent_heartbeat(args):
    with closing(connect(args.db)) as conn, conn:
        require_agent(conn, args.id)
        conn.execute(
            "UPDATE agents SET last_heartbeat = ? WHERE id = ?",
            (iso(utcnow()), args.id),
        )
        log_event(conn, args.id, "agent.heartbeat")
    print(f"heartbeat recorded for '{args.id}'")


def cmd_task_create(args):
    spec = read_text_arg(args.spec, args.spec_file)
    with closing(connect(args.db)) as conn, conn:
        cur = conn.execute(
            "INSERT INTO tasks (gitlab_issue, title, spec) VALUES (?, ?, ?)",
            (args.gitlab_issue, args.title, spec),
        )
        task_id = cur.lastrowid
        log_event(conn, args.actor, "task.created", task_id, args.title)
    print(f"created task {task_id}: {args.title}")


def cmd_task_list(args):
    query = "SELECT * FROM tasks"
    params = ()
    if args.status:
        query += " WHERE status = ?"
        params = (args.status,)
    query += " ORDER BY id"
    with closing(connect(args.db)) as conn:
        rows = conn.execute(query, params).fetchall()
    if not rows:
        print("no tasks")
        return
    for r in rows:
        print(
            f"[{r['id']}] {r['status']:<12} {r['title']}"
            f" (assignee: {r['assignee'] or '-'}, lease: {r['lease_expires'] or '-'})"
        )


def cmd_task_claim(args):
    conn = connect(args.db)
    try:
        conn.execute("BEGIN IMMEDIATE")
        require_agent(conn, args.agent)
        require_agent(conn, args.orchestrator)
        now = iso(utcnow())
        conn.execute(
            "UPDATE tasks SET status = 'open', assignee = NULL, lease_expires = NULL"
            " WHERE status = 'assigned' AND lease_expires < ?",
            (now,),
        )
        row = conn.execute(
            "SELECT * FROM tasks WHERE status = 'open' ORDER BY id LIMIT 1"
        ).fetchone()
        if row is None:
            conn.rollback()
            print("no open tasks")
            return
        lease = iso(utcnow() + timedelta(seconds=args.lease))
        task = conn.execute(
            "UPDATE tasks SET status = 'assigned', assignee = ?, lease_expires = ?"
            " WHERE id = ? AND status = 'open' RETURNING *",
            (args.agent, lease, row["id"]),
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
                args.orchestrator,
                args.agent,
                task["spec"] or task["title"],
            ),
        )
        log_event(conn, args.agent, "task.claimed", task["id"], task["title"])
        conn.commit()
    finally:
        conn.close()
    print(f"claimed task {task['id']}: {task['title']} (lease {args.lease}s)")


def cmd_message_send(args):
    body = read_text_arg(args.body, args.body_file)
    payload = args.payload or "{}"
    try:
        json.loads(payload)
    except json.JSONDecodeError as e:
        fail(f"invalid --payload JSON: {e}")
    thread = args.thread or (
        f"task-{args.task}" if args.task else uuid.uuid4().hex
    )
    with closing(connect(args.db)) as conn, conn:
        require_agent(conn, args.from_agent)
        require_agent(conn, args.to)
        if args.idempotency_key:
            existing = conn.execute(
                "SELECT id FROM messages WHERE idempotency_key = ?",
                (args.idempotency_key,),
            ).fetchone()
            if existing:
                print(
                    f"duplicate suppressed: message {existing['id']}"
                    f" already exists for key '{args.idempotency_key}'"
                )
                return
        try:
            cur = conn.execute(
                "INSERT INTO messages (thread_id, task_id, from_agent, to_agent,"
                " type, body, payload_json, idempotency_key)"
                " VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    thread,
                    args.task,
                    args.from_agent,
                    args.to,
                    args.type,
                    body,
                    payload,
                    args.idempotency_key,
                ),
            )
        except sqlite3.IntegrityError as e:
            fail(f"could not send message: {e}")
        log_event(
            conn, args.from_agent, "message.sent", args.task,
            f"{args.type} -> {args.to} (message {cur.lastrowid})",
        )
    print(f"sent message {cur.lastrowid} ({args.type}) to '{args.to}' on thread {thread}")


def cmd_message_inbox(args):
    query = "SELECT * FROM messages WHERE to_agent = ?"
    if not args.all:
        query += " AND status = 'pending'"
    query += " ORDER BY id"
    with closing(connect(args.db)) as conn:
        rows = conn.execute(query, (args.agent,)).fetchall()
    if not rows:
        print("inbox empty")
        return
    for r in rows:
        print(
            f"[{r['id']}] {r['status']} {r['type']}"
            f" {r['from_agent']} -> {r['to_agent']}"
            f" (task {r['task_id'] or '-'}, thread {r['thread_id']})"
        )
        if r["body"]:
            print(f"    {r['body']}")


def cmd_message_ack(args):
    status = "done" if args.done else "ack"
    with closing(connect(args.db)) as conn, conn:
        row = conn.execute(
            "UPDATE messages SET status = ? WHERE id = ? RETURNING *",
            (status, args.id),
        ).fetchone()
        if row is None:
            fail(f"message {args.id} not found")
        log_event(
            conn, row["to_agent"], f"message.{status}", row["task_id"],
            f"message {args.id} ({row['type']})",
        )
    print(f"message {args.id} marked {status}")


def cmd_event_list(args):
    query = "SELECT * FROM events"
    params = ()
    if args.task:
        query += " WHERE task_id = ?"
        params = (args.task,)
    query += " ORDER BY id"
    with closing(connect(args.db)) as conn:
        rows = conn.execute(query, params).fetchall()
    if not rows:
        print("no events")
        return
    for r in rows:
        print(
            f"[{r['id']}] {r['created_at']} {r['actor']} {r['action']}"
            f" (task {r['task_id'] or '-'}) {r['detail']}"
        )


def build_parser():
    parser = argparse.ArgumentParser(
        prog="orch",
        description="SQLite-backed message-passing CLI for multi-agent orchestration.",
    )
    parser.add_argument(
        "--db",
        default=os.environ.get("ORCH_DB", "orchestrator.db"),
        help="SQLite database path (default: $ORCH_DB or ./orchestrator.db)",
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p = sub.add_parser("init", help="Initialize the database schema")
    p.set_defaults(func=cmd_init)

    agent = sub.add_parser("agent", help="Manage agents")
    agent_sub = agent.add_subparsers(dest="agent_command", required=True)
    p = agent_sub.add_parser("register", help="Register an agent")
    p.add_argument("--id", required=True)
    p.add_argument("--role", required=True, choices=ROLES)
    p.add_argument("--workspace")
    p.add_argument("--pid", type=int)
    p.set_defaults(func=cmd_agent_register)
    p = agent_sub.add_parser("heartbeat", help="Record an agent heartbeat")
    p.add_argument("--id", required=True)
    p.set_defaults(func=cmd_agent_heartbeat)

    task = sub.add_parser("task", help="Manage tasks")
    task_sub = task.add_subparsers(dest="task_command", required=True)
    p = task_sub.add_parser("create", help="Create a task")
    p.add_argument("--title", required=True)
    p.add_argument("--spec", help="Task specification (inline text)")
    p.add_argument("--spec-file", help="Read the specification from a file")
    p.add_argument("--gitlab-issue", help="GitLab issue URL this task comes from")
    p.add_argument("--actor", default="orchestrator", help="Agent creating the task")
    p.set_defaults(func=cmd_task_create)
    p = task_sub.add_parser("list", help="List tasks")
    p.add_argument(
        "--status",
        choices=("open", "assigned", "in_progress", "in_review", "done", "blocked"),
    )
    p.set_defaults(func=cmd_task_list)
    p = task_sub.add_parser("claim", help="Atomically claim the oldest open task")
    p.add_argument("--agent", required=True, help="Agent claiming the task")
    p.add_argument(
        "--orchestrator",
        default="orchestrator",
        help="Agent id that sends the assign message (default: orchestrator)",
    )
    p.add_argument("--lease", type=int, default=DEFAULT_LEASE_SECONDS,
                   help="Lease duration in seconds before the task is requeued")
    p.set_defaults(func=cmd_task_claim)

    message = sub.add_parser("message", help="Send and receive messages")
    message_sub = message.add_subparsers(dest="message_command", required=True)
    p = message_sub.add_parser("send", help="Send a message to an agent")
    p.add_argument("--from", dest="from_agent", required=True)
    p.add_argument("--to", required=True)
    p.add_argument("--type", required=True, choices=MESSAGE_TYPES)
    p.add_argument("--task", type=int, help="Related task id")
    p.add_argument("--thread", help="Thread id (default: task-<id> or a random id)")
    p.add_argument("--body", help="Message body (inline text)")
    p.add_argument("--body-file", help="Read the message body from a file")
    p.add_argument("--payload", help="JSON payload string")
    p.add_argument("--idempotency-key", help="Deduplicate retries with this key")
    p.set_defaults(func=cmd_message_send)
    p = message_sub.add_parser("inbox", help="List messages sent to an agent")
    p.add_argument("--agent", required=True)
    p.add_argument("--all", action="store_true", help="Include acked/done messages")
    p.set_defaults(func=cmd_message_inbox)
    p = message_sub.add_parser("ack", help="Acknowledge a message")
    p.add_argument("--id", type=int, required=True)
    p.add_argument("--done", action="store_true",
                   help="Mark as done instead of just acknowledged")
    p.set_defaults(func=cmd_message_ack)

    event = sub.add_parser("event", help="Inspect the audit log")
    event_sub = event.add_subparsers(dest="event_command", required=True)
    p = event_sub.add_parser("list", help="List events")
    p.add_argument("--task", type=int, help="Filter by task id")
    p.set_defaults(func=cmd_event_list)

    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    if args.command != "init" and not Path(args.db).exists():
        fail(f"database '{args.db}' does not exist; run 'orch --db {args.db} init' first")
    try:
        args.func(args)
    except sqlite3.OperationalError as e:
        fail(str(e))


if __name__ == "__main__":
    main()
