mod common;

use std::path::{Path, PathBuf};

use common::{
    command, git, init_git_repo, register_primary_workspace, run_err, run_ok, scalar, scalar_i64,
};

struct Env {
    _temp: tempfile::TempDir,
    db: PathBuf,
    project: PathBuf,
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
            ("rev-1", "reviewer"),
        ] {
            run_ok(command(&db).args(["agent", "register", "--id", id, "--role", role]));
        }
        init_git_repo(&project);
        register_primary_workspace(&db, &project);
        Self {
            _temp: temp,
            db,
            project,
        }
    }

    fn create_task(&self, title: &str) -> i64 {
        run_ok(command(&self.db).args(["task", "create", "--title", title]));
        scalar_i64(&self.db, "SELECT MAX(id) FROM tasks")
    }

    fn claim(&self, agent: &str) {
        run_ok(command(&self.db).args(["task", "claim", "--agent", agent]));
    }

    fn set_status(&self, task: i64, status: &str, actor: &str) {
        run_ok(command(&self.db).args([
            "task",
            "set-status",
            "--id",
            &task.to_string(),
            "--status",
            status,
            "--actor",
            actor,
        ]));
    }

    fn request_review(&self, task: i64) {
        run_ok(command(&self.db).args(["task", "request-review", "--id", &task.to_string()]));
    }

    fn verdict(&self, task: i64, body: &str) {
        run_ok(command(&self.db).args([
            "message",
            "send",
            "--from",
            "rev-1",
            "--to",
            "dev-1",
            "--type",
            "review.verdict",
            "--task",
            &task.to_string(),
            "--body",
            body,
        ]));
    }

    fn worktree(&self, task: i64) -> PathBuf {
        PathBuf::from(scalar(
            &self.db,
            &format!("SELECT worktree_path FROM task_workspaces WHERE task_id = {task}"),
        ))
    }

    fn commit_file(&self, task: i64, name: &str, content: &str, message: &str) -> String {
        let worktree = self.worktree(task);
        std::fs::write(worktree.join(name), content).unwrap();
        git(&worktree, &["add", name]);
        git(&worktree, &["commit", "-m", message]);
        git(&worktree, &["rev-parse", "HEAD"]).trim().to_string()
    }
}

#[test]
fn parallel_worktrees_isolate_files_and_reassignment_reuses_identity() {
    let env = Env::new();
    let first = env.create_task("Shared filename");
    let second = env.create_task("Shared filename");
    env.claim("dev-1");
    env.claim("dev-2");

    let first_path = env.worktree(first);
    let second_path = env.worktree(second);
    assert_ne!(first_path, second_path);
    assert!(!first_path.starts_with(&env.project));
    assert!(!second_path.starts_with(&env.project));
    assert_eq!(
        scalar_i64(&env.db, "SELECT COUNT(*) FROM task_workspaces"),
        2
    );
    let first_branch = scalar(
        &env.db,
        "SELECT branch FROM task_workspaces WHERE task_id = 1",
    );
    let second_branch = scalar(
        &env.db,
        "SELECT branch FROM task_workspaces WHERE task_id = 2",
    );
    assert_ne!(first_branch, second_branch);

    std::fs::write(first_path.join("shared.txt"), "first\n").unwrap();
    std::fs::write(second_path.join("shared.txt"), "second\n").unwrap();
    assert_eq!(
        std::fs::read_to_string(first_path.join("shared.txt")).unwrap(),
        "first\n"
    );
    assert_eq!(
        std::fs::read_to_string(second_path.join("shared.txt")).unwrap(),
        "second\n"
    );

    let conn = rusqlite::Connection::open(&env.db).unwrap();
    conn.execute(
        "UPDATE tasks SET lease_expires = '2000-01-01T00:00:00.000Z' WHERE id = 2",
        [],
    )
    .unwrap();
    drop(conn);
    run_ok(command(&env.db).args(["task", "requeue"]));
    run_ok(command(&env.db).args([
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
        "Reassign without losing work",
        "--force",
        "--reason",
        "Developer unavailable",
    ]));

    assert_eq!(env.worktree(first), first_path);
    assert_eq!(
        scalar(
            &env.db,
            "SELECT branch FROM task_workspaces WHERE task_id = 1"
        ),
        first_branch
    );
    assert_eq!(
        std::fs::read_to_string(first_path.join("shared.txt")).unwrap(),
        "first\n"
    );
    assert_eq!(
        scalar_i64(&env.db, "SELECT COUNT(*) FROM task_workspaces"),
        2
    );
}

