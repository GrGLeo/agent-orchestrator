# ADR-0001: A deterministic workflow contract

- Status: **Proposed — for discussion**
- Date: 2027-01-01
- Scope: workflow-contract milestone

## Context

The Rust orchestrator coordinates tasks through SQLite, herdr panes, and vibe
agents. Recent fixes removed duplicate assignment delivery and orchestrator
self-notifications, and added vibe 3.2.10 approval-policy support. Those fixes
were necessary, but they also exposed the underlying problem: workflow rules
are split between Rust functions, watcher state, database state, and natural-
language prompts.

Today, `set_task_status` validates status names but not transitions, and
`request_review` accepts a task in any state. Notification suppression depends
partly on watcher bookkeeping rather than an explicit record of who caused a
change. Fake-herdr tests cannot reproduce real vibe prompt-queue behavior.
Adding more prompt instructions would leave these rules ambiguous and would
not protect against concurrent CLI, MCP, worker, and watcher actions.

We need a contract that makes the expected workflow executable and testable
before adding GitLab automation or more agent roles.

## Decision

Establish a **deterministic workflow contract enforced by Rust and SQLite**.
The contract owns assignment, task transitions, review entry, actor authority,
and notification recipients. CLI, MCP, workers, and the watcher must all use
the same contract; prompts may guide an agent's behavior but cannot override
the contract.

Delivery remains **at-least-once**. Consumers must be idempotent, and duplicate
active work must be suppressed by stable identities and transactional state.
We will not claim exactly-once delivery.

In parallel with the contract, add real herdr + vibe 3.2.10 integration tests
using a fake model provider. These tests are a P0 requirement, not a follow-up.

## Milestone scope

### P0: contract and proof

- One shared workflow-contract module used by CLI, MCP, worker, and watcher.
- Assignment deduplication and explicit supersession across spawn and manual
  assignment paths.
- A ratified transition table, review-entry rule, and role authority.
- Origin-aware, recipient-only notifications with no orchestrator self-nudges.
- Structured contract errors and additive event metadata for auditability.
- Unit/property tests plus real herdr/vibe scenarios with a fake model provider.

### P1: operability and hardening

- Observability and recovery commands such as `orch status`, `orch doctor`,
  `orch assignments`, and followable events.
- Concurrency, lease recovery, stop/respawn, and lifecycle hardening driven by
  contract tests.

### Outside this milestone

- `glab` issue synchronization, MR creation, and review-comment automation.
- New agent roles or a general-purpose distributed workflow engine.
- PostgreSQL, an external broker, or another big-bang rewrite.
- Paid model/API calls in the test suite.

## Contract invariants

### 1. Assignment has one unambiguous owner

- A task has at most one current assignee.
- At most one `pending` or `ack` assign message may be active for a given task
  and agent.
- Reassignment must explicitly supersede the previous assignee's active
  assignment; two agents must not believe they own the same task.
- Interactive `spawn --task` and manual `message send --type assign` share the
  same deduplication path. Choosing both must not deliver the ticket twice.
- Spawn delivery records the active assignment as acknowledged and records its
  delivery channel, such as `launch_prompt`, in structured payload metadata.
- `--force` is the explicit reassignment/redelivery operation. It supersedes
  the old assignment instead of silently creating a duplicate.
- Repeating an assignment or status command must not create another active
  notification for work already represented in the database.

Agent capacity—whether one agent may hold several active tasks—is an open
decision below. Whatever capacity is chosen, stop and reassignment operations
must account for every active assignment.

### 2. Task status has explicit semantics and legal transitions

The canonical path is:

```text
open -> assigned/in_progress -> implemented -> in_review -> done
```

- `implemented` means code-complete and awaiting review. It does **not** mean
  approved.
- `in_review` means an active review has been requested.
- `done` means the work was reviewed and approved. Approval records the
  reviewer identity and verdict event; the status alone is not proof of review.
- `blocked` is an explicit state with a reason, not an idle or finished state.

The proposed normal-transition table is:

