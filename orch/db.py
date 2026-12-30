import sqlite3
from datetime import datetime, timezone
from pathlib import Path

SCHEMA_PATH = Path(__file__).with_name("schema.sql")
DEFAULT_LEASE_SECONDS = 300


def utcnow() -> datetime:
    return datetime.now(timezone.utc)


def iso(dt: datetime) -> str:
    return dt.strftime("%Y-%m-%dT%H:%M:%S.") + f"{dt.microsecond // 1000:03d}Z"


def connect(db_path: str) -> sqlite3.Connection:
    conn = sqlite3.connect(db_path, timeout=30)
    conn.row_factory = sqlite3.Row
    conn.execute("PRAGMA journal_mode=WAL")
    conn.execute("PRAGMA busy_timeout=30000")
    conn.execute("PRAGMA foreign_keys=ON")
    return conn


TASKS_TABLE_SQL = """
CREATE TABLE tasks_new (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    gitlab_issue  TEXT,
    title         TEXT NOT NULL,
    spec          TEXT NOT NULL DEFAULT '',
    status        TEXT NOT NULL DEFAULT 'open'
                  CHECK (status IN ('open', 'assigned', 'in_progress', 'implemented', 'in_review', 'done', 'blocked')),
    assignee      TEXT REFERENCES agents(id),
    lease_expires TEXT,
    created_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
)
"""


def _tasks_needs_status_migration(conn) -> bool:
    row = conn.execute(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'tasks'"
    ).fetchone()
    return row is not None and "implemented" not in row["sql"]


def _migrate_tasks_status(conn) -> None:
    """Rebuild tasks with the extended status CHECK (adds 'implemented').

    Keep TASKS_TABLE_SQL in sync with tasks in schema.sql. Foreign keys are
    disabled during the rebuild; the schema script runs afterwards and
    recreates indexes and any missing tables.
    """
    conn.execute("PRAGMA foreign_keys=OFF")
    try:
        with conn:
            conn.execute(TASKS_TABLE_SQL)
            conn.execute(
                "INSERT INTO tasks_new (id, gitlab_issue, title, spec, status,"
                " assignee, lease_expires, created_at)"
                " SELECT id, gitlab_issue, title, spec, status, assignee,"
                " lease_expires, created_at FROM tasks"
            )
            conn.execute("DROP TABLE tasks")
            conn.execute("ALTER TABLE tasks_new RENAME TO tasks")
    finally:
        conn.execute("PRAGMA foreign_keys=ON")


def init_db(db_path: str) -> None:
    conn = connect(db_path)
    try:
        if _tasks_needs_status_migration(conn):
            _migrate_tasks_status(conn)
        with conn:
            conn.executescript(SCHEMA_PATH.read_text())
    finally:
        conn.close()
