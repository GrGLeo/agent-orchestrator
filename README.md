# agent-orchestrator

Native Rust orchestration for multi-agent development workflows with
[herdr](https://github.com/GrGLeo/herdr) and
[vibe](https://github.com/mistralai/mistral-vibe).

`orch` is a standalone binary: SQLite schema and role templates are embedded,
and no Python runtime or Python packages are required. It uses a shared SQLite
database for tasks, messages, leases, agent state, and a transactional JSON
event outbox.

## Build and install

Requires Rust 1.85+ and a C linker. SQLite is bundled into the binary.

```bash
cargo build --release
# binary: target/release/orch

# or install it into ~/.cargo/bin
cargo install --path .
```

You can copy `target/release/orch` to another machine with a compatible system
C library. `herdr` and `vibe` remain external programs and must be installed
separately. Vibe **3.2.10** is verified; older vibe versions use the legacy
template-permission path described below.

## Quickstart

```bash
# Install the embedded role templates into ~/.vibe
orch agent install-templates

# Initialize orchestrator.db and launch the interactive orchestrator in herdr
orch init
orch up --cwd ~/code/my-project

# In another terminal, create and delegate work
orch task create --title "Implement login" --spec "Add OAuth2 with GitHub"
orch spawn --agent dev-1 --role developer --task 1

# After the developer commits and marks the task implemented:
orch spawn --agent rev-1 --role reviewer --task 1

# Optional event-driven autopilot with polling fallback
orch watch --auto-review
```

`orch up` and `orch spawn` place the directory containing the current `orch`
binary on each pane's `PATH` and set `ORCH_DB`, so agents can coordinate through
the same executable. The primary checkout passed to `orch up` must be a Git
repository for task assignment. Task agents receive dedicated worktrees rather
than sharing that primary directory.

## Tasks and messages

```bash
orch task list
orch task claim --agent dev-1
orch task set-status --id 1 --status implemented --actor dev-1
orch task request-review --id 1
orch task requeue

orch message send --from orchestrator --to dev-1 --type question \
  --task 1 --body "Which provider?"
orch message inbox --agent dev-1
orch message ack --id 2 --done
orch event list --task 1
```

Task statuses:

| Status | Meaning |
|---|---|
| `open` | Created or requeued, waiting for work |
| `assigned` | Assigned to one agent; headless claims also have a lease |
| `in_progress` | Being implemented or revised |
| `implemented` | Code-complete, awaiting review |
| `in_review` | Review requested or underway |
| `done` | Reviewed and approved; not necessarily merged |
| `blocked` | Cannot proceed; includes a recorded reason |

Typical flow: `open → assigned/in_progress → implemented → in_review → done`.
Requested changes return the task to `in_progress`. Transitions and role
authority are strict: `open → implemented` is forbidden, and
`request_review` requires `implemented`. Repeating a status is a no-op.

A task has one owner, and an agent can hold only one active task or review.
Assignment is deduplicated across manual send, claim, and interactive spawn.
An active (`pending`/`ack`) `assign` message is not duplicated; interactive
spawn reuses it and marks it `ack` with `delivery = "launch_prompt"`.
Reassignment requires `--force` and `--reason`, supersedes the previous active
assignment, and still enforces the target agent's capacity.

## Task worktrees and review candidates

Every assignment resolves a durable task Git identity before launch. By default,
a primary checkout at `/home/leo/code/my-project` uses:

```text
/home/leo/code/.orch/my-project/task-<id>
```

The branch is `orch/task-<id>-<slug>`. The repository default head is recorded
as the full base SHA at first assignment. Pin a different base with
`orch task create --base-commit <sha>`, or choose another parent root before
assignment with `--worktree-root <path>` (also available as
`ORCH_WORKTREE_ROOT`). Respawn and reassignment reuse the recorded path and
branch; missing or invalid worktrees produce a recovery error instead of a
silent reset.

### Dependency-aware worktree creation

Dependencies block only the tasks that declare them; independent tasks can
still create worktrees and run in parallel:

```bash
orch task create --title "Build API" --spec "..."
orch task create --title "Build UI" --depends-on 1
orch task create --title "Integration" --depends-on 1,2

# Dependencies can also be added before the first assignment.
orch task add-dependency --id 3 --depends-on 2
```

At first assignment, the shared workspace resolver resolves the new task's
selected base and refuses to create its worktree until every declared
dependency is integrated into that exact base. `done` alone is insufficient:
it means reviewed and approved, not merged. Fast-forward and regular merges
are detected when the dependency's approved HEAD is an ancestor of the selected
base. After a squash merge, record the user-supplied merge commit explicitly:

```bash
# Optional metadata record for an approved HEAD already in the default branch.
orch task mark-merged --id 1

# Required to witness a squash merge; the commit must be in the default branch.
orch task mark-merged --id 1 --commit <merge-sha>

# If an explicit base is older than the dependency integration, update it
# before the dependent task's first assignment.
orch task set-base --id 2 --commit <new-base-sha>
```

Then retry the dependent assignment or spawn. A recorded merge or approved HEAD
that is absent from an explicit base produces `dependency_not_in_base`.
Missing tasks, self-dependencies, and dependency cycles are rejected. Dependency
and base changes are rejected after worktree creation; existing worktrees keep
their recorded base and are never silently rebased. `orch` never merges a
dependency itself—the user remains responsible for every merge.

Developers commit all intended changes and leave the worktree clean before
`implemented`. The review request stores the worktree path, branch, base, and
exact head in its payload and in `review_candidates`. Developer and reviewer
panes for the same task share this worktree. Spawn the reviewer after
implementation with `orch spawn --agent rev-1 --role reviewer --task N`.
Headless reviewers without a pane are also supported.

Entering `in_review` freezes the candidate. The CLI verifies HEAD and
cleanliness before verdicts and approval. Mutation blocks `done`, including
with force, and requires a return to `in_progress` plus a new committed
candidate. Use `orch worktree list` to inspect paths, branches, states, and
commits.

Worktrees survive stop, requeue, reassignment, and `done`. Only an explicit
`orch worktree cleanup --task N` removes an approved clean worktree, and cleanup
refuses while any agent tab still uses that directory. Dirty worktrees and
commits not contained in another local branch are preserved. Cleanup retains
the branch and audit metadata; branch deletion is separate. The orchestrator
never pushes, creates forks or PRs/MRs, or merges.

Reviewers must post a `review.verdict` before approval or returning work:

```bash
orch message send --from rev-1 --to dev-1 --type review.verdict \
  --task 1 --body "Approved"
orch task set-status --id 1 --status done --actor rev-1
```

Exceptional transitions require an orchestrator actor, `--force`, and a
non-empty `--reason`; the actor and reason are recorded in events. Ownership,
review-entry, and one-task capacity invariants cannot be bypassed. A normal
`blocked` transition accepts `--reason` without `--force`.

## Interactive agent lifecycle

- `orch agent list` shows agents, statuses, and current tabs.
- Task agents are short-lived. After `done`, the watcher delivers final
  notifications and automatically closes developer/reviewer tabs whose current
  canonical directory matches the completed task worktree. It reports the
  retired IDs in `stopped_agents` and any failures in `lifecycle_errors`.
- Prefer a fresh agent ID for each new task. Reusing an ID is supported:
  `orch spawn --agent dev-1 --role developer --task N` validates capacity and
  replaces the previous tab. Respawning the same task reuses its worktree; a
  new task receives a different worktree. Tab replacement never deletes Git
  state.
- `orch agent stop --agent dev-1` remains available for manual lifecycle
  control. Active tasks require `--force` and `--reason`; assigned work is
  requeued and active reviews return to `implemented`. Done work releases
  capacity.
- Spawned tickets are delivered once in the launch prompt. Their assign
  message is stored as `ack`, preventing duplicate inbox/watcher notifications.
- Task-scoped reviewer spawns use the same coalescing: the review request is
  stored as `ack` with `delivery = "launch_prompt"`, and the prompt contains the
  exact worktree, base, and head. Manual `request-review` and auto-review remain
  `pending` inbox deliveries. Attaching a spawn to an existing pending request
  upgrades it to launch delivery without a stale second nudge.
- Idle non-orchestrator launch prompts wait for an assignment rather than
  repeating the inbox command. A later manual notification supplies the only
  inbox instruction; the orchestrator retains its startup inbox read.
- File-write approval is version-aware:
  - **vibe 3.2+** — `orch` detects `--approval-policy` and launches developers
    with `--approval-policy accept-edits`. Template installation omits the
    `safety`, `permission = "always"`, and `bypass_tool_permissions` keys that
    these versions ignore. Agent `description`, `display_name`, and
    `system_prompt_id` are preserved and verified with the 3.2.10 parser.
  - **Older vibe** — `developer.toml` grants `write_file`, `edit`, and
    `search_replace` `permission = "always"` directly.
  - In both cases, bash, git, and other tools keep their normal approval
    behavior. Full `--auto-approve` remains optional; on vibe 3.2+ it must be
    selected at launch because custom-agent bypass keys are ignored.
- Headless developers likewise receive `--approval-policy accept-edits` on
  vibe 3.2+, allowing file edits in programmatic mode without approving bash.

After changing templates or permissions:

```bash
orch agent install-templates --force
# optional when vibe is not on PATH:
orch agent install-templates --force --vibe-binary /path/to/vibe
# restart existing agent tabs
```

## JSON event bus and autopilot

SQLite triggers write versioned JSON envelopes to a transactional `outbox` in
the same transaction as each mutation. CLI and MCP mutations then send a
newline-delimited JSON wakeup to a private Unix socket (mode `0600`, no network
listener).

The watcher:

1. Checks pane liveness.
2. Consumes outbox events in ID order and replays missed events using
   `bus_state.last_outbox_id`.
3. Uses event IDs and shared watch state to deduplicate replay, live events,
   and fallback polling.
4. Nudges live herdr panes and optionally routes `implemented` tasks to review.
5. After notifications, retires developer/reviewer tabs for `done` tasks whose
   current canonical directory matches the task worktree. Git branches and
   worktrees are retained, and a respawned tab for another task is not stopped.

Envelopes include `schema_version`, `event_id`, `actor`, `origin`,
`occurred_at`, stable task/message/assignment IDs, and transition from/to
values. Notifications derive from that metadata: self-addressed mail never
nudges the sender, orchestrator-initiated changes do not nudge the
orchestrator, and developer/reviewer changes notify the appropriate recipients.

Logical notifications are coalesced rather than merely deduplicated by event ID:

- Result reports stay pending in the orchestrator's inbox, but their associated
  `implemented`/`blocked` status event is the only wake-up.
- Review verdicts route to the developer and orchestrator. Actual deliveries
  and the observed task status are recorded in `notification_receipts`. A
  verdict that already exposed the resulting status suppresses the duplicate
  status nudge; an undelivered verdict or a later real transition still
  notifies.
- `implemented` transitions trigger auto-review regardless of their writer.

```bash
# Default socket: ~/.orch/bus-<database-hash>.sock
orch watch --auto-review

# Explicit socket or polling-only mode
orch watch --bus-sock /tmp/my-orch.sock
orch watch --no-bus
orch watch --once
```

The socket transport is Unix-only (Linux/macOS). Event payloads reference task,
message, and agent IDs rather than pane IDs. Done cleanup additionally compares
canonical working directories before closing a tab, preventing an old task's
cleanup from stopping a respawned tab for a different task.

## Headless workers

```bash
orch supervisor run --agent dev-1
orch worker run --agent dev-1 --message 1
```

The supervisor launches at most one pending assign message per tick in the
agent's herdr pane and enforces the same capacity and transition contract as
interactive agents. Its default worker command invokes the **current Rust
`orch` executable**—no Python interpreter. Workers heartbeat and extend leases,
run in the resolved task worktree, record output in a sibling `task-N-logs/`
directory outside that worktree, post a result message, and mark tasks
`implemented` or `blocked` through the shared contract. Workers must commit
intended changes and leave the worktree clean before `implemented`. Expired
leases can be requeued with `orch task requeue`, which also releases stale
assignments without deleting Git state.

## MCP

```bash
orch mcp install
orch mcp serve   # stdio JSON-RPC, normally launched by vibe
```

Tools: `spawn_agent`, `stop_agent`, `create_task`, `send_message`,
`read_inbox`, `ack_message`, `list_tasks`, `set_task_status`,
`request_review`, and `list_agents`. `create_task` accepts `depends_on` as an
array of task IDs; dependency/base/merge management uses the CLI commands above.
Force-capable tools accept `force` and `reason`; contract violations return
structured error codes and task/actor context. The installer writes a managed
`[[mcp_servers]]` block into `~/.vibe/config.toml` and validates the resulting TOML before writing.

## Existing Python databases

The SQLite schema is compatible with the earlier Python implementation.
Existing databases can be used directly; `orch init` automatically migrates the
legacy task-status constraint while preserving rows and autoincrement values.
Workflow migration also supersedes duplicate active assignments, adds the
watcher event-ID column, and creates the active-assignment uniqueness index.
Workspace migration additively creates `task_workspaces`, `review_candidates`,
and `task_dependencies`, and adds the optional task base-commit override and
merge-recording columns without rebuilding existing task rows. No Python
installation is needed after switching to the Rust binary.

## Architecture decisions

- [ADR-0001: A deterministic workflow contract](docs/adr/0001-workflow-contract.md)
  (accepted) defines strict assignment, transition, review, and notification
  rules with deterministic contract tests.
- [ADR-0002: Task worktree isolation and a provider-neutral forge port](docs/adr/0002-workspace-isolation-and-forge-port.md)
  (accepted) defines per-task Git branches/worktrees, frozen shared reviews
  with exact head verification, dependency-based merge barriers, cleanup only
  on user request, and a read-only forge boundary for `gh` now and `glab` later.
  Push, PR/MR creation, and merge remain user-controlled. Real vibe validation
  remains manual and outside these milestones.

## Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

Integration tests cover the CLI, strict transitions and role authority,
assignment capacity and concurrent reassignment, review deduplication and
verdicts, force audits, real SQLite migrations, structured MCP errors, embedded
templates, fake-herdr interactive lifecycle, event metadata and replay,
recipient routing and result/verdict notification coalescing, headless
workers/supervisor, real Unix socket wakeups with a 60-second poll interval,
and real temporary-Git worktree isolation, candidate freeze/re-review, custom
base/root handling, dependency merge barriers, squash-merge recording, and
cleanup safety. Real vibe compatibility validation remains a manual process
outside the workflow-contract milestone.
