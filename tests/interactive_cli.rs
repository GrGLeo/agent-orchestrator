#![cfg(unix)]

mod common;

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use common::{command, git, init_git_repo, run_err, run_ok, scalar, scalar_i64, FakeHerdr};

struct Env {
    _temp: tempfile::TempDir,
    db: PathBuf,
    fake: FakeHerdr,
    agents: PathBuf,
    prompts: PathBuf,
    project: PathBuf,
    sock: PathBuf,
}

impl Env {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("orch.db");
        let fake = FakeHerdr::new(temp.path());
        let agents = temp.path().join("agents");
        let prompts = temp.path().join("prompts");
        let project = temp.path().join("project");
        init_git_repo(&project);
        let sock = temp.path().join("bus.sock");
        let env = Self {
            _temp: temp,
            db,
            fake,
            agents,
            prompts,
            project,
            sock,
        };
        run_ok(env.cmd().args([
            "agent",
            "install-templates",
            "--agents-dir",
            env.agents.to_str().unwrap(),
            "--prompts-dir",
            env.prompts.to_str().unwrap(),
        ]));
        run_ok(env.cmd().args([
            "up",
            "--cwd",
            env.project.to_str().unwrap(),
            "--herdr-binary",
            env.fake.binary(),
            "--agents-dir",
            env.agents.to_str().unwrap(),
            "--prompts-dir",
            env.prompts.to_str().unwrap(),
        ]));
        env
    }

    fn cmd(&self) -> Command {
        let mut command = command(&self.db);
        self.fake.configure(&mut command);
        command.env("ORCH_BUS_SOCK", &self.sock);
        command
    }

    fn spawn(&self, agent: &str, role: &str, task: Option<i64>) {
        let mut cmd = self.cmd();
        cmd.args([
            "spawn",
            "--agent",
            agent,
            "--role",
            role,
            "--herdr-binary",
            self.fake.binary(),
            "--agents-dir",
            self.agents.to_str().unwrap(),
            "--prompts-dir",
            self.prompts.to_str().unwrap(),
        ]);
        if let Some(task) = task {
            cmd.arg("--task").arg(task.to_string());
        }
        run_ok(&mut cmd);
    }

    fn create_task(&self, title: &str) {
        run_ok(self.cmd().args(["task", "create", "--title", title]));
    }

    fn register(&self, agent: &str, role: &str) {
        run_ok(
            self.cmd()
                .args(["agent", "register", "--id", agent, "--role", role]),
        );
    }

    fn watch_once(&self, auto_review: bool) -> String {
        let mut cmd = self.cmd();
        cmd.args(["watch", "--once", "--herdr-binary", self.fake.binary()]);
        if auto_review {
            cmd.arg("--auto-review");
        }
        run_ok(&mut cmd)
    }
}

