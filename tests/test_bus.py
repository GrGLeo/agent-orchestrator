import select

import pytest

from orch.bus import (
    BusError,
    BusListener,
    decode_outbox_row,
    emit_event,
    send_wake,
)
from orch.db import connect, init_db


@pytest.fixture
def db(tmp_path):
    path = tmp_path / "bus.db"
    init_db(str(path))
    return path


def add_agent(conn, agent_id, role="developer"):
    conn.execute(
        "INSERT INTO agents (id, role) VALUES (?, ?)", (agent_id, role)
    )


def outbox_events(conn):
    rows = conn.execute("SELECT * FROM outbox ORDER BY id").fetchall()
    return [decode_outbox_row(row) for row in rows]


def test_triggers_emit_structured_task_events(db):
    conn = connect(str(db))
    with conn:
        add_agent(conn, "orchestrator", "orchestrator")
        add_agent(conn, "dev-1")
        conn.execute(
            "INSERT INTO tasks (title, spec) VALUES ('Implement login', 'OAuth2')"
        )
        conn.execute(
            "UPDATE tasks SET status = 'implemented', assignee = 'dev-1'"
            " WHERE id = 1"
        )
    events = outbox_events(conn)
    conn.close()

    created = next(e for e in events if e["type"] == "task.created")
    assert created["v"] == 1
    assert created["task_id"] == 1
    assert created["thread_id"] == "task-1"
    assert created["data"]["title"] == "Implement login"
    assert isinstance(created["id"], int)

    changed = next(e for e in events if e["type"] == "task.status_changed")
    assert changed["source"] == "dev-1"
    assert changed["data"]["from"] == "open"
    assert changed["data"]["to"] == "implemented"
    assert changed["data"]["assignee"] == "dev-1"
    assert "pane_id" not in changed["data"]
    assert "tab_id" not in changed["data"]


def test_message_trigger_includes_delivery_status(db):
    conn = connect(str(db))
    with conn:
        add_agent(conn, "orchestrator", "orchestrator")
        add_agent(conn, "dev-1")
        conn.execute("INSERT INTO tasks (title) VALUES ('Task')")
        conn.execute(
            "INSERT INTO messages (thread_id, task_id, from_agent, to_agent,"
            " type, body) VALUES ('task-1', 1, 'orchestrator', 'dev-1',"
            " 'question', 'Pending question')"
        )
        conn.execute(
            "INSERT INTO messages (thread_id, task_id, from_agent, to_agent,"
            " type, body, status) VALUES ('task-1', 1, 'orchestrator', 'dev-1',"
            " 'assign', 'Delivered ticket', 'ack')"
        )
    events = [e for e in outbox_events(conn) if e["type"] == "message.created"]
    conn.close()

    assert events[0]["data"]["to"] == "dev-1"
    assert events[0]["data"]["status"] == "pending"
    assert events[0]["data"]["message_type"] == "question"
    assert events[1]["data"]["status"] == "ack"
    assert events[1]["data"]["message_type"] == "assign"


def test_emit_event_returns_outbox_id_and_decodable_envelope(db):
    conn = connect(str(db))
    with conn:
        event_id = emit_event(
            conn,
            "review.requested",
            "orchestrator",
            {"reviewer_id": "rev-1", "message_id": 8},
            task_id=1,
            thread_id="task-1",
        )
    row = conn.execute(
        "SELECT * FROM outbox WHERE id = ?", (event_id,)
    ).fetchone()
    event = decode_outbox_row(row)
    conn.close()
    assert event["id"] == event_id
    assert event["type"] == "review.requested"
    assert event["data"]["reviewer_id"] == "rev-1"
    assert event["task_id"] == 1


def test_socket_wakeup_roundtrip(db, tmp_path):
    path = tmp_path / "bus.sock"
    assert send_wake(str(db), socket_path=path) is False  # no listener

    listener = BusListener(path)
    try:
        assert send_wake(str(db), source="test", socket_path=path) is True
        readable, _, _ = select.select([listener.socket], [], [], 1.0)
        assert readable
        events = listener.read_wakes()
    finally:
        listener.close()

    assert len(events) == 1
    assert events[0]["type"] == "outbox.wake"
    assert events[0]["source"] == "test"
    assert events[0]["v"] == 1
    assert not path.exists()  # close removes the socket file


def test_second_active_listener_is_refused(db, tmp_path):
    path = tmp_path / "bus.sock"
    listener = BusListener(path)
    try:
        with pytest.raises(BusError, match="another watcher"):
            BusListener(path)
    finally:
        listener.close()


def test_invalid_wakeup_json_is_rejected(db, tmp_path):
    import socket

    path = tmp_path / "bus.sock"
    listener = BusListener(path)
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
            sock.connect(str(path))
            sock.sendall(b"not-json\n")
        select.select([listener.socket], [], [], 1.0)
        with pytest.raises(BusError, match="invalid wakeup JSON"):
            listener.read_wakes()
    finally:
        listener.close()
