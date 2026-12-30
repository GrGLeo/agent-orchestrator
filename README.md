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

- **M1 (current)** — SQLite schema + `orch` message/task CLI, manual task flow.
- **M2** — Spawn `vibe` CLI agents in herdr workspaces; heartbeats, leases,
  crash recovery.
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