fn wait_until(mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn interactive_lifecycle_and_auto_review() {
    let env = Env::new();
    env.create_task("Implement login");
    env.spawn("dev-1", "developer", Some(1));
    env.register("rev-1", "reviewer");
    env.watch_once(false);
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    let result = env.watch_once(true);
    let result: serde_json::Value = serde_json::from_str(&result).unwrap();
    assert_eq!(result["bus_errors"].as_array().unwrap().len(), 0);
    assert_eq!(
        scalar(&env.db, "SELECT status FROM tasks WHERE id = 1"),
        "in_review"
    );
    assert_eq!(
        scalar(
            &env.db,
            "SELECT to_agent FROM messages WHERE type = 'review.request'"
        ),
        "rev-1"
    );

    run_ok(env.cmd().args([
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
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "done",
        "--actor",
        "rev-1",
    ]));
    run_ok(env.cmd().args([
        "agent",
        "stop",
        "--agent",
        "dev-1",
        "--herdr-binary",
        env.fake.binary(),
    ]));
    assert_eq!(
        scalar_i64(
            &env.db,
            "SELECT COUNT(*) FROM workspaces WHERE agent_id = 'dev-1'"
        ),
        0
    );
    env.create_task("Second task");
    env.spawn("dev-1", "developer", Some(2));
    assert_eq!(
        scalar(
            &env.db,
            "SELECT tab_id FROM workspaces WHERE agent_id = 'dev-1'"
        ),
        "w1:t3"
    );
}

#[test]
fn done_agents_stop_after_notifications_and_keep_their_worktree() {
    let env = Env::new();
    env.create_task("Short lived agents");
    env.spawn("dev-1", "developer", Some(1));
    env.watch_once(false);
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    env.spawn("rev-1", "reviewer", Some(1));
    let worktree = scalar(
        &env.db,
        "SELECT worktree_path FROM task_workspaces WHERE task_id = 1",
    );
    let branch = scalar(
        &env.db,
        "SELECT branch FROM task_workspaces WHERE task_id = 1",
    );
    run_ok(env.cmd().args([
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
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "done",
        "--actor",
        "rev-1",
    ]));

    let result: serde_json::Value = serde_json::from_str(&env.watch_once(false)).unwrap();
    let nudged = result["nudged"].as_array().unwrap();
    assert!(nudged.contains(&serde_json::json!("dev-1")), "{result}");
    assert!(
        nudged.contains(&serde_json::json!("orchestrator")),
        "{result}"
    );
    let stopped = result["stopped_agents"].as_array().unwrap();
    assert!(stopped.contains(&serde_json::json!("dev-1")), "{result}");
    assert!(stopped.contains(&serde_json::json!("rev-1")), "{result}");
    assert_eq!(
        scalar_i64(
            &env.db,
            "SELECT COUNT(*) FROM workspaces WHERE agent_id IN ('dev-1', 'rev-1')"
        ),
        0
    );
    assert_eq!(
        scalar_i64(
            &env.db,
            "SELECT COUNT(*) FROM agents WHERE id IN ('dev-1', 'rev-1') AND status = 'stopped'"
        ),
        2
    );
    assert_eq!(
        scalar(
            &env.db,
            "SELECT state FROM task_workspaces WHERE task_id = 1"
        ),
        "done"
    );
    assert!(std::path::Path::new(&worktree).is_dir());
    git(
        &env.project,
        &["show-ref", "--verify", &format!("refs/heads/{branch}")],
    );
    run_ok(env.cmd().args(["worktree", "cleanup", "--task", "1"]));
    assert!(!std::path::Path::new(&worktree).exists());
}

#[test]
fn respawn_replaces_the_old_tab_and_done_cleanup_skips_the_new_task() {
    let env = Env::new();
    env.create_task("First short task");
    env.spawn("dev-1", "developer", Some(1));
    env.register("rev-1", "reviewer");
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    run_ok(env.cmd().args(["task", "request-review", "--id", "1"]));
    run_ok(env.cmd().args([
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
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "done",
        "--actor",
        "rev-1",
    ]));
    let old_tab = scalar(
        &env.db,
        "SELECT tab_id FROM workspaces WHERE agent_id = 'dev-1'",
    );
    let old_worktree = scalar(
        &env.db,
        "SELECT worktree_path FROM task_workspaces WHERE task_id = 1",
    );

    env.create_task("Second short task");
    env.spawn("dev-1", "developer", Some(2));
    let new_tab = scalar(
        &env.db,
        "SELECT tab_id FROM workspaces WHERE agent_id = 'dev-1'",
    );
    let new_worktree = scalar(
        &env.db,
        "SELECT worktree_path FROM task_workspaces WHERE task_id = 2",
    );
    assert_ne!(old_tab, new_tab);
    assert_ne!(old_worktree, new_worktree);
    let log = std::fs::read_to_string(&env.fake.log).unwrap();
    assert!(log.contains(&format!("tab close {old_tab}")), "{log}");

    let result: serde_json::Value = serde_json::from_str(&env.watch_once(false)).unwrap();
    let stopped = result["stopped_agents"].as_array().unwrap();
    assert!(!stopped.contains(&serde_json::json!("dev-1")), "{result}");
    assert_eq!(
        scalar(
            &env.db,
            "SELECT tab_id FROM workspaces WHERE agent_id = 'dev-1'"
        ),
        new_tab
    );
    assert_eq!(
        scalar(
            &env.db,
            "SELECT cwd FROM workspaces WHERE agent_id = 'dev-1'"
        ),
        new_worktree
    );
    assert_eq!(
        scalar(&env.db, "SELECT status FROM agents WHERE id = 'dev-1'"),
        "idle"
    );
    assert!(std::path::Path::new(&old_worktree).is_dir());
    assert!(std::path::Path::new(&new_worktree).is_dir());
}

#[test]
fn socket_wakeup_beats_long_poll_interval() {
    let env = Env::new();
    env.create_task("Implement login");
    env.spawn("dev-1", "developer", Some(1));
    env.register("rev-1", "reviewer");
    let child = env
        .cmd()
        .args([
            "watch",
            "--auto-review",
            "--interval",
            "60",
            "--bus-sock",
            env.sock.to_str().unwrap(),
            "--herdr-binary",
            env.fake.binary(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut guard = ChildGuard(child);
    assert!(wait_until(|| {
        env.sock.exists() && scalar_i64(&env.db, "SELECT COUNT(*) FROM task_watch_state") == 1
    }));
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    assert!(wait_until(|| {
        scalar(&env.db, "SELECT status FROM tasks WHERE id = 1") == "in_review"
    }));
    assert_eq!(
        scalar(
            &env.db,
            "SELECT to_agent FROM messages WHERE type = 'review.request'"
        ),
        "rev-1"
    );
    assert_eq!(
        scalar_i64(
            &env.db,
            "SELECT COUNT(*) FROM events WHERE action = 'bus.event_failed'"
        ),
        0
    );
    guard.0.kill().unwrap();
    guard.0.wait().unwrap();
}

#[test]
fn only_the_recipient_is_nudged_for_new_mail() {
    let env = Env::new();
    env.spawn("dev-1", "developer", None);
    run_ok(env.cmd().args([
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
    ]));

    let first: serde_json::Value = serde_json::from_str(&env.watch_once(false)).unwrap();
    assert_eq!(first["nudged"], serde_json::json!(["dev-1"]));

    run_ok(env.cmd().args(["message", "ack", "--id", "1", "--done"]));
    run_ok(env.cmd().args([
        "message",
        "send",
        "--from",
        "dev-1",
        "--to",
        "orchestrator",
        "--type",
        "answer",
        "--body",
        "GitHub",
    ]));

    let second: serde_json::Value = serde_json::from_str(&env.watch_once(false)).unwrap();
    assert_eq!(second["nudged"], serde_json::json!(["orchestrator"]));
    let third: serde_json::Value = serde_json::from_str(&env.watch_once(false)).unwrap();
    assert_eq!(third["nudged"], serde_json::json!([]));
}

#[test]
fn orchestrator_is_not_nudged_for_its_own_review_request() {
    let env = Env::new();
    env.create_task("Implement login");
    env.spawn("dev-1", "developer", Some(1));
    env.watch_once(false);

    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    env.spawn("rev-1", "reviewer", Some(1));
    assert_eq!(
        scalar(
            &env.db,
            "SELECT cwd FROM workspaces WHERE agent_id = 'rev-1'"
        ),
        scalar(
            &env.db,
            "SELECT worktree_path FROM task_workspaces WHERE task_id = 1"
        )
    );
    let result: serde_json::Value = serde_json::from_str(&env.watch_once(false)).unwrap();
    assert_eq!(result["nudged"], serde_json::json!([]));
    let log = std::fs::read_to_string(&env.fake.log).unwrap();
    assert!(
        !log.lines().any(|line| {
            line.starts_with("pane run w1:p1 :: [orch-watch] Task")
                && line.contains("implemented -> in_review")
        }),
        "orchestrator was nudged about its own review request:\n{log}"
    );
}

#[test]
fn task_scoped_reviewer_launch_is_the_only_review_notification() {
    let env = Env::new();
    env.create_task("Review once");
    env.spawn("dev-1", "developer", Some(1));
    env.watch_once(false);
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    env.watch_once(false);

    env.spawn("reviewer-1", "reviewer", Some(1));
    let result: serde_json::Value = serde_json::from_str(&env.watch_once(false)).unwrap();
    assert_eq!(result["nudged"], serde_json::json!([]), "{result}");
    assert_eq!(
        scalar(
            &env.db,
            "SELECT status FROM messages WHERE type = 'review.request'"
        ),
        "ack"
    );
    assert!(scalar(
        &env.db,
        "SELECT payload_json FROM messages WHERE type = 'review.request'"
    )
    .contains("launch_prompt"));

    let log = std::fs::read_to_string(&env.fake.log).unwrap();
    assert!(!log.contains(
        "pending message(s) in your orch inbox. Read them with: orch message inbox --agent reviewer-1"
    ));
    let base = scalar(
        &env.db,
        "SELECT base_commit FROM review_candidates WHERE task_id = 1",
    );
    let head = scalar(
        &env.db,
        "SELECT head_commit FROM review_candidates WHERE task_id = 1",
    );
    assert!(log.contains(&base), "launch prompt omitted base {base}");
    assert!(log.contains(&head), "launch prompt omitted head {head}");
}

#[test]
fn pending_review_upgraded_to_launch_does_not_emit_a_stale_nudge() {
    let env = Env::new();
    env.create_task("Review upgrade");
    env.spawn("dev-1", "developer", Some(1));
    env.watch_once(false);
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    env.watch_once(false);
    env.register("reviewer-1", "reviewer");
    run_ok(env.cmd().args([
        "task",
        "request-review",
        "--id",
        "1",
        "--reviewer",
        "reviewer-1",
    ]));
    assert_eq!(
        scalar(
            &env.db,
            "SELECT status FROM messages WHERE type = 'review.request'"
        ),
        "pending"
    );

    env.spawn("reviewer-1", "reviewer", Some(1));
    let result: serde_json::Value = serde_json::from_str(&env.watch_once(false)).unwrap();
    assert_eq!(result["nudged"], serde_json::json!([]), "{result}");
    assert_eq!(
        scalar(
            &env.db,
            "SELECT status FROM messages WHERE type = 'review.request'"
        ),
        "ack"
    );
    assert!(scalar(
        &env.db,
        "SELECT payload_json FROM messages WHERE type = 'review.request'"
    )
    .contains("launch_prompt"));
}

#[test]
fn idle_reviewer_prompt_does_not_duplicate_the_manual_inbox_nudge() {
    let env = Env::new();
    env.create_task("Manual review");
    env.spawn("dev-1", "developer", Some(1));
    env.watch_once(false);
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    env.watch_once(false);
    let worktree = scalar(
        &env.db,
        "SELECT worktree_path FROM task_workspaces WHERE task_id = 1",
    );
    let mut spawn = env.cmd();
    spawn.args([
        "spawn",
        "--agent",
        "reviewer-1",
        "--role",
        "reviewer",
        "--cwd",
        &worktree,
        "--herdr-binary",
        env.fake.binary(),
        "--agents-dir",
        env.agents.to_str().unwrap(),
        "--prompts-dir",
        env.prompts.to_str().unwrap(),
    ]);
    run_ok(&mut spawn);
    run_ok(env.cmd().args([
        "task",
        "request-review",
        "--id",
        "1",
        "--reviewer",
        "reviewer-1",
    ]));

    let result: serde_json::Value = serde_json::from_str(&env.watch_once(false)).unwrap();
    assert_eq!(result["nudged"], serde_json::json!(["reviewer-1"]));
    assert_eq!(
        scalar(
            &env.db,
            "SELECT status FROM messages WHERE type = 'review.request'"
        ),
        "pending"
    );
    let log = std::fs::read_to_string(&env.fake.log).unwrap();
    assert_eq!(
        log.matches("orch message inbox --agent reviewer-1").count(),
        1,
        "inbox instruction was duplicated:\n{log}"
    );
}

#[test]
fn orchestrator_status_change_does_not_nudge_self() {
    let env = Env::new();
    env.create_task("Implement login");
    env.spawn("dev-1", "developer", Some(1));
    env.watch_once(false);
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "in_progress",
        "--actor",
        "orchestrator",
    ]));
    env.watch_once(false);
    let log = std::fs::read_to_string(&env.fake.log).unwrap();
    assert!(!log
        .lines()
        .any(|line| { line.starts_with("pane run w1:p1 :: [orch-watch] Task") }));
}

#[test]
fn developer_status_change_still_nudges_orchestrator() {
    let env = Env::new();
    env.create_task("Implement login");
    env.spawn("dev-1", "developer", Some(1));
    env.watch_once(false);
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    env.watch_once(false);
    let log = std::fs::read_to_string(&env.fake.log).unwrap();
    assert!(log.lines().any(|line| {
        line.starts_with("pane run w1:p1 :: [orch-watch] Task 1 changed: assigned -> implemented")
    }));
}

#[test]
fn orchestrator_implemented_still_triggers_auto_review() {
    let env = Env::new();
    env.create_task("Implement login");
    env.spawn("dev-1", "developer", Some(1));
    env.register("rev-1", "reviewer");
    env.watch_once(false);
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "orchestrator",
    ]));
    env.watch_once(true);
    assert_eq!(
        scalar(&env.db, "SELECT status FROM tasks WHERE id = 1"),
        "in_review"
    );
    assert_eq!(
        scalar(
            &env.db,
            "SELECT to_agent FROM messages WHERE type = 'review.request'"
        ),
        "rev-1"
    );
}

