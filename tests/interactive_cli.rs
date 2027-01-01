#![cfg(unix)]

mod common;

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use common::{command, run_ok, scalar, scalar_i64, FakeHerdr};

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
        std::fs::create_dir_all(&project).unwrap();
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
    env.spawn("rev-1", "reviewer", None);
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
        "w1:t4"
    );
}

#[test]
fn socket_wakeup_beats_long_poll_interval() {
    let env = Env::new();
    env.create_task("Implement login");
    env.spawn("dev-1", "developer", Some(1));
    env.spawn("rev-1", "reviewer", None);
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
