mod agents;
mod bus;
mod core;
mod db;
mod herdr;
mod mcp;
mod model;
mod watch;
mod worker;
mod workflow;
mod workspace;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};

use crate::core as orch_core;
use agents::InteractiveOptions;
use bus::send_wake;
use db::{connect, init_db, transaction_immediate, DEFAULT_LEASE_SECONDS};
use watch::WatchOptions;

#[derive(Parser)]
#[command(
    name = "orch",
    version,
    about = "SQLite-backed multi-agent orchestrator"
)]
struct Cli {
    #[arg(
        long,
        env = "ORCH_DB",
        default_value = "orchestrator.db",
        global = true
    )]
    db: PathBuf,
    #[arg(
        long,
        env = "ORCH_WORKTREE_ROOT",
        global = true,
        help = "Root under which <repository>/task-<id> worktrees are created"
    )]
    worktree_root: Option<PathBuf>,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    Init,
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
    Task {
        #[command(subcommand)]
        command: TaskCommand,
    },
    Message {
        #[command(subcommand)]
        command: MessageCommand,
    },
    Event {
        #[command(subcommand)]
        command: EventCommand,
    },
    Workspace {
        #[command(subcommand)]
        command: WorkspaceCommand,
    },
    Worktree {
        #[command(subcommand)]
        command: WorktreeCommand,
    },
    Supervisor {
        #[command(subcommand)]
        command: SupervisorCommand,
    },
    Worker {
        #[command(subcommand)]
        command: WorkerCommand,
    },
    Up(UpArgs),
    Spawn(SpawnArgs),
    Mcp {
        #[command(subcommand)]
        command: McpCommand,
    },
    Watch(WatchArgs),
}

#[derive(Subcommand)]
enum AgentCommand {
    Register(RegisterArgs),
    Heartbeat {
        #[arg(long)]
        id: String,
    },
    List,
    Stop(StopArgs),
    InstallTemplates(InstallTemplatesArgs),
}

#[derive(Subcommand)]
enum TaskCommand {
    Create(CreateTaskArgs),
    List(ListTasksArgs),
    Claim(ClaimArgs),
    SetStatus(SetStatusArgs),
    Requeue,
    RequestReview(ReviewArgs),
    AddDependency(DependencyArgs),
    SetBase(BaseArgs),
    MarkMerged(MarkMergedArgs),
}

#[derive(Subcommand)]
enum MessageCommand {
    Send(Box<SendMessageArgs>),
    Inbox(InboxArgs),
    Ack(AckArgs),
}

#[derive(Subcommand)]
enum EventCommand {
    List {
        #[arg(long)]
        task: Option<i64>,
    },
}

#[derive(Subcommand)]
enum WorkspaceCommand {
    Create(WorkspaceCreateArgs),
}

#[derive(Subcommand)]
enum WorktreeCommand {
    List,
    Cleanup(WorktreeCleanupArgs),
}

#[derive(Subcommand)]
enum SupervisorCommand {
    Run(SupervisorArgs),
}

#[derive(Subcommand)]
enum WorkerCommand {
    Run(WorkerArgs),
}

#[derive(Subcommand)]
enum McpCommand {
    Serve,
    Install(McpInstallArgs),
}

#[derive(Args)]
struct RegisterArgs {
    #[arg(long)]
    id: String,
    #[arg(long)]
    role: String,
    #[arg(long)]
    workspace: Option<String>,
    #[arg(long)]
    pid: Option<i64>,
}

#[derive(Args)]
struct StopArgs {
    #[arg(long)]
    agent: String,
    #[arg(long)]
    force: bool,
    #[arg(long)]
    reason: Option<String>,
    #[arg(long, default_value = "herdr")]
    herdr_binary: String,
}

#[derive(Args)]
struct InstallTemplatesArgs {
    #[arg(long)]
    agents_dir: Option<PathBuf>,
    #[arg(long)]
    prompts_dir: Option<PathBuf>,
    #[arg(long, default_value = "vibe")]
    vibe_binary: String,
    #[arg(long)]
    force: bool,
    #[arg(long)]
    auto_approve: bool,
}