#[test]
fn manual_assign_before_spawn_is_delivered_only_once() {
    let env = Env::new();
    run_ok(
        env.cmd()
            .args(["agent", "register", "--id", "dev-1", "--role", "developer"]),
    );
    env.create_task("Python Calculator");
    run_ok(env.cmd().args([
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
        "Build the calculator",
    ]));
    assert_eq!(
        scalar(&env.db, "SELECT status FROM messages WHERE type = 'assign'"),
        "pending"
    );

    env.spawn("dev-1", "developer", Some(1));
    assert_eq!(
        scalar_i64(
            &env.db,
            "SELECT COUNT(*) FROM messages WHERE type = 'assign'"
        ),
        1
    );
    assert_eq!(
        scalar(&env.db, "SELECT status FROM messages WHERE type = 'assign'"),
        "ack"
    );
    assert!(scalar(
        &env.db,
        "SELECT payload_json FROM messages WHERE type = 'assign'"
    )
    .contains("launch_prompt"));

    let result: serde_json::Value = serde_json::from_str(&env.watch_once(false)).unwrap();
    assert_eq!(result["nudged"], serde_json::json!([]));
    let log = std::fs::read_to_string(&env.fake.log).unwrap();
    assert!(!log.contains("[orch-watch] 1 pending message(s)"));
    assert_eq!(log.matches("Ticket:").count(), 1);
}

