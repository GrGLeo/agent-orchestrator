mod common;

use std::io::Write;
use std::process::{Command, Stdio};

use common::{
    command, init_git_repo, register_primary_workspace, run_err, run_ok, scalar, scalar_i64,
};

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
    let project = temp.path().join("project");
    init_git_repo(&project);
    register_primary_workspace(&db, &project);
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
    assert_eq!(
        scalar(
            &db,
            "SELECT status FROM messages WHERE type = 'review.request'"
        ),
        "pending"
    );
    assert!(scalar(
        &db,
        "SELECT payload_json FROM messages WHERE type = 'review.request'"
    )
    .contains("inbox"));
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

    let project = temp.path().join("project");
    init_git_repo(&project);
    register_primary_workspace(&db, &project);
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
        0
    );
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT COUNT(*) FROM messages WHERE type = 'assign' AND status = 'done'"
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
    register(&db, "orchestrator", "orchestrator");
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
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"create_task","arguments":{"title":"Dependent MCP task","depends_on":[1]}}}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"create_task","arguments":{"title":"Missing dependency","depends_on":[99]}}}"#,
        r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"list_tasks","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"set_task_status","arguments":{"task_id":2,"status":"implemented","actor":"orchestrator"}}}"#,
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
    assert_eq!(responses.len(), 7);
    assert_eq!(
        responses[0]["result"]["serverInfo"]["name"],
        "agent-orchestrator"
    );
    let tools = responses[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 10);
    let create_task = tools
        .iter()
        .find(|tool| tool["name"] == "create_task")
        .unwrap();
    assert_eq!(
        create_task["inputSchema"]["properties"]["depends_on"]["type"],
        "array"
    );
    assert_eq!(responses[2]["result"]["isError"], false);
    assert_eq!(responses[3]["result"]["isError"], false);
    assert_eq!(responses[4]["result"]["isError"], true);
    assert_eq!(
        responses[4]["result"]["data"]["code"],
        "dependency_not_found"
    );
    assert!(responses[5]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Dependent MCP task"));
    assert_eq!(responses[6]["result"]["isError"], true);
    assert_eq!(responses[6]["result"]["data"]["code"], "invalid_transition");
    let error: serde_json::Value = serde_json::from_str(
        responses[6]["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(error["code"], "invalid_transition");
    assert_eq!(error["task_id"], 2);
    assert_eq!(scalar_i64(&db, "SELECT COUNT(*) FROM tasks"), 2);
    assert_eq!(scalar_i64(&db, "SELECT COUNT(*) FROM task_dependencies"), 1);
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
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT COUNT(*) FROM pragma_table_info('tasks') \
             WHERE name IN ('base_commit_override', 'merged_commit', 'merged_at')"
        ),
        3
    );
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' \
             AND name IN ('task_workspaces', 'review_candidates', 'task_dependencies')"
        ),
        3
    );
    register(&db, "orchestrator", "orchestrator");
    register(&db, "dev-1", "developer");
    let project = temp.path().join("project");
    init_git_repo(&project);
    register_primary_workspace(&db, &project);
    run_ok(command(&db).args(["task", "create", "--title", "New task"]));
    run_ok(command(&db).args(["task", "claim", "--agent", "dev-1"]));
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
    run_ok(command(&db).args([
        "task",
        "create",
        "--title",
        "Dependent task",
        "--depends-on",
        "2",
    ]));
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT depends_on_task_id FROM task_dependencies WHERE task_id = 3"
        ),
        2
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

fn register_contract_agents(db: &std::path::Path) {
    run_ok(command(db).arg("init"));
    for (id, role) in [
        ("orchestrator", "orchestrator"),
        ("dev-1", "developer"),
        ("dev-2", "developer"),
        ("rev-1", "reviewer"),
        ("rev-2", "reviewer"),
    ] {
        register(db, id, role);
    }
    let project = db.parent().unwrap().join("project");
    init_git_repo(&project);
    register_primary_workspace(db, &project);
}

fn create_task(db: &std::path::Path, title: &str) {
    run_ok(command(db).args(["task", "create", "--title", title]));
}

fn set_status(db: &std::path::Path, id: i64, status: &str, actor: &str) {
    run_ok(command(db).args([
        "task",
        "set-status",
        "--id",
        &id.to_string(),
        "--status",
        status,
        "--actor",
        actor,
    ]));
}

