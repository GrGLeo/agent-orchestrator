use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{bail, Context, Result};
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use serde_json::json;

use crate::db::{absolute_path, agent_by_id, log_event, now, task_by_id, workspace_by_agent};
use crate::model::{Task, TaskWorkspace};
use crate::workflow::ContractError;

fn error(
    code: &'static str,
    message: impl Into<String>,
    actor: &str,
    task_id: Option<i64>,
) -> anyhow::Error {
    ContractError::new(code, message, actor, task_id, None, None).into()
}

fn git_output(repository: &Path, args: &[&str]) -> Result<Output> {
    Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(args)
        .output()
        .with_context(|| format!("could not run git in {}", repository.display()))
}

fn git_stdout(repository: &Path, args: &[&str]) -> Result<String> {
    let output = git_output(repository, args)?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn canonicalize_missing(path: &Path) -> Result<PathBuf> {
    let absolute = absolute_path(path);
    let mut ancestor = absolute.as_path();
    let mut missing = Vec::<OsString>::new();
    while !ancestor.exists() {
        let name = ancestor
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("invalid path {}", ancestor.display()))?;
        missing.push(name.to_os_string());
        ancestor = ancestor
            .parent()
            .ok_or_else(|| anyhow::anyhow!("invalid path {}", ancestor.display()))?;
    }
    let mut canonical = fs::canonicalize(ancestor)?;
    for component in missing.iter().rev() {
        canonical.push(component);
    }
    Ok(canonical)
}

fn repository_name(repository: &Path) -> Result<String> {
    repository
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| anyhow::anyhow!("repository {} has no directory name", repository.display()))
}

pub fn primary_checkout(conn: &Connection, actor: &str) -> Result<PathBuf> {
    let workspace = workspace_by_agent(conn, "orchestrator")?.ok_or_else(|| {
        error(
            "git_required",
            "no orchestrator workspace; run 'orch up --cwd <git-repository>' first",
            actor,
            None,
        )
    })?;
    let cwd = PathBuf::from(&workspace.cwd);
    let output = git_output(&cwd, &["rev-parse", "--show-toplevel"]).map_err(|cause| {
        error(
            "git_required",
            format!("could not inspect primary checkout: {cause:#}"),
            actor,
            None,
        )
    })?;
    if !output.status.success() {
        return Err(error(
            "git_required",
            format!(
                "orchestrator cwd {} is not a Git checkout; task agents require Git",
                cwd.display()
            ),
            actor,
            None,
        ));
    }
    let root = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(fs::canonicalize(&root)?)
}

fn task_path(
    primary: &Path,
    task_id: i64,
    worktree_root: Option<&Path>,
    actor: &str,
) -> Result<(PathBuf, PathBuf)> {
    let repository = repository_name(primary)?;
    let base = worktree_root.map(Path::to_path_buf).unwrap_or_else(|| {
        primary
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(".orch")
    });
    let lexical_root = absolute_path(&base).join(&repository);
    let canonical_root = canonicalize_missing(&lexical_root)?;
    let lexical_target = lexical_root.join(format!("task-{task_id}"));
    let canonical_target = canonicalize_missing(&lexical_target)?;
    let expected = canonical_root.join(format!("task-{task_id}"));
    if canonical_target != expected || !canonical_target.starts_with(&canonical_root) {
        return Err(error(
            "workspace_root_invalid",
            format!(
                "task worktree {} resolves outside approved root {}",
                canonical_target.display(),
                canonical_root.display()
            ),
            actor,
            Some(task_id),
        ));
    }
    if canonical_target.starts_with(primary) {
        return Err(error(
            "workspace_root_invalid",
            format!(
                "task worktree {} must be outside primary checkout {}",
                canonical_target.display(),
                primary.display()
            ),
            actor,
            Some(task_id),
        ));
    }
    Ok((canonical_root, canonical_target))
}

fn task_workspace_by_id(conn: &Connection, task_id: i64) -> Result<Option<TaskWorkspace>> {
    Ok(conn
        .query_row(
            "SELECT * FROM task_workspaces WHERE task_id = ?",
            [task_id],
            TaskWorkspace::from_row,
        )
        .optional()?)
}