#[test]
fn manual_assign_after_spawn_is_suppressed() {
    let env = Env::new();
    env.create_task("Python Calculator");
    env.spawn("dev-1", "developer", Some(1));
    let output = run_ok(env.cmd().args([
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
        "Duplicate ticket",
    ]));
    assert!(output.contains("duplicate suppressed"));
    assert_eq!(
        scalar_i64(
            &env.db,
            "SELECT COUNT(*) FROM messages WHERE type = 'assign'"
        ),
        1
    );
    let result: serde_json::Value = serde_json::from_str(&env.watch_once(false)).unwrap();
    assert_eq!(result["nudged"], serde_json::json!([]));
}

#[test]
fn force_assign_supersedes_and_redelivers_intentionally() {
    let env = Env::new();
    env.create_task("Python Calculator");
    env.spawn("dev-1", "developer", Some(1));
    let output = run_ok(env.cmd().args([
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
        "Revised requirements",
        "--force",
        "--reason",
        "Requirements changed after review",
    ]));
    assert!(output.contains("sent message 2"));
    assert_eq!(
        scalar(&env.db, "SELECT status FROM messages WHERE id = 1"),
        "done"
    );
    assert_eq!(
        scalar(&env.db, "SELECT status FROM messages WHERE id = 2"),
        "pending"
    );
    let result: serde_json::Value = serde_json::from_str(&env.watch_once(false)).unwrap();
    assert_eq!(result["nudged"], serde_json::json!(["dev-1"]));
}

