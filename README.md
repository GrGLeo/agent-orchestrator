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
orch spawn --agent rev-1 --role reviewer

# Event-driven autopilot with polling fallback
orch watch --auto-review
```

`orch up` and `orch spawn` place the directory containing the current `orch`
binary on each pane's `PATH` and set `ORCH_DB`, so agents can coordinate through
the same executable.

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
| `assigned` | Claimed by a headless worker with a lease |
| `in_progress` | Being implemented or revised |
| `implemented` | Code-complete, awaiting review |
| `in_review` | Review requested or underway |
| `done` | Reviewed and approved |
| `blocked` | Cannot proceed |

Typical flow: `open → in_progress → implemented → in_review → done`.
Requested changes return the task to `in_progress`.

Assignment is deduplicated per task and agent. An active (`pending`/`ack`)
`assign` message is not duplicated by another `message send --type assign`;
interactive spawn reuses it and marks it `ack` with `delivery =
"launch_prompt"`. Use `message send --type assign --force` only to supersede
an active assignment and intentionally deliver a new one.

## Interactive agent lifecycle

- `orch agent list` shows agents, statuses, and current tabs.
- `orch agent stop --agent dev-1` closes the tab and marks the agent stopped.
  Active tasks require `--force`, which requeues them.
- `orch spawn --agent dev-1 --role developer --task N` revives the same ID in
  a fresh tab.
- Spawned tickets are delivered once in the launch prompt. Their assign
  message is stored as `ack`, preventing duplicate inbox/watcher notifications.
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
3. Uses shared watch state to deduplicate live events and fallback polling.
4. Nudges live herdr panes and optionally routes `implemented` tasks to review.

Notifications are recipient-only. Orchestrator-initiated review requests,
spawn assignments, and non-`implemented` status changes are marked as already
observed, so the orchestrator doesn't respond to its own actions. Developer
and reviewer changes still notify the orchestrator, and `implemented`
transitions still trigger auto-review even when the orchestrator wrote the
status.

```bash
# Default socket: ~/.orch/bus-<database-hash>.sock
orch watch --auto-review

# Explicit socket or polling-only mode
orch watch --bus-sock /tmp/my-orch.sock
orch watch --no-bus
orch watch --once
```

The socket transport is Unix-only (Linux/macOS). Event payloads reference task,
message, and agent IDs rather than pane IDs, so stop/respawn remains safe.

## Headless workers

```bash
orch supervisor run --agent dev-1
orch worker run --agent dev-1 --message 1
```

The supervisor launches pending assign messages in the agent's herdr pane.
Its default worker command invokes the **current Rust `orch` executable**—no
Python interpreter. Workers heartbeat and extend leases, record output under
`.orch/`, post a result message, and mark tasks `implemented` or `blocked`.
Expired leases can be requeued with `orch task requeue`.

## MCP

```bash
orch mcp install
orch mcp serve   # stdio JSON-RPC, normally launched by vibe
```

Tools: `spawn_agent`, `stop_agent`, `create_task`, `send_message`,
`read_inbox`, `ack_message`, `list_tasks`, `set_task_status`,
`request_review`, and `list_agents`. The installer writes a managed
`[[mcp_servers]]` block into `~/.vibe/config.toml` and validates the resulting
TOML before writing.

## Existing Python databases

The SQLite schema is compatible with the earlier Python implementation.
Existing databases can be used directly; `orch init` automatically migrates the
legacy task-status constraint while preserving rows and autoincrement values.
No Python installation is needed after switching to the Rust binary.

## Architecture decisions

- [ADR-0001: A deterministic workflow contract](docs/adr/0001-workflow-contract.md)
  (proposed) defines the next milestone: enforceable assignment, transition,
  review, and notification rules with deterministic contract tests before
  GitLab automation. Real vibe validation remains manual and outside the
  milestone.

## Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

Integration tests cover the CLI, real SQLite migrations, MCP stdio and config
installation, embedded templates, fake-herdr interactive lifecycle, headless
workers/supervisor, and real Unix socket wakeups with a 60-second poll interval.
