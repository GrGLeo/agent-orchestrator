import json

import pytest
from typer.testing import CliRunner

from orch.cli import app
from orch.db import connect

runner = CliRunner()

FAKE_HERD = """#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
if args[:2] == ["workspace", "create"]:
    print(json.dumps({"result": {
        "workspace": {"workspace_id": "w1"},
        "tab": {"tab_id": "w1:t1"},
        "root_pane": {"pane_id": "w1:p1"},
    }}))
elif args[:2] == ["pane", "run"]:
    if os.environ.get("FAKE_HERD_FAIL_PANE"):
        sys.stderr.write(json.dumps({"error": "pane unavailable"}))
        sys.exit(1)
    with open(os.environ["FAKE_HERD_LOG"], "a") as f:
        f.write(args[2] + "\\n" + args[3] + "\\n")
    print(json.dumps({"result": {"pane_id": args[2]}}))
else:
    sys.stderr.write(json.dumps({"error": "unknown command"}))
    sys.exit(1)
"""

FAKE_VIBE = """#!/usr/bin/env python3
import json, os, sys
with open(os.environ["FAKE_VIBE_LOG"], "a") as f:
    f.write(json.dumps(sys.argv[1:]) + "\\n")
print("Implemented the task successfully.")
sys.exit(int(os.environ.get("FAKE_VIBE_EXIT", "0")))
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


def write_exe(path, content):
    path.write_text(content)
    path.chmod(0o755)
    return str(path)


@pytest.fixture
def db(tmp_path):
    path = tmp_path / "test.db"
    result = run_cli(path, "init")
    assert result.exit_code == 0, output(result)
    return path


@pytest.fixture
def fake_bins(tmp_path, monkeypatch):
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    herd_log = tmp_path / "herd.log"
    vibe_log = tmp_path / "vibe.log"
    monkeypatch.setenv("FAKE_HERD_LOG", str(herd_log))
    monkeypatch.setenv("FAKE_VIBE_LOG", str(vibe_log))
    monkeypatch.delenv("FAKE_HERD_FAIL_PANE", raising=False)
    monkeypatch.delenv("FAKE_VIBE_EXIT", raising=False)
    return {
        "herdr": write_exe(bin_dir / "herdr", FAKE_HERD),
        "vibe": write_exe(bin_dir / "vibe", FAKE_VIBE),
        "herd_log": herd_log,
        "vibe_log": vibe_log,
    }


def register(db, agent_id, role):
    result = run_cli(db, "agent", "register", "--id", agent_id, "--role", role)
    assert result.exit_code == 0, output(result)


def setup_agents(db):
    register(db, "orchestrator", "orchestrator")
    register(db, "dev-1", "developer")


def create_workspace(db, fake_bins, cwd):
    result = run_cli(db, "workspace", "create", "--agent", "dev-1",
                     "--cwd", str(cwd), "--label", "dev-1",
                     "--herdr-binary", fake_bins["herdr"])
    assert result.exit_code == 0, output(result)
    return result


def assign_task(db, title="Implement login"):
    result = run_cli(db, "task", "create", "--title", title,
                     "--spec", "Add OAuth2 login")
    assert result.exit_code == 0, output(result)
    result = run_cli(db, "message", "send", "--from", "orchestrator",
                     "--to", "dev-1", "--type", "assign", "--task", "1",
                     "--body", "Please implement this.")
    assert result.exit_code == 0, output(result)


def launch(db, fake_bins):
    result = run_cli(db, "supervisor", "run", "--agent", "dev-1", "--once",
                     "--herdr-binary", fake_bins["herdr"])
    assert result.exit_code == 0, output(result)
    return result


def run_worker(db, fake_bins):
    return run_cli(db, "worker", "run", "--agent", "dev-1", "--message", "1",
                   "--vibe-binary", fake_bins["vibe"],
                   "--heartbeat-interval", "0.05")


def fetch_one(db, query, params=()):
    conn = connect(str(db))
    row = conn.execute(query, params).fetchone()
    conn.close()
    return row


def test_workspace_create_registers_pane(db, fake_bins, tmp_path):
    setup_agents(db)
    cwd = tmp_path / "proj"
    cwd.mkdir()
    result = create_workspace(db, fake_bins, cwd)
    assert "w1" in output(result)
    row = fetch_one(db, "SELECT * FROM workspaces WHERE agent_id = 'dev-1'")
    assert row["workspace_id"] == "w1"
    assert row["pane_id"] == "w1:p1"
    assert row["cwd"] == str(cwd)


def test_supervisor_launches_worker_in_pane(db, fake_bins, tmp_path):
    setup_agents(db)
    create_workspace(db, fake_bins, tmp_path)
    assign_task(db)
    result = launch(db, fake_bins)
    assert "launched: [1]" in output(result)

    log = fake_bins["herd_log"].read_text()
    assert "w1:p1" in log
    assert "worker run --agent dev-1 --message 1" in log

    message = fetch_one(db, "SELECT * FROM messages WHERE id = 1")
    assert message["status"] == "ack"
    task = fetch_one(db, "SELECT * FROM tasks WHERE id = 1")
    assert task["status"] == "in_progress"
    assert task["assignee"] == "dev-1"
    assert task["lease_expires"] is not None


def test_worker_posts_result_and_completes_task(db, fake_bins, tmp_path):
    setup_agents(db)
    create_workspace(db, fake_bins, tmp_path)
    assign_task(db)
    launch(db, fake_bins)
    lease_before = fetch_one(db, "SELECT lease_expires FROM tasks WHERE id = 1")[0]

    result = run_worker(db, fake_bins)
    assert result.exit_code == 0, output(result)
    assert "task implemented" in output(result)

    message = fetch_one(db, "SELECT * FROM messages WHERE id = 1")
    assert message["status"] == "done"
    task = fetch_one(db, "SELECT * FROM tasks WHERE id = 1")
    assert task["status"] == "implemented"
    assert task["lease_expires"] > lease_before  # worker heartbeats extend the lease

    result_msg = fetch_one(db, "SELECT * FROM messages WHERE type = 'result'")
    assert result_msg["from_agent"] == "dev-1"
    assert result_msg["to_agent"] == "orchestrator"
    assert result_msg["status"] == "pending"
    assert "Implemented the task successfully." in result_msg["body"]
    assert json.loads(result_msg["payload_json"])["exit_code"] == 0

    artifact = fetch_one(db, "SELECT * FROM artifacts WHERE kind = 'result'")
    assert artifact["task_id"] == 1

    vibe_args = json.loads(fake_bins["vibe_log"].read_text().splitlines()[0])
    assert "-p" in vibe_args
    prompt = vibe_args[vibe_args.index("-p") + 1]
    assert "Implement login" in prompt
    assert "Add OAuth2 login" in prompt
    assert vibe_args[vibe_args.index("--workdir") + 1] == str(tmp_path)


def test_worker_failure_blocks_task(db, fake_bins, tmp_path, monkeypatch):
    monkeypatch.setenv("FAKE_VIBE_EXIT", "3")
    setup_agents(db)
    create_workspace(db, fake_bins, tmp_path)
    assign_task(db)
    launch(db, fake_bins)

    result = run_worker(db, fake_bins)
    assert result.exit_code == 0, output(result)
    assert "task blocked" in output(result)
    task = fetch_one(db, "SELECT * FROM tasks WHERE id = 1")
    assert task["status"] == "blocked"
    result_msg = fetch_one(db, "SELECT * FROM messages WHERE type = 'result'")
    assert json.loads(result_msg["payload_json"])["exit_code"] == 3


def test_worker_auto_approve_flag(db, fake_bins, tmp_path):
    setup_agents(db)
    create_workspace(db, fake_bins, tmp_path)
    assign_task(db)
    launch(db, fake_bins)
    result = run_cli(db, "worker", "run", "--agent", "dev-1", "--message", "1",
                     "--vibe-binary", fake_bins["vibe"],
                     "--heartbeat-interval", "0.05", "--auto-approve")
    assert result.exit_code == 0, output(result)
    vibe_args = json.loads(fake_bins["vibe_log"].read_text().splitlines()[0])
    assert "--auto-approve" in vibe_args


def test_expired_lease_requeues_and_relaunches(db, fake_bins, tmp_path):
    setup_agents(db)
    create_workspace(db, fake_bins, tmp_path)
    assign_task(db)
    launch(db, fake_bins)

    conn = connect(str(db))
    with conn:
        conn.execute(
            "UPDATE tasks SET lease_expires = '2000-01-01T00:00:00.000Z'"
        )
    conn.close()

    result = run_cli(db, "task", "requeue")
    assert "requeued tasks: [1]" in output(result)
    task = fetch_one(db, "SELECT * FROM tasks WHERE id = 1")
    assert task["status"] == "open"
    message = fetch_one(db, "SELECT * FROM messages WHERE id = 1")
    assert message["status"] == "pending"

    launch(db, fake_bins)
    log = fake_bins["herd_log"].read_text()
    assert log.count("worker run --agent dev-1 --message 1") == 2


def test_supervisor_without_workspace_fails(db, fake_bins):
    setup_agents(db)
    assign_task(db)
    result = run_cli(db, "supervisor", "run", "--agent", "dev-1", "--once",
                     "--herdr-binary", fake_bins["herdr"])
    assert result.exit_code != 0
    assert "no workspace" in output(result)


def test_herdr_failure_is_recovered_via_lease(db, fake_bins, tmp_path,
                                              monkeypatch):
    monkeypatch.setenv("FAKE_HERD_FAIL_PANE", "1")
    setup_agents(db)
    create_workspace(db, fake_bins, tmp_path)
    assign_task(db)
    result = run_cli(db, "supervisor", "run", "--agent", "dev-1", "--once",
                     "--herdr-binary", fake_bins["herdr"])
    assert result.exit_code == 0, output(result)
    assert "nothing to launch" in output(result)
    # A failed pane run may still have started the worker: do not relaunch
    # blindly, wait for the lease to expire instead.
    message = fetch_one(db, "SELECT * FROM messages WHERE id = 1")
    assert message["status"] == "ack"
    task = fetch_one(db, "SELECT * FROM tasks WHERE id = 1")
    assert task["status"] == "in_progress"
    event = fetch_one(db, "SELECT * FROM events WHERE action = 'supervisor.launch_failed'")
    assert event is not None

    monkeypatch.delenv("FAKE_HERD_FAIL_PANE")
    conn = connect(str(db))
    with conn:
        conn.execute(
            "UPDATE tasks SET lease_expires = '2000-01-01T00:00:00.000Z'"
        )
    conn.close()
    run_cli(db, "task", "requeue")
    launch(db, fake_bins)
    message = fetch_one(db, "SELECT * FROM messages WHERE id = 1")
    assert message["status"] == "ack"
    assert "worker run --agent dev-1 --message 1" in fake_bins["herd_log"].read_text()


def test_worker_rejects_non_assign_message(db, fake_bins, tmp_path):
    setup_agents(db)
    create_workspace(db, fake_bins, tmp_path)
    run_cli(db, "task", "create", "--title", "Implement login")
    run_cli(db, "message", "send", "--from", "dev-1", "--to", "dev-1",
            "--type", "question", "--task", "1", "--body", "hello?")
    result = run_worker(db, fake_bins)
    assert result.exit_code != 0
    assert "only execute 'assign'" in output(result)
