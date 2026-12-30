import asyncio
import json

import pytest
from mcp.shared.memory import create_connected_server_and_client_session
from typer.testing import CliRunner

from orch.cli import app
from orch.db import connect
from orch.interactive import install_templates
from orch.mcp_server import CONFIG_BEGIN, mcp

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
    log_line("tab create " + " ".join(args[2:]))
    print(json.dumps({"result": {"tab": {"tab_id": "w1:t2"}, "root_pane": {"pane_id": "w1:p2"}}}))
elif args[:2] == ["tab", "close"]:
    log_line("tab close " + args[2])
    print(json.dumps({"result": {}}))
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


def call_tool(tool, args):
    async def run():
        async with create_connected_server_and_client_session(
            mcp._mcp_server
        ) as session:
            return await session.call_tool(tool, args)

    result = asyncio.run(run())
    text = result.content[0].text
    try:
        payload = json.loads(text)
    except json.JSONDecodeError:
        payload = text
    return result, payload


def list_tools():
    async def run():
        async with create_connected_server_and_client_session(
            mcp._mcp_server
        ) as session:
            return await session.list_tools()

    return asyncio.run(run())


@pytest.fixture
def db(tmp_path, monkeypatch):
    path = tmp_path / "test.db"
    result = run_cli(path, "init")
    assert result.exit_code == 0, output(result)
    monkeypatch.setenv("ORCH_DB", str(path))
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


def register(db, agent_id, role):
    result = run_cli(db, "agent", "register", "--id", agent_id, "--role", role)
    assert result.exit_code == 0, output(result)


def test_mcp_lists_tools(db):
    names = {t.name for t in list_tools().tools}
    assert {
        "spawn_agent", "create_task", "send_message", "read_inbox",
        "ack_message", "list_tasks", "set_task_status", "list_agents",
        "request_review", "stop_agent",
    } <= names


def test_mcp_task_lifecycle(db):
    result, payload = call_tool("create_task", {"title": "Implement login",
                                                "spec": "Add OAuth2 login"})
    assert not result.isError
    assert payload["task_id"] == 1

    result, payload = call_tool("set_task_status",
                                {"task_id": 1, "status": "in_progress"})
    assert not result.isError
    result, payload = call_tool("list_tasks", {"status": "in_progress"})
    assert len(payload["tasks"]) == 1
    assert payload["tasks"][0]["title"] == "Implement login"

    result, _ = call_tool("set_task_status", {"task_id": 1, "status": "bogus"})
    assert result.isError


def test_mcp_messaging(db):
    register(db, "orchestrator", "orchestrator")
    register(db, "dev-1", "developer")
    call_tool("create_task", {"title": "Implement login"})

    result, payload = call_tool("send_message", {
        "from_agent": "orchestrator", "to_agent": "dev-1", "type": "assign",
        "task_id": 1, "body": "Please implement.", "idempotency_key": "a1",
    })
    assert not result.isError
    assert payload["duplicate"] is False
    message_id = payload["message_id"]

    result, payload = call_tool("send_message", {
        "from_agent": "orchestrator", "to_agent": "dev-1", "type": "assign",
        "task_id": 1, "body": "Please implement.", "idempotency_key": "a1",
    })
    assert payload["duplicate"] is True
    assert payload["message_id"] == message_id

    result, payload = call_tool("read_inbox", {"agent_id": "dev-1"})
    assert len(payload["messages"]) == 1
    assert payload["messages"][0]["body"] == "Please implement."

    call_tool("ack_message", {"message_id": message_id})
    result, payload = call_tool("read_inbox", {"agent_id": "dev-1"})
    assert payload["messages"] == []
    result, payload = call_tool("read_inbox", {"agent_id": "dev-1",
                                               "include_all": True})
    assert len(payload["messages"]) == 1

    result, _ = call_tool("send_message", {
        "from_agent": "orchestrator", "to_agent": "dev-1", "type": "bogus",
        "body": "x",
    })
    assert result.isError


def test_mcp_spawn_agent_with_ticket(db, fake_herdr, templates, tmp_path):
    register(db, "orchestrator", "orchestrator")
    result = run_cli(db, "up", "--cwd", str(tmp_path),
                     "--herdr-binary", fake_herdr["binary"],
                     "--agents-dir", str(templates["agents"]),
                     "--prompts-dir", str(templates["prompts"]))
    assert result.exit_code == 0, output(result)

    result, payload = call_tool("spawn_agent", {
        "agent_id": "dev-1",
        "role": "developer",
        "prompt": "Implement OAuth2 login with GitHub",
        "auto_approve": True,
        "herdr_binary": fake_herdr["binary"],
        "agents_dir": str(templates["agents"]),
        "prompts_dir": str(templates["prompts"]),
    })
    assert not result.isError, payload
    assert payload["pane_id"] == "w1:p2"
    assert payload["tab_id"] == "w1:t2"
    assert payload["task_id"] == 1  # task created from the prompt

    conn = connect(str(db))
    task = conn.execute("SELECT * FROM tasks WHERE id = 1").fetchone()
    message = conn.execute(
        "SELECT * FROM messages WHERE to_agent = 'dev-1'").fetchone()
    agent = conn.execute("SELECT * FROM agents WHERE id = 'dev-1'").fetchone()
    conn.close()
    assert "Implement OAuth2 login with GitHub" in task["spec"]
    assert message["type"] == "assign"
    assert message["status"] == "ack"  # delivered once, in the launch prompt
    assert "Implement OAuth2 login with GitHub" in message["body"]
    assert agent["role"] == "developer"
    log = fake_herdr["log"].read_text()
    assert "pane run w1:p2" in log
    assert "--auto-approve" in log
    assert "Implement OAuth2 login with GitHub" in log  # ticket in prompt