#[test]
fn strict_workflow_review_and_force_audit() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("contract.db");
    register_contract_agents(&db);
    create_task(&db, "Strict workflow");

    let error = run_err(command(&db).args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    assert!(error.contains("invalid_transition"), "{error}");
    let error = run_err(command(&db).args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "orchestrator",
        "--force",
        "--reason",
        "try to bypass",
    ]));
    assert!(error.contains("invalid_transition"), "{error}");
    let error = run_err(command(&db).args(["task", "request-review", "--id", "1"]));
    assert!(error.contains("invalid_transition"), "{error}");

    run_ok(command(&db).args(["task", "claim", "--agent", "dev-1"]));
    set_status(&db, 1, "implemented", "dev-1");
    set_status(&db, 1, "implemented", "dev-1");
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT COUNT(*) FROM outbox WHERE event_type = 'task.status_changed'"
        ),
        2
    );

    run_ok(command(&db).args(["task", "request-review", "--id", "1"]));
    let duplicate = run_ok(command(&db).args(["task", "request-review", "--id", "1"]));
    assert!(duplicate.contains("duplicate suppressed"), "{duplicate}");
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT COUNT(*) FROM messages WHERE type = 'review.request'"
        ),
        1
    );

    let error = run_err(command(&db).args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "done",
        "--actor",
        "rev-1",
    ]));
    assert!(error.contains("review_verdict_required"), "{error}");
    run_ok(command(&db).args([
        "message",
        "send",
        "--from",
        "rev-1",
        "--to",
        "rev-2",
        "--type",
        "review.verdict",
        "--task",
        "1",
        "--body",
        "Approved",
    ]));
    let error = run_err(command(&db).args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "done",
        "--actor",
        "rev-1",
    ]));
    assert!(error.contains("review_verdict_required"), "{error}");
    run_ok(command(&db).args([
        "message",
        "send",
        "--from",
        "rev-1",
        "--to",
        "dev-1",
        "--type",
        "review.verdict",
        "--task",
        "1",
        "--body",
        "Approved",
    ]));
    set_status(&db, 1, "done", "rev-1");
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT COUNT(*) FROM events WHERE action = 'task.review_verdict_applied'"
        ),
        1
    );
    assert_eq!(
        scalar(&db, "SELECT status FROM messages WHERE type = 'assign'"),
        "done"
    );
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT COUNT(*) FROM tasks WHERE id = 1 AND lease_expires IS NULL"
        ),
        1
    );

    let error = run_err(command(&db).args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "in_progress",
        "--actor",
        "orchestrator",
        "--force",
    ]));
    assert!(error.contains("force_reason_required"), "{error}");
    run_ok(command(&db).args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "in_progress",
        "--actor",
        "orchestrator",
        "--force",
        "--reason",
        "Reopen rejected work",
    ]));
    let payload = scalar(
        &db,
        "SELECT payload_json FROM outbox WHERE event_type = 'task.force_transition' \
         ORDER BY id DESC LIMIT 1",
    );
    assert!(payload.contains("\"actor\":\"orchestrator\""), "{payload}");
    assert!(payload.contains("\"origin\":\"cli\""), "{payload}");
    assert!(payload.contains("Reopen rejected work"), "{payload}");
}

#[test]
fn assignment_capacity_and_reassignment_are_enforced() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("capacity.db");
    register_contract_agents(&db);
    create_task(&db, "First task");
    create_task(&db, "Second task");

    run_ok(command(&db).args([
        "message",
        "send",
        "--from",
        "orchestrator",
        "--to",
        "dev-1",
        "--type",
        "assign",
        "--task",
        "1",
        "--body",
        "First",
    ]));
    assert_eq!(
        scalar(&db, "SELECT status FROM tasks WHERE id = 1"),
        "assigned"
    );
    assert_eq!(
        scalar(&db, "SELECT assignee FROM tasks WHERE id = 1"),
        "dev-1"
    );

    let error = run_err(command(&db).args([
        "message",
        "send",
        "--from",
        "orchestrator",
        "--to",
        "dev-1",
        "--type",
        "assign",
        "--task",
        "2",
        "--body",
        "Second",
    ]));
    assert!(error.contains("agent_capacity_conflict"), "{error}");
    let error = run_err(command(&db).args([
        "message",
        "send",
        "--from",
        "orchestrator",
        "--to",
        "dev-2",
        "--type",
        "assign",
        "--task",
        "1",
        "--body",
        "Steal",
    ]));
    assert!(error.contains("reassignment_requires_force"), "{error}");

    run_ok(command(&db).args([
        "message",
        "send",
        "--from",
        "orchestrator",
        "--to",
        "dev-2",
        "--type",
        "assign",
        "--task",
        "1",
        "--body",
        "Reassign",
        "--force",
        "--reason",
        "Developer unavailable",
    ]));
    assert_eq!(
        scalar(&db, "SELECT assignee FROM tasks WHERE id = 1"),
        "dev-2"
    );
    assert_eq!(
        scalar(&db, "SELECT status FROM messages WHERE id = 1"),
        "done"
    );
    assert_eq!(
        scalar(&db, "SELECT status FROM messages WHERE id = 2"),
        "pending"
    );

    run_ok(command(&db).args([
        "message",
        "send",
        "--from",
        "orchestrator",
        "--to",
        "dev-1",
        "--type",
        "assign",
        "--task",
        "2",
        "--body",
        "Second",
    ]));
    let error = run_err(command(&db).args([
        "message",
        "send",
        "--from",
        "orchestrator",
        "--to",
        "dev-1",
        "--type",
        "assign",
        "--task",
        "1",
        "--body",
        "Over capacity",
        "--force",
        "--reason",
        "Must still enforce capacity",
    ]));
    assert!(error.contains("agent_capacity_conflict"), "{error}");
    assert_eq!(
        scalar(&db, "SELECT assignee FROM tasks WHERE id = 1"),
        "dev-2"
    );
}

