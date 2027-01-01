# agent-orchestrator

A local-first orchestrator for long-lived, multi-agent development tasks.
Agents (orchestrator, developer, reviewer, architect) coordinate through a
shared SQLite database used as a message mailbox and task queue — no direct
agent-to-agent RPC, full audit trail, restart-safe.

## Roles

- **Orchestrator** — owns the task queue, decomposes GitLab issues into tasks,
  spawns and monitors developer agents, routes messages.
- **Developer** — implements tasks, pushes branches, opens MRs via `glab`.
- **Reviewer** — reviews diffs via `glab`, posts approve / changes-requested.
- **Architect** — design decisions, ADRs, escalation target.

## Milestones

- **M1 (done)** — SQLite schema + `orch` message/task CLI, manual task flow.
- **M2 (done)** — Interactive vibe agents in herdr workspaces (`orch up`,
  `orch spawn`), MCP tools for the orchestrator, an autopilot watcher
  (`orch watch`), plus an optional headless supervisor mode; heartbeats,
  leases, crash recovery.
- **M3 (done)** — Task-change notifications, autonomous implemented →
  review routing (`--auto-review`, `request_review`), reviewer + architect
  loop, explicit `implemented` vs `done` statuses.
- **M4 (current)** — Structured JSON event bus: transactional SQLite outbox,
  Unix socket wakeups, replay/deduplication, and fallback polling.
- **M5** — `glab` integration: issue sync, MR creation, review comments.
- **M6** — Hardening: dead-letter queue, retries, audit reporting.

## M1 quickstart (manual CLI flow)

