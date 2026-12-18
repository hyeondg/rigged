# store

`Store` persists sessions, immutable captures, event history, agent runs and
proposal receipts in SQLite. It also records agent coordination, scheduled
work and GitHub sharing grants. The [workspace](../workspace/README.md)
manages Loro history in the same database. The [assignment](../assignment/README.md)
crate owns local execution grants and the canonical commit journal.

[Archive](src/archive.rs) exposes root-bound, read-only historical queries.
The [local CLI](../teammates/README.md#historical-sessions) opens a read
transaction without running any migrations. The normal socket owner uses
`Store::open_workspace` to retain access control without job recovery.
The automation client acquires its own lock and calls `Store::open_automation` to reconcile jobs after verifying workspace identity.

`Store::initialize_workspace` performs the schema and root checks without
reconciling interrupted jobs. The workspace-only owner uses this migration
entry point and drops the connection. It never opens a Rig transcript.
`Store::reviewable_draft` validates historical task eligibility before exposing
a bounded source and provenance to [integration](../workspace/src/integration.rs).

## Opening a database

The [CLI](../teammates/src/main.rs) acquires an exclusive owner lock before
calling [Store::open](src/store.rs). Supply an absolute database path and
an existing project directory. The store canonicalizes the root and checks
the stored project binding before startup recovery. Opening a second owner
can interrupt active runs, so use the existing socket for another client.

The connection uses foreign keys, recursive triggers, WAL, full synchronous
writes and a three-second busy timeout. On a new file the store installs
[001_initial.sql](../../migrations/001_initial.sql). An unrecognized
nonempty database with user version zero is rejected. SQLite `user_version`
and the workspace's `workspace_meta.schema_version` are checked separately.
Use the migration conditions in `Store::open` and `Workspace::open` when
changing a schema. File numbering alone does not define execution order.

[Migration 015](../../migrations/015_task_runs.sql) upgrades SQLite
`user_version` to 7. It preserves command, invocation and delegation
receipts and backfills `task_runs` from historical agent IDs. New tasks
insert their membership row in the run transaction. The same agent can
now hold an editor session and a task session with independent visibility
and approval rules. `reviewable_task_drafts` checks membership, generation
and parent completion before exposing a draft for integration.

[Migration 016](../../migrations/016_acp_prompts.sql) adds the `acp_prompts`
receipt table when the store opens. For an ACP v2 prompt carrying an
`idempotencyKey`, the run transaction records the session ID, SHA-256 digest
of the key and run ID. The session and digest form the primary key.
`acp_prompt_run` lets the adapter acknowledge a retry without starting a
second worker. Existing sessions and the SQLite version marker are unchanged.

[Migration 017](../../migrations/017_workspace_reviews.sql) creates the
workspace review and integration rejection tables. The workspace applies
it on open without advancing either version marker.

## Current SQLite schema

[master.sql](../../migrations/master.sql) is an executable snapshot for an
empty SQLite database with FTS5. The owner tables, indexes, views and triggers
live in `main`. The script attaches two in-memory databases so the private
Rig transcript (`rig`) and per-checkout search index (`search`) remain
isolated. Both attachments disappear when the connection closes. At runtime
Rig opens its own persistent file and Memory builds a temporary index.

For each migration, update the appropriate startup code, run `just schema`
and commit the generated file in the same change. The generator opens a
clean database through Store, Workspace and Assignments. It records both
version markers and a digest of the numbered files so data-only migrations
also require a refresh. The [schema test](../teammates/tests/schema.rs)
replays the script, compares the database objects, opens the workspace,
edits a document and checks database integrity and foreign keys.

Run `just schema-check` for a read-only comparison. Without Just, use these
commands to regenerate and verify the snapshot respectively.

```sh
TEAMMATES_WRITE_SCHEMA=1 cargo test --locked -p teammates --test schema
cargo test --locked -p teammates --test schema
```

## Following a session through storage

| Step | API | Durable evidence |
| --- | --- | --- |
| Open | `create_session` | Root-bound session and opening event. |
| Capture | `capture` or `capture_workspace` | Snapshot, content blob and source metadata. |
| Start | `start_with_context` | Run, request manifest, pinned context and event dependencies. |
| Execute | `record_tool_event` | Event associated with a running generation. |
| Finish | `complete_run`, `fail_run` or `cancel_run` | Terminal state and event. Only completed structured messages enter later history. |

A partial unique index permits one active run per session.
Generation checks prevent a late worker from completing a cancelled run. When adding
a side effect, keep its receipt and state transition in the same transaction
where possible. A model call can outlive a database transaction, so record
enough information to distinguish a retry from new work.

### Captures and history

`capture` validates an editor lease, project path and line representation.
`capture_workspace` pins a document UUID and version. The
[source migration](../../migrations/013_snapshot_sources.sql) records this
distinction. The [protocol snapshot](../protocol/src/snapshot.rs) preserves
the difference between the stored body and complete LF text.

Event payloads reference SHA-256 blobs. The sequence orders display and
reconnection. `event_parents` records dependencies within a session.
Use `event_page` for bounded replay, `run_context` to recover the input
context and `history` for the completed conversation. Replaying every
diagnostic and tool event as a chat message would duplicate information
and include unfinished work.

`search` quotes each whitespace-separated term and combines terms with
AND in FTS5. It ranks by BM25 and then descending event sequence. It
accepts limits from 1 to 100 and excludes sessions containing task runs.
For file relationships and citations at a pinned Thread version use
[workspace Memory](../workspace/src/memory.rs).

## Proposal application and recovery

An unprepared proposal can be rejected or prepared. `prepare_proposal`
moves it to `applying` with an apply token. For shared documents,
`prepare_canonical_proposal` also inserts the canonical journal intent in
the same transaction. `record_proposal` validates the token and receipt.
An `applied` receipt must include the SHA-256 digest of the replacement
lines joined by LF. A repeated receipt must agree with the stored one.

Consider a crash after an editor applied a change but before it acknowledged
the write. `reconcile_startup` performs the following transitions.

| Before restart | After restart | Consequence |
| --- | --- | --- |
| Running run | `interrupted`, generation advanced | Old workers lose authority. No automatic relaunch occurs. |
| Applying proposal | `unknown`, token retained | A genuine late receipt may resolve the outcome. Do not issue the edit again. |

The canonical broker can separately resume a recorded intent using its
stable workspace operation ID. Inspect the journal before concluding that
a missing final result means no mutation occurred.

## Other transaction boundaries

- [task.rs](src/task.rs) records task command fingerprints, invocation
  results, dependent runs and task handoffs. A draft refers to a prior
  read receipt.
- [fork.rs](src/fork.rs) persists a `StagedFork` inside the caller's
  transaction. It inserts the fork point, checkpoint, metadata and inherited
  history prefix. A dependent run and its fork can commit together.
- [schedule.rs](src/schedule.rs) stores versioned responsibility plans and
  occurrence slots. Weekly schedules use IANA zones and ISO weekdays.
  A missing local time is skipped and a repeated time uses its first instant.
- [github.rs](src/github.rs) associates access with a numeric account ID.
  A changed login updates the display name without transferring grants.

## Verification

Run from the repository root.

```sh
cargo test --locked -p store
cargo test --locked -p store canonical_prepare_and_journal_admission_are_atomic
cargo test --locked -p store startup_interrupts_run_and_preserves_unknown_effect_without_replay
```

The focused tests inject a journal failure and reopen a database with
unfinished work. For a migration change also inspect the baseline binary
requirements in [upgrade.py](../../tests/upgrade.py).
