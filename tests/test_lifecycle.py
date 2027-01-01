import json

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
def next_id():
    p = os.environ["FAKE_HERD_COUNTER"]
    n = int(open(p).read()) if os.path.exists(p) else 1
    n += 1
    open(p, "w").write(str(n))
    return n
if args[:2] == ["workspace", "create"]:
    print(json.dumps({"result": {
        "workspace": {"workspace_id": "w1"},
        "tab": {"tab_id": "w1:t1"},
        "root_pane": {"pane_id": "w1:p1"},
    }}))
elif args[:2] == ["tab", "create"]:
    n = next_id()
    log_line(f"tab create n={n}")
    print(json.dumps({"result": {"tab": {"tab_id": f"w1:t{n}"},
                                   "root_pane": {"pane_id": f"w1:p{n}"}}}))
elif args[:2] == ["tab", "close"]:
    log_line("tab close " + args[2])
    print(json.dumps({"result": {}}))
elif args[:2] == ["pane", "get"]:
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
def env(tmp_path, monkeypatch):
    db = tmp_path / "test.db"
    result = run_cli(db, "init")
    assert result.exit_code == 0, output(result)
    binary = tmp_path / "herdr"
    binary.write_text(FAKE_HERD)
    binary.chmod(0o755)
    log = tmp_path / "herd.log"
    counter = tmp_path / "counter"
    counter.write_text("1")
    monkeypatch.setenv("FAKE_HERD_LOG", str(log))
    monkeypatch.setenv("FAKE_HERD_COUNTER", str(counter))
    agents = tmp_path / "vibe" / "agents"
    prompts = tmp_path / "vibe" / "prompts"
    install_templates(agents, prompts)
    return {
        "db": db, "herdr": str(binary), "log": log,
        "agents": agents, "prompts": prompts, "cwd": tmp_path,
    }


def do_up(env):
    result = run_cli(env["db"], "up", "--cwd", str(env["cwd"]),
                     "--herdr-binary", env["herdr"],
                     "--agents-dir", str(env["agents"]),
                     "--prompts-dir", str(env["prompts"]))
    assert result.exit_code == 0, output(result)


def do_spawn(env, *argv):
    result = run_cli(env["db"], "spawn", "--herdr-binary", env["herdr"],
                     "--agents-dir", str(env["agents"]),
                     "--prompts-dir", str(env["prompts"]), *argv)
    assert result.exit_code == 0, output(result)
    return result


def do_stop(env, *argv):
    return run_cli(env["db"], "agent", "stop",
                   "--herdr-binary", env["herdr"], *argv)


def do_watch(env):
    result = run_cli(env["db"], "watch", "--once",
                     "--herdr-binary", env["herdr"])
    assert result.exit_code == 0, output(result)
    parsed = json.loads(output(result))
    assert parsed["bus_errors"] == [], parsed["bus_errors"]
    return parsed


def fetch_one(env, query, params=()):
    conn = connect(str(env["db"]))
    row = conn.execute(query, params).fetchone()
    conn.close()
    return row


def test_stop_idle_agent_closes_tab_and_watch_ignores_it(env):
    do_up(env)
    do_spawn(env, "--agent", "dev-1", "--role", "developer")

    result = do_stop(env, "--agent", "dev-1")
    assert result.exit_code == 0, output(result)
    assert "stopped" in output(result)
    assert "tab close w1:t2" in env["log"].read_text()

    agent = fetch_one(env, "SELECT * FROM agents WHERE id = 'dev-1'")
    assert agent["status"] == "stopped"
    assert fetch_one(env, "SELECT * FROM workspaces WHERE agent_id = 'dev-1'") is None

    result = do_watch(env)
    assert result["offline"] == []
    assert fetch_one(env, "SELECT * FROM events WHERE action = 'watch.offline'") is None


def test_stop_with_active_task_requires_force(env):
    do_up(env)
    run_cli(env["db"], "task", "create", "--title", "Implement login")
    do_spawn(env, "--agent", "dev-1", "--role", "developer", "--task", "1")
    run_cli(env["db"], "task", "set-status", "--id", "1",
            "--status", "in_progress", "--actor", "dev-1")

    result = do_stop(env, "--agent", "dev-1")
    assert result.exit_code != 0
    assert "active tasks [1]" in output(result)
    assert "tab close" not in env["log"].read_text()

    result = do_stop(env, "--agent", "dev-1", "--force")
    assert result.exit_code == 0, output(result)
    assert "requeued tasks [1]" in output(result)
    task = fetch_one(env, "SELECT * FROM tasks WHERE id = 1")
    assert task["status"] == "open"
    assert task["assignee"] is None


def test_respawn_same_agent_id_after_stop(env):
    do_up(env)
    do_spawn(env, "--agent", "dev-1", "--role", "developer")
    result = do_stop(env, "--agent", "dev-1")
    assert result.exit_code == 0, output(result)

    run_cli(env["db"], "task", "create", "--title", "New fix")
    result = do_spawn(env, "--agent", "dev-1", "--role", "developer", "--task", "1")
    assert "tab w1:t3" in output(result)  # fresh tab, same agent id
    agent = fetch_one(env, "SELECT * FROM agents WHERE id = 'dev-1'")
    assert agent["status"] == "idle"
    ws = fetch_one(env, "SELECT * FROM workspaces WHERE agent_id = 'dev-1'")
    assert ws["pane_id"] == "w1:p3"


def test_stop_orchestrator_is_refused(env):
    do_up(env)
    result = do_stop(env, "--agent", "orchestrator")
    assert result.exit_code != 0
    assert "orchestrator" in output(result)