#[test]
fn outbox_metadata_and_replay_are_idempotent() {
    let env = Env::new();
    env.create_task("Metadata task");
    env.spawn("dev-1", "developer", Some(1));
    env.watch_once(false);
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    let event_id = scalar_i64(
        &env.db,
        "SELECT id FROM outbox WHERE event_type = 'task.status_changed' ORDER BY id DESC LIMIT 1",
    );
    let payload: serde_json::Value = serde_json::from_str(&scalar(
        &env.db,
        "SELECT payload_json FROM outbox WHERE event_type = 'task.status_changed' ORDER BY id DESC LIMIT 1",
    ))
    .unwrap();
    assert_eq!(payload["actor"], "dev-1");
    assert_eq!(payload["origin"], "cli");
    assert_eq!(payload["schema_version"], 1);
    assert_eq!(payload["event_id"], event_id);
    assert_eq!(payload["from"], "assigned");
    assert_eq!(payload["to"], "implemented");
    assert!(payload["occurred_at"].as_str().is_some());
    assert_eq!(payload["assignment_id"], 1);

    env.watch_once(false);
    let log = std::fs::read_to_string(&env.fake.log).unwrap();
    let notifications = log.matches("[orch-watch] Task").count();
    let conn = rusqlite::Connection::open(&env.db).unwrap();
    conn.execute(
        "UPDATE bus_state SET last_outbox_id = ? WHERE id = 1",
        [event_id - 1],
    )
    .unwrap();
    drop(conn);
    env.watch_once(false);
    let replayed_log = std::fs::read_to_string(&env.fake.log).unwrap();
    assert_eq!(
        replayed_log.matches("[orch-watch] Task").count(),
        notifications
    );
}