def test_mcp_request_review(db):
    register(db, "orchestrator", "orchestrator")
    register(db, "rev-1", "reviewer")
    call_tool("create_task", {"title": "Implement login"})

    result, payload = call_tool("request_review", {"task_id": 1})
    assert not result.isError, payload
    assert payload["reviewer_id"] == "rev-1"
    assert payload["status"] == "in_review"

    result, payload = call_tool("read_inbox", {"agent_id": "rev-1"})
    assert payload["messages"][0]["type"] == "review.request"
    result, payload = call_tool("list_tasks", {})
    assert payload["tasks"][0]["status"] == "in_review"

    result, _ = call_tool("request_review", {"task_id": 99})
    assert result.isError


def test_mcp_stop_agent(db, fake_herdr, templates, tmp_path):
    register(db, "orchestrator", "orchestrator")
    result = run_cli(db, "up", "--cwd", str(tmp_path),
                     "--herdr-binary", fake_herdr["binary"],
                     "--agents-dir", str(templates["agents"]),
                     "--prompts-dir", str(templates["prompts"]))
    assert result.exit_code == 0, output(result)
    result = run_cli(db, "spawn", "--agent", "dev-1", "--role", "developer",
                     "--herdr-binary", fake_herdr["binary"],
                     "--agents-dir", str(templates["agents"]),
                     "--prompts-dir", str(templates["prompts"]))
    assert result.exit_code == 0, output(result)

    result, payload = call_tool("stop_agent", {
        "agent_id": "dev-1", "herdr_binary": fake_herdr["binary"],
    })
    assert not result.isError, payload
    assert payload["status"] == "stopped"
    assert "tab close w1:t2" in fake_herdr["log"].read_text()


def test_mcp_install_config(db, tmp_path):
    config = tmp_path / "config.toml"
    config.write_text('active_model = "devstral"\n')
    result = run_cli(db, "mcp", "install", "--config-file", str(config))
    assert result.exit_code == 0, output(result)
    text = config.read_text()
    assert 'active_model = "devstral"' in text  # existing config preserved
    assert "[[mcp_servers]]" in text
    assert 'name = "agent-orchestrator"' in text
    assert 'transport = "stdio"' in text
    assert f"ORCH_DB = {json.dumps(str(db))}" in text
    assert 'args = ["mcp", "serve"]' in text

    result = run_cli(db, "mcp", "install", "--config-file", str(config))
    assert result.exit_code == 0, output(result)
    assert config.read_text().count(CONFIG_BEGIN) == 1  # replaced, not duplicated


def test_mcp_install_refuses_table_format_mcp_servers(db, tmp_path):
    config = tmp_path / "config.toml"
    original = '[mcp_servers]\nmy-server = { command = "other" }\n'
    config.write_text(original)
    result = run_cli(db, "mcp", "install", "--config-file", str(config))
    assert result.exit_code != 0
    assert "array of tables" in output(result)
    assert config.read_text() == original  # untouched


def test_mcp_install_replaces_empty_inline_mcp_servers_key(db, tmp_path):
    config = tmp_path / "config.toml"
    config.write_text('mcp_servers = []\nactive_model = "devstral"\n')
    result = run_cli(db, "mcp", "install", "--config-file", str(config))
    assert result.exit_code == 0, output(result)
    assert "removed empty inline" in output(result)
    text = config.read_text()
    assert "mcp_servers = []" not in text
    assert "[[mcp_servers]]" in text
    assert 'active_model = "devstral"' in text
    import tomllib
    tomllib.loads(text)  # valid TOML


def test_mcp_install_refuses_nonempty_inline_mcp_servers_key(db, tmp_path):
    config = tmp_path / "config.toml"
    original = ('mcp_servers = [{name = "other", transport = "stdio",'
                ' command = "other"}]\n')
    config.write_text(original)
    result = run_cli(db, "mcp", "install", "--config-file", str(config))
    assert result.exit_code != 0
    assert "non-empty inline" in output(result)
    assert config.read_text() == original


def test_mcp_install_refuses_invalid_existing_toml(db, tmp_path):
    config = tmp_path / "config.toml"
    original = "this is not = valid = toml\n"
    config.write_text(original)
    result = run_cli(db, "mcp", "install", "--config-file", str(config))
    assert result.exit_code != 0
    assert "invalid TOML" in output(result)
    assert config.read_text() == original
