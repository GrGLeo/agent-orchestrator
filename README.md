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

Requires Python 3.10+ (stdlib only, no dependencies).

```bash
python3 -m venv .venv && . .venv/bin/activate
pip install -e .

export ORCH_DB=orchestrator.db

orch init
orch agent register --id orchestrator --role orchestrator
orch agent register --id dev-1 --role developer

# Orchestrator creates work (manually in M1, from GitLab issues in M4)
orch task create --title "Implement login" --spec "Add OAuth2 login"

# Developer claims the oldest open task; an 'assign' message lands in its inbox
orch task claim --agent dev-1
orch message inbox --agent dev-1

# Developer asks the orchestrator something (dev -> orchestrator)
orch message send --from dev-1 --to orchestrator --type question \
  --task 1 --body "Which OAuth2 provider?" --idempotency-key q1

# Orchestrator reads and acknowledges
orch message inbox --agent orchestrator
orch message ack --id 2

# Audit trail
orch event list --task 1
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
python3 -m unittest discover -s tests -v
```