#[test]
fn self_messages_are_not_nudged() {
    let env = Env::new();
    env.spawn("dev-1", "developer", None);
    run_ok(env.cmd().args([
        "message",
        "send",
        "--from",
        "dev-1",
        "--to",
        "dev-1",
        "--type",
        "question",
        "--body",
        "Note to self",
    ]));
    let result: serde_json::Value = serde_json::from_str(&env.watch_once(false)).unwrap();
    assert_eq!(result["nudged"], serde_json::json!([]));
}

#[test]
fn review_verdict_routes_to_developer_and_orchestrator() {
    let env = Env::new();
    env.create_task("Verdict routing");
    env.spawn("dev-1", "developer", Some(1));
    env.register("rev-1", "reviewer");
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    run_ok(env.cmd().args(["task", "request-review", "--id", "1"]));
    run_ok(env.cmd().args([
        "message",
        "send",
        "--from",
        "rev-1",
        "--to",
        "orchestrator",
        "--type",
        "review.verdict",
        "--task",
        "1",
        "--body",
        "Approved",
    ]));
    let result: serde_json::Value = serde_json::from_str(&env.watch_once(false)).unwrap();
    let nudged = result["nudged"].as_array().unwrap();
    assert_eq!(nudged.len(), 2, "{result}");
    assert!(nudged.contains(&serde_json::json!("dev-1")));
    assert!(nudged.contains(&serde_json::json!("orchestrator")));
    assert_eq!(
        scalar_i64(
            &env.db,
            "SELECT COUNT(*) FROM notification_receipts \
             WHERE agent_id = 'orchestrator' AND message_id = \
             (SELECT id FROM messages WHERE type = 'review.verdict' AND task_id = 1)"
        ),
        1
    );
}

#[test]
fn stop_active_task_requires_audited_force_and_releases_capacity() {
    let env = Env::new();
    env.create_task("Stop task");
    env.spawn("dev-1", "developer", Some(1));
    let error = run_err(env.cmd().args([
        "agent",
        "stop",
        "--agent",
        "dev-1",
        "--herdr-binary",
        env.fake.binary(),
    ]));
    assert!(error.contains("agent_capacity_conflict"), "{error}");
    let error = run_err(env.cmd().args([
        "agent",
        "stop",
        "--agent",
        "dev-1",
        "--herdr-binary",
        env.fake.binary(),
        "--force",
    ]));
    assert!(error.contains("force_reason_required"), "{error}");
    run_ok(env.cmd().args([
        "agent",
        "stop",
        "--agent",
        "dev-1",
        "--herdr-binary",
        env.fake.binary(),
        "--force",
        "--reason",
        "Requeue abandoned work",
    ]));
    assert_eq!(
        scalar_i64(
            &env.db,
            "SELECT COUNT(*) FROM tasks WHERE id = 1 AND status = 'open' AND assignee IS NULL"
        ),
        1
    );
    assert_eq!(
        scalar(&env.db, "SELECT status FROM messages WHERE type = 'assign'"),
        "done"
    );
    env.create_task("Next task");
    env.spawn("dev-1", "developer", Some(2));
    assert_eq!(
        scalar(&env.db, "SELECT assignee FROM tasks WHERE id = 2"),
        "dev-1"
    );
}

