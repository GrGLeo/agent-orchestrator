import json
import tomllib

import pytest
from typer.testing import CliRunner

from orch.cli import app
from orch.db import connect
from orch.interactive import install_templates

runner = CliRunner()

FAKE_HERD = """#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
log = os.environ.get("FAKE_HERD_LOG")
def log_line(line):
    if log:
        with open(log, "a") as f:
            f.write(line + "\\n")
if args[:2] == ["workspace", "create"]:
    print(json.dumps({"result": {
        "workspace": {"workspace_id": "w1"},
        "tab": {"tab_id": "w1:t1"},
        "root_pane": {"pane_id": "w1:p1"},
    }}))
elif args[:2] == ["tab", "create"]:
    print(json.dumps({"result": {"tab": {"tab_id": "w1:t2"}, "root_pane": {"pane_id": "w1:p2"}}}))
elif args[:2] == ["pane", "get"]:
    dead = os.environ.get("FAKE_HERD_DEAD_PANES", "").split(",")
    if args[2] in dead:
        sys.stderr.write(json.dumps({"error": "pane not found"}))
        sys.exit(1)
    print(json.dumps({"result": {"pane": {"pane_id": args[2]}}}))
elif args[:2] == ["pane", "run"]:
    log_line("pane run " + args[2] + " :: " + args[3])
    print(json.dumps({"result": {"pane_id": args[2]}}))
else:
    sys.stderr.write(json.dumps({"error": "unknown command"}))
    sys.exit(1)
"""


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


@pytest.fixture
def fake_herdr(tmp_path, monkeypatch):
    binary = tmp_path / "herdr"
    binary.write_text(FAKE_HERD)
    binary.chmod(0o755)
    log = tmp_path / "herd.log"
    monkeypatch.setenv("FAKE_HERD_LOG", str(log))
    monkeypatch.delenv("FAKE_HERD_DEAD_PANES", raising=False)
    return {"binary": str(binary), "log": log}


@pytest.fixture
def templates(tmp_path):
    agents = tmp_path / "vibe" / "agents"
    prompts = tmp_path / "vibe" / "prompts"
    install_templates(agents, prompts)
    return {"agents": agents, "prompts": prompts}


def do_up(db, fake_herdr, templates, cwd):
    result = run_cli(db, "up", "--cwd", str(cwd),
                     "--herdr-binary", fake_herdr["binary"],
                     "--agents-dir", str(templates["agents"]),
                     "--prompts-dir", str(templates["prompts"]))
    assert result.exit_code == 0, output(result)


def do_spawn(db, fake_herdr, templates, *argv):
    result = run_cli(db, "spawn", "--herdr-binary", fake_herdr["binary"],
                     "--agents-dir", str(templates["agents"]),
                     "--prompts-dir", str(templates["prompts"]), *argv)
    assert result.exit_code == 0, output(result)


def do_watch(db, fake_herdr):
    result = run_cli(db, "watch", "--once",
                     "--herdr-binary", fake_herdr["binary"])
    assert result.exit_code == 0, output(result)
    parsed = json.loads(output(result))
    assert parsed["bus_errors"] == [], parsed["bus_errors"]
    return parsed


def fetch_one(db, query, params=()):
    conn = connect(str(db))
    row = conn.execute(query, params).fetchone()
    conn.close()
    return row


def test_watch_nudges_each_message_once(db, fake_herdr, templates, tmp_path):
    do_up(db, fake_herdr, templates, tmp_path)
    run_cli(db, "task", "create", "--title", "Implement login")
    do_spawn(db, fake_herdr, templates,
             "--agent", "dev-1", "--role", "developer", "--task", "1")
    # Spawn delivers the ticket in the launch prompt (assign = ack), so new
    # mail must arrive separately to trigger a nudge.
    run_cli(db, "message", "send", "--from", "orchestrator", "--to", "dev-1",
            "--type", "question", "--task", "1", "--body", "Which provider?")

    result = do_watch(db, fake_herdr)
    assert result["nudged"] == ["dev-1"]
    assert result["offline"] == []
    log = fake_herdr["log"].read_text()
    assert "[orch-watch]" in log
    assert "orch message inbox --agent dev-1" in log
    assert "pane run w1:p2" in log

    result = do_watch(db, fake_herdr)
    assert result["nudged"] == []  # no repeat nudge for the same message
    assert fake_herdr["log"].read_text().count("[orch-watch]") == 1

    # Dev replies: the orchestrator gets nudged on the next tick.
    run_cli(db, "message", "send", "--from", "dev-1", "--to", "orchestrator",
            "--type", "result", "--task", "1", "--body", "Implemented.")
    result = do_watch(db, fake_herdr)
    assert result["nudged"] == ["orchestrator"]
    assert "pane run w1:p1" in fake_herdr["log"].read_text()


def test_watch_marks_dead_pane_offline_and_recovers(db, fake_herdr, templates,
                                                    tmp_path, monkeypatch):
    do_up(db, fake_herdr, templates, tmp_path)
    run_cli(db, "task", "create", "--title", "Implement login")
    do_spawn(db, fake_herdr, templates,
             "--agent", "dev-1", "--role", "developer", "--task", "1")
    run_cli(db, "message", "send", "--from", "orchestrator", "--to", "dev-1",
            "--type", "question", "--task", "1", "--body", "Which provider?")

    monkeypatch.setenv("FAKE_HERD_DEAD_PANES", "w1:p2")
    result = do_watch(db, fake_herdr)
    assert result["offline"] == ["dev-1"]
    assert result["nudged"] == []  # never nudge a dead pane
    agent = fetch_one(db, "SELECT * FROM agents WHERE id = 'dev-1'")
    assert agent["status"] == "offline"
    event = fetch_one(db, "SELECT * FROM events WHERE action = 'watch.offline'")
    assert event is not None
    assert "[orch-watch]" not in fake_herdr["log"].read_text()

    monkeypatch.delenv("FAKE_HERD_DEAD_PANES")
    do_watch(db, fake_herdr)
    agent = fetch_one(db, "SELECT * FROM agents WHERE id = 'dev-1'")
    assert agent["status"] == "idle"
    assert agent["last_heartbeat"] is not None


def test_watch_no_pending_messages_no_nudge(db, fake_herdr, templates, tmp_path):
    do_up(db, fake_herdr, templates, tmp_path)
    result = do_watch(db, fake_herdr)
    assert result["nudged"] == []
    assert result["offline"] == []
    assert result["task_changes"] == []
    assert result["reviews_requested"] == []
    assert "[orch-watch]" not in fake_herdr["log"].read_text()


def test_install_templates_auto_approve_is_opt_in(db, tmp_path):
    agents = tmp_path / "agents"
    prompts = tmp_path / "prompts"
    result = run_cli(db, "agent", "install-templates",
                     "--agents-dir", str(agents), "--prompts-dir", str(prompts))
    assert result.exit_code == 0, output(result)
    assert "bypass_tool_permissions" not in (agents / "developer.toml").read_text()

    result = run_cli(db, "agent", "install-templates",
                     "--agents-dir", str(agents), "--prompts-dir", str(prompts),
                     "--auto-approve", "--force")
    assert result.exit_code == 0, output(result)
    data = tomllib.loads((agents / "developer.toml").read_text())
    assert data["bypass_tool_permissions"] is True  # root key, not in a table
    assert "bypass_tool_permissions" not in data["tools"]["search_replace"]