#[test]
fn review_freeze_detects_mutation_and_rereview_uses_a_new_head() {
    let env = Env::new();
    let task = env.create_task("Frozen review");
    env.claim("dev-1");
    let worktree = env.worktree(task);
    std::fs::write(worktree.join("feature.txt"), "first\n").unwrap();

    let error = run_err(command(&env.db).args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "implemented",
        "--actor",
        "dev-1",
    ]));
    assert!(error.contains("workspace_dirty"), "{error}");
    let error = run_err(command(&env.db).args([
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
        "Try to bypass the clean candidate",
    ]));
    assert!(error.contains("workspace_dirty"), "{error}");

    let first_head = env.commit_file(task, "feature.txt", "first\n", "Implement feature");
    env.set_status(task, "implemented", "dev-1");
    assert_eq!(
        scalar(
            &env.db,
            "SELECT head_commit FROM task_workspaces WHERE task_id = 1"
        ),
        first_head
    );
    env.request_review(task);
    assert_eq!(
        scalar(
            &env.db,
            "SELECT head_commit FROM review_candidates WHERE task_id = 1"
        ),
        first_head
    );
    let error = run_err(command(&env.db).args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "done",
        "--actor",
        "orchestrator",
        "--force",
        "--reason",
        "Try to approve without a verdict",
    ]));
    assert!(error.contains("review_verdict_required"), "{error}");
    env.verdict(task, "Approved");

    std::fs::write(worktree.join("feature.txt"), "mutated during review\n").unwrap();
    let error = run_err(command(&env.db).args([
        "task",
        "set-status",
        "--id",
        "1",
        "--status",
        "done",
        "--actor",
        "rev-1",
    ]));
    assert!(error.contains("review_candidate_changed"), "{error}");
    assert_eq!(
        scalar(&env.db, "SELECT status FROM tasks WHERE id = 1"),
        "in_review"
    );

    env.set_status(task, "in_progress", "rev-1");
    assert_eq!(
        scalar(
            &env.db,
            "SELECT state FROM review_candidates WHERE task_id = 1"
        ),
        "returned"
    );
    let second_head = env.commit_file(task, "feature.txt", "fixed\n", "Fix review finding");
    assert_ne!(first_head, second_head);
    env.set_status(task, "implemented", "dev-1");
    env.request_review(task);
    env.verdict(task, "Approved after fixes");
    env.set_status(task, "done", "rev-1");
    assert_eq!(
        scalar(
            &env.db,
            "SELECT head_commit FROM review_candidates WHERE task_id = 1 AND state = 'approved'"
        ),
        second_head
    );

    let error = run_err(command(&env.db).args(["worktree", "cleanup", "--task", "1"]));
    assert!(error.contains("cleanup_unmerged_commits"), "{error}");
    assert!(worktree.exists());
    let branch = scalar(
        &env.db,
        "SELECT branch FROM task_workspaces WHERE task_id = 1",
    );
    git(&env.project, &["merge", "--ff-only", &branch]);
    run_ok(command(&env.db).args(["worktree", "cleanup", "--task", "1"]));
    assert!(!worktree.exists());
}