#[test]
fn reviewer_capacity_is_checked_and_auto_selection_skips_busy_reviewers() {
    let env = Env::new();
    env.create_task("First review");
    env.spawn("dev-1", "developer", Some(1));
    env.register("rev-1", "reviewer");
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    run_ok(env.cmd().args(["task", "request-review", "--id", "1"]));

    env.create_task("Second review");
    env.spawn("dev-2", "developer", Some(2));
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "2",
        "--status",
        "implemented",
        "--actor",
        "dev-2",
    ]));
    let error =
        run_err(
            env.cmd()
                .args(["task", "request-review", "--id", "2", "--reviewer", "rev-1"]),
        );
    assert!(error.contains("agent_capacity_conflict"), "{error}");

    env.register("rev-2", "reviewer");
    run_ok(env.cmd().args(["task", "request-review", "--id", "2"]));
    assert_eq!(
        scalar(
            &env.db,
            "SELECT to_agent FROM messages WHERE type = 'review.request' AND task_id = 2"
        ),
        "rev-2"
    );
}

#[test]
fn invalid_spawn_force_fails_before_creating_a_tab() {
    let env = Env::new();
    env.create_task("Spawn force validation");
    let command = |task: Option<i64>, force: bool, reason: Option<&str>| {
        let mut cmd = env.cmd();
        cmd.args([
            "spawn",
            "--agent",
            "dev-1",
            "--role",
            "developer",
            "--herdr-binary",
            env.fake.binary(),
            "--agents-dir",
            env.agents.to_str().unwrap(),
            "--prompts-dir",
            env.prompts.to_str().unwrap(),
        ]);
        if let Some(task) = task {
            cmd.arg("--task").arg(task.to_string());
        }
        if force {
            cmd.arg("--force");
        }
        if let Some(reason) = reason {
            cmd.arg("--reason").arg(reason);
        }
        cmd
    };

    let error = run_err(&mut command(Some(1), true, None));
    assert!(error.contains("force_reason_required"), "{error}");
    let error = run_err(&mut command(None, true, Some("No task")));
    assert!(error.contains("force_not_supported"), "{error}");
    assert!(!std::fs::read_to_string(&env.fake.log)
        .unwrap()
        .contains("tab create"));
    assert_eq!(
        scalar_i64(
            &env.db,
            "SELECT COUNT(*) FROM workspaces WHERE agent_id = 'dev-1'"
        ),
        0
    );

    env.spawn("dev-1", "developer", Some(1));
    assert!(std::fs::read_to_string(&env.fake.log)
        .unwrap()
        .contains("tab create"));
}

#[test]
fn result_and_implemented_produce_one_orchestrator_wakeup() {
    let env = Env::new();
    env.create_task("Result notification");
    env.spawn("dev-1", "developer", Some(1));
    env.watch_once(false);
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    run_ok(env.cmd().args([
        "message",
        "send",
        "--from",
        "dev-1",
        "--to",
        "orchestrator",
        "--type",
        "result",
        "--task",
        "1",
        "--body",
        "Implementation complete",
    ]));
    env.watch_once(false);

    let log = std::fs::read_to_string(&env.fake.log).unwrap();
    let task_nudges = log
        .lines()
        .filter(|line| {
            line.starts_with(
                "pane run w1:p1 :: [orch-watch] Task 1 changed: assigned -> implemented",
            )
        })
        .count();
    let inbox_nudges = log
        .lines()
        .filter(|line| {
            line.starts_with("pane run w1:p1 :: [orch-watch]")
                && line.contains("pending message(s)")
        })
        .count();
    assert_eq!(task_nudges, 1, "{log}");
    assert_eq!(inbox_nudges, 0, "{log}");
    assert_eq!(
        scalar(
            &env.db,
            "SELECT status FROM messages WHERE type = 'result' AND task_id = 1"
        ),
        "pending"
    );
    assert_eq!(
        scalar_i64(
            &env.db,
            "SELECT COUNT(*) FROM notification_receipts WHERE message_id = \
             (SELECT id FROM messages WHERE type = 'result' AND task_id = 1)"
        ),
        0
    );
}

