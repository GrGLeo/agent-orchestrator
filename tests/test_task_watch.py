import json
import threading
import time

import pytest
from typer.testing import CliRunner

from orch.bus import send_wake
from orch.cli import app
from orch.db import connect
from orch.interactive import install_templates
from orch.watch import run_watch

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
    log_line(f"tab create n={n} " + " ".join(args[2:]))
    print(json.dumps({"result": {"tab": {"tab_id": f"w1:t{n}"},
                                   "root_pane": {"pane_id": f"w1:p{n}"}}}))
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


def do_watch(env, *argv):
    result = run_cli(env["db"], "watch", "--once",
                     "--herdr-binary", env["herdr"], *argv)
    assert result.exit_code == 0, output(result)
    parsed = json.loads(output(result))
    assert parsed["bus_errors"] == [], parsed["bus_errors"]
    return parsed


def fetch_one(env, query, params=()):
    conn = connect(str(env["db"]))
    row = conn.execute(query, params).fetchone()
    conn.close()
    return row


def setup_dev_and_task(env):
    do_up(env)
    run_cli(env["db"], "task", "create", "--title", "Implement login")
    do_spawn(env, "--agent", "dev-1", "--role", "developer", "--task", "1")
    do_watch(env)  # baseline: records task state (spawn ticket was delivered
    # in the launch prompt, so there is no inbox nudge for it)


def test_task_done_notifies_orchestrator(env):
    setup_dev_and_task(env)
    run_cli(env["db"], "task", "set-status", "--id", "1",
            "--status", "implemented", "--actor", "dev-1")

    result = do_watch(env)
    assert len(result["task_changes"]) == 1
    change = result["task_changes"][0]
    assert change["task_id"] == 1
    assert change["to"] == "implemented"

    log = env["log"].read_text()
    nudge = [l for l in log.splitlines() if "pane run w1:p1" in l and "Task 1" in l]
    assert nudge, "orchestrator pane was not nudged about the task change"
    assert "implemented" in nudge[0]
    event = fetch_one(env, "SELECT * FROM events WHERE action = 'watch.task_changed'")
    assert event["task_id"] == 1


def test_auto_review_routes_done_task_to_reviewer(env):
    setup_dev_and_task(env)
    do_spawn(env, "--agent", "rev-1", "--role", "reviewer")  # pane w1:p3
    do_watch(env)  # baseline for the reviewer too
    run_cli(env["db"], "task", "set-status", "--id", "1",
            "--status", "implemented", "--actor", "dev-1")

    result = do_watch(env, "--auto-review")
    assert len(result["reviews_requested"]) == 1
    review = result["reviews_requested"][0]
    assert review["reviewer_id"] == "rev-1"
    assert review["status"] == "in_review"

    task = fetch_one(env, "SELECT * FROM tasks WHERE id = 1")
    assert task["status"] == "in_review"
    message = fetch_one(env, "SELECT * FROM messages WHERE type = 'review.request'")
    assert message["to_agent"] == "rev-1"
    assert message["status"] == "pending"
    assert message["task_id"] == 1

    # The reviewer is nudged in the same tick via its new pending message.
    log = env["log"].read_text()
    assert "pane run w1:p3" in log
    assert "[orch-watch]" in [l for l in log.splitlines() if "w1:p3" in l][-1]


def test_auto_review_without_reviewer_only_notifies(env):
    setup_dev_and_task(env)
    run_cli(env["db"], "task", "set-status", "--id", "1",
            "--status", "implemented", "--actor", "dev-1")

    result = do_watch(env, "--auto-review")
    assert result["reviews_requested"] == []
    assert "review_error" in result["task_changes"][0]
    task = fetch_one(env, "SELECT * FROM tasks WHERE id = 1")
    assert task["status"] == "implemented"  # not moved without a reviewer
    assert "Task 1" in env["log"].read_text()


