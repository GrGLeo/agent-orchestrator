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

- **M1 (in progress)** — SQLite schema + `orch` message/task CLI, manual task flow.
- **M2** — Spawn `vibe` CLI agents in herdr workspaces; heartbeats, leases,
  crash recovery.
- **M3** — Reviewer + architect roles; full assign → implement → review loop.
- **M4** — `glab` integration: issue sync, MR creation, review comments.
- **M5** — Hardening: dead-letter queue, retries, audit reporting.
