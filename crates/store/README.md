# store

`Store` persists sessions, immutable captures, event history, agent runs and
proposal receipts in SQLite. It also records agent coordination, scheduled
work and GitHub sharing grants. The [workspace](../workspace/README.md)
manages Loro history in the same database. Old assignment receipts remain readable through `historical_assignment`.
A fresh database has no direct-edit grants or legacy assignment journal.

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
calling [Store::open_workspace](src/store.rs). Supply an absolute database path and
an existing project directory. The store canonicalizes the root and checks
the stored project binding before startup recovery. Opening a second owner
can interrupt active runs, so use the existing socket for another client.

The connection uses foreign keys, recursive triggers, WAL, full synchronous
writes and a three-second busy timeout. On a new file the store installs
[001_initial.sql](../../migrations/001_initial.sql). An unrecognized
nonempty database with user version zero is rejected. SQLite `user_version`
and the workspace's `workspace_meta.schema_version` are checked separately.
Use the migration conditions in `Store::open_workspace` and `Workspace::open` when
changing a schema. File numbering alone does not define execution order.

[Migration 015](../../migrations/015_task_runs.sql) upgrades SQLite
`user_version` to 7. It preserves command, invocation and delegation
receipts and backfills `task_runs` from historical agent IDs. New tasks
insert their membership row in the run transaction. The store checks membership, generation
and parent completion before exposing a draft for integration.

[Migration 016](../../migrations/016_acp_prompts.sql) retains the historical
prompt key table. New command receipts use `task_commands`. Rig owns its
ACP session idempotency keys in its separate database.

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
clean database through Store and Workspace. It records both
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

## Following a job through storage

1. `start_scoped_task` checks the durable operation receipt and commits the
   source snapshot, job record, context and any staged fork together. A retry
   uses the original method fingerprint even after an editor upgrade.
2. Automation records ACP prompt preparation and acceptance before processing
   the result. The store keeps the pinned document and version alongside the
   text. Older snapshots may include an editor lease for archival decoding.
3. A tool invocation must belong to the active generation. Only a successful
   earlier read can authorize a draft. The invocation receipt and draft commit
   atomically. A repeated call ID with changed arguments fails.
4. A completed child draft enters human review through
   [workspace integration](../workspace/src/integration.rs). Verification
   and commit recheck the source, target and generation. The receipt and
   canonical edit commit together. No job authorizes an editor write.
5. Recovery interrupts unfinished runs and advances their generations. An
   older proposal left in `applying` becomes `unknown` with its token retained.
   Inspect the saved evidence before resolving any ambiguous effect manually.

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
cargo test --locked -p store older_assignments_are_read_only_and_never_redispatched
cargo test --locked -p store startup_interrupts_run_and_preserves_unknown_effect_without_replay
```

The focused tests check historical replay and reopen a database with
unfinished work. For a migration change also inspect the baseline binary
requirements in [upgrade.py](../../tests/upgrade.py).
