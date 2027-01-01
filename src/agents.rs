use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use rusqlite::Connection;
use serde::Serialize;

use crate::core::{
    active_task_ids_for_agent, assign_task_in_tx, create_task, ensure_agent_capacity,
    mark_task_seen, request_review_with_delivery, requeue_task_in_tx, set_task_status_in_tx,
    AssignRequest, AssignmentDelivery, ReviewDelivery, ReviewResult, TaskDraft,
};
use crate::db::{
    absolute_path, agent_by_id, connect, init_db, log_event, now, require_agent, task_by_id,
    transaction, transaction_immediate, upsert_workspace, workspace_by_agent,
};
use crate::herdr::{HerdrClient, WorkspaceIds};
use crate::workflow;
use crate::workspace;

pub const ROLES: &[&str] = &["orchestrator", "developer", "reviewer", "architect"];

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()))
}

pub fn default_agents_dir() -> PathBuf {
    home().join(".vibe").join("agents")
}

pub fn default_prompts_dir() -> PathBuf {
    home().join(".vibe").join("prompts")
}

pub fn default_bin_dir() -> Result<PathBuf> {
    Ok(std::env::current_exe()?
        .parent()
        .context("could not determine orch binary directory")?
        .to_path_buf())
}

pub fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "@%+=:,./_-".contains(c))
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

#[derive(Clone)]
pub struct InteractiveOptions {
    pub herdr_binary: String,
    pub vibe_binary: String,
    pub bin_dir: Option<PathBuf>,
    pub agents_dir: PathBuf,
    pub prompts_dir: PathBuf,
    pub auto_approve: bool,
    pub worktree_root: Option<PathBuf>,
}

impl Default for InteractiveOptions {
    fn default() -> Self {
        Self {
            herdr_binary: "herdr".into(),
            vibe_binary: "vibe".into(),
            bin_dir: None,
            agents_dir: default_agents_dir(),
            prompts_dir: default_prompts_dir(),
            auto_approve: false,
            worktree_root: None,
        }
    }
}

fn agent_template(role: &str) -> Option<&'static str> {
    match role {
        "orchestrator" => Some(include_str!("../assets/templates/agents/orchestrator.toml")),
        "developer" => Some(include_str!("../assets/templates/agents/developer.toml")),
        "reviewer" => Some(include_str!("../assets/templates/agents/reviewer.toml")),
        "architect" => Some(include_str!("../assets/templates/agents/architect.toml")),
        _ => None,
    }
}

fn prompt_template(role: &str) -> Option<&'static str> {
    match role {
        "orchestrator" => Some(include_str!("../assets/templates/prompts/orchestrator.md")),
        "developer" => Some(include_str!("../assets/templates/prompts/developer.md")),
        "reviewer" => Some(include_str!("../assets/templates/prompts/reviewer.md")),
        "architect" => Some(include_str!("../assets/templates/prompts/architect.md")),
        _ => None,
    }
}

pub fn supports_approval_policy(vibe_binary: &str) -> bool {
    Command::new(vibe_binary)
        .arg("--help")
        .output()
        .map(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("--approval-policy")
        })
        .unwrap_or(false)
}

pub fn with_auto_approve(content: &str) -> String {
    let mut lines: Vec<String> = content.lines().map(str::to_string).collect();
    if let Some(index) = lines.iter().position(|line| line.starts_with('[')) {
        lines.insert(
            index,
            "bypass_tool_permissions = true  # added by install-templates --auto-approve".into(),
        );
        return lines.join("\n") + "\n";
    }
    content.to_string()
        + "\nbypass_tool_permissions = true  # added by install-templates --auto-approve\n"
}

fn render_agent_template(
    role: &str,
    content: &str,
    modern_approval: bool,
    auto_approve: bool,
) -> String {
    if !modern_approval {
        return if auto_approve {
            with_auto_approve(content)
        } else {
            content.to_string()
        };
    }
    let mut rendered = String::new();
    let mut in_tools = false;
    for line in content.lines() {
        if line.starts_with('[') {
            in_tools = role == "developer" && line.starts_with("[tools.");
        }
        if line.starts_with("safety =") || in_tools {
            continue;
        }
        rendered.push_str(line);
        rendered.push('\n');
    }
    rendered
}

