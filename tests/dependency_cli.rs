mod common;

use std::path::PathBuf;

use common::{
    command, git, init_git_repo, register_primary_workspace, run_err, run_ok, scalar, scalar_i64,
};

struct Env {
    _temp: tempfile::TempDir,
    db: PathBuf,
    project: PathBuf,
    initial_head: String,
}

impl Env {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("orch.db");
        let project = temp.path().join("project");
        run_ok(command(&db).arg("init"));
        for (id, role) in [
            ("orchestrator", "orchestrator"),
            ("dev-1", "developer"),
            ("dev-2", "developer"),
            ("dev-3", "developer"),
            ("rev-1", "reviewer"),
        ] {
            run_ok(command(&db).args(["agent", "register", "--id", id, "--role", role]));
        }
        let initial_head = init_git_repo(&project);
        register_primary_workspace(&db, &project);
        Self {
            _temp: temp,
            db,
            project,
            initial_head,
        }
    }

    fn create_task(&self, title: &str) -> i64 {
        run_ok(command(&self.db).args(["task", "create", "--title", title]));
        scalar_i64(&self.db, "SELECT MAX(id) FROM tasks")
    }

    fn create_dependent_task(&self, title: &str, dependency: i64) -> i64 {
        run_ok(command(&self.db).args([
            "task",
            "create",
            "--title",
            title,
            "--depends-on",
            &dependency.to_string(),
        ]));
        scalar_i64(&self.db, "SELECT MAX(id) FROM tasks")
    }

    fn assign(&self, task: i64, agent: &str) {
        run_ok(command(&self.db).args([
            "message",
            "send",
            "--from",
            "orchestrator",
            "--to",
            agent,
            "--type",
            "assign",
            "--task",
            &task.to_string(),
            "--body",
            "Implement",
        ]));
    }

    fn assign_error(&self, task: i64, agent: &str) -> String {
        run_err(command(&self.db).args([
            "message",
            "send",
            "--from",
            "orchestrator",
            "--to",
            agent,
            "--type",
            "assign",
            "--task",
            &task.to_string(),
            "--body",
            "Implement",
        ]))
    }

    fn worktree(&self, task: i64) -> PathBuf {
        PathBuf::from(scalar(
            &self.db,
            &format!("SELECT worktree_path FROM task_workspaces WHERE task_id = {task}"),
        ))
    }

    fn complete_task(&self, task: i64, agent: &str, filename: &str) -> String {
        let worktree = self.worktree(task);
        std::fs::write(worktree.join(filename), format!("task {task}\n")).unwrap();
        git(&worktree, &["add", filename]);
        git(
            &worktree,
            &["commit", "-m", &format!("Complete task {task}")],
        );
        let head = git(&worktree, &["rev-parse", "HEAD"]).trim().to_string();
        run_ok(command(&self.db).args([
            "task",
            "set-status",
            "--id",
            &task.to_string(),
            "--status",
            "implemented",
            "--actor",
            agent,
        ]));
        run_ok(command(&self.db).args(["task", "request-review", "--id", &task.to_string()]));
        run_ok(command(&self.db).args([
            "message",
            "send",
            "--from",
            "rev-1",
            "--to",
            agent,
            "--type",
            "review.verdict",
            "--task",
            &task.to_string(),
            "--body",
            "Approved",
        ]));
        run_ok(command(&self.db).args([
            "task",
            "set-status",
            "--id",
            &task.to_string(),
            "--status",
            "done",
            "--actor",
            "rev-1",
        ]));
        head
    }

    fn merge_fast_forward(&self, task: i64) -> String {
        let branch = scalar(
            &self.db,
            &format!("SELECT branch FROM task_workspaces WHERE task_id = {task}"),
        );
        git(&self.project, &["merge", "--ff-only", &branch]);
        git(&self.project, &["rev-parse", "HEAD"])
            .trim()
            .to_string()
    }

    fn mark_merged(&self, task: i64, commit: Option<&str>) -> String {
        let mut cmd = command(&self.db);
        cmd.args(["task", "mark-merged", "--id", &task.to_string()]);
        if let Some(commit) = commit {
            cmd.arg("--commit").arg(commit);
        }
        run_ok(&mut cmd)
    }
}

#[test]
fn dependent_worktree_waits_for_merge_while_independent_tasks_stay_parallel() {
    let env = Env::new();
    let first = env.create_task("First");
    let dependent = env.create_dependent_task("Dependent", first);
    let independent = env.create_task("Independent");

    env.assign(first, "dev-1");
    let error = env.assign_error(dependent, "dev-3");
    assert!(error.contains("dependency_not_merged"), "{error}");
    assert_eq!(
        scalar_i64(
            &env.db,
            "SELECT COUNT(*) FROM task_workspaces WHERE task_id = 2"
        ),
        0
    );

    env.assign(independent, "dev-2");
    assert_eq!(
        scalar(
            &env.db,
            "SELECT base_commit FROM task_workspaces WHERE task_id = 3"
        ),
        env.initial_head
    );

    let approved_head = env.complete_task(first, "dev-1", "first.txt");
    let error = env.assign_error(dependent, "dev-3");
    assert!(error.contains("dependency_not_merged"), "{error}");
    let merged_head = env.merge_fast_forward(first);
    assert_eq!(approved_head, merged_head);

    env.assign(dependent, "dev-3");
    assert_eq!(
        scalar(
            &env.db,
            "SELECT base_commit FROM task_workspaces WHERE task_id = 2"
        ),
        merged_head
    );
    assert!(env.worktree(dependent).join("first.txt").is_file());
    assert!(!env.worktree(independent).join("first.txt").exists());

    env.mark_merged(first, None);
    let duplicate = env.mark_merged(first, None);
    assert!(duplicate.contains("no-op"), "{duplicate}");
    let tasks = run_ok(command(&env.db).args(["task", "list"]));
    assert!(tasks.contains("deps=[1]"), "{tasks}");
    assert!(tasks.contains(&format!("merged={merged_head}")), "{tasks}");
}

