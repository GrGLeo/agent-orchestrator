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
    base_commit_override TEXT,
    merged_commit TEXT,
    merged_at     TEXT,
    created_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE IF NOT EXISTS task_dependencies (
    task_id           INTEGER NOT NULL REFERENCES tasks(id),
    depends_on_task_id INTEGER NOT NULL REFERENCES tasks(id),
    created_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (task_id, depends_on_task_id),
    CHECK (task_id != depends_on_task_id)
);

CREATE INDEX IF NOT EXISTS idx_task_dependencies_dependency
ON task_dependencies (depends_on_task_id, task_id);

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

CREATE TABLE IF NOT EXISTS task_workspaces (
    task_id      INTEGER PRIMARY KEY REFERENCES tasks(id),
    worktree_path TEXT NOT NULL UNIQUE,
    branch       TEXT NOT NULL UNIQUE,
    base_commit  TEXT NOT NULL,
    head_commit  TEXT,
    state        TEXT NOT NULL,
    created_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE IF NOT EXISTS review_candidates (
    review_message_id INTEGER PRIMARY KEY REFERENCES messages(id),
    task_id           INTEGER NOT NULL REFERENCES tasks(id),
    reviewer_id       TEXT NOT NULL REFERENCES agents(id),
    base_commit       TEXT NOT NULL,
    head_commit       TEXT NOT NULL,
    forge_pull_request_ref TEXT,
    state             TEXT NOT NULL,
    created_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE INDEX IF NOT EXISTS idx_review_candidates_task
ON review_candidates (task_id, review_message_id);

CREATE TABLE IF NOT EXISTS watch_state (
    agent_id               TEXT PRIMARY KEY REFERENCES agents(id),
    last_nudged_message_id INTEGER NOT NULL DEFAULT 0,
    last_nudge_at          TEXT
);

CREATE TABLE IF NOT EXISTS notification_receipts (
    agent_id    TEXT NOT NULL REFERENCES agents(id),
    message_id  INTEGER NOT NULL REFERENCES messages(id),
    notified_at TEXT NOT NULL,
    task_status TEXT,
    PRIMARY KEY (agent_id, message_id)
);

CREATE TABLE IF NOT EXISTS task_watch_state (
    task_id       INTEGER PRIMARY KEY REFERENCES tasks(id),
    last_status   TEXT NOT NULL,
    last_assignee TEXT,
    last_event_id INTEGER NOT NULL DEFAULT 0,
    updated_at    TEXT
);

CREATE TABLE IF NOT EXISTS outbox (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    event_type  TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE IF NOT EXISTS bus_state (
    id             INTEGER PRIMARY KEY CHECK (id = 1),
    last_outbox_id INTEGER NOT NULL DEFAULT 0
);

INSERT OR IGNORE INTO bus_state (id, last_outbox_id) VALUES (1, 0);

CREATE TRIGGER IF NOT EXISTS trg_tasks_created_outbox
AFTER INSERT ON tasks
BEGIN
    INSERT INTO outbox (event_type, payload_json) VALUES (
        'task.created',
        json_object(
            'v', 1,
            'type', 'task.created',
            'ts', strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
            'source', COALESCE(NEW.assignee, 'orchestrator'),
            'task_id', NEW.id,
            'thread_id', 'task-' || NEW.id,
            'data', json_object(
                'title', NEW.title,
                'status', NEW.status,
                'assignee', NEW.assignee
            )
        )
    );
END;

CREATE TRIGGER IF NOT EXISTS trg_tasks_changed_outbox
AFTER UPDATE OF status, assignee ON tasks
FOR EACH ROW
WHEN NEW.status != OLD.status OR NEW.assignee IS NOT OLD.assignee
BEGIN
    INSERT INTO outbox (event_type, payload_json) VALUES (
        CASE WHEN NEW.status != OLD.status
             THEN 'task.status_changed'
             ELSE 'task.assignee_changed' END,
        json_object(
            'v', 1,
            'type', CASE WHEN NEW.status != OLD.status
                         THEN 'task.status_changed'
                         ELSE 'task.assignee_changed' END,
            'ts', strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
            'source', COALESCE(NEW.assignee, OLD.assignee, 'orchestrator'),
            'task_id', NEW.id,
            'thread_id', 'task-' || NEW.id,
            'data', json_object(
                'from', OLD.status,
                'to', NEW.status,
                'from_assignee', OLD.assignee,
                'assignee', NEW.assignee
            )
        )
    );
END;

CREATE TRIGGER IF NOT EXISTS trg_messages_created_outbox
AFTER INSERT ON messages
BEGIN
    INSERT INTO outbox (event_type, payload_json) VALUES (
        'message.created',
        json_object(
            'v', 1,
            'type', 'message.created',
            'ts', strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
            'source', NEW.from_agent,
            'task_id', NEW.task_id,
            'thread_id', NEW.thread_id,
            'data', json_object(
                'message_id', NEW.id,
                'from', NEW.from_agent,
                'to', NEW.to_agent,
                'message_type', NEW.type,
                'status', NEW.status
            )
        )
    );
END;

CREATE TRIGGER IF NOT EXISTS trg_agents_registered_outbox
AFTER INSERT ON agents
BEGIN
    INSERT INTO outbox (event_type, payload_json) VALUES (
        'agent.registered',
        json_object(
            'v', 1,
            'type', 'agent.registered',
            'ts', strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
            'source', NEW.id,
            'data', json_object('role', NEW.role, 'status', NEW.status)
        )
    );
END;

CREATE TRIGGER IF NOT EXISTS trg_agents_status_outbox
AFTER UPDATE OF status ON agents
FOR EACH ROW
WHEN NEW.status != OLD.status
BEGIN
    INSERT INTO outbox (event_type, payload_json) VALUES (
        'agent.status_changed',
        json_object(
            'v', 1,
            'type', 'agent.status_changed',
            'ts', strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
            'source', NEW.id,
            'data', json_object('from', OLD.status, 'to', NEW.status)
        )
    );
END;

CREATE INDEX IF NOT EXISTS idx_messages_inbox ON messages (to_agent, status);
CREATE INDEX IF NOT EXISTS idx_messages_thread ON messages (thread_id);
CREATE INDEX IF NOT EXISTS idx_tasks_status ON tasks (status);
CREATE INDEX IF NOT EXISTS idx_events_task ON events (task_id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_messages_one_active_assign_per_task
ON messages (task_id)
WHERE task_id IS NOT NULL AND type = 'assign' AND status IN ('pending', 'ack');