#[test]
fn cleanup_is_explicit_and_preserves_dirty_worktrees() {
    let env = Env::new();
    let task = env.create_task("Clean cleanup");
    env.claim("dev-1");
    let worktree = env.worktree(task);
    let branch = scalar(
        &env.db,
        "SELECT branch FROM task_workspaces WHERE task_id = 1",
    );

    let error = run_err(command(&env.db).args(["worktree", "cleanup", "--task", "1"]));
    assert!(error.contains("cleanup_not_ready"), "{error}");
    env.set_status(task, "implemented", "dev-1");
    env.request_review(task);
    run_ok(command(&env.db).args([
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
        "--idempotency-key",
        "cleanup-verdict",
    ]));
    env.set_status(task, "done", "rev-1");
    let duplicate = run_ok(command(&env.db).args([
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
        "--idempotency-key",
        "cleanup-verdict",
    ]));
    assert!(duplicate.contains("duplicate suppressed"), "{duplicate}");
    let error =
        run_err(command(&env.db).args(["worktree", "cleanup", "--task", "1", "--actor", "dev-1"]));
    assert!(error.contains("role_forbidden"), "{error}");

    let conn = rusqlite::Connection::open(&env.db).unwrap();
    conn.execute(
        "INSERT INTO workspaces (agent_id, workspace_id, tab_id, pane_id, cwd) \
         VALUES ('dev-1', 'w1', 'w1:t2', 'w1:p2', ?)",
        [worktree.to_str().unwrap()],
    )
    .unwrap();
    drop(conn);
    let error = run_err(command(&env.db).args(["worktree", "cleanup", "--task", "1"]));
    assert!(error.contains("cleanup_agent_active"), "{error}");
    assert!(worktree.exists());
    let conn = rusqlite::Connection::open(&env.db).unwrap();
    conn.execute("DELETE FROM workspaces WHERE agent_id = 'dev-1'", [])
        .unwrap();
    drop(conn);

    std::fs::write(worktree.join("untracked.txt"), "preserve me\n").unwrap();
    let error = run_err(command(&env.db).args(["worktree", "cleanup", "--task", "1"]));
    assert!(error.contains("workspace_dirty"), "{error}");
    assert!(worktree.exists());
    std::fs::remove_file(worktree.join("untracked.txt")).unwrap();

    run_ok(command(&env.db).args(["worktree", "cleanup", "--task", "1"]));
    assert!(!worktree.exists());
    assert_eq!(
        scalar(
            &env.db,
            "SELECT state FROM task_workspaces WHERE task_id = 1"
        ),
        "cleaned"
    );
    git(
        &env.project,
        &["show-ref", "--verify", &format!("refs/heads/{branch}")],
    );
    assert!(run_ok(command(&env.db).args(["worktree", "list"])).contains("cleaned"));
}

#[test]
fn custom_root_and_base_override_are_recorded() {
    let env = Env::new();
    let first_base = git(&env.project, &["rev-parse", "HEAD"]).trim().to_string();
    std::fs::write(env.project.join("later.txt"), "later\n").unwrap();
    git(&env.project, &["add", "later.txt"]);
    git(&env.project, &["commit", "-m", "Later primary commit"]);
    let later_base = git(&env.project, &["rev-parse", "HEAD"]).trim().to_string();
    assert_ne!(first_base, later_base);

    run_ok(command(&env.db).args([
        "task",
        "create",
        "--title",
        "Pinned base",
        "--base-commit",
        &first_base,
    ]));
    let root = env.project.parent().unwrap().join("custom-worktrees");
    run_ok(
        command(&env.db)
            .arg("--worktree-root")
            .arg(&root)
            .args(["task", "claim", "--agent", "dev-1"]),
    );
    let worktree = env.worktree(1);
    assert!(worktree.starts_with(&root));
    assert_eq!(
        scalar(
            &env.db,
            "SELECT base_commit FROM task_workspaces WHERE task_id = 1"
        ),
        first_base
    );
    assert_eq!(git(&worktree, &["rev-parse", "HEAD"]).trim(), first_base);
    env.set_status(1, "implemented", "dev-1");

    run_ok(command(&env.db).args(["task", "create", "--title", "Nested root"]));
    let error = run_err(
        command(&env.db)
            .arg("--worktree-root")
            .arg(env.project.join("nested"))
            .args(["task", "claim", "--agent", "dev-2"]),
    );
    assert!(error.contains("workspace_root_invalid"), "{error}");
    assert_eq!(
        scalar_i64(
            &env.db,
            "SELECT COUNT(*) FROM task_workspaces WHERE task_id = 2"
        ),
        0
    );
}