#[test]
fn squash_merge_requires_an_explicit_verified_merge_record() {
    let env = Env::new();
    let first = env.create_task("Squash me");
    let dependent = env.create_dependent_task("After squash", first);
    env.assign(first, "dev-1");
    let approved_head = env.complete_task(first, "dev-1", "squashed.txt");
    let branch = scalar(
        &env.db,
        "SELECT branch FROM task_workspaces WHERE task_id = 1",
    );
    git(&env.project, &["merge", "--squash", &branch]);
    git(&env.project, &["commit", "-m", "Squash first task"]);
    let squash_head = git(&env.project, &["rev-parse", "HEAD"]).trim().to_string();
    assert_ne!(approved_head, squash_head);

    let error = env.assign_error(dependent, "dev-3");
    assert!(error.contains("dependency_not_merged"), "{error}");
    let error = run_err(command(&env.db).args(["task", "mark-merged", "--id", "1"]));
    assert!(error.contains("merge_not_in_default_branch"), "{error}");

    env.mark_merged(first, Some(&squash_head));
    env.assign(dependent, "dev-3");
    assert_eq!(
        scalar(
            &env.db,
            "SELECT base_commit FROM task_workspaces WHERE task_id = 2"
        ),
        squash_head
    );
    assert!(env.worktree(dependent).join("squashed.txt").is_file());
    assert_eq!(
        scalar(&env.db, "SELECT merged_commit FROM tasks WHERE id = 1"),
        squash_head
    );
}

#[test]
fn dependency_cycles_and_post_worktree_changes_are_rejected() {
    let env = Env::new();
    env.create_task("A");
    env.create_task("B");
    run_ok(command(&env.db).args(["task", "add-dependency", "--id", "1", "--depends-on", "2"]));
    let duplicate =
        run_ok(command(&env.db).args(["task", "add-dependency", "--id", "1", "--depends-on", "2"]));
    assert!(duplicate.contains("already exists"), "{duplicate}");
    assert_eq!(
        scalar_i64(&env.db, "SELECT COUNT(*) FROM task_dependencies"),
        1
    );

    let error = run_err(command(&env.db).args([
        "task",
        "add-dependency",
        "--id",
        "2",
        "--depends-on",
        "1",
    ]));
    assert!(error.contains("dependency_cycle"), "{error}");
    let error = run_err(command(&env.db).args([
        "task",
        "add-dependency",
        "--id",
        "1",
        "--depends-on",
        "1",
    ]));
    assert!(error.contains("dependency_cycle"), "{error}");
    let error = run_err(command(&env.db).args([
        "task",
        "create",
        "--title",
        "Missing dependency",
        "--depends-on",
        "99",
    ]));
    assert!(error.contains("dependency_not_found"), "{error}");
    assert_eq!(scalar_i64(&env.db, "SELECT COUNT(*) FROM tasks"), 2);

    let independent = env.create_task("Independent");
    env.assign(independent, "dev-1");
    let error = run_err(command(&env.db).args([
        "task",
        "add-dependency",
        "--id",
        &independent.to_string(),
        "--depends-on",
        "1",
    ]));
    assert!(error.contains("dependency_worktree_exists"), "{error}");
    let error = run_err(command(&env.db).args([
        "task",
        "set-base",
        "--id",
        &independent.to_string(),
        "--commit",
        &env.initial_head,
    ]));
    assert!(error.contains("base_change_after_workspace"), "{error}");
    let error =
        run_err(command(&env.db).args(["task", "mark-merged", "--id", &independent.to_string()]));
    assert!(error.contains("merge_not_ready"), "{error}");
}

#[test]
fn older_base_override_is_rejected_and_can_be_updated_before_creation() {
    let env = Env::new();
    let first = env.create_task("Merged dependency");
    env.assign(first, "dev-1");
    env.complete_task(first, "dev-1", "needed.txt");
    let merged_head = env.merge_fast_forward(first);

    run_ok(command(&env.db).args([
        "task",
        "create",
        "--title",
        "Wrong base",
        "--base-commit",
        &env.initial_head,
        "--depends-on",
        "1",
    ]));
    let dependent = scalar_i64(&env.db, "SELECT MAX(id) FROM tasks");
    let error = env.assign_error(dependent, "dev-3");
    assert!(error.contains("dependency_not_in_base"), "{error}");
    assert_eq!(
        scalar_i64(
            &env.db,
            "SELECT COUNT(*) FROM task_workspaces WHERE task_id = 2"
        ),
        0
    );

    env.mark_merged(first, None);
    run_ok(command(&env.db).args([
        "task",
        "set-base",
        "--id",
        &dependent.to_string(),
        "--commit",
        &merged_head,
    ]));
    env.assign(dependent, "dev-3");
    assert_eq!(
        scalar(
            &env.db,
            "SELECT base_commit FROM task_workspaces WHERE task_id = 2"
        ),
        merged_head
    );
    assert!(env.worktree(dependent).join("needed.txt").is_file());
}
