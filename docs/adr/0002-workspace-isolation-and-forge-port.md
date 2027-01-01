# ADR-0002: Task worktree isolation and a provider-neutral forge port

- Status: **Accepted**
- Date: 2027-01-01
- Scope: parallel workspace isolation, then GitHub integration with a GitLab-ready boundary

## Context

ADR-0001 made task ownership, capacity, transitions, review, and notifications
deterministic. It did not isolate the files on which those tasks operate.
Interactive agents currently default to the orchestrator's working directory,
so two developers can edit the same source files, tests, and build artifacts at
the same time. Prompt instructions cannot prevent those writes or produce a
reliable review diff.

Tasks also lack durable Git identity. The database records status, assignee,
and messages, but not the base commit, task branch, worktree path, or exact
commit reviewed. Respawning an agent or requesting another review therefore has
no stable Git context to reuse.

The next integration requirement is GitHub through `gh`, with GitLab through
`glab` expected later. Calling either CLI directly from task, review, and
notification code would couple the workflow to provider-specific commands,
identifiers, and state models.

## Decision

Adopt two related but independently deliverable contracts:

1. **Isolate every task in a dedicated Git branch and worktree**, with durable
   task/branch/commit metadata and an exact commit for every review.
2. **Introduce a narrow, provider-neutral forge port** before implementing
   GitHub automation. `gh` is the first adapter; `glab` is a later adapter, not
   a workflow rewrite.

Deliver workspace isolation first. Define the forge boundary while implementing
it, but do not make worktree correctness depend on forge availability.

## Goals

- Allow independent tasks to run in parallel without cross-task file or test
  interference.
- Make respawn, reassignment, and re-review reuse stable Git context.
- Let a reviewer inspect and test the exact submitted commit, and detect any
  worktree mutation before approval rather than assuming the review is stable.
- Preserve uncommitted work and avoid destructive Git operations by default.
- Keep GitHub and GitLab details outside the workflow contract.
- Test Git and forge behavior deterministically without network access or paid
  model/API calls.

## Non-goals

- Automated push, fork creation, PR/MR creation, merges, force-pushes, or
  writes to protected branches in the first increment. The user controls remote
  publication, PR/MR creation, and merge.
- Public webhook ingress or a general-purpose CI system.
- A distributed workflow engine.
- A large abstraction covering every GitHub and GitLab feature.
- Implementing `glab` in the first forge increment.
- Deleting worktrees merely because an agent stopped, a lease expired, or a
  task became blocked.
- Automated real-vibe testing; manual vibe validation remains outside these
  design increments as ratified in ADR-0001.

## Workspace contract

### 1. Git identity belongs to the task, not to an agent process

- A task has at most one active development branch and development worktree.
- The branch and worktree survive agent stop, respawn, reassignment, lease
  expiry, and review. Agent identity must not be required to recover them.
- ADR-0001 ownership and capacity rules still apply: one current assignee per
  task and one active task per agent.
- A suggested branch format is `orch/task-<id>-<slug>`. At first assignment,
  record the repository default branch's full head SHA as `base_commit`, with an
  explicit task-level override when needed. Create the branch from that recorded
  commit; a moving branch name alone is not enough to reproduce the starting
  point.

Per-task identity is preferable to per-agent identity because reassignment and
respawn must continue the same task history rather than fork it accidentally.

### 2. Worktree location is explicit and validated

The ratified default is a configurable sibling of the primary checkout:

```text
primary: /home/leo/code/my-project
worktrees: /home/leo/code/.orch/my-project/task-<id>
```

A sibling root avoids nesting task checkouts inside the primary worktree,
where they could be accidentally committed or picked up by recursive tools.
`--worktree-root` or equivalent configuration must allow another local root.

Before creation or cleanup, the implementation must canonicalize paths and
verify that:

- The development worktree is outside the primary checkout.
- Two tasks cannot resolve to the same worktree path.
- Developer and reviewer panes for one task resolve to the same canonical task
  worktree, while different tasks cannot alias one another.
- Symlinks or moved repositories cannot redirect cleanup outside the approved
  root.

### 3. Metadata is durable and additive

Add task-Git metadata rather than overloading the existing agent/pane
`workspaces` table. A proposed `task_workspaces` record contains:

- `task_id` (primary key)
- `worktree_path`
- `branch`
- `base_commit`
- `head_commit`
- `state`
- `created_at` and `updated_at`

A proposed `review_candidates` record contains:

- `review_message_id` (primary key)
- `task_id` and `reviewer_id`
- `base_commit` and `head_commit`
- `forge_pull_request_ref`, when a PR/MR exists
- `state`

The candidate references the existing `task_workspaces` path; a second
checkout is not required. Previous candidates remain as audit metadata when a
re-review uses a new head.

