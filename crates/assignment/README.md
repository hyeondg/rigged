# assignment

This crate models the historical SQLite assignment journal for migration and
schema tests. Neither production executable uses it to dispatch agents or
approve edits. The [automation client](../automation/README.md) starts ACP v2
tasks and the [workspace owner](../workspace/README.md) verifies integrations.
The [provider](../../docs/acp-provider.md) supports scoped source grants and
reviewed candidates.

## What persists

[Assignments::open](src/assignment.rs) opens a SQLite connection to the
same file used by [store](../store/README.md) and
[workspace](../workspace/README.md). It configures WAL, full synchronous
writes and a three-second busy timeout. When the publications table exists,
it installs the [execution triggers](../../migrations/004_execution_publications.sql).

| Table | Key constraints | Purpose |
| --- | --- | --- |
| `execution_grants` | Unique grant ID and operation ID | Document, agent, expiry and revocation state. |
| `task_assignments` | Unique task and operation IDs. A run ID is optional and unique when present. | Serialized `Assignment` and original request fingerprint. |
| `canonical_commits` | One row per operation, unique proposal ID | Prepared edit intent and eventual result. |

An `Assignment` links the annotation, executor replica, agent profile,
optional actor, document and base version. `mode` and `grant_id` describe
the requested application policy. `status`, `run_id` and `detail` describe
execution. Use `get` for a task ID, `for_run` for a run ID and `list` for
local records in insertion order.

## Reading existing assignments

[Store::historical_assignment](../store/src/task.rs) checks an existing
operation before automation admits new work. An identical retry returns
the saved assignment. Changed input fails with `operation_reused`.
Unfinished assignments appear as interrupted. Opening an older workspace
never redispatches an assignment or transfers direct-edit authority.

The original journal distinguishes prepared effects from acknowledged
receipts. A historical grant or unresolved effect cannot authorize a new
write. A new assignment uses review mode and records the source context,
child Thread, run and operation receipt together. A change to the source
during context lookup invalidates admission.

## Verification

Run from the repository root.

```sh
cargo test --locked -p assignment
cargo test --locked -p teammates --test schema
cargo build --locked
python3 tests/workspace.py AssignmentTests
```

The schema test checks the master DDL against migrated databases. The
process tests cover rejection of direct grants, attribution, verification,
transaction rollback and replay through the production endpoints.