#[test]
fn verdict_and_review_status_produce_one_orchestrator_wakeup() {
    let env = Env::new();
    env.create_task("Verdict notification");
    env.spawn("dev-1", "developer", Some(1));
    env.register("rev-1", "reviewer");
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    run_ok(env.cmd().args(["task", "request-review", "--id", "1"]));
    env.watch_once(false);
    let previous_log = std::fs::read_to_string(&env.fake.log).unwrap();

    run_ok(env.cmd().args([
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
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "done",
        "--actor",
        "rev-1",
    ]));
    env.watch_once(false);

    let log = std::fs::read_to_string(&env.fake.log).unwrap();
    let new_lines = &log[previous_log.len()..];
    let verdict_nudges = new_lines
        .lines()
        .filter(|line| line.starts_with("pane run w1:p1 :: [orch-watch] Routed review.verdict"))
        .count();
    let status_nudges = new_lines
        .lines()
        .filter(|line| {
            line.starts_with("pane run w1:p1 :: [orch-watch] Task 1 changed: in_review -> done")
        })
        .count();
    assert_eq!(verdict_nudges, 1, "{new_lines}");
    assert_eq!(status_nudges, 0, "{new_lines}");
}

#[test]
fn undelivered_verdict_falls_back_to_status_notification() {
    let env = Env::new();
    env.create_task("Verdict fallback");
    env.spawn("dev-1", "developer", Some(1));
    env.register("rev-1", "reviewer");
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    run_ok(env.cmd().args(["task", "request-review", "--id", "1"]));
    env.watch_once(false);
    let previous_log = std::fs::read_to_string(&env.fake.log).unwrap();

    run_ok(env.cmd().args([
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
    let verdict_id = scalar_i64(
        &env.db,
        "SELECT id FROM messages WHERE type = 'review.verdict' AND task_id = 1",
    );
    run_ok(
        env.cmd()
            .args(["message", "ack", "--id", &verdict_id.to_string(), "--done"]),
    );
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "done",
        "--actor",
        "rev-1",
    ]));
    env.watch_once(false);

    let log = std::fs::read_to_string(&env.fake.log).unwrap();
    let new_lines = &log[previous_log.len()..];
    let verdict_nudges = new_lines
        .lines()
        .filter(|line| line.starts_with("pane run w1:p1 :: [orch-watch] Routed review.verdict"))
        .count();
    let status_nudges = new_lines
        .lines()
        .filter(|line| {
            line.starts_with("pane run w1:p1 :: [orch-watch] Task 1 changed: in_review -> done")
        })
        .count();
    assert_eq!(verdict_nudges, 0, "{new_lines}");
    assert_eq!(status_nudges, 1, "{new_lines}");
    assert_eq!(
        scalar_i64(
            &env.db,
            &format!(
                "SELECT COUNT(*) FROM notification_receipts \
                 WHERE agent_id = 'orchestrator' AND message_id = {verdict_id}"
            ),
        ),
        0
    );
}

#[test]
fn status_after_an_earlier_verdict_still_notifies() {
    let env = Env::new();
    env.create_task("Verdict delivery race");
    env.spawn("dev-1", "developer", Some(1));
    env.register("rev-1", "reviewer");
    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    run_ok(env.cmd().args(["task", "request-review", "--id", "1"]));
    env.watch_once(false);
    run_ok(env.cmd().args([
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
    env.watch_once(false);
    let previous_log = std::fs::read_to_string(&env.fake.log).unwrap();
    let verdict_id = scalar_i64(
        &env.db,
        "SELECT id FROM messages WHERE type = 'review.verdict' AND task_id = 1",
    );
    assert_eq!(
        scalar(
            &env.db,
            &format!(
                "SELECT task_status FROM notification_receipts \
                 WHERE agent_id = 'orchestrator' AND message_id = {verdict_id}"
            ),
        ),
        "in_review"
    );

    run_ok(env.cmd().args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "done",
        "--actor",
        "rev-1",
    ]));
    env.watch_once(false);
    let log = std::fs::read_to_string(&env.fake.log).unwrap();
    let new_lines = &log[previous_log.len()..];
    let status_nudges = new_lines
        .lines()
        .filter(|line| {
            line.starts_with("pane run w1:p1 :: [orch-watch] Task 1 changed: in_review -> done")
        })
        .count();
    assert_eq!(status_nudges, 1, "{new_lines}");
}