The existing `workspaces` table continues to map an agent to its herdr tab,
pane, and current working directory. These mappings are related but distinct:
a pane can be recreated while the task's Git worktree remains unchanged.

Schema changes must be additive and preserve existing local databases.

### 4. Every assignment path resolves the task worktree before launch

Interactive spawn, manual assignment, claim, and supervisor/worker launch must
all use the same workspace resolver. A task agent must not silently fall back
to the orchestrator's shared `cwd`.

- First assignment creates the branch/worktree from the recorded base.
- Respawn reuses the existing task branch/worktree after validating it.
- Reassignment gives the new agent the same task worktree and branch.
- A missing or invalid worktree produces a structured recovery error. The
  implementation must not silently reset the branch or discard unique commits.
- Idle agents without a task may continue to use a general workspace.

### 5. Implementation produces an immutable review candidate

Before `implemented` can be routed to review:

- All intended source and test changes must be committed on the task branch.
- The development worktree must be clean apart from ignored build artifacts.
- The exact `head_commit` must be recorded in the task metadata, review request,
  and resulting event.

Uncommitted or untracked intended files block review with a structured error.
`--force` cannot bypass review-commit identity; an exceptional recovery may
repair metadata, but must not make an unreviewed working-directory state appear
to be an immutable commit.

### 6. Review shares a frozen task worktree

The ratified model uses the same task worktree for development and review.
Entering `in_review` freezes that worktree at the recorded `head_commit`:

- The developer must not edit or commit while the task is `in_review`. Changes
  require the reviewer or orchestrator to return the task to `in_progress`.
- The reviewer uses the same directory for tests and for raw files only when
  more context is needed. The reviewer does not edit source files.
- Review diffs come through the forge port's diff operation when a PR/MR exists,
  using the provider CLI's existing diff command. Local `git diff` is the
  fallback before the user publishes a PR/MR or when the provider is unavailable.
- Raw file reads are targeted to a path and the recorded head; bulk file dumps
  are not the default review input.
- Before a verdict or approval is accepted, the implementation verifies that
  `HEAD` still equals the candidate head and that the worktree is still clean.
  A mismatch invalidates the candidate, blocks `done`, and requires a return to
  `in_progress` and a new review candidate.

The freeze is therefore verified rather than inferred from prompts alone. A
re-review after changes uses the same worktree at its new head, while previous
candidate metadata remains available for audit. Verdicts and approval record
the reviewer, verdict message, and exact approved commit.

### 7. Lifecycle operations preserve recoverability

- `blocked`, stop, requeue, reassignment, and lease expiry do not delete Git
  worktrees.
- Returning a task to `in_progress` unfreezes the task worktree; previous
  review-candidate metadata remains unchanged for audit.
- `done` records the approved head but does not automatically merge or delete
  anything.
- Idle agent tabs may be closed under ADR-0001 while Git state is retained.

Worktrees are **retained until the user explicitly requests cleanup**. A future
`orch worktree cleanup --task N` may remove clean task worktrees and any
explicitly created snapshots after approval or merge. Cleanup must fail safely
and preserve the path when uncommitted files, untracked files, or unique
unmerged commits are present. Branch deletion is a separate, explicit operation.

### 8. Git safety rules

- Never force-push or update a protected/base branch implicitly.
- The orchestrator does not push task branches, create forks, or create PRs/MRs
  in the first increment. The user controls remote publication and may update
  only the intended task branch, never the base branch.
- Never automatically merge a task branch; the user controls merge.
- Never remove a dirty worktree or one containing unique unmerged commits;
  cleanup preserves them for user recovery.
- Record actor, origin, reason, base/head commits, and cleanup outcome for
  exceptional Git operations.
- Forge approval or merge status must not bypass ADR-0001 review requirements.

### 9. Dependency integration is a base-commit barrier

Tasks may declare finish-to-start dependencies before their first assignment.
This is a dependency-based barrier, not a global requirement that every older
task merge before any new worktree: independent tasks remain parallel.

Before creating a dependent task's worktree, the shared workspace resolver
resolves that task's selected base and verifies every declared dependency
against the same base:

- `done` records review approval, not integration. It never satisfies the
  barrier by itself.
- A fast-forward or regular merge satisfies the barrier when the exact approved
  review-candidate HEAD is an ancestor of the selected base.
- A squash merge has no approved-HEAD ancestry relationship. The user or
  orchestrator must record its explicit merge commit with
  `orch task mark-merged --id N --commit <sha>`; the command verifies that the
  commit is contained in the repository default head. The recorded merge commit
  must then be an ancestor of the dependent task's selected base.
- An explicit base that lacks the integration is rejected with
  `dependency_not_in_base`. Its base may be changed before first assignment;
  after creation, both base and dependencies are immutable and the existing
  worktree is reused without rebasing.