pub fn install_templates(
    agents_dir: &Path,
    prompts_dir: &Path,
    force: bool,
    auto_approve: bool,
    vibe_binary: &str,
) -> Result<Vec<String>> {
    let modern_approval = supports_approval_policy(vibe_binary);
    let mut installed = Vec::new();
    for role in ROLES {
        for (content, directory, suffix) in [
            (agent_template(role).unwrap(), agents_dir, ".toml"),
            (prompt_template(role).unwrap(), prompts_dir, ".md"),
        ] {
            fs::create_dir_all(directory)?;
            let destination = directory.join(format!("{role}{suffix}"));
            if destination.exists() && !force {
                installed.push(format!(
                    "skipped {} (exists; use --force to overwrite)",
                    destination.display()
                ));
                continue;
            }
            let content = if suffix == ".toml" {
                render_agent_template(role, content, modern_approval, auto_approve)
            } else {
                content.to_string()
            };
            fs::write(&destination, content)?;
            installed.push(format!("installed {}", destination.display()));
        }
    }
    if modern_approval && auto_approve {
        installed.push(
            "note: vibe 3.2+ selects approval policy at launch; use 'orch up' or 'orch spawn' with --auto-approve (template bypass keys are ignored)".into(),
        );
    }
    Ok(installed)
}

pub fn check_templates(agents_dir: &Path, prompts_dir: &Path, roles: &[&str]) -> Result<()> {
    let mut missing = Vec::new();
    for role in roles {
        for (directory, suffix) in [(agents_dir, ".toml"), (prompts_dir, ".md")] {
            let path = directory.join(format!("{role}{suffix}"));
            if !path.is_file() {
                missing.push(path.display().to_string());
            }
        }
    }
    if !missing.is_empty() {
        bail!(
            "missing vibe role templates: {}; run 'orch agent install-templates' first",
            missing.join(", ")
        );
    }
    Ok(())
}

pub fn build_initial_prompt(agent_id: &str, role: &str, task: Option<(i64, &str, &str)>) -> String {
    let Some((task_id, title, body)) = task else {
        if role == "orchestrator" {
            return format!(
                "You are '{agent_id}', a {role} agent coordinated through the orch CLI. \
                 Start by reading your inbox: orch message inbox --agent {agent_id}"
            );
        }
        return format!(
            "You are '{agent_id}', a {role} agent coordinated through the orch CLI. \
             Wait for the orchestrator to assign work; you will be notified when it arrives."
        );
    };
    let mut lines = vec![
        format!("You are '{agent_id}', a {role} agent coordinated through the orch CLI."),
        format!("Task {task_id} ({title}) has been assigned to you."),
    ];
    if !body.is_empty() {
        lines.extend([String::new(), "Ticket:".into(), body.to_string()]);
    }
    lines.push(String::new());
    if role == "reviewer" {
        lines.extend([
            format!(
                "Review task {task_id} in the current task worktree, shared with the developer. \
                 Read the review request payload for the exact base and head commits. \
                 Do not edit source files or commit while the task is in_review. \
                 Inspect the diff and run tests, then post a review.verdict before changing status."
            ),
            format!("For review mail, check: orch message inbox --agent {agent_id}"),
        ]);
    } else {
        lines.extend([
            format!(
                "Work on it in the current task worktree. Mark it in_progress when you start. \
                 Commit all intended source and test changes on the task branch and ensure \
                 'git status --porcelain' is clean before marking it implemented. Do not push. \
                 When complete, run: orch task set-status --id {task_id} --status implemented \
                 --actor {agent_id} and send a result message to the orchestrator. \
                 'implemented' means code-complete and awaiting review; 'done' is only for approved work. \
                 Transition rules are strict and developers cannot use --force."
            ),
            format!("For any other mail, check: orch message inbox --agent {agent_id}"),
        ]);
    }
    lines.join("\n")
}