| Current state | Normal next states |
| --- | --- |
| `open` | `assigned`, `in_progress`, `implemented`, `blocked` |
| `assigned` | `in_progress`, `implemented`, `open`, `blocked` |
| `in_progress` | `implemented`, `open`, `blocked` |
| `implemented` | `in_review`, `in_progress`, `blocked` |
| `in_review` | `done`, `in_progress`, `blocked` |
| `done` | terminal unless explicitly reopened with `--force` |
| `blocked` | `open`, `assigned`, `in_progress` |

`open -> implemented` is retained as an explicit exception for work completed
outside the normal assignment path. Whether to retain it is part of the strict-
transition decision below. Repeating the current status should be an idempotent
no-op rather than a new workflow event.

Role authority is part of the transition, not just the target state:

- The orchestrator assigns, requeues, requests review, and performs authorized
  recovery.
- The assigned developer marks work `in_progress`, `implemented`, or `blocked`;
  a developer cannot approve their own work as `done`.
- A reviewer approves with `done` or returns work to `in_progress` with a
  verdict.
- The watcher may perform lease recovery and auto-review only where the
  contract permits it.
- Exceptional transitions require an explicit `--force` and record the actor
  and reason. Prompts are not an authorization mechanism.

### 3. Review entry is deliberate and idempotent

The recommended rule is that `request_review` requires `implemented`. A second
request for the same task and reviewer while already `in_review` returns the
existing active request instead of notifying the reviewer again. Changing
reviewer or deliberately requesting another review requires explicit
supersession.

This is a compatibility change: the current implementation accepts review
requests from `open` and other states. It must be ratified before enforcement.

### 4. Notifications derive from origin and recipient rules

- Direct messages nudge only their recipient, never the sender.
- Task notifications are derived from a transactional event containing the
  actor and origin, not inferred solely from the watcher's previous snapshot.
- Orchestrator-originated actions do not nudge the orchestrator itself.
- Developer and reviewer actions still notify the appropriate orchestrator or
  peer.
- `implemented` remains eligible for auto-review regardless of whether the
  orchestrator, a worker, or a developer wrote that status.
- Review requests nudge the reviewer; review verdicts nudge the relevant
  developer and orchestrator according to the same recipient table.
- Event payloads reference stable task, message, assignment, and agent IDs, not
  pane IDs. The current pane is resolved at delivery time so stop/respawn does
  not invalidate an event.

Outbox/envelope metadata should be additive and versioned. At minimum it needs
`schema_version`, `event_id`, `type`, `actor`, `origin`, `task_id`,
`assignment_id` where applicable, `from`/`to` for transitions, and
`occurred_at`. This makes deduplication and audit possible without parsing
natural-language prompts.

### 5. Delivery is at-least-once, consumption is idempotent

A crash may cause an event or message to be delivered again. Stable event and
idempotency IDs, active-assignment state, and conditional database updates must
make retries safe. The watcher, workers, and agents must tolerate repeated
delivery without repeating the work or emitting another logical notification.

## Implementation shape

1. Add a focused Rust workflow-contract module for pure transition, authority,
   recipient, and deduplication decisions.
2. Keep persistence transactional. Use conditional updates and appropriate
   SQLite constraints so two concurrent commands cannot both create active
   ownership or perform an invalid transition.
3. Route CLI, MCP, worker, and watcher operations through that module; remove
   divergent policy from callers as they are migrated.
4. Return structured contract errors containing a stable code, actor, task,
   current state, and requested state. Render them as human-readable CLI errors
   and structured MCP errors.
5. Apply additive schema migrations for origin/assignment metadata. Do not
   require an external service or discard existing local databases.
6. Shorten prompts after enforcement lands. Prompts should explain role goals
   and command usage, not serve as the only copy of workflow rules.

## Verification

### Fast deterministic tests

- Table-driven tests for every allowed and rejected transition and actor role.
- Property tests proving that retries and concurrent assignment attempts never
  leave duplicate active ownership.
- Scenario tests proving zero sender/orchestrator self-nudges and exactly the
  intended recipient set.