- Missing tasks, self-dependencies, and direct or transitive cycles are
  rejected. Dependency and merge metadata is additive and migrates existing
  databases.

The barrier runs only during new-worktree creation in the shared resolver, so
interactive spawn, manual assignment, claim, MCP-originated assignment, and
workers all enforce the same rule. It never merges a dependency, updates a
base/protected branch, or rebases an existing worktree. The user retains merge
control under R7.

## Forge port

### 1. Boundary and canonical models

Add a small synchronous forge module matching the current Rust architecture.
The workflow depends on canonical models, not on `gh` or `glab` output:

- `ForgeKind`: `GitHub` or `GitLab`.
- `ForgeIssueRef` and `ForgePullRequestRef`: provider, repository/project, and
  provider-specific number or IID.
- `ForgeIssue`: canonical identity, title, state, URL, and raw adapter metadata.
- `ForgePullRequest`: canonical identity, source/target branches, head SHA,
  state, URL, merge status, and CI status.
- `ForgeDiff`: canonical changed-file metadata and patch text for a PR/MR.
- `ForgeFileContent`: one targeted path and blob at an exact commit.
- `ForgeReview`: author, verdict/comment, submitted commit, and creation time.
- `ForgeCapabilities`: issues, pull requests, diffs, targeted file content,
  review comments, CI status, and merge support.

Provider-specific values remain in adapter metadata. GitHub issue numbers,
GitLab IIDs, PRs versus MRs, and different CI/approval states must not leak into
workflow transitions.

### 2. Narrow initial capability set

The first forge increment is read-only apart from linking existing references
to local tasks:

- Reading an issue and linking it to a task.
- Reading an existing PR/MR and linking its reference to a task.
- Retrieving the PR/MR diff through the provider CLI's existing diff command.
- Reading one raw file at an exact path and head SHA when more context is needed.
- Reading CI and merge status.

A local commit does not imply remote publication. The user controls pushing the
task branch, creating the PR/MR, and merging it. Once the user has created a
PR/MR, its reference can be linked to the task for reads and review diffs. The
first increment has no `orch forge publish` operation and does not automate
push, fork creation, PR/MR creation, review comments, or merge. Review comments
require separate explicit confirmation before they are added to the port.

Unsupported operations return a structured `unsupported_capability` error
rather than silently doing nothing.

### 3. Adapters and command execution

- `GitHubForge` translates canonical operations to `gh` commands and JSON.
- `GitLabForge` can later translate the same operations to `glab`.
- Diff adapters use the provider's existing diff operation, such as
  `gh pr diff` and the corresponding `glab` MR diff command, subject to
  capability detection. Raw content is fetched only for a requested path and
  exact head SHA, not as a bulk repository download.
- A `ForgeCommandRunner` boundary injects command execution. Production uses a
  process runner; tests use a fake runner with deterministic stdout, stderr,
  and exit codes.
- Provider configuration explicitly selects the adapter, repository/project,
  and default base branch. Remote/fork publication mapping is deferred to a
  future user-driven flow. The workflow does not infer the provider from a URL
  or issue column name.
- Authentication remains with the installed CLI. Tokens, cookies, signed URLs,
  and credential output must not be stored in SQLite, events, or logs.

### 4. Errors, idempotency, and authority

Forge errors include a stable code, provider, operation, and canonical reference.
Command output is parsed by the adapter and credentials are redacted before
errors reach events or users.

Linking is idempotent: repeating a read/link operation for the same canonical
issue or PR/MR reference reuses the existing local link instead of creating a
duplicate. Creation idempotency is deferred until a future increment explicitly
adds external creation capabilities.

The local workflow contract remains authoritative for assignment, status, and
review approval. Forge state is mirrored with actor/origin metadata; a CI or
merge webhook must not directly mark a task `done` without the required local
verdict and contract checks.

### 5. Issue-reference migration

The existing `tasks.gitlab_issue` column is provider-specific. Preserve it for
compatibility and add a canonical `task_forge_refs` mapping containing task ID,
provider, external identity, and URL. Existing values can be interpreted as
GitLab references during migration; new GitHub references use the same canonical
mapping. A destructive column rename is not required for the first increment.

## Rollout

1. Add characterization tests showing the current shared-`cwd` behavior and
   define the Git/forge fakes.
2. Add additive task-Git metadata and the shared workspace resolver.
3. Route every assignment and worker launch through per-task development
   worktrees, including respawn and reassignment recovery.
4. Require clean committed review candidates and add frozen shared-worktree
   reviews with head and cleanliness verification.
5. Update role prompts and CLI documentation for task worktrees, the review
   freeze, provider diffs, targeted raw files, user-managed publication, and
   user-requested cleanup.
6. Add explicit, safety-checked cleanup and lifecycle recovery tests.
7. Prove parallel behavior in real temporary Git repositories: independent
   files, the same file on different branches, freeze-mutation detection,
   re-review after new commits, and cleanup refusal for dirty worktrees.