#[derive(Args)]
struct CreateTaskArgs {
    #[arg(long)]
    title: String,
    #[arg(long)]
    spec: Option<String>,
    #[arg(long)]
    spec_file: Option<PathBuf>,
    #[arg(long)]
    gitlab_issue: Option<String>,
    #[arg(long)]
    base_commit: Option<String>,
    #[arg(long = "depends-on", value_delimiter = ',')]
    depends_on: Vec<i64>,
    #[arg(long, default_value = "orchestrator")]
    actor: String,
}

#[derive(Args)]
struct ListTasksArgs {
    #[arg(long)]
    status: Option<String>,
}

#[derive(Args)]
struct ClaimArgs {
    #[arg(long)]
    agent: String,
    #[arg(long, default_value = "orchestrator")]
    orchestrator: String,
    #[arg(long, default_value_t = DEFAULT_LEASE_SECONDS)]
    lease: i64,
}

#[derive(Args)]
struct SetStatusArgs {
    #[arg(long)]
    id: i64,
    #[arg(long)]
    status: String,
    #[arg(long, default_value = "orchestrator")]
    actor: String,
    #[arg(long)]
    force: bool,
    #[arg(long)]
    reason: Option<String>,
}

#[derive(Args)]
struct ReviewArgs {
    #[arg(long)]
    id: i64,
    #[arg(long)]
    reviewer: Option<String>,
    #[arg(long)]
    body: Option<String>,
    #[arg(long)]
    force: bool,
    #[arg(long)]
    reason: Option<String>,
}

#[derive(Args)]
struct DependencyArgs {
    #[arg(long)]
    id: i64,
    #[arg(long = "depends-on")]
    depends_on: i64,
    #[arg(long, default_value = "orchestrator")]
    actor: String,
}

#[derive(Args)]
struct BaseArgs {
    #[arg(long)]
    id: i64,
    #[arg(long)]
    commit: String,
    #[arg(long, default_value = "orchestrator")]
    actor: String,
}

#[derive(Args)]
struct MarkMergedArgs {
    #[arg(long)]
    id: i64,
    #[arg(long)]
    commit: Option<String>,
    #[arg(long, default_value = "orchestrator")]
    actor: String,
}

#[derive(Args)]
struct SendMessageArgs {
    #[arg(long = "from")]
    from_agent: String,
    #[arg(long)]
    to: String,
    #[arg(long = "type")]
    message_type: String,
    #[arg(long)]
    task: Option<i64>,
    #[arg(long)]
    thread: Option<String>,
    #[arg(long)]
    body: Option<String>,
    #[arg(long)]
    body_file: Option<PathBuf>,
    #[arg(long, default_value = "{}")]
    payload: String,
    #[arg(long)]
    idempotency_key: Option<String>,
    #[arg(long)]
    force: bool,
    #[arg(long)]
    reason: Option<String>,
}

#[derive(Args)]
struct InboxArgs {
    #[arg(long)]
    agent: String,
    #[arg(long = "all")]
    show_all: bool,
}

#[derive(Args)]
struct AckArgs {
    #[arg(long)]
    id: i64,
    #[arg(long)]
    done: bool,
}

#[derive(Args)]
struct WorkspaceCreateArgs {
    #[arg(long)]
    agent: String,
    #[arg(long)]
    cwd: PathBuf,
    #[arg(long)]
    label: Option<String>,
    #[arg(long)]
    env: Vec<String>,
    #[arg(long, default_value = "herdr")]
    herdr_binary: String,
}

#[derive(Args)]
struct WorktreeCleanupArgs {
    #[arg(long)]
    task: i64,
    #[arg(long, default_value = "orchestrator")]
    actor: String,
}

#[derive(Args, Clone)]
struct InteractiveArgs {
    #[arg(long, default_value = "herdr")]
    herdr_binary: String,
    #[arg(long, default_value = "vibe")]
    vibe_binary: String,
    #[arg(long)]
    bin_dir: Option<PathBuf>,
    #[arg(long)]
    agents_dir: Option<PathBuf>,
    #[arg(long)]
    prompts_dir: Option<PathBuf>,
    #[arg(long)]
    auto_approve: bool,
}