fn build_review_initial_prompt(
    agent_id: &str,
    task_id: i64,
    title: &str,
    body: &str,
    review: &ReviewResult,
) -> String {
    let mut lines = vec![
        format!("You are '{agent_id}', a reviewer agent coordinated through the orch CLI."),
        format!("Task {task_id} ({title}) has been assigned to you for review."),
    ];
    if !body.is_empty() {
        lines.extend([String::new(), "Ticket:".into(), body.to_string()]);
    }
    lines.extend([
        String::new(),
        "This launch prompt is your review assignment; no separate inbox notification is required.".into(),
        format!("Worktree: {}", review.worktree_path),
        format!("Base commit: {}", review.base_commit),
        format!("Head commit: {}", review.head_commit),
        format!(
            "Review the exact candidate in the current task worktree, shared with the developer. \
             Inspect 'git diff {}..{}' and run tests. Do not edit source files, commit, or leave \
             the worktree dirty while the task is in_review. Post a review.verdict before changing status.",
            review.base_commit, review.head_commit
        ),
        format!("For any other mail, check: orch message inbox --agent {agent_id}"),
    ]);
    lines.join("\n")
}

pub fn build_launch_command(
    db_path: &Path,
    agent_id: &str,
    role: &str,
    cwd: &Path,
    initial_prompt: &str,
    options: &InteractiveOptions,
) -> Result<String> {
    let bin_dir = match &options.bin_dir {
        Some(path) => path.clone(),
        None => default_bin_dir()?,
    };
    let db_path = absolute_path(db_path);
    let mut env = format!(
        "export ORCH_DB={}; export PATH={}:$PATH; ",
        shell_quote(&db_path.to_string_lossy()),
        shell_quote(&bin_dir.to_string_lossy())
    );
    if let Some(root) = &options.worktree_root {
        env.push_str(&format!(
            "export ORCH_WORKTREE_ROOT={}; ",
            shell_quote(&root.to_string_lossy())
        ));
    }
    let approval = if options.auto_approve {
        " --auto-approve"
    } else if role == "developer" && supports_approval_policy(&options.vibe_binary) {
        " --approval-policy accept-edits"
    } else {
        ""
    };
    let vibe = format!(
        "{} --agent {} --workdir {}{} {}",
        shell_quote(&options.vibe_binary),
        shell_quote(role),
        shell_quote(&cwd.to_string_lossy()),
        approval,
        shell_quote(initial_prompt)
    );
    let _ = agent_id;
    Ok(env + &vibe)
}

pub fn register_agent(
    conn: &Connection,
    id: &str,
    role: &str,
    workspace: Option<&str>,
    pid: Option<i64>,
) -> Result<()> {
    if !ROLES.contains(&role) {
        bail!("unknown role '{role}'");
    }
    transaction(conn, || {
        let inserted = conn.execute(
            "INSERT INTO agents (id, role, workspace, pid, last_heartbeat) \
             VALUES (?, ?, ?, ?, ?)",
            (id, role, workspace, pid, now()),
        );
        if inserted.is_err() {
            bail!("agent '{id}' is already registered");
        }
        log_event(conn, id, "agent.registered", None, role)?;
        Ok(())
    })
}

pub fn heartbeat(conn: &Connection, id: &str) -> Result<()> {
    transaction(conn, || {
        require_agent(conn, id)?;
        conn.execute(
            "UPDATE agents SET last_heartbeat = ? WHERE id = ?",
            (now(), id),
        )?;
        log_event(conn, id, "agent.heartbeat", None, "")?;
        Ok(())
    })
}

#[derive(Debug, Serialize)]
pub struct AgentInfo {
    pub id: String,
    pub role: String,
    pub status: String,
    pub last_heartbeat: Option<String>,
    pub workspace_id: Option<String>,
    pub tab_id: Option<String>,
    pub pane_id: Option<String>,
    pub cwd: Option<String>,
}