8. Implement the canonical forge models, command-runner fake, and read-only
   `gh` adapter for the ratified capabilities, including existing PR/MR reads
   and links, provider diffs, and targeted raw-file reads.
9. Run the same forge contract suite against a future `glab` adapter. Live
   GitHub/GitLab validation remains manual and uses the user's own credentials.

Each step should be independently reviewable; this is not a combined rewrite of
workspace and forge code.

## Ratified decisions

- **R1:** use the configurable sibling root `../.orch/<repo>/task-<id>` so task
  checkouts stay outside the primary checkout and avoid recursive discovery.
- **R2:** development and review share the task worktree. `in_review` freezes
  it at the candidate head, with head and cleanliness verification before a
  verdict. Provider CLI diffs are the primary review input; targeted raw files
  are read only when more context is needed.
- **R3:** retain worktrees until the user explicitly requests cleanup. Cleanup
  must be safety-checked; stopping an agent or marking a task `done` does not
  remove Git state.
- **R4:** record the repository default branch's full head SHA at first
  assignment, with an explicit task-level override. Create the task branch from
  that immutable base commit.
- **R5:** require a clean, committed review candidate. `--force` cannot bypass
  commit identity or make an uncommitted working-directory state reviewable as
  an immutable commit.
- **R6:** the initial forge scope is issue read/link, existing PR/MR read/link,
  provider diffs, targeted raw-file reads, and CI/merge-status reads.
  Review comments require separate explicit confirmation; approval
  synchronization and merge automation remain deferred.
- **R7:** the user controls push, fork/remote selection, PR/MR creation, and
  merge. The first increment automates none of them and never publishes to the
  base branch.
- **R8:** only declared dependencies block worktree creation, and only until
  their approved or explicitly recorded merge commit is contained in the new
  task's selected base. Independent tasks remain parallel; existing worktrees
  are never automatically rebased.

## Success criteria

- Two developers editing the same filename in different tasks cannot see or
  overwrite each other's uncommitted changes.
- Parallel test runs use separate build artifacts and cannot contaminate one
  another through a shared target directory.
- Respawn and reassignment reuse the same task branch/worktree without creating
  a duplicate.
- Any worktree mutation during `in_review` is detected and blocks approval until
  a new candidate is reviewed.
- Review diffs come from the provider CLI when available; raw file reads are
  targeted to a path and exact head and used only for additional context.
- Existing databases migrate additively and existing agent/pane mappings remain
  valid.
- Independent tasks create worktrees in parallel, while a dependent task waits
  for its dependency's integration in the exact selected base. Squash merges
  require an explicit verified merge record.
- The same forge contract tests pass against fake `gh` and future fake `glab`
  runners without network access or stored credentials.
- Worktrees are removed only after an explicit user cleanup request, and dirty
  or unique-commit worktrees are preserved.
- Remote publication, PR/MR creation, and merge remain under user control;
  base/protected branches are never updated implicitly.
- No forge operation can bypass local review, capacity, or transition rules.

## Alternatives considered

- **Shared checkout plus better prompts:** rejected. Prompts cannot prevent
  cross-task writes or produce an immutable review diff.
- **One worktree per agent:** rejected as the primary identity. It makes task
  reassignment and respawn history harder to recover; agent/pane mapping stays
  separate from task-Git identity.
- **A full clone per task:** rejected for the first increment. It duplicates
  repository data and remotes; worktrees share the local Git object database.
- **Detached review worktrees by default:** not selected under R2. A shared,
  verified-freeze worktree is simpler; detached snapshots remain an optional
  recovery mechanism if the freeze cannot be enforced.
- **Direct `gh`/`glab` conditionals in workflow code:** rejected. Provider
  details would leak into transitions, reviews, and notifications.
- **A lowest-common-denominator forge abstraction:** rejected. Capabilities and
  structured unsupported errors are safer than pretending all providers behave
  identically.
- **Automatic merge or cleanup on `done`:** rejected because it can destroy
  unreviewed or unmerged work and bypass human control.
- **A global all-previous-tasks-merged barrier:** rejected under R8 because it
  serializes independent development. Only declared dependencies block, and
  only against the new task's selected base.
- **Automated push and PR/MR creation in the first increment:** rejected under
  R7. The user controls publication and forge writes; the initial adapter only
  reads and links existing references.

## References

- [ADR-0001: A deterministic workflow contract](0001-workflow-contract.md).
- PR #8 and merge commit `e564d9c`: workflow contract and notification
  coalescing.
- `src/agents.rs`: current shared-`cwd` spawn behavior and agent/pane mapping.
- `src/core.rs` and `src/worker.rs`: assignment, claim, and worker launch paths.
- `assets/schema.sql`: current task, artifact, and workspace persistence.
