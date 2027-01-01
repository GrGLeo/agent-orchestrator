#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use common::{
    command, init_git_repo, register_primary_workspace, run_ok, scalar, scalar_i64, FakeHerdr,
};

fn executable(path: &Path, content: &str) {
    std::fs::write(path, content).unwrap();
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).unwrap();
}

fn setup(db: &Path, project: &Path) {
    run_ok(command(db).arg("init"));
    for (id, role) in [("orchestrator", "orchestrator"), ("dev-1", "developer")] {
        run_ok(command(db).args(["agent", "register", "--id", id, "--role", role]));
    }
    init_git_repo(project);
    register_primary_workspace(db, project);
    run_ok(command(db).args([
        "task",
        "create",
        "--title",
        "Worker task",
        "--spec",
        "Do it",
    ]));
    run_ok(command(db).args(["task", "claim", "--agent", "dev-1"]));
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute(
        "INSERT INTO workspaces (agent_id, workspace_id, tab_id, pane_id, cwd) \
         VALUES ('dev-1', 'w1', 'w1:t2', 'w1:p2', ?)",
        [project.to_str().unwrap()],
    )
    .unwrap();
}

#[test]
fn worker_marks_implemented_and_records_result() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("worker.db");
    let project = temp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    setup(&db, &project);
    let vibe = temp.path().join("vibe");
    executable(
        &vibe,
        "#!/bin/sh\nprintf '%s\\n' '{\"result\":\"completed\"}'\n",
    );

    let output = run_ok(command(&db).args([
        "worker",
        "run",
        "--agent",
        "dev-1",
        "--message",
        "1",
        "--vibe-binary",
        vibe.to_str().unwrap(),
        "--heartbeat-interval",
        "0.05",
    ]));
    assert!(output.contains("task implemented"));
    assert_eq!(
        scalar(&db, "SELECT status FROM tasks WHERE id = 1"),
        "implemented"
    );
    assert_eq!(
        scalar(&db, "SELECT status FROM messages WHERE id = 1"),
        "done"
    );
    assert_eq!(
        scalar(&db, "SELECT status FROM agents WHERE id = 'dev-1'"),
        "idle"
    );
    assert_eq!(
        scalar(&db, "SELECT to_agent FROM messages WHERE type = 'result'"),
        "orchestrator"
    );
    assert_eq!(scalar_i64(&db, "SELECT COUNT(*) FROM artifacts"), 1);
    let worktree = scalar(
        &db,
        "SELECT worktree_path FROM task_workspaces WHERE task_id = 1",
    );
    let log = Path::new(&worktree)
        .parent()
        .unwrap()
        .join("task-1-logs/task-1-message-1.log");
    assert!(log.exists());
    assert!(!project.join(".orch/task-1-message-1.log").exists());
}

#[test]
fn supervisor_launches_current_rust_executable() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("supervisor.db");
    let project = temp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    setup(&db, &project);
    let fake = FakeHerdr::new(temp.path());
    let mut cmd = command(&db);
    fake.configure(&mut cmd);
    let output = run_ok(cmd.args([
        "supervisor",
        "run",
        "--once",
        "--agent",
        "dev-1",
        "--herdr-binary",
        fake.binary(),
    ]));
    assert!(output.contains("launched: [1]"));
    assert_eq!(
        scalar(&db, "SELECT status FROM messages WHERE id = 1"),
        "ack"
    );
    assert_eq!(
        scalar(&db, "SELECT status FROM tasks WHERE id = 1"),
        "in_progress"
    );
    let log = std::fs::read_to_string(fake.log).unwrap();
    assert!(log.contains("worker run --agent dev-1 --message 1"));
    assert!(!log.contains("python"));
}

#[test]
fn worker_uses_accept_edits_on_modern_vibe() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("worker-modern.db");
    let project = temp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    setup(&db, &project);
    let vibe = temp.path().join("vibe");
    let args_log = temp.path().join("vibe-args");
    executable(
        &vibe,
        "#!/bin/sh\nif [ \"$1\" = \"--help\" ]; then\n  echo '--approval-policy <NAME>'\n  exit 0\nfi\nprintf '%s\\n' \"$@\" > \"$FAKE_VIBE_ARGS\"\nprintf '%s\\n' '{\"result\":\"completed\"}'\n",
    );
    let mut cmd = command(&db);
    cmd.env("FAKE_VIBE_ARGS", &args_log).args([
        "worker",
        "run",
        "--agent",
        "dev-1",
        "--message",
        "1",
        "--vibe-binary",
        vibe.to_str().unwrap(),
        "--heartbeat-interval",
        "0.05",
    ]);
    run_ok(&mut cmd);
    let args = std::fs::read_to_string(args_log).unwrap();
    assert!(args.contains("--approval-policy\naccept-edits\n"));
}
