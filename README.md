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
- **M2 (current)** — Spawn `vibe` CLI agents in herdr workspaces; heartbeats,
  leases, crash recovery.
- **M3** — Reviewer + architect roles; full assign → implement → review loop.
- **M4** — `glab` integration: issue sync, MR creation, review comments.
- **M5** — Hardening: dead-letter queue, retries, audit reporting.

## M1 quickstart

Requires Python 3.10+ and [uv](https://docs.astral.sh/uv/). The CLI is built
with [Typer](https://typer.tiangolo.com/), tests run with
[pytest](https://pytest.org/).

```bash
uv sync  # creates .venv, installs the project and dev dependencies

export ORCH_DB=orchestrator.db

uv run orch init
uv run orch agent register --id orchestrator --role orchestrator
uv run orch agent register --id dev-1 --role developer

# Orchestrator creates work (manually in M1, from GitLab issues in M4)
uv run orch task create --title "Implement login" --spec "Add OAuth2 login"

# Developer claims the oldest open task; an 'assign' message lands in its inbox
uv run orch task claim --agent dev-1
uv run orch message inbox --agent dev-1

# Developer asks the orchestrator something (dev -> orchestrator)
uv run orch message send --from dev-1 --to orchestrator --type question \
  --task 1 --body "Which OAuth2 provider?" --idempotency-key q1

# Orchestrator reads and acknowledges
uv run orch message inbox --agent orchestrator
uv run orch message ack --id 2

# Audit trail
uv run orch event list --task 1
```

## M2 quickstart (herdr + vibe)

Requires [herdr](https://herdr.dev/tui/docs/quick-start/) installed and
running, and the `vibe` CLI. `vibe` is driven through `herdr pane run` +
its programmatic mode (`vibe -p ... --trust --output json`), because it is
not one of the kinds supported by `herdr agent start`.

```bash
# One-time: give dev-1 a herdr workspace (creates workspace + root pane)
uv run orch workspace create --agent dev-1 --cwd ~/code/my-project --label dev-1

# Long-running supervisor: heartbeats + launches workers in the herdr pane
uv run orch supervisor run --agent dev-1

# Orchestrator side: assign work (no manual claim needed in M2)
uv run orch task create --title "Implement login" --spec "Add OAuth2 login"
uv run orch message send --from orchestrator --to dev-1 --type assign --task 1

# The worker runs vibe in the pane, then posts a result message back
uv run orch message inbox --agent orchestrator

# Crash recovery: requeue tasks whose worker stopped heartbeating
uv run orch task requeue
```

How it fits together:

- **`orch supervisor run`** — per-developer loop. Heartbeats the agent, polls
  the SQLite inbox for pending `assign` messages, and launches
  `orch worker run` inside the agent's herdr pane via `herdr pane run`.
- **`orch worker run`** — executes one assign message: builds a prompt from
  the task spec, runs `vibe -p ... --workdir <cwd> --trust --output json`,
  heartbeats and extends the task lease while vibe runs, then posts a
  `result` message to the sender and marks the task `done` (or `blocked` on
  non-zero exit). Full vibe output is kept in `<cwd>/.orch/*.log` and
  registered as an artifact.
- **Crash recovery** — a live worker keeps its lease fresh. If a worker
  dies, its lease expires and `orch task requeue` (also run automatically on
  every `task claim`) reopens the task and resets its assign message to
  `pending`, so the supervisor relaunches it. A failed `pane run` does *not*
  trigger an immediate retry — the command may have started anyway — it is
  logged as `supervisor.launch_failed` and recovered via the lease.
- **`orch init` is idempotent** — re-run it after upgrading to add new
  tables (M2 adds `workspaces`) to an existing database.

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
uv run pytest  # run the test suite
```