impl InteractiveArgs {
    fn options(&self) -> InteractiveOptions {
        InteractiveOptions {
            herdr_binary: self.herdr_binary.clone(),
            vibe_binary: self.vibe_binary.clone(),
            bin_dir: self.bin_dir.clone(),
            agents_dir: self
                .agents_dir
                .clone()
                .unwrap_or_else(agents::default_agents_dir),
            prompts_dir: self
                .prompts_dir
                .clone()
                .unwrap_or_else(agents::default_prompts_dir),
            auto_approve: self.auto_approve,
            worktree_root: None,
        }
    }
}

#[derive(Args)]
struct UpArgs {
    #[arg(long)]
    cwd: Option<PathBuf>,
    #[arg(long, default_value = "orchestrator")]
    label: String,
    #[arg(long)]
    focus: bool,
    #[command(flatten)]
    interactive: InteractiveArgs,
}

#[derive(Args)]
struct SpawnArgs {
    #[arg(long)]
    agent: String,
    #[arg(long)]
    role: String,
    #[arg(long)]
    task: Option<i64>,
    #[arg(long)]
    prompt: Option<String>,
    #[arg(long)]
    label: Option<String>,
    #[arg(long)]
    cwd: Option<PathBuf>,
    #[arg(long)]
    focus: bool,
    #[arg(long)]
    force: bool,
    #[arg(long)]
    reason: Option<String>,
    #[command(flatten)]
    interactive: InteractiveArgs,
}

#[derive(Args)]
struct SupervisorArgs {
    #[arg(long)]
    agent: String,
    #[arg(long, default_value_t = 5.0)]
    poll_interval: f64,
    #[arg(long)]
    once: bool,
    #[arg(long, default_value = "herdr")]
    herdr_binary: String,
    #[arg(long, default_value = worker::DEFAULT_WORKER_COMMAND)]
    worker_command: String,
    #[arg(long, default_value_t = DEFAULT_LEASE_SECONDS)]
    lease: i64,
}

#[derive(Args)]
struct WorkerArgs {
    #[arg(long)]
    agent: String,
    #[arg(long)]
    message: i64,
    #[arg(long, default_value = "vibe")]
    vibe_binary: String,
    #[arg(long, default_value_t = DEFAULT_LEASE_SECONDS)]
    lease: i64,
    #[arg(long, default_value_t = 10.0)]
    heartbeat_interval: f64,
    #[arg(long)]
    max_turns: Option<u32>,
    #[arg(long)]
    auto_approve: bool,
}

#[derive(Args)]
struct McpInstallArgs {
    #[arg(long)]
    config_file: Option<PathBuf>,
    #[arg(long)]
    bin_dir: Option<PathBuf>,
}

#[derive(Args)]
struct WatchArgs {
    #[arg(long, default_value_t = 5.0)]
    interval: f64,
    #[arg(long)]
    once: bool,
    #[arg(long, default_value = "herdr")]
    herdr_binary: String,
    #[arg(long)]
    agents: Option<String>,
    #[arg(long)]
    no_nudge_orchestrator: bool,
    #[arg(long)]
    auto_review: bool,
    #[arg(long)]
    bus_sock: Option<PathBuf>,
    #[arg(long)]
    no_bus: bool,
}

fn get_conn(path: &Path) -> Result<rusqlite::Connection> {
    init_db(path)?;
    connect(path)
}

fn read_text_arg(inline: Option<&str>, file: Option<&PathBuf>) -> Result<String> {
    match (inline, file) {
        (Some(text), _) => Ok(text.to_string()),
        (None, Some(path)) => Ok(fs::read_to_string(path)
            .with_context(|| format!("could not read {}", path.display()))?),
        (None, None) => Ok(String::new()),
    }
}

