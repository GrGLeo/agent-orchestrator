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
    log_line("workspace create " + " ".join(args[2:]))
    print(json.dumps({"result": {
        "workspace": {"workspace_id": "w1"},
        "tab": {"tab_id": "w1:t1"},
        "root_pane": {"pane_id": "w1:p1"},
    }}))
elif args[:2] == ["tab", "create"]:
    log_line("tab create " + " ".join(args[2:]))
    print(json.dumps({"result": {"tab": {"tab_id": "w1:t2"}, "root_pane": {"pane_id": "w1:p2"}}}))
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
    return {"binary": str(binary), "log": log}


@pytest.fixture
def templates(tmp_path):
    agents = tmp_path / "vibe" / "agents"
    prompts = tmp_path / "vibe" / "prompts"
    install_templates(agents, prompts)
    return {"agents": agents, "prompts": prompts}


def do_up(db, fake_herdr, templates, cwd):
    result = run_cli(
        db, "up", "--cwd", str(cwd),
        "--herdr-binary", fake_herdr["binary"],
        "--agents-dir", str(templates["agents"]),
        "--prompts-dir", str(templates["prompts"]),
    )
    assert result.exit_code == 0, output(result)
    return result


def do_spawn(db, fake_herdr, templates, *argv):
    return run_cli(
        db, "spawn", "--herdr-binary", fake_herdr["binary"],
        "--agents-dir", str(templates["agents"]),
        "--prompts-dir", str(templates["prompts"]), *argv,
    )


def fetch_one(db, query, params=()):
    conn = connect(str(db))
    row = conn.execute(query, params).fetchone()
    conn.close()
    return row


def test_install_templates(tmp_path):
    agents = tmp_path / "agents"
    prompts = tmp_path / "prompts"
    result = run_cli(tmp_path / "x.db", "agent", "install-templates",
                     "--agents-dir", str(agents), "--prompts-dir", str(prompts))
    assert result.exit_code == 0, output(result)
    for role in ("orchestrator", "developer", "reviewer", "architect"):
        assert (agents / f"{role}.toml").is_file()
        assert (prompts / f"{role}.md").is_file()
    toml = (agents / "orchestrator.toml").read_text()
    assert 'system_prompt_id = "orchestrator"' in toml

    result = run_cli(tmp_path / "x.db", "agent", "install-templates",
                     "--agents-dir", str(agents), "--prompts-dir", str(prompts))
    assert "skipped" in output(result)
    result = run_cli(tmp_path / "x.db", "agent", "install-templates",
                     "--agents-dir", str(agents), "--prompts-dir", str(prompts),
                     "--force")
    assert "skipped" not in output(result)


def test_developer_template_allows_file_writes_without_full_auto_approve(tmp_path):
    agents = tmp_path / "agents"
    prompts = tmp_path / "prompts"
    install_templates(agents, prompts)
    data = tomllib.loads((agents / "developer.toml").read_text())
    assert data["tools"]["write_file"]["permission"] == "always"
    assert data["tools"]["edit"]["permission"] == "always"
    assert data["tools"]["search_replace"]["permission"] == "always"
    assert "bypass_tool_permissions" not in data
    assert "bash" not in data["tools"]


def test_up_launches_interactive_orchestrator(db, fake_herdr, templates, tmp_path):
    result = do_up(db, fake_herdr, templates, tmp_path)
    assert "workspace w1 ready" in output(result)

    agent = fetch_one(db, "SELECT * FROM agents WHERE id = 'orchestrator'")
    assert agent["role"] == "orchestrator"
    ws = fetch_one(db, "SELECT * FROM workspaces WHERE agent_id = 'orchestrator'")
    assert ws["pane_id"] == "w1:p1"
    assert ws["cwd"] == str(tmp_path)

    log = fake_herdr["log"].read_text()
    assert "pane run w1:p1" in log
    launch = log.split("pane run w1:p1 :: ")[1]
    assert "--agent orchestrator" in launch
    assert f"ORCH_DB={db}" in launch
    assert "export PATH=" in launch
    assert "--trust" in launch