pub fn list_agents(conn: &Connection) -> Result<Vec<AgentInfo>> {
    let mut statement = conn.prepare(
        "SELECT a.id, a.role, a.status, a.last_heartbeat, w.workspace_id, w.tab_id, \
         w.pane_id, w.cwd FROM agents a LEFT JOIN workspaces w ON w.agent_id = a.id \
         ORDER BY a.id",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok(AgentInfo {
                id: row.get(0)?,
                role: row.get(1)?,
                status: row.get(2)?,
                last_heartbeat: row.get(3)?,
                workspace_id: row.get(4)?,
                tab_id: row.get(5)?,
                pane_id: row.get(6)?,
                cwd: row.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn workspace_create(
    db_path: &Path,
    agent: &str,
    cwd: &Path,
    label: Option<&str>,
    env: &[(String, String)],
    herdr_binary: &str,
) -> Result<WorkspaceIds> {
    init_db(db_path)?;
    let ids = HerdrClient::new(herdr_binary).workspace_create(
        &cwd.to_string_lossy(),
        label,
        env,
        false,
    )?;
    let conn = connect(db_path)?;
    transaction(&conn, || {
        require_agent(&conn, agent)?;
        upsert_workspace(
            &conn,
            agent,
            &ids.workspace_id,
            &ids.tab_id,
            &ids.pane_id,
            &cwd.to_string_lossy(),
        )?;
        log_event(&conn, agent, "workspace.created", None, &ids.workspace_id)?;
        Ok(())
    })?;
    Ok(ids)
}

pub fn up(
    db_path: &Path,
    cwd: &Path,
    label: Option<&str>,
    focus: bool,
    options: &InteractiveOptions,
) -> Result<WorkspaceIds> {
    check_templates(&options.agents_dir, &options.prompts_dir, &["orchestrator"])?;
    init_db(db_path)?;
    let client = HerdrClient::new(&options.herdr_binary);
    let conn = connect(db_path)?;
    transaction(&conn, || {
        conn.execute(
            "INSERT OR IGNORE INTO agents (id, role, last_heartbeat) VALUES ('orchestrator', 'orchestrator', ?)",
            [now()],
        )?;
        Ok(())
    })?;
    let ids = client.workspace_create(&cwd.to_string_lossy(), label, &[], focus)?;
    transaction(&conn, || {
        upsert_workspace(
            &conn,
            "orchestrator",
            &ids.workspace_id,
            &ids.tab_id,
            &ids.pane_id,
            &cwd.to_string_lossy(),
        )?;
        log_event(
            &conn,
            "orchestrator",
            "workspace.created",
            None,
            &ids.workspace_id,
        )?;
        Ok(())
    })?;
    let prompt = build_initial_prompt("orchestrator", "orchestrator", None);
    let command = build_launch_command(
        db_path,
        "orchestrator",
        "orchestrator",
        cwd,
        &prompt,
        options,
    )?;
    client.pane_run(&ids.pane_id, &command)?;
    Ok(ids)
}

#[derive(Debug, Serialize)]
pub struct SpawnResult {
    pub agent_id: String,
    pub role: String,
    pub pane_id: String,
    pub tab_id: String,
    pub workspace_id: String,
    pub task_id: Option<i64>,
    pub assign_message_id: Option<i64>,
    pub worktree_path: Option<String>,
}

fn validate_spawn_force(task_id: Option<i64>, force: bool, reason: Option<&str>) -> Result<()> {
    if task_id.is_none() && (force || reason.is_some()) {
        return Err(workflow::ContractError::new(
            "force_not_supported",
            "spawn --force and --reason require --task",
            "orchestrator",
            None,
            None,
            Some("spawn"),
        )
        .into());
    }
    if force && reason.map(str::trim).unwrap_or("").is_empty() {
        return Err(workflow::ContractError::new(
            "force_reason_required",
            "--force requires a non-empty --reason",
            "orchestrator",
            task_id,
            None,
            Some("assigned"),
        )
        .into());
    }
    if !force && reason.is_some() {
        return Err(workflow::ContractError::new(
            "reason_requires_force",
            "--reason is only valid together with --force",
            "orchestrator",
            task_id,
            None,
            Some("assigned"),
        )
        .into());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_agent(
    db_path: &Path,
    agent_id: &str,
    role: &str,
    mut task_id: Option<i64>,
    prompt: Option<&str>,
    cwd: Option<&Path>,
    worktree_root: Option<&Path>,
    focus: bool,
    label: Option<&str>,
    options: &InteractiveOptions,
    origin: &str,
    force: bool,
    reason: Option<&str>,
) -> Result<SpawnResult> {
    if !ROLES.contains(&role) {
        bail!("unknown role '{role}'; expected one of {ROLES:?}");
    }
    if role == "orchestrator" {
        bail!("the orchestrator is started with 'orch up'");
    }
    validate_spawn_force(task_id, force, reason)?;
    check_templates(&options.agents_dir, &options.prompts_dir, &[role])?;
    init_db(db_path)?;
    let client = HerdrClient::new(&options.herdr_binary);
    let conn = connect(db_path)?;
    let orch_workspace = workspace_by_agent(&conn, "orchestrator")?
        .ok_or_else(|| anyhow::anyhow!("no orchestrator workspace; run 'orch up' first"))?;
    transaction(&conn, || {
        if let Some(existing) = agent_by_id(&conn, agent_id)? {
            if existing.role != role {
                bail!(
                    "agent '{agent_id}' is already registered as '{}'",
                    existing.role
                );
            }
        }
        conn.execute(
            "INSERT OR IGNORE INTO agents (id, role, last_heartbeat) VALUES (?, ?, ?)",
            (agent_id, role, now()),
        )?;
        conn.execute(
            "UPDATE agents SET status = 'idle', last_heartbeat = ? WHERE id = ?",
            (now(), agent_id),
        )?;
        Ok(())
    })?;
    if task_id.is_none() {
        if let Some(prompt) = prompt {
            let title = prompt
                .lines()
                .next()
                .unwrap_or("Untitled task")
                .chars()
                .take(100)
                .collect::<String>();
            task_id = Some(create_task(
                &conn,
                TaskDraft {
                    title: if title.is_empty() {
                        "Untitled task"
                    } else {
                        &title
                    },
                    spec: prompt,
                    gitlab_issue: None,
                    base_commit_override: None,
                    dependencies: &[],
                },
                "orchestrator",
                origin,
            )?);
        }
    }
    ensure_agent_capacity(&conn, agent_id, task_id.unwrap_or(0), "orchestrator")?;
    if task_id.is_some() && cwd.is_some() {
        bail!("--cwd cannot override a task worktree; use --worktree-root before assignment");
    }
    let mut task_title = None;
    let mut task_body = None;
    let mut task_workspace_path = None;
    if let Some(id) = task_id {
        let task = task_by_id(&conn, id)?.ok_or_else(|| anyhow::anyhow!("task {id} not found"))?;
        task_title = Some(task.title.clone());
        task_body = Some(prompt.map(str::to_string).unwrap_or_else(|| {
            if !task.spec.is_empty() {
                task.spec.clone()
            } else {
                task.title.clone()
            }
        }));
        let task_workspace = if role == "reviewer" {
            if !matches!(task.status.as_str(), "implemented" | "in_review") {
                return Err(workflow::ContractError::new(
                    "review_candidate_required",
                    "reviewer spawn requires an implemented task or an active review",
                    "orchestrator",
                    Some(id),
                    Some(&task.status),
                    Some("in_review"),
                )
                .into());
            }
            workspace::require_task_workspace(&conn, id, "orchestrator")?
        } else {
            transaction_immediate(&conn, || {
                workspace::ensure_task_workspace(
                    &conn,
                    &task,
                    "orchestrator",
                    origin,
                    worktree_root,
                )
            })?
        };
        task_workspace_path = Some(task_workspace.worktree_path);
    }
    let pane_cwd = task_workspace_path
        .as_ref()
        .map(PathBuf::from)
        .or_else(|| cwd.map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from(&orch_workspace.cwd));
    if let Some(previous) = workspace_by_agent(&conn, agent_id)? {
        client.tab_close(&previous.tab_id)?;
        transaction(&conn, || {
            conn.execute("DELETE FROM workspaces WHERE agent_id = ?", [agent_id])?;
            log_event(
                &conn,
                "orchestrator",
                "agent.tab_replaced",
                task_id,
                &format!("agent {agent_id} previous tab {} closed", previous.tab_id),
            )?;
            Ok(())
        })?;
    }
    let tab = client.tab_create(
        &orch_workspace.workspace_id,
        Some(&pane_cwd.to_string_lossy()),
        Some(label.unwrap_or(agent_id)),
        focus,
    )?;
    let mut assign_message_id = None;
    let assignment = transaction_immediate(&conn, || {
        upsert_workspace(
            &conn,
            agent_id,
            &orch_workspace.workspace_id,
            &tab.tab_id,
            &tab.pane_id,
            &pane_cwd.to_string_lossy(),
        )?;
        if let Some(id) = task_id {
            if role != "reviewer" {
                let body = task_body.as_deref().unwrap_or("");
                let thread = format!("task-{id}");
                let outcome = assign_task_in_tx(
                    &conn,
                    &AssignRequest {
                        task_id: id,
                        agent_id,
                        actor: "orchestrator",
                        thread_id: &thread,
                        body,
                        payload_json: "{}",
                        idempotency_key: None,
                        force,
                        reason,
                        origin,
                        delivery: AssignmentDelivery::LaunchPrompt,
                        lease_expires: None,
                        worktree_root,
                    },
                )?;
                assign_message_id = Some(outcome.message_id);
            }
            mark_task_seen(&conn, id)?;
        }
        Ok(())
    });
    if let Err(error) = assignment {
        let _ = client.tab_close(&tab.tab_id);
        return Err(error);
    }
    let mut review_result = None;
    if role == "reviewer" {
        if let Some(id) = task_id {
            match request_review_with_delivery(
                &conn,
                id,
                Some(agent_id),
                "orchestrator",
                None,
                origin,
                ReviewDelivery::LaunchPrompt,
                force,
                reason,
            ) {
                Ok(result) => review_result = Some(result),
                Err(error) => {
                    let _ = client.tab_close(&tab.tab_id);
                    let _ = transaction(&conn, || {
                        conn.execute("DELETE FROM workspaces WHERE agent_id = ?", [agent_id])?;
                        Ok(())
                    });
                    return Err(error);
                }
            }
        }
    }
    let task_context = task_id.map(|id| {
        (
            id,
            task_title.as_deref().unwrap_or(""),
            task_body.as_deref().unwrap_or(""),
        )
    });
    let initial_prompt = if role == "reviewer" {
        match (task_id, review_result.as_ref()) {
            (Some(id), Some(review)) => build_review_initial_prompt(
                agent_id,
                id,
                task_title.as_deref().unwrap_or(""),
                task_body.as_deref().unwrap_or(""),
                review,
            ),
            _ => build_initial_prompt(agent_id, role, task_context),
        }
    } else {
        build_initial_prompt(agent_id, role, task_context)
    };
    let command =
        build_launch_command(db_path, agent_id, role, &pane_cwd, &initial_prompt, options)?;
    client.pane_run(&tab.pane_id, &command)?;
    Ok(SpawnResult {
        agent_id: agent_id.into(),
        role: role.into(),
        pane_id: tab.pane_id,
        tab_id: tab.tab_id,
        workspace_id: orch_workspace.workspace_id,
        task_id,
        assign_message_id,
        worktree_path: task_workspace_path,
    })
}

#[derive(Debug, Serialize)]
pub struct StopResult {
    pub agent_id: String,
    pub tab_id: String,
    pub status: String,
    pub requeued_tasks: Vec<i64>,
}

fn validate_stop_force(force: bool, reason: Option<&str>) -> Result<()> {
    if force && reason.map(str::trim).unwrap_or("").is_empty() {
        return Err(workflow::ContractError::new(
            "force_reason_required",
            "--force requires a non-empty --reason",
            "orchestrator",
            None,
            Some("active"),
            Some("stopped"),
        )
        .into());
    }
    if !force && reason.is_some() {
        return Err(workflow::ContractError::new(
            "reason_requires_force",
            "--reason is only valid together with --force",
            "orchestrator",
            None,
            Some("active"),
            Some("stopped"),
        )
        .into());
    }
    Ok(())
}

pub fn stop_agent(
    db_path: &Path,
    agent_id: &str,
    herdr_binary: &str,
    force: bool,
    origin: &str,
    reason: Option<&str>,
) -> Result<StopResult> {
    if agent_id == "orchestrator" {
        bail!("the orchestrator tab is not stopped with this command; close its workspace from herdr instead");
    }
    validate_stop_force(force, reason)?;
    init_db(db_path)?;
    let conn = connect(db_path)?;
    if agent_by_id(&conn, agent_id)?.is_none() {
        bail!("unknown agent '{agent_id}'");
    }
    let workspace = workspace_by_agent(&conn, agent_id)?
        .ok_or_else(|| anyhow::anyhow!("agent '{agent_id}' has no open tab (already stopped?)"))?;
    let active = active_task_ids_for_agent(&conn, agent_id)?;
    if !active.is_empty() && !force {
        return Err(workflow::ContractError::new(
            "agent_capacity_conflict",
            format!("agent '{agent_id}' has active tasks {active:?}; stop anyway and requeue them with --force and --reason"),
            "orchestrator",
            None,
            Some("active"),
            Some("stopped"),
        )
        .into());
    }
    if let Err(error) = HerdrClient::new(herdr_binary).tab_close(&workspace.tab_id) {
        if !force {
            return Err(error);
        }
    }
    transaction_immediate(&conn, || {
        for task_id in &active {
            let Some(task) = task_by_id(&conn, *task_id)? else {
                continue;
            };
            if task.assignee.as_deref() == Some(agent_id) {
                requeue_task_in_tx(&conn, *task_id, "orchestrator", origin, true, reason)?;
            } else if task.status == "in_review" {
                set_task_status_in_tx(
                    &conn,
                    *task_id,
                    "implemented",
                    "orchestrator",
                    origin,
                    true,
                    reason,
                    workflow::TransitionAction::SetStatus,
                )?;
            } else {
                conn.execute(
                    "UPDATE messages SET status = 'done' WHERE task_id = ? AND to_agent = ? \
                     AND type = 'assign' AND status IN ('pending', 'ack')",
                    (task_id, agent_id),
                )?;
            }
        }
        conn.execute(
            "UPDATE agents SET status = 'stopped' WHERE id = ?",
            [agent_id],
        )?;
        conn.execute("DELETE FROM workspaces WHERE agent_id = ?", [agent_id])?;
        log_event(
            &conn,
            "orchestrator",
            "agent.stopped",
            None,
            &format!("agent {agent_id} tab {} closed", workspace.tab_id),
        )?;
        Ok(())
    })?;
    Ok(StopResult {
        agent_id: agent_id.into(),
        tab_id: workspace.tab_id,
        status: "stopped".into(),
        requeued_tasks: if force { active } else { Vec::new() },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modern_templates_keep_identity_but_drop_ignored_permissions() {
        let developer = render_agent_template(
            "developer",
            agent_template("developer").unwrap(),
            true,
            true,
        );
        assert!(developer.contains("description = \"Implements assigned tasks"));
        assert!(developer.contains("system_prompt_id = \"developer\""));
        assert!(!developer.contains("safety ="));
        assert!(!developer.contains("[tools."));
        assert!(!developer.contains("bypass_tool_permissions"));

        let orchestrator = render_agent_template(
            "orchestrator",
            agent_template("orchestrator").unwrap(),
            true,
            false,
        );
        assert!(orchestrator.contains("description = \"Coordinates tasks"));
        assert!(orchestrator.contains("system_prompt_id = \"orchestrator\""));
        assert!(!orchestrator.contains("safety ="));
    }

    #[cfg(unix)]
    #[test]
    fn modern_launch_uses_accept_edits_only_for_developers() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let vibe = temp.path().join("vibe");
        fs::write(&vibe, "#!/bin/sh\necho '--approval-policy <NAME>'\n").unwrap();
        let mut permissions = fs::metadata(&vibe).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&vibe, permissions).unwrap();
        let options = InteractiveOptions {
            vibe_binary: vibe.to_string_lossy().into_owned(),
            bin_dir: Some(temp.path().to_path_buf()),
            worktree_root: Some(temp.path().join("worktrees")),
            ..InteractiveOptions::default()
        };
        let db = temp.path().join("orch.db");

        let developer = build_launch_command(
            &db,
            "dev-1",
            "developer",
            temp.path(),
            "Implement it",
            &options,
        )
        .unwrap();
        assert!(developer.contains("--approval-policy accept-edits"));
        assert!(developer.contains("export ORCH_WORKTREE_ROOT="));
        assert!(developer.contains("worktrees"));

        let reviewer =
            build_launch_command(&db, "rev-1", "reviewer", temp.path(), "Review it", &options)
                .unwrap();
        assert!(!reviewer.contains("--approval-policy"));

        let automatic = InteractiveOptions {
            auto_approve: true,
            ..options
        };
        let command = build_launch_command(
            &db,
            "dev-1",
            "developer",
            temp.path(),
            "Implement it",
            &automatic,
        )
        .unwrap();
        assert!(command.contains("--auto-approve"));
        assert!(!command.contains("accept-edits"));
    }
}
