# assignment

This crate belongs to the [v1 compatibility executable](../../tests/compat/README.md).
The production provider uses [source grants and candidates](../../docs/acp-provider.md) for review.

This crate records which local executor accepted an annotation assignment,
which run it started and whether a direct edit is authorized. A replicated
discussion can describe a task. Only the owner's local database holds the
grant that permits automatic application.

`Assignments::effects()` borrows an `Effects` view for grant decisions and
canonical application intents. Assignment tracking keeps its own methods.
These tables support legacy jobs. The independent [workspace review](../workspace/src/review.rs)
stores its grant and receipt within the workspace and disables automatic edits.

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

## From annotation to proposal

1. The [service](../../tests/compat/src/legacy.rs) checks `previous(op_id, input)`
   before launching work. An identical retry returns the saved task.
   Different input under the same operation ID yields `operation_reused`.
2. The service resolves the target, checks the agent's context access and
   pins the document version. It calls `insert` for the local receipt,
   publishes assignment metadata and starts the run. `save` updates the
   run link and status.
3. In the default `review` mode a returned proposal awaits human review.
   In `direct` mode the service also checks file and draft access, attachment
   confidence and the local grant. It checks the grant again before applying.
4. A revoked grant, expired grant or stale preimage can leave the proposal
   in `awaiting_review` with an explanation. Inspect the task before
   issuing another assignment.

`task.list` returns local `tasks` and `replicated_assignments` separately.
Importing the latter cannot start a run.

## Grant lifetime

For example, suppose the owner grants one agent access to a document for
600 seconds. Repeating `permission.grant` with the same operation ID,
document, agent and TTL returns the original ID and expiry. It will also
return the current revocation flag. A retry never extends the deadline.
Use a fresh operation ID for a new authorization.

`grant` defaults to 3,600 seconds and accepts TTLs from 1 to 86,400 seconds.
`authorize` requires an exact grant, agent and document match, an expiry
strictly later than the current Unix second and an unset revocation flag.
`revoke` marks the row so retries can still find it.

## Recovery after interruption

Opening the executor marks `queued`, `starting` and `running` tasks
`interrupted`. An ACP agent may already have received the request.
Inspect its effects and explicitly assign new work if necessary. Opening
another executor against a live database would also run this recovery.

Canonical proposal commits have a separate recovery path. The service
reads `commit_journal` using the original operation ID and input.

| Journal result | Service action |
| --- | --- |
| No row | Check the proposal and preimage. `Store::prepare_canonical_proposal` atomically saves the preparation and intent. |
| Intent only | Recheck run authority and resume using the saved edit operation ID. |
| Intent and result | Return the stored result without applying a second edit. |

`finish_commit` records the result after the shared edit and proposal
receipt. The service uses the store transaction for preparation so a failed
journal insertion cannot leave a separately prepared proposal.

## Verification

Run from the repository root.

```sh
cargo test --locked -p assignment
cargo test --locked -p service late_agent_failure_cannot_change_a_cancelled_assignment
```

The grant test covers replay, parameter reuse, scope and revocation. The
service test exercises cancellation when a late runtime failure arrives.
