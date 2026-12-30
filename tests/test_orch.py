import sqlite3

import pytest
from typer.testing import CliRunner

from orch.cli import app
from orch.db import connect, iso, utcnow

runner = CliRunner()


def run_cli(db, *argv):
    return runner.invoke(app, ["--db", str(db), *argv])


def output(result):
    text = result.output or ""
    try:
        text += result.stderr or ""
    except (ValueError, AttributeError):
        pass
    return text


@pytest.fixture
def db(tmp_path):
    path = tmp_path / "test.db"
    result = run_cli(path, "init")
    assert result.exit_code == 0, output(result)
    return path


def register(db, agent_id, role):
    result = run_cli(db, "agent", "register", "--id", agent_id, "--role", role)
    assert result.exit_code == 0, output(result)


def test_full_orchestrator_developer_loop(db):
    register(db, "orchestrator", "orchestrator")
    register(db, "dev-1", "developer")

    result = run_cli(db, "task", "create", "--title", "Implement login",
                     "--spec", "Add OAuth2 login", "--gitlab-issue",
                     "https://gitlab.com/example/proj/-/issues/1")
    assert result.exit_code == 0, output(result)
    result = run_cli(db, "task", "create", "--title", "Write docs")
    assert result.exit_code == 0, output(result)

    result = run_cli(db, "task", "claim", "--agent", "dev-1")
    assert "claimed task 1" in output(result)
    result = run_cli(db, "task", "claim", "--agent", "dev-1")
    assert "claimed task 2" in output(result)
    result = run_cli(db, "task", "claim", "--agent", "dev-1")
    assert "no open tasks" in output(result)

    result = run_cli(db, "message", "inbox", "--agent", "dev-1")
    assert "assign" in output(result)
    assert "Add OAuth2 login" in output(result)

    result = run_cli(db, "message", "send", "--from", "dev-1", "--to", "orchestrator",
                     "--type", "question", "--task", "1",
                     "--body", "Which OAuth2 provider?",
                     "--idempotency-key", "q1")
    assert result.exit_code == 0, output(result)
    result = run_cli(db, "message", "send", "--from", "dev-1", "--to", "orchestrator",
                     "--type", "question", "--task", "1",
                     "--body", "Which OAuth2 provider?",
                     "--idempotency-key", "q1")
    assert "duplicate suppressed" in output(result)

    result = run_cli(db, "message", "inbox", "--agent", "orchestrator")
    assert output(result).count("question") == 1
    assert "Which OAuth2 provider?" in output(result)

    result = run_cli(db, "message", "ack", "--id", "3")
    assert result.exit_code == 0, output(result)
    result = run_cli(db, "message", "inbox", "--agent", "orchestrator")
    assert "inbox empty" in output(result)
    result = run_cli(db, "message", "inbox", "--agent", "orchestrator", "--all")
    assert "ack question" in output(result)

    result = run_cli(db, "event", "list", "--task", "1")
    assert "task.created" in output(result)
    assert "task.claimed" in output(result)
    assert "message.sent" in output(result)
    assert "message.ack" in output(result)


def test_expired_lease_is_requeued(db):
    register(db, "orchestrator", "orchestrator")
    register(db, "dev-1", "developer")
    register(db, "dev-2", "developer")
    run_cli(db, "task", "create", "--title", "Implement login")
    run_cli(db, "task", "claim", "--agent", "dev-1")

    conn = connect(str(db))
    with conn:
        conn.execute(
            "UPDATE tasks SET lease_expires = '2000-01-01T00:00:00.000Z'"
        )
    conn.close()

    result = run_cli(db, "task", "claim", "--agent", "dev-2")
    assert "claimed task 1" in output(result)
    conn = connect(str(db))
    task = conn.execute("SELECT * FROM tasks WHERE id = 1").fetchone()
    conn.close()
    assert task["assignee"] == "dev-2"


def test_claim_requires_registered_agent(db):
    register(db, "orchestrator", "orchestrator")
    run_cli(db, "task", "create", "--title", "Implement login")
    result = run_cli(db, "task", "claim", "--agent", "ghost")
    assert result.exit_code != 0
    assert "unknown agent 'ghost'" in output(result)


def test_duplicate_agent_registration_fails(db):
    register(db, "dev-1", "developer")
    result = run_cli(db, "agent", "register", "--id", "dev-1", "--role", "developer")
    assert result.exit_code != 0
    assert "already registered" in output(result)


def test_send_validates_payload_and_agents(db):
    register(db, "dev-1", "developer")
    result = run_cli(db, "message", "send", "--from", "dev-1", "--to", "dev-1",
                     "--type", "question", "--payload", "{invalid")
    assert result.exit_code != 0
    assert "invalid --payload JSON" in output(result)
    result = run_cli(db, "message", "send", "--from", "dev-1", "--to", "ghost",
                     "--type", "question")
    assert result.exit_code != 0
    assert "unknown agent 'ghost'" in output(result)


def test_send_rejects_invalid_type(db):
    register(db, "dev-1", "developer")
    result = run_cli(db, "message", "send", "--from", "dev-1", "--to", "dev-1",
                     "--type", "nonsense")
    assert result.exit_code != 0


def test_ack_unknown_message_fails(db):
    result = run_cli(db, "message", "ack", "--id", "99")
    assert result.exit_code != 0
    assert "message 99 not found" in output(result)


def test_commands_fail_on_uninitialized_database(tmp_path):
    missing = tmp_path / "missing.db"
    result = run_cli(missing, "task", "list")
    assert result.exit_code != 0
    assert "does not exist" in output(result)


def test_python_timestamps_match_sqlite_format(db):
    conn = connect(str(db))
    sqlite_ts = conn.execute(
        "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now') AS ts"
    ).fetchone()["ts"]
    conn.close()
    python_ts = iso(utcnow())
    assert len(python_ts) == len(sqlite_ts)
    assert python_ts.endswith("Z") and python_ts[19] == "."
    assert sqlite_ts.endswith("Z") and sqlite_ts[19] == "."


def test_wal_mode_enabled(db):
    conn = sqlite3.connect(str(db))
    mode = conn.execute("PRAGMA journal_mode").fetchone()[0]
    conn.close()
    assert mode == "wal"