Requires Python 3.10+ and [uv](https://docs.astral.sh/uv/). The CLI is built
with [Typer](https://typer.tiangolo.com/), tests run with
[pytest](https://pytest.org/).

```bash
uv sync  # creates .venv, installs the project and dev dependencies

export ORCH_DB=orchestrator.db

uv run orch init
uv run orch agent register --id orchestrator --role orchestrator
uv run orch agent register --id dev-1 --role developer
uv run orch task create --title "Implement login" --spec "Add OAuth2 login"
uv run orch task claim --agent dev-1
uv run orch message inbox --agent dev-1
uv run orch message send --from dev-1 --to orchestrator --type question \
  --task 1 --body "Which OAuth2 provider?" --idempotency-key q1
uv run orch message inbox --agent orchestrator
uv run orch message ack --id 2
uv run orch event list --task 1
```

## M2 quickstart (interactive herdr cockpit)

Requires [herdr](https://herdr.dev/tui/docs/quick-start/) installed and
running, and an authenticated `vibe` CLI.

```bash
# One-time: install role templates into ~/.vibe/agents + ~/.vibe/prompts
uv run orch agent install-templates

export ORCH_DB="$PWD/orchestrator.db"   # absolute path — panes have other cwds

# Create the herdr workspace; the first pane runs the interactive
# orchestrator vibe TUI (click into it and type to it)
uv run orch up --cwd ~/code/my-project
herdr  # attach to the workspace

# Spawn role tabs — each is an interactive vibe session with its role
# template. Run these yourself, or let the orchestrator agent run them.
uv run orch task create --title "Implement login" --spec "Add OAuth2 login"
uv run orch spawn --agent dev-1 --role developer --task 1
uv run orch spawn --agent rev-1 --role reviewer
uv run orch spawn --agent arch-1 --role architect
```

How it fits together:

- **`orch up`** — creates the herdr workspace, registers the orchestrator,
  and launches `vibe --agent orchestrator` in the root pane. The pane shell
  exports `ORCH_DB` and puts the `orch` CLI on PATH, so the agent coordinates
  through SQLite from inside vibe.
- **`orch spawn`** — opens a new **tab** in the workspace (`--label` to name
  it, `--focus` to switch to it), registers the agent, optionally sends it an
  `assign` message (`--task N` or `--prompt "ticket text"`), and launches
  `vibe --agent <role>` with your agent id in the initial prompt.
- **Single delivery** — a spawned task's ticket is delivered **once**, in
  the launch prompt (which now contains the full ticket text). Its `assign`
  message is stored as `ack` (delivered), so neither the inbox nor the
  watcher notifies about it again. Only *later* mail triggers inbox +
  watcher nudges.
- **Role templates** — `orch/templates/agents/*.toml` +
  `orch/templates/prompts/*.md`, installed into `~/.vibe/agents` and
  `~/.vibe/prompts` by `orch agent install-templates`. They tell each role
  which `orch` commands to use (`message inbox`, `message send`,
  `task set-status`, …). Edit them and reinstall with `--force` to customize.
- **Developer file permissions** — `developer.toml` grants `write_file`,
  `edit` (vibe 2.23+), and `search_replace` (legacy vibe) `permission =
  "always"`, so creating and modifying files needs no approval. Bash, git,
  and other tools keep their normal approval behavior. Reinstall with
  `--force` and restart dev tabs to apply it.
- **You stay in the loop** — every tab is a real interactive vibe TUI; click
  into any tab and talk to that agent directly.

### Agent lifecycle (stop / respawn)

Workers don't stay open when idle:

- `orch agent list` — show agents, roles, statuses, and tabs.
- `orch agent stop --agent dev-1` — closes the herdr tab and marks the
  agent `stopped`; its workspaces row is removed so the watcher ignores it
  (no `offline` alarms). MCP equivalent: `stop_agent(agent_id)`.
- Agents with active (`assigned`/`in_progress`) tasks refuse to stop unless
  `--force`, which requeues those tasks as `open`.
- Respawn the same id anytime: `orch spawn --agent dev-1 --role developer
  --task N` revives it in a fresh tab (`status = idle`). So dev-1 and dev-2
  can independently alternate between alive and stopped as work comes and
  goes.
- The orchestrator prompt instructs it to close idle dev/reviewer tabs
  after tasks complete; developers and reviewers report when they're idle.

### MCP integration (orchestrator → agents)

The orchestrator can create devs and hand them tickets through MCP tools
instead of shell commands:

```bash
uv run orch mcp install   # writes a [[mcp_servers]] block to ~/.vibe/config.toml
# restart vibe (or re-run orch up) to load the tools
```

The stdio server (`orch mcp serve`) exposes: `spawn_agent`, `create_task`,
`send_message`, `read_inbox`, `ack_message`, `list_tasks`,
`set_task_status`, `list_agents`. Example orchestrator call:

```
spawn_agent(agent_id="dev-1", role="developer",
            prompt="Implement OAuth2 login with GitHub")
```

This single call creates the task from the prompt, opens a herdr tab,
launches the interactive developer vibe, and sends the assign message.
List tools return wrapped objects (`{"tasks": [...]}`, `{"messages": [...]}`,
`{"agents": [...]}`). The MCP SDK is pinned to `mcp>=1.2,<2` (v1 FastMCP API).

### Autopilot (`orch watch`)

Interactive vibe TUIs only act when prompted, so the watcher closes the
loop between panes:

```bash
# Opt-in: launch agents without tool approval prompts
# (security-relevant — only use in workspaces you trust)
uv run orch up --cwd ~/code/my-project --auto-approve
uv run orch spawn --agent dev-1 --role developer --task 1 --auto-approve
# MCP equivalent: spawn_agent(..., auto_approve=true)
# Headless mode: orch worker run ... --auto-approve
# Alternative: bake it into the templates with
#   orch agent install-templates --auto-approve --force

# Start the autopilot loop
uv run orch watch --auto-review
```

`--auto-approve` maps to vibe's native `--auto-approve`/`--yolo` flag
(verified on vibe 2.23.2): all tool calls are approved for that session.
Existing sessions keep their old permissions — relaunch them with the flag
to change that. If you only need unattended file edits, the developer
template already allows them; full `--auto-approve` is optional.

### JSON event bus (outbox + Unix socket)

- SQLite triggers insert **versioned JSON event envelopes** into the
  `outbox` table in the same transaction as each task/message/agent
  mutation. Events include `task.status_changed`, `message.created`,
  `review.requested`, and agent lifecycle events; payloads reference task,
  message, and agent IDs rather than stale pane/tab IDs.
- After a successful commit, CLI and MCP mutations send a newline-delimited
  JSON wakeup to a **local Unix stream socket** (default
  `~/.orch/bus-<db-hash>.sock`, override with `ORCH_BUS_SOCK` or
  `--bus-sock`). The socket is mode `0600`; no network listener is created.
  This transport is Unix-only (Linux/macOS); use `--no-bus` on platforms
  without `AF_UNIX`. Event payloads use SQLite JSON functions, standard in
  current Python/SQLite builds.
- The watcher waits on the socket with `select`, then consumes outbox rows
  in ID order. `bus_state.last_outbox_id` provides replay after downtime;
  shared watch state makes live events and fallback polling idempotent.
  Handlers drain events generated during a tick (such as auto-review)
  before sleeping again.
- The interval poll remains as a safety net for liveness and missed
  wakeups. `--no-bus` disables the socket listener; `--once` processes the
  outbox without opening one.

- As a fallback and for liveness, every `--interval` seconds (default 5), the watcher checks each agent pane
  with `herdr pane get`: live panes get a heartbeat (and are marked `idle`
  again if they were `offline`); dead panes mark the agent `offline` and log
  a `watch.offline` event.
- When an agent has pending inbox messages with an id newer than its last
  nudge, the watcher types a nudge into its pane via `herdr pane run`:
  *"[orch-watch] N pending message(s)… read them with `orch message inbox
  --agent <id>`"*. Each message is nudged **at most once** — no spam; new
  mail triggers a new nudge. This works for the orchestrator too, so a dev's
  `result` prompts the orchestrator to keep the workflow moving.
- Options: `--agents dev-1,rev-1` to limit scope, `--no-nudge-orchestrator`,
  `--once` for a single tick, `--bus-sock PATH`, `--no-bus`.
- **Task-change notifications** — outbox events and the fallback poll detect
  task changes. First sight of a task only records a baseline; after that, any
  status/assignee change logs a `watch.task_changed` event and nudges the
  orchestrator with the task id and transition (e.g. `in_progress ->
  implemented`), so it can act without you.
- **`--auto-review`** — on a transition to `implemented`, the watcher routes
  the task to review itself: picks a reviewer, sends a `review.request`
  message, moves the task to `in_review`, and the reviewer is nudged in the
  same tick. If no reviewer exists, it only notifies the orchestrator. Final
  `done` (approved) never triggers another review.
- **Manual routing** — `orch task request-review --id N [--reviewer ID]` and
  the MCP tool `request_review(task_id, ...)` do the same routing on demand.
- Limits: a nudge is just input — the agent still decides what to do, and
  without `--auto-approve` it may stop at tool approval prompts. The watcher
  does not auto-requeue interactive agents' tasks (that exists for headless
  workers via `orch task requeue`).

### Autonomous mode (optional)

The headless execution path is still available for unattended work:

- **`orch supervisor run --agent dev-1`** — heartbeat loop that launches
  `orch worker run` in the agent's herdr pane for pending `assign` messages.
- **`orch worker run`** — runs `vibe -p ... --workdir <cwd> --trust --output
  json` for one assign message, heartbeats and extends the task lease, posts
  a `result` message, marks the task `implemented`/`blocked`; full output in
  `<cwd>/.orch/*.log` (registered as artifacts).
- **`orch task requeue`** — crash recovery: expired leases reopen the task
  and reset its assign message to `pending` so work is relaunched (also runs
  on every `task claim`). A failed `pane run` does *not* retry immediately —
  the worker may have started anyway; it is logged as
  `supervisor.launch_failed` and recovered through the lease.
- **`orch init` is idempotent** — re-run it after upgrading to migrate an
  existing database (M2 adds `workspaces`; M3 rebuilds `tasks` to add the
  `implemented` status). Existing rows are preserved; note that pre-M3
  `done` tasks are treated as approved, so move any awaiting-review tasks
  to `implemented` manually.

## Task statuses

| Status | Meaning |
|---|---|
| `open` | Created or requeued, waiting for work |
| `assigned` | Claimed by a headless worker with a lease |
| `in_progress` | Actively being implemented or revised |
| `implemented` | **Code-complete, awaiting review** (dev marks this) |
| `in_review` | Review requested / underway |
| `done` | **Reviewed and approved** (final) |
| `blocked` | Cannot proceed (manual or worker failure) |

Typical flow: `open → in_progress → implemented → in_review → done`.
Changes requested sends the task back to `in_progress`. Auto-review triggers
only on `implemented`, never on final `done`.

## Design notes

- **WAL mode + busy timeout** so multiple agents write concurrently.
- **Atomic task claiming** (`BEGIN IMMEDIATE` + `UPDATE ... RETURNING`) with
  expiring leases: a crashed agent's task is automatically requeued.
- **Every message has a `thread_id`** rooted at a task; dev↔dev,
  dev↔orchestrator and orchestrator↔dev all use the same `messages` table.
- **Idempotency keys** on messages so retries never duplicate work.
- **Append-only `events` table** logs every action for auditability.

## Development

```bash
uv sync        # install project + dev dependencies
uv run pytest  # run the test suite (66 tests, fake herdr/vibe + real local Unix sockets)
```