fn wake_source(command: &Commands) -> Option<&'static str> {
    match command {
        Commands::Agent { command } => match command {
            AgentCommand::Register(_) => Some("cli:agent.register"),
            AgentCommand::Stop(_) => Some("cli:agent.stop"),
            _ => None,
        },
        Commands::Task { command } => match command {
            TaskCommand::Create(_) => Some("cli:task.create"),
            TaskCommand::Claim(_) => Some("cli:task.claim"),
            TaskCommand::SetStatus(_) => Some("cli:task.set-status"),
            TaskCommand::Requeue => Some("cli:task.requeue"),
            TaskCommand::RequestReview(_) => Some("cli:task.request-review"),
            TaskCommand::AddDependency(_) => Some("cli:task.add-dependency"),
            TaskCommand::SetBase(_) => Some("cli:task.set-base"),
            TaskCommand::MarkMerged(_) => Some("cli:task.mark-merged"),
            _ => None,
        },
        Commands::Message { command } => match command {
            MessageCommand::Send(_) => Some("cli:message.send"),
            MessageCommand::Ack(_) => Some("cli:message.ack"),
            _ => None,
        },
        Commands::Workspace { .. } => Some("cli:workspace.create"),
        Commands::Worktree { command } => match command {
            WorktreeCommand::Cleanup(_) => Some("cli:worktree.cleanup"),
            WorktreeCommand::List => None,
        },
        Commands::Up(_) => Some("cli:up"),
        Commands::Spawn(_) => Some("cli:spawn"),
        Commands::Worker { .. } => Some("cli:worker.run"),
        Commands::Supervisor { .. } => Some("cli:supervisor.run"),
        _ => None,
    }
}