def test_up_with_auto_approve(db, fake_herdr, templates, tmp_path):
    result = run_cli(db, "up", "--cwd", str(tmp_path),
                     "--herdr-binary", fake_herdr["binary"],
                     "--agents-dir", str(templates["agents"]),
                     "--prompts-dir", str(templates["prompts"]),
                     "--auto-approve")
    assert result.exit_code == 0, output(result)
    launch = fake_herdr["log"].read_text().split("pane run w1:p1 :: ")[1]
    assert "--auto-approve" in launch


def test_up_without_templates_fails(db, fake_herdr, tmp_path):
    result = run_cli(db, "up", "--cwd", str(tmp_path),
                     "--herdr-binary", fake_herdr["binary"],
                     "--agents-dir", str(tmp_path / "nope"),
                     "--prompts-dir", str(tmp_path / "nope"))
    assert result.exit_code != 0
    assert "install-templates" in output(result)


def test_spawn_creates_pane_and_assigns_task(db, fake_herdr, templates, tmp_path):
    do_up(db, fake_herdr, templates, tmp_path)
    run_cli(db, "task", "create", "--title", "Implement login",
            "--spec", "Add OAuth2 login")

    result = do_spawn(db, fake_herdr, templates,
                      "--agent", "dev-1", "--role", "developer", "--task", "1")
    assert result.exit_code == 0, output(result)
    assert "started in tab w1:t2 (pane w1:p2) with task 1" in output(result)

    agent = fetch_one(db, "SELECT * FROM agents WHERE id = 'dev-1'")
    assert agent["role"] == "developer"
    ws = fetch_one(db, "SELECT * FROM workspaces WHERE agent_id = 'dev-1'")
    assert ws["pane_id"] == "w1:p2"
    assert ws["tab_id"] == "w1:t2"
    assert ws["workspace_id"] == "w1"

    message = fetch_one(db, "SELECT * FROM messages WHERE to_agent = 'dev-1'")
    assert message["type"] == "assign"
    assert message["status"] == "ack"  # delivered in the launch prompt, not inbox
    assert message["task_id"] == 1
    assert message["from_agent"] == "orchestrator"

    log = fake_herdr["log"].read_text()
    assert "tab create" in log
    assert "--workspace w1" in log
    launch = log.split("pane run w1:p2 :: ")[1]
    assert "--agent developer" in launch
    assert "dev-1" in launch
    assert "Add OAuth2 login" in launch  # ticket delivered once, in the prompt


def test_spawn_without_up_fails(db, fake_herdr, templates, tmp_path):
    result = do_spawn(db, fake_herdr, templates,
                      "--agent", "dev-1", "--role", "developer")
    assert result.exit_code != 0
    assert "orch up" in output(result)


def test_spawn_rejects_id_with_different_role(db, fake_herdr, templates, tmp_path):
    do_up(db, fake_herdr, templates, tmp_path)
    result = do_spawn(db, fake_herdr, templates,
                      "--agent", "dev-1", "--role", "developer")
    assert result.exit_code == 0, output(result)
    result = do_spawn(db, fake_herdr, templates,
                      "--agent", "dev-1", "--role", "reviewer")
    assert result.exit_code != 0
    assert "already registered as 'developer'" in output(result)


def test_task_set_status(db):
    run_cli(db, "task", "create", "--title", "Implement login")
    result = run_cli(db, "task", "set-status", "--id", "1",
                     "--status", "in_progress", "--actor", "dev-1")
    assert result.exit_code == 0, output(result)
    task = fetch_one(db, "SELECT * FROM tasks WHERE id = 1")
    assert task["status"] == "in_progress"
    event = fetch_one(db, "SELECT * FROM events WHERE action = 'task.status_changed'")
    assert event["actor"] == "dev-1"

    result = run_cli(db, "task", "set-status", "--id", "99", "--status", "done")
    assert result.exit_code != 0
    assert "task 99 not found" in output(result)