#[test]
fn reviewer_pane_must_use_the_same_task_worktree() {
    let env = Env::new();
    let task = env.create_task("Reviewer workspace");
    env.claim("dev-1");
    env.set_status(task, "implemented", "dev-1");
    let worktree = env.worktree(task);
    let conn = rusqlite::Connection::open(&env.db).unwrap();
    conn.execute(
        "INSERT INTO workspaces (agent_id, workspace_id, tab_id, pane_id, cwd) \
         VALUES ('rev-1', 'w1', 'w1:t9', 'w1:p9', ?)",
        [env.project.to_str().unwrap()],
    )
    .unwrap();
    drop(conn);

    let error = run_err(command(&env.db).args([
        "task",
        "request-review",
        "--id",
        "1",
        "--reviewer",
        "rev-1",
    ]));
    assert!(error.contains("reviewer_workspace_mismatch"), "{error}");
    assert_eq!(
        scalar(&env.db, "SELECT status FROM tasks WHERE id = 1"),
        "implemented"
    );

    let conn = rusqlite::Connection::open(&env.db).unwrap();
    conn.execute(
        "UPDATE workspaces SET cwd = ? WHERE agent_id = 'rev-1'",
        [worktree.to_str().unwrap()],
    )
    .unwrap();
    drop(conn);
    run_ok(command(&env.db).args(["task", "request-review", "--id", "1", "--reviewer", "rev-1"]));
}

#[test]
fn duplicate_assignment_recovers_missing_legacy_workspace_metadata() {
    let env = Env::new();
    let task = env.create_task("Legacy assignment");
    let conn = rusqlite::Connection::open(&env.db).unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'assigned', assignee = 'dev-1' WHERE id = 1",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO messages (thread_id, task_id, from_agent, to_agent, type, body, status) \
         VALUES ('task-1', 1, 'orchestrator', 'dev-1', 'assign', 'Legacy', 'pending')",
        [],
    )
    .unwrap();
    drop(conn);

    let duplicate = run_ok(command(&env.db).args([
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
        "Legacy",
    ]));
    assert!(duplicate.contains("duplicate suppressed"), "{duplicate}");
    assert!(env.worktree(task).is_dir());
    assert_eq!(
        scalar_i64(&env.db, "SELECT COUNT(*) FROM task_workspaces"),
        1
    );
}

#[test]
fn non_git_primary_checkout_never_falls_back_to_shared_cwd() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("orch.db");
    let project = temp.path().join("not-git");
    std::fs::create_dir_all(&project).unwrap();
    run_ok(command(&db).arg("init"));
    for (id, role) in [("orchestrator", "orchestrator"), ("dev-1", "developer")] {
        run_ok(command(&db).args(["agent", "register", "--id", id, "--role", role]));
    }
    register_primary_workspace(&db, &project);
    run_ok(command(&db).args(["task", "create", "--title", "No Git"]));

    let error = run_err(command(&db).args(["task", "claim", "--agent", "dev-1"]));
    assert!(error.contains("git_required"), "{error}");
    assert_eq!(scalar(&db, "SELECT status FROM tasks WHERE id = 1"), "open");
    assert_eq!(scalar_i64(&db, "SELECT COUNT(*) FROM task_workspaces"), 0);
    assert!(!Path::new(&project).join(".git").exists());
}
