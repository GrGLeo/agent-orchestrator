mod common;

use std::io::Write;
use std::process::{Command, Stdio};

use common::{command, run_ok, scalar, scalar_i64};

fn register(db: &std::path::Path, id: &str, role: &str) {
    run_ok(command(db).args(["agent", "register", "--id", id, "--role", role]));
}

#[test]
fn task_message_review_flow() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("test.db");
    run_ok(command(&db).arg("init"));
    register(&db, "orchestrator", "orchestrator");
    register(&db, "dev-1", "developer");
    register(&db, "rev-1", "reviewer");
    run_ok(command(&db).args([
        "task",
        "create",
        "--title",
        "Implement login",
        "--spec",
        "OAuth2",
    ]));
    let claimed = run_ok(command(&db).args(["task", "claim", "--agent", "dev-1"]));
    assert!(claimed.contains("claimed task 1"));
    let inbox = run_ok(command(&db).args(["message", "inbox", "--agent", "dev-1"]));
    assert!(inbox.contains("pending assign"));
    assert!(inbox.contains("OAuth2"));

    run_ok(command(&db).args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    let review = run_ok(command(&db).args(["task", "request-review", "--id", "1"]));
    assert!(review.contains("rev-1"));
    assert_eq!(
        scalar(&db, "SELECT status FROM tasks WHERE id = 1"),
        "in_review"
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT to_agent FROM messages WHERE type = 'review.request'"
        ),
        "rev-1"
    );
    assert!(
        scalar_i64(
            &db,
            "SELECT COUNT(*) FROM outbox WHERE event_type = 'review.requested'"
        ) >= 1
    );
}

#[test]
fn idempotency_ack_and_lease_requeue() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("test.db");
    run_ok(command(&db).arg("init"));
    register(&db, "orchestrator", "orchestrator");
    register(&db, "dev-1", "developer");
    run_ok(command(&db).args([
        "message",
        "send",
        "--from",
        "orchestrator",
        "--to",
        "dev-1",
        "--type",
        "question",
        "--body",
        "Which provider?",
        "--idempotency-key",
        "q1",
    ]));
    let duplicate = run_ok(command(&db).args([
        "message",
        "send",
        "--from",
        "orchestrator",
        "--to",
        "dev-1",
        "--type",
        "question",
        "--body",
        "Which provider?",
        "--idempotency-key",
        "q1",
    ]));
    assert!(duplicate.contains("duplicate suppressed"));
    assert_eq!(scalar_i64(&db, "SELECT COUNT(*) FROM messages"), 1);
    run_ok(command(&db).args(["message", "ack", "--id", "1", "--done"]));
    assert!(
        run_ok(command(&db).args(["message", "inbox", "--agent", "dev-1"])).contains("inbox empty")
    );
    assert!(
        run_ok(command(&db).args(["message", "inbox", "--agent", "dev-1", "--all"]))
            .contains("done question")
    );

    run_ok(command(&db).args(["task", "create", "--title", "Lease task"]));
    run_ok(command(&db).args(["task", "claim", "--agent", "dev-1"]));
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE tasks SET lease_expires = '2000-01-01T00:00:00.000Z' WHERE id = 1",
        [],
    )
    .unwrap();
    drop(conn);
    let requeued = run_ok(command(&db).args(["task", "requeue"]));
    assert!(requeued.contains("requeued tasks: [1]"));
    assert_eq!(scalar(&db, "SELECT status FROM tasks WHERE id = 1"), "open");
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT COUNT(*) FROM messages WHERE type = 'assign' AND status = 'pending'"
        ),
        1
    );
}

#[test]
fn developer_permissions_and_auto_approve_root_key() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("test.db");
    let agents = temp.path().join("agents");
    let prompts = temp.path().join("prompts");
    run_ok(command(&db).args([
        "agent",
        "install-templates",
        "--agents-dir",
        agents.to_str().unwrap(),
        "--prompts-dir",
        prompts.to_str().unwrap(),
    ]));
    let path = agents.join("developer.toml");
    let data = std::fs::read_to_string(&path)
        .unwrap()
        .parse::<toml::Value>()
        .unwrap();
    for tool in ["write_file", "edit", "search_replace"] {
        assert_eq!(data["tools"][tool]["permission"].as_str(), Some("always"));
    }
    assert!(data.get("bypass_tool_permissions").is_none());
    assert!(data["tools"].get("bash").is_none());

    run_ok(command(&db).args([
        "agent",
        "install-templates",
        "--agents-dir",
        agents.to_str().unwrap(),
        "--prompts-dir",
        prompts.to_str().unwrap(),
        "--auto-approve",
        "--force",
    ]));
    let data = std::fs::read_to_string(&path)
        .unwrap()
        .parse::<toml::Value>()
        .unwrap();
    assert_eq!(data["bypass_tool_permissions"].as_bool(), Some(true));
    assert!(data["tools"]["search_replace"]
        .get("bypass_tool_permissions")
        .is_none());
}