- Review tests distinguishing `implemented`, `in_review`, and approved `done`.
- Regression scenarios for manual-before-spawn, manual-after-spawn, forced
  reassignment, duplicate watcher delivery, lease replay, and stop/respawn.

### Real integration harness

- Run real herdr and vibe 3.2.10 in pseudo-terminals with a fake model provider.
- Reproduce prompt queuing, inbox-plus-launch-prompt delivery, approval-policy
  behavior, and agent description/prompt loading.
- Make no paid model/API calls; fake provider responses must be deterministic.
- Run the harness in CI alongside formatting, clippy, unit tests, and existing
  SQLite/MCP/socket integration tests.

The supported vibe version matrix is an open decision below. Fake-herdr tests
remain useful for fast feedback but are not sufficient evidence of vibe
compatibility.

## Rollout

1. Add characterization tests for current behavior and document intentional
   compatibility exceptions.
2. Introduce the shared contract without changing unrelated CLI behavior.
3. Enforce assignment and notification invariants first, preserving the recent
   duplicate-delivery and self-notification fixes.
4. Ratify and enforce the transition/review table with structured errors and an
   explicit force path.
5. Add the real herdr/vibe fake-model harness and run it in CI.
6. Update prompts and user documentation to describe the enforced contract.
7. Move to P1 observability and lifecycle hardening, then reconsider `glab`.

Each step should be independently reviewable; this is not a rewrite milestone.

## Open decisions for ratification

### D1: Strict transitions and role authority

**Recommendation:** adopt the table and role rules above, with `--force` plus a
recorded reason for exceptional transitions. The alternative is an advisory
table that warns but still permits every transition, which would be easier to
adopt but would not prevent invalid workflow states.

This decision includes whether `open -> implemented` remains allowed.

### D2: Review entry

**Recommendation:** require `implemented` for `request_review` and suppress a
duplicate active request for the same task/reviewer. Current callers that
request review directly from `open` would need to mark the task `implemented`
first or use an explicit exception.

### D3: Agent capacity and reassignment

Decide whether an agent may hold multiple active tasks or exactly one. Also
ratify that reassignment supersedes the previous assignee's active assignment.
The recommendation is to enforce one current owner per task now, while leaving
per-agent capacity explicit rather than hiding it in prompts.

### D4: Supported vibe versions

**Recommendation:** test vibe 3.2.10 and the previous supported version, then
deprecate older versions deliberately. Support only 3.2.10+ if legacy approval
and agent-schema compatibility is no longer required.

## Success criteria

- The duplicate-ticket scenarios fail before the contract and pass after it.
- No scenario produces an orchestrator self-nudge or sender self-nudge.
- No test execution leaves two active owners for one task.
- `done` is reachable only through the ratified approval path, unless forced.
- Invalid transitions return stable structured errors across CLI and MCP.
- Real vibe 3.2.10 scenarios run deterministically in CI without paid API calls.
- Existing local databases migrate additively and remain usable.

## Alternatives considered

- **More prompt engineering only:** rejected. Prompts allowed two valid-looking
  assignment paths and cannot enforce concurrency or actor authority.
- **External broker or PostgreSQL:** rejected for this milestone. It conflicts
  with the local-first SQLite design and adds operational complexity.
- **Exactly-once delivery claims:** rejected. Use at-least-once delivery with
  idempotent consumers and explicit deduplication.
- **Another big-bang rewrite:** rejected. Apply the contract incrementally with
  characterization tests and reviewable steps.
- **Fake herdr/vibe tests only:** rejected as sufficient verification. They
  missed real vibe prompt-queue and approval-policy behavior.

## References

- PR #6: standalone Rust rewrite and merged workflow fixes.
- Commit `31faa3c`: prevent orchestrator self-notifications.
- Commit `52583b8`: deduplicate interactive task assignment delivery.
- Commit `5f1c4b0`: vibe 3.2.10 approval policies and agent schema.
- `src/core.rs`, `src/watch.rs`, `src/worker.rs`, and `assets/schema.sql` for
  the current persistence and notification behavior.
