import sqlite3

import pytest

from orch.db import connect, init_db

OLD_TASKS_SQL = """
CREATE TABLE tasks (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    gitlab_issue  TEXT,
    title         TEXT NOT NULL,
    spec          TEXT NOT NULL DEFAULT '',
    status        TEXT NOT NULL DEFAULT 'open'
                  CHECK (status IN ('open', 'assigned', 'in_progress', 'in_review', 'done', 'blocked')),
    assignee      TEXT,
    lease_expires TEXT,
    created_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
)
"""


def test_init_migrates_old_tasks_status_constraint(tmp_path):
    db = tmp_path / "old.db"
    conn = sqlite3.connect(str(db))
    conn.execute(OLD_TASKS_SQL)
    conn.execute(
        "INSERT INTO tasks (title, spec, status) VALUES ('Legacy', 'spec', 'done')"
    )
    conn.commit()
    conn.close()

    init_db(str(db))

    conn = connect(str(db))
    row = conn.execute("SELECT * FROM tasks WHERE id = 1").fetchone()
    assert row["title"] == "Legacy"
    assert row["status"] == "done"  # existing rows preserved

    cur = conn.execute(
        "INSERT INTO tasks (title, status) VALUES ('New', 'implemented')"
    )
    assert cur.lastrowid == 2  # autoincrement continues
    with pytest.raises(sqlite3.IntegrityError):
        conn.execute("INSERT INTO tasks (title, status) VALUES ('Bad', 'bogus')")
    conn.rollback()

    # Child tables still reference the rebuilt tasks table.
    conn.execute("INSERT INTO agents (id, role) VALUES ('dev-1', 'developer')")
    conn.execute(
        "INSERT INTO messages (thread_id, task_id, from_agent, to_agent, type)"
        " VALUES ('task-1', 1, 'dev-1', 'dev-1', 'question')"
    )
    conn.commit()
    sql = conn.execute(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'tasks'"
    ).fetchone()["sql"]
    conn.close()
    assert "implemented" in sql


def test_fresh_db_status_constraint(tmp_path):
    db = tmp_path / "fresh.db"
    init_db(str(db))
    conn = connect(str(db))
    conn.execute("INSERT INTO tasks (title, status) VALUES ('A', 'implemented')")
    conn.execute("INSERT INTO tasks (title, status) VALUES ('B', 'done')")
    with pytest.raises(sqlite3.IntegrityError):
        conn.execute("INSERT INTO tasks (title, status) VALUES ('C', 'bogus')")
    conn.close()
