CREATE TABLE IF NOT EXISTS agents (
    id              TEXT PRIMARY KEY,
    role            TEXT NOT NULL CHECK (role IN ('orchestrator', 'developer', 'reviewer', 'architect')),
    status          TEXT NOT NULL DEFAULT 'idle',
    workspace       TEXT,
    pid             INTEGER,
    last_heartbeat  TEXT
);

CREATE TABLE IF NOT EXISTS tasks (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    gitlab_issue  TEXT,
    title         TEXT NOT NULL,
    spec          TEXT NOT NULL DEFAULT '',
    status        TEXT NOT NULL DEFAULT 'open'
                  CHECK (status IN ('open', 'assigned', 'in_progress', 'implemented', 'in_review', 'done', 'blocked')),
    assignee      TEXT REFERENCES agents(id),
    lease_expires TEXT,
    created_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE IF NOT EXISTS messages (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    thread_id       TEXT NOT NULL,
    task_id         INTEGER REFERENCES tasks(id),
    from_agent      TEXT NOT NULL REFERENCES agents(id),
    to_agent        TEXT NOT NULL REFERENCES agents(id),
    type            TEXT NOT NULL
                    CHECK (type IN ('assign', 'result', 'question', 'answer',
                                    'review.request', 'review.verdict', 'escalate')),
    body            TEXT NOT NULL DEFAULT '',
    payload_json    TEXT NOT NULL DEFAULT '{}',
    status          TEXT NOT NULL DEFAULT 'pending'
                    CHECK (status IN ('pending', 'ack', 'done')),
    idempotency_key TEXT UNIQUE,
    created_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE IF NOT EXISTS artifacts (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id    INTEGER NOT NULL REFERENCES tasks(id),
    kind       TEXT NOT NULL,
    ref        TEXT NOT NULL,
    created_by TEXT NOT NULL REFERENCES agents(id),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE IF NOT EXISTS events (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id    INTEGER REFERENCES tasks(id),
    actor      TEXT NOT NULL,
    action     TEXT NOT NULL,
    detail     TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE IF NOT EXISTS workspaces (
    agent_id     TEXT PRIMARY KEY REFERENCES agents(id),
    workspace_id TEXT NOT NULL,
    tab_id       TEXT NOT NULL,
    pane_id      TEXT NOT NULL,
    cwd          TEXT NOT NULL,
    created_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE IF NOT EXISTS watch_state (
    agent_id               TEXT PRIMARY KEY REFERENCES agents(id),
    last_nudged_message_id INTEGER NOT NULL DEFAULT 0,
    last_nudge_at          TEXT
);

CREATE TABLE IF NOT EXISTS task_watch_state (
    task_id       INTEGER PRIMARY KEY REFERENCES tasks(id),
    last_status   TEXT NOT NULL,
    last_assignee TEXT,
    updated_at    TEXT
);

CREATE INDEX IF NOT EXISTS idx_messages_inbox ON messages (to_agent, status);
CREATE INDEX IF NOT EXISTS idx_messages_thread ON messages (thread_id);
CREATE INDEX IF NOT EXISTS idx_tasks_status ON tasks (status);
CREATE INDEX IF NOT EXISTS idx_events_task ON events (task_id);