fn dispatch(db: &Path, worktree_root: Option<&Path>, command: &Commands) -> Result<()> {
    match command {
        Commands::Init => {
            init_db(db)?;
            println!("initialized {}", db.display());
        }
        Commands::Agent { command } => match command {
            AgentCommand::Register(args) => {
                let conn = get_conn(db)?;
                agents::register_agent(
                    &conn,
                    &args.id,
                    &args.role,
                    args.workspace.as_deref(),
                    args.pid,
                )?;
                println!("registered {} '{}'", args.role, args.id);
            }
            AgentCommand::Heartbeat { id } => {
                let conn = get_conn(db)?;
                agents::heartbeat(&conn, id)?;
                println!("heartbeat recorded for '{id}'");
            }
            AgentCommand::List => {
                let conn = get_conn(db)?;
                let agents = agents::list_agents(&conn)?;
                if agents.is_empty() {
                    println!("no agents");
                }
                for agent in agents {
                    println!(
                        "{:<20} {:<12} {:<10} tab={} pane={}",
                        agent.id,
                        agent.role,
                        agent.status,
                        agent.tab_id.as_deref().unwrap_or("-"),
                        agent.pane_id.as_deref().unwrap_or("-")
                    );
                }
            }
            AgentCommand::Stop(args) => {
                let result = agents::stop_agent(
                    db,
                    &args.agent,
                    &args.herdr_binary,
                    args.force,
                    workflow::origin::CLI,
                    args.reason.as_deref(),
                )?;
                println!(
                    "agent '{}' stopped (tab {} closed){}",
                    args.agent,
                    result.tab_id,
                    if result.requeued_tasks.is_empty() {
                        String::new()
                    } else {
                        format!("; requeued tasks {:?}", result.requeued_tasks)
                    }
                );
            }
            AgentCommand::InstallTemplates(args) => {
                let agents_dir = args
                    .agents_dir
                    .clone()
                    .unwrap_or_else(agents::default_agents_dir);
                let prompts_dir = args
                    .prompts_dir
                    .clone()
                    .unwrap_or_else(agents::default_prompts_dir);
                for line in agents::install_templates(
                    &agents_dir,
                    &prompts_dir,
                    args.force,
                    args.auto_approve,
                    &args.vibe_binary,
                )? {
                    println!("{line}");
                }
            }
        },
        Commands::Task { command } => match command {
            TaskCommand::Create(args) => {
                let spec = read_text_arg(args.spec.as_deref(), args.spec_file.as_ref())?;
                let conn = get_conn(db)?;
                let task_id = orch_core::create_task(
                    &conn,
                    orch_core::TaskDraft {
                        title: &args.title,
                        spec: &spec,
                        gitlab_issue: args.gitlab_issue.as_deref(),
                        base_commit_override: args.base_commit.as_deref(),
                        dependencies: &args.depends_on,
                    },
                    &args.actor,
                    workflow::origin::CLI,
                )?;
                println!("created task {task_id}: {}", args.title);
            }
            TaskCommand::List(args) => {
                let conn = get_conn(db)?;
                let tasks = orch_core::list_tasks(&conn, args.status.as_deref())?;
                if tasks.is_empty() {
                    println!("no tasks");
                }
                for task in tasks {
                    let dependencies = orch_core::task_dependency_ids(&conn, task.id)?
                        .iter()
                        .map(i64::to_string)
                        .collect::<Vec<_>>()
                        .join(",");
                    let dependency_text = if dependencies.is_empty() {
                        String::new()
                    } else {
                        format!(" deps=[{dependencies}]")
                    };
                    let merged_text = task
                        .merged_commit
                        .as_deref()
                        .map(|commit| format!(" merged={commit}"))
                        .unwrap_or_default();
                    println!(
                        "[{}] {:<12} {} (assignee: {}, lease: {}){}{}",
                        task.id,
                        task.status,
                        task.title,
                        task.assignee.as_deref().unwrap_or("-"),
                        task.lease_expires.as_deref().unwrap_or("-"),
                        dependency_text,
                        merged_text
                    );
                }
            }
            TaskCommand::Claim(args) => {
                let conn = get_conn(db)?;
                if let Some(task) = orch_core::claim_task(
                    &conn,
                    &args.agent,
                    &args.orchestrator,
                    args.lease,
                    worktree_root,
                )? {
                    println!(
                        "claimed task {}: {} (lease {}s)",
                        task.id, task.title, args.lease
                    );
                } else {
                    println!("no open tasks");
                }
            }
            TaskCommand::SetStatus(args) => {
                let conn = get_conn(db)?;
                let changed = orch_core::set_task_status(
                    &conn,
                    args.id,
                    &args.status,
                    &args.actor,
                    workflow::origin::CLI,
                    args.force,
                    args.reason.as_deref(),
                )?;
                if changed {
                    println!("task {} -> {}", args.id, args.status);
                } else {
                    println!("task {} already {} (no-op)", args.id, args.status);
                }
            }
            TaskCommand::Requeue => {
                let conn = get_conn(db)?;
                let task_ids = orch_core::requeue_expired_tx(&conn, workflow::origin::CLI)?;
                if task_ids.is_empty() {
                    println!("no expired tasks");
                } else {
                    println!("requeued tasks: {task_ids:?}");
                }
            }
            TaskCommand::RequestReview(args) => {
                let conn = get_conn(db)?;
                let result = orch_core::request_review(
                    &conn,
                    args.id,
                    args.reviewer.as_deref(),
                    "orchestrator",
                    args.body.as_deref(),
                    workflow::origin::CLI,
                    args.force,
                    args.reason.as_deref(),
                )?;
                if result.duplicate {
                    println!(
                        "duplicate suppressed: review request {} for task {} already exists with {}",
                        result.message_id, args.id, result.reviewer_id
                    );
                } else {
                    println!(
                        "task {} -> in_review; review requested from {} (message {})",
                        args.id, result.reviewer_id, result.message_id
                    );
                }
            }
            TaskCommand::AddDependency(args) => {
                let conn = get_conn(db)?;
                let added = orch_core::add_task_dependency(
                    &conn,
                    args.id,
                    args.depends_on,
                    &args.actor,
                    workflow::origin::CLI,
                )?;
                if added {
                    println!("task {} now depends on task {}", args.id, args.depends_on);
                } else {
                    println!(
                        "dependency already exists: task {} depends on task {}",
                        args.id, args.depends_on
                    );
                }
            }
            TaskCommand::SetBase(args) => {
                let conn = get_conn(db)?;
                let resolved = orch_core::set_task_base(
                    &conn,
                    args.id,
                    &args.commit,
                    &args.actor,
                    workflow::origin::CLI,
                )?;
                println!("task {} base set to {}", args.id, resolved);
            }
            TaskCommand::MarkMerged(args) => {
                let conn = get_conn(db)?;
                let recorded = transaction_immediate(&conn, || {
                    workspace::mark_task_merged(
                        &conn,
                        args.id,
                        &args.actor,
                        workflow::origin::CLI,
                        args.commit.as_deref(),
                    )
                })?;
                if recorded {
                    println!("task {} merge recorded", args.id);
                } else {
                    println!("task {} merge already recorded (no-op)", args.id);
                }
            }
        },
        Commands::Message { command } => match command {
            MessageCommand::Send(args) => {
                let body = read_text_arg(args.body.as_deref(), args.body_file.as_ref())?;
                let conn = get_conn(db)?;
                let outcome = orch_core::send_message(
                    &conn,
                    &args.from_agent,
                    &args.to,
                    &args.message_type,
                    &body,
                    args.task,
                    args.thread.as_deref(),
                    &args.payload,
                    args.idempotency_key.as_deref(),
                    args.force,
                    args.reason.as_deref(),
                    workflow::origin::CLI,
                    worktree_root,
                )?;
                if outcome.duplicate {
                    println!(
                        "duplicate suppressed: message {} already exists for key '{}'",
                        outcome.message_id,
                        args.idempotency_key.as_deref().unwrap_or("")
                    );
                } else {
                    println!(
                        "sent message {} ({}) to '{}' on thread {}",
                        outcome.message_id, args.message_type, args.to, outcome.thread_id
                    );
                }
            }
            MessageCommand::Inbox(args) => {
                let conn = get_conn(db)?;
                let messages = orch_core::list_messages(&conn, &args.agent, args.show_all)?;
                if messages.is_empty() {
                    println!("inbox empty");
                }
                for message in messages {
                    println!(
                        "[{}] {} {} {} -> {} (task {}, thread {})",
                        message.id,
                        message.status,
                        message.message_type,
                        message.from_agent,
                        message.to_agent,
                        message
                            .task_id
                            .map(|id| id.to_string())
                            .unwrap_or_else(|| "-".into()),
                        message.thread_id
                    );
                    if !message.body.is_empty() {
                        println!("    {}", message.body);
                    }
                }
            }
            MessageCommand::Ack(args) => {
                let conn = get_conn(db)?;
                let message = orch_core::ack_message(&conn, args.id, args.done)?;
                println!("message {} marked {}", message.id, message.status);
            }
        },
        Commands::Event {
            command: EventCommand::List { task },
        } => {
            let conn = get_conn(db)?;
            let events = orch_core::list_events(&conn, *task)?;
            if events.is_empty() {
                println!("no events");
            }
            for event in events {
                println!(
                    "[{}] {} {} {} (task {}) {}",
                    event.id,
                    event.created_at,
                    event.actor,
                    event.action,
                    event
                        .task_id
                        .map(|id| id.to_string())
                        .unwrap_or_else(|| "-".into()),
                    event.detail
                );
            }
        }
        Commands::Workspace {
            command: WorkspaceCommand::Create(args),
        } => {
            let mut env = Vec::new();
            for item in &args.env {
                let Some((key, value)) = item.split_once('=') else {
                    bail!("invalid --env '{item}'; expected KEY=VALUE");
                };
                env.push((key.to_string(), value.to_string()));
            }
            let ids = agents::workspace_create(
                db,
                &args.agent,
                &args.cwd,
                args.label.as_deref(),
                &env,
                &args.herdr_binary,
            )?;
            println!(
                "workspace {} registered for '{}' (pane {}, cwd {})",
                ids.workspace_id,
                args.agent,
                ids.pane_id,
                args.cwd.display()
            );
        }
        Commands::Worktree { command } => match command {
            WorktreeCommand::List => {
                let conn = get_conn(db)?;
                let workspaces = workspace::list_task_workspaces(&conn)?;
                if workspaces.is_empty() {
                    println!("no task worktrees");
                }
                for workspace in workspaces {
                    println!(
                        "[{}] {} branch={} base={} head={} path={}",
                        workspace.task_id,
                        workspace.state,
                        workspace.branch,
                        workspace.base_commit,
                        workspace.head_commit.as_deref().unwrap_or("-"),
                        workspace.worktree_path
                    );
                }
            }
            WorktreeCommand::Cleanup(args) => {
                let conn = get_conn(db)?;
                let result = transaction_immediate(&conn, || {
                    workspace::cleanup_task_workspace(
                        &conn,
                        args.task,
                        &args.actor,
                        workflow::origin::CLI,
                        worktree_root,
                    )
                })?;
                println!(
                    "task {} worktree cleaned: {} (branch {} retained at {})",
                    result.task_id, result.worktree_path, result.branch, result.head_commit
                );
            }
        },
        Commands::Up(args) => {
            let cwd = args
                .cwd
                .clone()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
            let mut options = args.interactive.options();
            options.worktree_root = worktree_root.map(Path::to_path_buf);
            let ids = agents::up(db, &cwd, Some(&args.label), args.focus, &options)?;
            println!(
                "workspace {} ready; orchestrator starting in pane {}",
                ids.workspace_id, ids.pane_id
            );
            println!("Attach to it with: herdr");
        }
        Commands::Spawn(args) => {
            let mut options = args.interactive.options();
            options.worktree_root = worktree_root.map(Path::to_path_buf);
            let result = agents::spawn_agent(
                db,
                &args.agent,
                &args.role,
                args.task,
                args.prompt.as_deref(),
                args.cwd.as_deref(),
                worktree_root,
                args.focus,
                args.label.as_deref(),
                &options,
                workflow::origin::CLI,
                args.force,
                args.reason.as_deref(),
            )?;
            println!(
                "agent '{}' ({}) started in tab {} (pane {}){}",
                result.agent_id,
                result.role,
                result.tab_id,
                result.pane_id,
                result
                    .task_id
                    .map(|id| format!(" with task {id}"))
                    .unwrap_or_default()
            );
            if let Some(path) = &result.worktree_path {
                println!("task worktree: {path}");
            }
        }
        Commands::Supervisor {
            command: SupervisorCommand::Run(args),
        } => {
            let launched = worker::run_supervisor(
                db,
                &args.agent,
                &args.herdr_binary,
                args.poll_interval,
                args.once,
                &args.worker_command,
                args.lease,
            )?;
            if args.once {
                if launched.is_empty() {
                    println!("nothing to launch");
                } else {
                    println!("launched: {launched:?}");
                }
            }
        }
        Commands::Worker {
            command: WorkerCommand::Run(args),
        } => {
            let result = worker::run_worker(
                db,
                &args.agent,
                args.message,
                &args.vibe_binary,
                args.lease,
                args.heartbeat_interval,
                args.max_turns,
                args.auto_approve,
            )?;
            println!(
                "worker finished: result {}, exit {}, task {}",
                result.result_id, result.exit_code, result.status
            );
        }
        Commands::Mcp { command } => match command {
            McpCommand::Serve => mcp::serve(db, worktree_root)?,
            McpCommand::Install(args) => {
                let config = args.config_file.clone().unwrap_or_else(|| {
                    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()))
                        .join(".vibe")
                        .join("config.toml")
                });
                let (block, notes) = mcp::install_mcp_config(&config, db, args.bin_dir.as_deref())?;
                for note in notes {
                    println!("note: {note}");
                }
                println!("wrote MCP config to {}:\n{block}", config.display());
                println!("Restart vibe to load the agent-orchestrator MCP tools.");
            }
        },
        Commands::Watch(args) => {
            let options = WatchOptions {
                only_agent_ids: args.agents.as_ref().map(|agents| {
                    agents
                        .split(',')
                        .map(|agent| agent.trim().to_string())
                        .filter(|agent| !agent.is_empty())
                        .collect()
                }),
                nudge_orchestrator: !args.no_nudge_orchestrator,
                auto_review: args.auto_review,
            };
            let result = watch::run_watch(
                db,
                args.interval,
                args.once,
                &args.herdr_binary,
                &options,
                args.bus_sock.as_deref(),
                !args.no_bus,
            )?;
            if args.once {
                println!("{}", serde_json::to_string(&result)?);
            }
        }
    }
    Ok(())
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let source = wake_source(&cli.command);
    dispatch(&cli.db, cli.worktree_root.as_deref(), &cli.command)?;
    if let Some(source) = source {
        send_wake(&cli.db, source, None);
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}