def test_auto_review_does_not_retrigger_on_final_done(env):
    setup_dev_and_task(env)
    do_spawn(env, "--agent", "rev-1", "--role", "reviewer")
    do_watch(env)
    run_cli(env["db"], "task", "set-status", "--id", "1",
            "--status", "implemented", "--actor", "dev-1")
    result = do_watch(env, "--auto-review")
    assert len(result["reviews_requested"]) == 1

    # Reviewer approves: in_review -> done must NOT request another review.
    run_cli(env["db"], "task", "set-status", "--id", "1",
            "--status", "done", "--actor", "rev-1")
    result = do_watch(env, "--auto-review")
    assert result["reviews_requested"] == []
    task = fetch_one(env, "SELECT * FROM tasks WHERE id = 1")
    assert task["status"] == "done"
    conn = connect(str(env["db"]))
    count = conn.execute(
        "SELECT COUNT(*) AS n FROM messages WHERE type = 'review.request'"
    ).fetchone()["n"]
    conn.close()
    assert count == 1


def test_request_review_cli(env):
    do_up(env)
    do_spawn(env, "--agent", "rev-1", "--role", "reviewer")
    run_cli(env["db"], "task", "create", "--title", "Implement login")

    result = run_cli(env["db"], "task", "request-review", "--id", "1")
    assert result.exit_code == 0, output(result)
    assert "in_review" in output(result)
    assert "rev-1" in output(result)
    task = fetch_one(env, "SELECT * FROM tasks WHERE id = 1")
    assert task["status"] == "in_review"

    result = run_cli(env["db"], "task", "request-review", "--id", "99")
    assert result.exit_code != 0
    assert "task 99 not found" in output(result)


def wait_for(predicate, timeout=4.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(0.02)
    return False


def test_outbox_replays_events_after_watcher_downtime(env):
    setup_dev_and_task(env)
    do_spawn(env, "--agent", "rev-1", "--role", "reviewer")
    do_watch(env)
    run_cli(env["db"], "task", "set-status", "--id", "1",
            "--status", "implemented", "--actor", "dev-1")

    # No watcher is running: the event is durable but not yet acted on.
    task = fetch_one(env, "SELECT * FROM tasks WHERE id = 1")
    assert task["status"] == "implemented"

    result = do_watch(env, "--auto-review")
    assert result["bus_events"] >= 1
    assert len(result["reviews_requested"]) == 1
    task = fetch_one(env, "SELECT * FROM tasks WHERE id = 1")
    assert task["status"] == "in_review"

    # Replay is idempotent: the next tick has no new outbox rows and does
    # not request another review.
    result = do_watch(env, "--auto-review")
    assert result["bus_events"] == 0
    assert result["reviews_requested"] == []


def test_socket_wakeup_beats_long_poll_interval(env, monkeypatch):
    setup_dev_and_task(env)
    do_spawn(env, "--agent", "rev-1", "--role", "reviewer")
    do_watch(env)
    sock = env["cwd"] / "bus.sock"
    monkeypatch.setenv("ORCH_BUS_SOCK", str(sock))
    stop = threading.Event()
    errors = []

    def target():
        try:
            run_watch(
                str(env["db"]), interval=60.0,
                herdr_binary=env["herdr"], auto_review=True,
                stop_event=stop,
            )
        except Exception as e:  # pragma: no cover - asserted below
            errors.append(e)

    thread = threading.Thread(target=target, daemon=True)
    thread.start()
    try:
        ready = wait_for(
            lambda: sock.exists()
            and send_wake(str(env["db"]), source="test-ready")
        )
        assert ready, "watcher socket did not start"

        run_cli(env["db"], "task", "set-status", "--id", "1",
                "--status", "implemented", "--actor", "dev-1")

        # The poll interval is 60s; only the socket wakeup can make this
        # complete within the timeout.
        assert wait_for(
            lambda: fetch_one(
                env, "SELECT status FROM tasks WHERE id = 1"
            )["status"] == "in_review"
        ), "socket wakeup did not trigger outbox processing"
        message = fetch_one(
            env, "SELECT * FROM messages WHERE type = 'review.request'"
        )
        assert message["to_agent"] == "rev-1"
    finally:
        stop.set()
        thread.join(timeout=3)
    assert not thread.is_alive()
    assert errors == []