#[test]
fn concurrent_duplicate_assigns_leave_one_active_message() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("concurrent.db");
    register_contract_agents(&db);
    create_task(&db, "Concurrent assignment");
    let mut handles = Vec::new();
    for _ in 0..6 {
        let db = db.clone();
        handles.push(std::thread::spawn(move || {
            command(&db)
                .args([
                    "message",
                    "send",
                    "--from",
                    "orchestrator",
                    "--to",
                    "dev-1",
                    "--type",
                    "assign",
                    "--task",
                    "1",
                    "--body",
                    "Concurrent",
                ])
                .output()
                .unwrap()
        }));
    }
    for handle in handles {
        common::ok(handle.join().unwrap());
    }
    assert_eq!(scalar_i64(&db, "SELECT COUNT(*) FROM messages"), 1);
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT COUNT(*) FROM messages WHERE type = 'assign' AND status IN ('pending', 'ack')"
        ),
        1
    );
}

#[test]
fn init_deduplicates_legacy_assignments_and_adds_watch_event_ids() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("migration.db");
    register_contract_agents(&db);
    create_task(&db, "Legacy duplicates");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "DROP INDEX idx_messages_one_active_assign_per_task;\
         ALTER TABLE task_watch_state DROP COLUMN last_event_id;\
         ALTER TABLE notification_receipts DROP COLUMN task_status;",
    )
    .unwrap();
    for body in ["first", "second"] {
        conn.execute(
            "INSERT INTO messages (thread_id, task_id, from_agent, to_agent, type, body, status) \
             VALUES ('task-1', 1, 'orchestrator', 'dev-1', 'assign', ?, 'pending')",
            [body],
        )
        .unwrap();
    }
    drop(conn);

    run_ok(command(&db).arg("init"));
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT COUNT(*) FROM messages WHERE type = 'assign' AND status IN ('pending', 'ack')"
        ),
        1
    );
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT COUNT(*) FROM messages WHERE type = 'assign' AND status = 'done'"
        ),
        1
    );
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT COUNT(*) FROM pragma_table_info('task_watch_state') WHERE name = 'last_event_id'"
        ),
        1
    );
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT COUNT(*) FROM pragma_table_info('notification_receipts') WHERE name = 'task_status'"
        ),
        1
    );
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' \
             AND name = 'idx_messages_one_active_assign_per_task'"
        ),
        1
    );
}

#[test]
fn blocked_reason_is_recorded_without_force() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("blocked.db");
    register_contract_agents(&db);
    create_task(&db, "Blocked task");
    run_ok(command(&db).args(["task", "claim", "--agent", "dev-1"]));
    run_ok(command(&db).args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "blocked",
        "--actor",
        "dev-1",
        "--reason",
        "Waiting for credentials",
    ]));
    assert_eq!(
        scalar(&db, "SELECT status FROM tasks WHERE id = 1"),
        "blocked"
    );
    let payload = scalar(
        &db,
        "SELECT payload_json FROM outbox WHERE event_type = 'task.blocked'",
    );
    assert!(payload.contains("Waiting for credentials"), "{payload}");
    assert!(payload.contains("\"actor\":\"dev-1\""), "{payload}");
    set_status(&db, 1, "in_progress", "dev-1");
}

#[test]
fn concurrent_reassignment_attempts_leave_one_owner() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("concurrent-owners.db");
    register_contract_agents(&db);
    create_task(&db, "Concurrent owners");
    let mut handles = Vec::new();
    for index in 0..6 {
        let db = db.clone();
        let agent = if index % 2 == 0 { "dev-1" } else { "dev-2" };
        handles.push(std::thread::spawn(move || {
            command(&db)
                .args([
                    "message",
                    "send",
                    "--from",
                    "orchestrator",
                    "--to",
                    agent,
                    "--type",
                    "assign",
                    "--task",
                    "1",
                    "--body",
                    "Concurrent",
                ])
                .output()
                .unwrap()
        }));
    }
    let mut successes = 0;
    for handle in handles {
        let output = handle.join().unwrap();
        if output.status.success() {
            successes += 1;
        } else {
            let error = common::err(output);
            assert!(error.contains("reassignment_requires_force"), "{error}");
        }
    }
    assert!(successes >= 1);
    assert_eq!(scalar_i64(&db, "SELECT COUNT(*) FROM messages"), 1);
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT COUNT(*) FROM messages WHERE type = 'assign' AND status IN ('pending', 'ack')"
        ),
        1
    );
    assert_eq!(
        scalar(&db, "SELECT assignee FROM tasks WHERE id = 1"),
        scalar(
            &db,
            "SELECT to_agent FROM messages WHERE type = 'assign' AND status IN ('pending', 'ack')"
        )
    );
}