fn worktree_list_has(primary: &Path, path: &Path, branch: &str) -> Result<bool> {
    let list = git_stdout(primary, &["worktree", "list", "--porcelain"])?;
    let worktree = format!("worktree {}", path.display());
    let branch_ref = format!("branch refs/heads/{branch}");
    Ok(list.split("\n\n").any(|entry| {
        entry.lines().any(|line| line == worktree) && entry.lines().any(|line| line == branch_ref)
    }))
}

fn validate_existing(
    conn: &Connection,
    workspace: &TaskWorkspace,
    actor: &str,
) -> Result<TaskWorkspace> {
    let result = (|| -> Result<TaskWorkspace> {
        if workspace.state == "cleaned" {
            bail!("task worktree was already cleaned")
        }
        let primary = primary_checkout(conn, actor)?;
        let path = PathBuf::from(&workspace.worktree_path);
        if !path.is_dir() {
            bail!("recorded worktree {} is missing", path.display())
        }
        let canonical = fs::canonicalize(&path)?;
        if canonical.starts_with(&primary) {
            bail!("recorded worktree is inside the primary checkout")
        }
        let top = git_stdout(&canonical, &["rev-parse", "--show-toplevel"])?;
        if fs::canonicalize(&top)? != canonical {
            bail!("recorded path is not the worktree root")
        }
        let branch = git_stdout(&canonical, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
        if branch != workspace.branch {
            bail!(
                "recorded branch '{}' does not match checked-out branch '{branch}'",
                workspace.branch
            )
        }
        let head = git_stdout(&canonical, &["rev-parse", "HEAD"])?;
        let ancestor = git_output(
            &canonical,
            &["merge-base", "--is-ancestor", &workspace.base_commit, &head],
        )?;
        if !ancestor.status.success() {
            bail!("recorded base commit is not an ancestor of the worktree HEAD")
        }
        if !worktree_list_has(&primary, &canonical, &workspace.branch)? {
            bail!("primary repository does not register the recorded worktree and branch")
        }
        Ok(workspace.clone())
    })();
    result.map_err(|cause| {
        error(
            "workspace_recovery_required",
            format!(
                "task {} worktree validation failed: {cause:#}; restore the recorded path/branch or repair metadata explicitly",
                workspace.task_id
            ),
            actor,
            Some(workspace.task_id),
        )
    })
}

fn default_reference(primary: &Path) -> Result<String> {
    let origin = git_output(
        primary,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )?;
    if origin.status.success() {
        Ok(String::from_utf8_lossy(&origin.stdout).trim().to_string())
    } else {
        Ok("HEAD".into())
    }
}

pub fn resolve_commit(primary: &Path, reference: &str) -> Result<String> {
    let commit = format!("{reference}^{{commit}}");
    git_stdout(primary, &["rev-parse", "--verify", &commit])
}

fn base_commit(primary: &Path, task: &Task, actor: &str) -> Result<String> {
    let reference = match task.base_commit_override.as_deref() {
        Some(override_commit) => override_commit.to_string(),
        None => default_reference(primary)?,
    };
    resolve_commit(primary, &reference).map_err(|cause| {
        error(
            "invalid_base_commit",
            format!("could not resolve task base '{reference}': {cause:#}"),
            actor,
            Some(task.id),
        )
    })
}

fn commit_is_ancestor(primary: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    let output = git_output(
        primary,
        &["merge-base", "--is-ancestor", ancestor, descendant],
    )?;
    if output.status.success() {
        return Ok(true);
    }
    if output.status.code() == Some(1) {
        return Ok(false);
    }
    bail!(
        "git merge-base failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

fn branch_slug(title: &str) -> String {
    let mut slug = String::new();
    let mut separator = false;
    for character in title.chars() {
        if character.is_ascii_alphanumeric() {
            if separator && !slug.is_empty() {
                slug.push('-');
            }
            separator = false;
            slug.push(character.to_ascii_lowercase());
        } else {
            separator = true;
        }
        if slug.len() >= 48 {
            break;
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        "task".into()
    } else {
        slug.into()
    }
}

fn approved_head(conn: &Connection, task_id: i64) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT head_commit FROM review_candidates \
             WHERE task_id = ? AND state = 'approved' \
             ORDER BY review_message_id DESC LIMIT 1",
            [task_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?)
}

fn ensure_dependencies_merged(
    conn: &Connection,
    primary: &Path,
    task: &Task,
    base: &str,
    actor: &str,
) -> Result<()> {
    let mut statement = conn.prepare(
        "SELECT depends_on_task_id FROM task_dependencies WHERE task_id = ? ORDER BY depends_on_task_id",
    )?;
    let dependencies = statement
        .query_map([task.id], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);

    'dependencies: for dependency_id in dependencies {
        let dependency = task_by_id(conn, dependency_id)?.ok_or_else(|| {
            error(
                "dependency_not_found",
                format!("dependency task {dependency_id} not found"),
                actor,
                Some(task.id),
            )
        })?;
        let approved = approved_head(conn, dependency_id)?;
        for witness in [dependency.merged_commit.as_deref(), approved.as_deref()]
            .into_iter()
            .flatten()
        {
            if commit_is_ancestor(primary, witness, base)? {
                continue 'dependencies;
            }
        }
        let not_in_base = |witness: &str| {
            error(
                "dependency_not_in_base",
                format!(
                    "task {dependency_id} integration {witness} is not contained in task {} base {base}; select a newer base with 'orch task set-base --id {} --commit <sha>'",
                    task.id, task.id
                ),
                actor,
                Some(task.id),
            )
        };
        if let Some(merged_commit) = dependency.merged_commit.as_deref() {
            return Err(not_in_base(merged_commit));
        }
        if let Some(approved) = approved.as_deref() {
            let default_head = resolve_commit(primary, &default_reference(primary)?)?;
            if commit_is_ancestor(primary, approved, &default_head)? {
                return Err(not_in_base(approved));
            }
        }
        return Err(error(
            "dependency_not_merged",
            format!(
                "task {dependency_id} must be merged into task {} base {base} before worktree creation; merge it and run 'orch task mark-merged --id {dependency_id} --commit <merge-sha>' for squash merges",
                task.id
            ),
            actor,
            Some(task.id),
        ));
    }
    Ok(())
}

pub fn ensure_task_workspace(
    conn: &Connection,
    task: &Task,
    actor: &str,
    origin: &str,
    worktree_root: Option<&Path>,
) -> Result<TaskWorkspace> {
    if let Some(existing) = task_workspace_by_id(conn, task.id)? {
        let validated = validate_existing(conn, &existing, actor)?;
        if worktree_root.is_some() {
            let primary = primary_checkout(conn, actor)?;
            let (_, expected) = task_path(&primary, task.id, worktree_root, actor)?;
            if fs::canonicalize(&validated.worktree_path)? != expected {
                return Err(error(
                    "workspace_root_invalid",
                    format!(
                        "task {} is registered at {}; restore its original --worktree-root instead of moving it",
                        task.id, validated.worktree_path
                    ),
                    actor,
                    Some(task.id),
                ));
            }
        }
        return Ok(validated);
    }

    let primary = primary_checkout(conn, actor)?;
    let (root, path) = task_path(&primary, task.id, worktree_root, actor)?;
    if path.exists() {
        return Err(error(
            "workspace_recovery_required",
            format!(
                "task worktree path {} already exists without metadata; refusing to reset or adopt it",
                path.display()
            ),
            actor,
            Some(task.id),
        ));
    }
    let base = base_commit(&primary, task, actor)?;
    ensure_dependencies_merged(conn, &primary, task, &base, actor)?;
    let branch = format!("orch/task-{}-{}", task.id, branch_slug(&task.title));
    fs::create_dir_all(&root)?;
    let path_text = path.to_string_lossy().into_owned();
    let output = git_output(
        &primary,
        &["worktree", "add", "-b", &branch, &path_text, &base],
    )?;
    if !output.status.success() {
        return Err(error(
            "workspace_create_failed",
            format!(
                "git worktree add failed for task {}: {}",
                task.id,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            actor,
            Some(task.id),
        ));
    }
    let timestamp = now();
    conn.execute(
        "INSERT INTO task_workspaces \
         (task_id, worktree_path, branch, base_commit, head_commit, state, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'assigned', ?, ?)",
        (
            task.id, &path_text, &branch, &base, &base, &timestamp, &timestamp,
        ),
    )?;
    let workspace = task_workspace_by_id(conn, task.id)?.ok_or_else(|| {
        error(
            "workspace_recovery_required",
            "task workspace metadata disappeared after creation",
            actor,
            Some(task.id),
        )
    })?;
    log_event(
        conn,
        actor,
        "task_worktree.created",
        Some(task.id),
        &json!({
            "origin": origin,
            "worktree_path": path_text,
            "branch": branch,
            "base_commit": base,
            "head_commit": base,
        })
        .to_string(),
    )?;
    Ok(workspace)
}

pub fn mark_task_merged(
    conn: &Connection,
    task_id: i64,
    actor: &str,
    origin: &str,
    reference: Option<&str>,
) -> Result<bool> {
    let actor_role = agent_by_id(conn, actor)?
        .ok_or_else(|| {
            error(
                "unknown_actor",
                format!("unknown actor '{actor}'"),
                actor,
                Some(task_id),
            )
        })?
        .role;
    if actor_role != "orchestrator" {
        return Err(error(
            "role_forbidden",
            "only the orchestrator may record a task merge",
            actor,
            Some(task_id),
        ));
    }
    let task = task_by_id(conn, task_id)?.ok_or_else(|| {
        error(
            "task_not_found",
            format!("task {task_id} not found"),
            actor,
            Some(task_id),
        )
    })?;
    if task.status != "done" {
        return Err(error(
            "merge_not_ready",
            format!(
                "task {task_id} is '{}'; only approved done tasks can be marked merged",
                task.status
            ),
            actor,
            Some(task_id),
        ));
    }
    let primary = primary_checkout(conn, actor)?;
    let default_reference = default_reference(&primary)?;
    let default_head = resolve_commit(&primary, &default_reference)?;
    let integrated_commit = match reference {
        Some(reference) => resolve_commit(&primary, reference).map_err(|cause| {
            error(
                "invalid_merge_commit",
                format!("could not resolve merge commit '{reference}': {cause:#}"),
                actor,
                Some(task_id),
            )
        })?,
        None => approved_head(conn, task_id)?.ok_or_else(|| {
            error(
                "merge_commit_required",
                "no approved head found; pass --commit with the merge commit",
                actor,
                Some(task_id),
            )
        })?,
    };
    if !commit_is_ancestor(&primary, &integrated_commit, &default_head)? {
        return Err(error(
            "merge_not_in_default_branch",
            format!(
                "commit {integrated_commit} is not contained in default branch head {default_head}; merge it before recording the task merge"
            ),
            actor,
            Some(task_id),
        ));
    }
    if let Some(existing) = task.merged_commit.as_deref() {
        if existing == integrated_commit {
            return Ok(false);
        }
        return Err(error(
            "already_merged",
            format!("task {task_id} is already recorded at merge {existing}"),
            actor,
            Some(task_id),
        ));
    }
    let merged_at = now();
    conn.execute(
        "UPDATE tasks SET merged_commit = ?, merged_at = ? WHERE id = ?",
        (&integrated_commit, &merged_at, task_id),
    )?;
    log_event(
        conn,
        actor,
        "task.mark_merged",
        Some(task_id),
        &json!({
            "origin": origin,
            "merged_commit": integrated_commit,
            "default_head": default_head,
            "merged_at": merged_at,
        })
        .to_string(),
    )?;
    Ok(true)
}

pub fn require_task_workspace(
    conn: &Connection,
    task_id: i64,
    actor: &str,
) -> Result<TaskWorkspace> {
    let workspace = task_workspace_by_id(conn, task_id)?.ok_or_else(|| {
        error(
            "workspace_required",
            format!(
                "task {task_id} has no Git workspace; assign it through the shared assignment path first"
            ),
            actor,
            Some(task_id),
        )
    })?;
    validate_existing(conn, &workspace, actor)
}

fn clean_head(workspace: &TaskWorkspace, actor: &str) -> Result<String> {
    let path = PathBuf::from(&workspace.worktree_path);
    let status = git_stdout(&path, &["status", "--porcelain", "--untracked-files=all"]).map_err(
        |cause| {
            error(
                "workspace_recovery_required",
                format!("could not inspect task worktree: {cause:#}"),
                actor,
                Some(workspace.task_id),
            )
        },
    )?;
    if !status.is_empty() {
        return Err(error(
            "workspace_dirty",
            format!(
                "task {} worktree has uncommitted or untracked files; commit intended changes and clean the worktree before review: {}",
                workspace.task_id, status
            ),
            actor,
            Some(workspace.task_id),
        ));
    }
    git_stdout(&path, &["rev-parse", "HEAD"]).map_err(|cause| {
        error(
            "workspace_recovery_required",
            format!("could not resolve task HEAD: {cause:#}"),
            actor,
            Some(workspace.task_id),
        )
    })
}

pub fn capture_head(
    conn: &Connection,
    task_id: i64,
    actor: &str,
) -> Result<(TaskWorkspace, String)> {
    let workspace = require_task_workspace(conn, task_id, actor)?;
    let head = clean_head(&workspace, actor)?;
    Ok((workspace, head))
}

pub fn verify_head(
    conn: &Connection,
    task_id: i64,
    expected_head: &str,
    actor: &str,
) -> Result<TaskWorkspace> {
    let workspace = require_task_workspace(conn, task_id, actor)?;
    let head = clean_head(&workspace, actor).map_err(|cause| {
        if cause
            .downcast_ref::<ContractError>()
            .map(|error| error.code)
            == Some("workspace_dirty")
        {
            error(
                "review_candidate_changed",
                format!(
                    "task {task_id} worktree changed after candidate {expected_head}; return it to in_progress and submit a new candidate: {cause:#}"
                ),
                actor,
                Some(task_id),
            )
        } else {
            cause
        }
    })?;
    if head != expected_head {
        return Err(error(
            "review_candidate_changed",
            format!(
                "task {} HEAD {head} does not match review candidate {expected_head}; return it to in_progress and submit a new candidate",
                task_id
            ),
            actor,
            Some(task_id),
        ));
    }
    Ok(workspace)
}

pub fn update_workspace_state(
    conn: &Connection,
    task_id: i64,
    state: &str,
    head_commit: Option<&str>,
) -> Result<()> {
    conn.execute(
        "UPDATE task_workspaces SET state = ?, \
         head_commit = COALESCE(?, head_commit), updated_at = ? WHERE task_id = ?",
        (state, head_commit, now(), task_id),
    )?;
    Ok(())
}

pub fn reviewer_workspace_matches(
    conn: &Connection,
    reviewer_id: &str,
    workspace: &TaskWorkspace,
) -> Result<bool> {
    let Some(agent_workspace) = workspace_by_agent(conn, reviewer_id)? else {
        return Ok(true);
    };
    let Ok(actual) = fs::canonicalize(&agent_workspace.cwd) else {
        return Ok(false);
    };
    let Ok(expected) = fs::canonicalize(&workspace.worktree_path) else {
        return Ok(false);
    };
    Ok(actual == expected)
}

pub fn list_task_workspaces(conn: &Connection) -> Result<Vec<TaskWorkspace>> {
    let mut statement = conn.prepare("SELECT * FROM task_workspaces ORDER BY task_id")?;
    let workspaces = statement
        .query_map([], TaskWorkspace::from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(workspaces)
}

#[derive(Debug, Serialize)]
pub struct CleanupResult {
    pub task_id: i64,
    pub worktree_path: String,
    pub branch: String,
    pub head_commit: String,
    pub state: String,
}

fn merged_elsewhere(primary: &Path, workspace: &TaskWorkspace, head: &str) -> Result<bool> {
    let branches = git_stdout(
        primary,
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            "--contains",
            head,
            "refs/heads",
        ],
    )?;
    Ok(branches
        .lines()
        .any(|branch| !branch.is_empty() && branch != workspace.branch))
}

pub fn cleanup_task_workspace(
    conn: &Connection,
    task_id: i64,
    actor: &str,
    origin: &str,
    worktree_root: Option<&Path>,
) -> Result<CleanupResult> {
    let actor_role = agent_by_id(conn, actor)?
        .ok_or_else(|| {
            error(
                "unknown_actor",
                format!("unknown actor '{actor}'"),
                actor,
                Some(task_id),
            )
        })?
        .role;
    if actor_role != "orchestrator" {
        return Err(error(
            "role_forbidden",
            "only the orchestrator may clean a task worktree",
            actor,
            Some(task_id),
        ));
    }
    let task = task_by_id(conn, task_id)?.ok_or_else(|| {
        error(
            "task_not_found",
            format!("task {task_id} not found"),
            actor,
            Some(task_id),
        )
    })?;
    if task.status != "done" {
        return Err(error(
            "cleanup_not_ready",
            format!(
                "task {task_id} is '{}'; only approved done tasks can be cleaned",
                task.status
            ),
            actor,
            Some(task_id),
        ));
    }
    let workspace = require_task_workspace(conn, task_id, actor)?;
    let mut statement = conn.prepare("SELECT agent_id, cwd FROM workspaces")?;
    let agent_workspaces = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    for (agent_id, cwd) in agent_workspaces {
        if let (Ok(actual), Ok(expected)) = (
            fs::canonicalize(&cwd),
            fs::canonicalize(&workspace.worktree_path),
        ) {
            if actual == expected {
                return Err(error(
                    "cleanup_agent_active",
                    format!(
                        "agent '{agent_id}' still has a tab in this worktree; stop the task agent before cleanup"
                    ),
                    actor,
                    Some(task_id),
                ));
            }
        }
    }
    let head = clean_head(&workspace, actor)?;
    let primary = primary_checkout(conn, actor)?;
    if worktree_root.is_some() {
        let (_, expected) = task_path(&primary, task_id, worktree_root, actor)?;
        if fs::canonicalize(&workspace.worktree_path)? != expected {
            return Err(error(
                "workspace_root_invalid",
                "recorded worktree does not match the approved cleanup root",
                actor,
                Some(task_id),
            ));
        }
    } else {
        let path = fs::canonicalize(&workspace.worktree_path)?;
        let repository = repository_name(&primary)?;
        let valid_name = path.file_name().and_then(|name| name.to_str())
            == Some(format!("task-{task_id}").as_str());
        let valid_repository = path
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            == Some(repository.as_str());
        if !valid_name || !valid_repository {
            return Err(error(
                "workspace_root_invalid",
                "recorded worktree path failed cleanup validation",
                actor,
                Some(task_id),
            ));
        }
    }
    if head != workspace.base_commit && !merged_elsewhere(&primary, &workspace, &head)? {
        return Err(error(
            "cleanup_unmerged_commits",
            format!(
                "task {} has commits not contained in another local branch; merge or recover them before cleanup",
                task_id
            ),
            actor,
            Some(task_id),
        ));
    }
    let output = git_output(&primary, &["worktree", "remove", &workspace.worktree_path])?;
    if !output.status.success() {
        return Err(error(
            "cleanup_refused",
            format!(
                "git worktree remove refused task {task_id}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            actor,
            Some(task_id),
        ));
    }
    update_workspace_state(conn, task_id, "cleaned", Some(&head))?;
    log_event(
        conn,
        actor,
        "task_worktree.cleaned",
        Some(task_id),
        &json!({
            "origin": origin,
            "worktree_path": workspace.worktree_path,
            "branch": workspace.branch,
            "base_commit": workspace.base_commit,
            "head_commit": head,
        })
        .to_string(),
    )?;
    Ok(CleanupResult {
        task_id,
        worktree_path: workspace.worktree_path,
        branch: workspace.branch,
        head_commit: head,
        state: "cleaned".into(),
    })
}