#[test]
fn mcp_stdio_initialize_tools_and_calls() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("test.db");
    run_ok(command(&db).arg("init"));
    let mut child = Command::new(env!("CARGO_BIN_EXE_orch"))
        .args(["--db", db.to_str().unwrap(), "mcp", "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let requests = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"create_task","arguments":{"title":"MCP task"}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"list_tasks","arguments":{}}}"#,
    ];
    {
        let stdin = child.stdin.as_mut().unwrap();
        for request in requests {
            writeln!(stdin, "{request}").unwrap();
        }
    }
    drop(child.stdin.take());
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let responses: Vec<serde_json::Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(responses.len(), 4);
    assert_eq!(
        responses[0]["result"]["serverInfo"]["name"],
        "agent-orchestrator"
    );
    assert_eq!(
        responses[1]["result"]["tools"].as_array().unwrap().len(),
        10
    );
    assert_eq!(responses[2]["result"]["isError"], false);
    assert!(responses[3]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("MCP task"));
}

#[test]
fn init_migrates_legacy_status_constraint() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("legacy.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE tasks (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            gitlab_issue TEXT,
            title TEXT NOT NULL,
            spec TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL DEFAULT 'open'
              CHECK (status IN ('open', 'assigned', 'in_progress', 'in_review', 'done', 'blocked')),
            assignee TEXT,
            lease_expires TEXT,
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
        );
        INSERT INTO tasks (title, status) VALUES ('Legacy', 'done');",
    )
    .unwrap();
    drop(conn);

    run_ok(command(&db).arg("init"));
    assert_eq!(
        scalar(&db, "SELECT title FROM tasks WHERE id = 1"),
        "Legacy"
    );
    assert_eq!(scalar(&db, "SELECT status FROM tasks WHERE id = 1"), "done");
    register(&db, "dev-1", "developer");
    run_ok(command(&db).args(["task", "create", "--title", "New task"]));
    run_ok(command(&db).args([
        "task",
        "set-status",
        "--id",
        "2",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    assert!(
        command(&db)
            .args(["task", "set-status", "--id", "2", "--status", "bogus"])
            .output()
            .unwrap()
            .status
            .code()
            != Some(0)
    );
}

#[test]
fn mcp_install_is_idempotent_and_valid_toml() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("test.db");
    let config = temp.path().join("config.toml");
    let bin_dir = temp.path().join("bin");
    run_ok(command(&db).arg("init"));
    for _ in 0..2 {
        run_ok(command(&db).args([
            "mcp",
            "install",
            "--config-file",
            config.to_str().unwrap(),
            "--bin-dir",
            bin_dir.to_str().unwrap(),
        ]));
    }
    let text = std::fs::read_to_string(&config).unwrap();
    let parsed = text.parse::<toml::Value>().unwrap();
    assert_eq!(text.matches("# BEGIN agent-orchestrator MCP").count(), 1);
    assert_eq!(
        parsed["mcp_servers"][0]["command"].as_str(),
        Some(bin_dir.join("orch").to_str().unwrap())
    );
    assert_eq!(parsed["mcp_servers"][0]["args"][0].as_str(), Some("mcp"));
    assert!(parsed["mcp_servers"][0]["env"]["ORCH_DB"]
        .as_str()
        .unwrap()
        .ends_with("test.db"));
}

#[cfg(unix)]
#[test]
fn modern_vibe_install_omits_ignored_agent_settings() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("test.db");
    let vibe = temp.path().join("vibe");
    std::fs::write(&vibe, "#!/bin/sh\necho '--approval-policy <NAME>'\n").unwrap();
    let mut permissions = std::fs::metadata(&vibe).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&vibe, permissions).unwrap();
    let agents = temp.path().join("agents");
    let prompts = temp.path().join("prompts");
    run_ok(command(&db).args([
        "agent",
        "install-templates",
        "--agents-dir",
        agents.to_str().unwrap(),
        "--prompts-dir",
        prompts.to_str().unwrap(),
        "--vibe-binary",
        vibe.to_str().unwrap(),
    ]));
    let developer = std::fs::read_to_string(agents.join("developer.toml"))
        .unwrap()
        .parse::<toml::Value>()
        .unwrap();
    assert!(developer.get("description").is_some());
    assert_eq!(developer["system_prompt_id"].as_str(), Some("developer"));
    assert!(developer.get("safety").is_none());
    assert!(developer.get("tools").is_none());

    let output = run_ok(command(&db).args([
        "agent",
        "install-templates",
        "--agents-dir",
        agents.to_str().unwrap(),
        "--prompts-dir",
        prompts.to_str().unwrap(),
        "--vibe-binary",
        vibe.to_str().unwrap(),
        "--auto-approve",
        "--force",
    ]));
    assert!(output.contains("selects approval policy at launch"));
    let developer = std::fs::read_to_string(agents.join("developer.toml"))
        .unwrap()
        .parse::<toml::Value>()
        .unwrap();
    assert!(developer.get("bypass_tool_permissions").is_none());
}
