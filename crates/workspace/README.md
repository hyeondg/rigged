# workspace

A `Workspace` owns the replicated project state. It opens a primary
`Thread` and loads child Threads on demand. Each Thread has a Loro
document, an immutable projection of its files and annotations, and a
local undo history. Editing the workspace leaves project files and editor
buffers untouched. Clients decide how and when to display or save a change.

[Workspace reviews](src/review.rs) bind a single-use grant to a document,
Thread, version, path, digest and actor. The [local review tables](../../migrations/019_workspace.sql)
retain approval and revocation independently of task state. The canonical
replacement and its receipt commit in one transaction. A child edit remains
in its Thread until a separate verified integration. See the
[provider contract](../../docs/acp-provider.md) for the complete API.

A **Thread** here is a branch of project history. An **annotation** is a
discussion attached to a selection within that history. A session in
[store](../store/README.md) tracks a conversation with an agent. Keep these
three identities separate when routing requests.

## Reading a retained document

In a running owner, acquire the database lock and open `Store` before
`Workspace::open`. The following example assumes an initialized workspace
and a newly registered path. See the [crate example](src/workspace.rs)
for isolated setup with a temporary database.

```rust
use protocol::Method;
use serde_json::json;
use uuid::Uuid;
use workspace::Workspace;

fn read_selection(project: &mut Workspace) -> anyhow::Result<()> {
    let result = project.request(Method::DocumentOpen, json!({
        "op_id": Uuid::new_v4(),
        "path": "notes.txt",
        "text": "aλb"
    }))?;
    let id = result["document_id"].as_str()
        .ok_or_else(|| anyhow::anyhow!("missing document ID"))?;
    let thread = project.primary();
    let view = thread.document(id, None)?;
    let pin = view.identifier();
    assert_eq!(thread.document_at(&pin)?.text_in(1..3)?, "λ");
    assert!(view.text_in(1..2).is_err());
    Ok(())
}
```

[DocumentView](src/document.rs) holds an `Arc<Document>` and a `Version`.
Cloning a view shares the buffer. Keeping only `Identifier<DocumentId>`
lets the buffer go and retains a way to reopen it while history is available.
Keep the owning Thread ID alongside the pin for routing. A path can be
renamed, disputed or reused after retirement.

## Choosing a view of history

| Question | API | Detail |
| --- | --- | --- |
| Which branch? | `primary`, `thread` or `child` | `child` requires a nonprimary Thread. |
| What content is published? | `Thread::head` | A `ThreadSnapshot` shares unchanged documents and tracks annotation indexes. |
| What is the current Loro checkout? | `current_version` | Includes service records that may leave the content head unchanged. |
| How do I walk back? | `Thread::previous_version(&version)` and `Thread::snapshot_at(&version)` | The local chain ends at the branch origin. Continue through `parent` at its pinned version. |
| Which files can be addressed by path? | `unambiguous_documents` | Use `documents` to include disputed and retired items. |

[WorkspaceId::primary_thread_id](../protocol/src/identity.rs) derives the
same primary Thread UUID on every replica. [Thread::id](src/thread.rs)
supplies the routing key, version prefix and input for deterministic Delta
IDs on every Thread. During bootstrap the receiver derives the primary
Thread ID from the incoming workspace identity before adopting it.

[ForkPoint](src/thread.rs) pins two checkouts as `Identifier<ThreadId>`.
`parent` selects the source checkout. `child` selects the first checkout
after the child commits its fork marker. Both pins stay fixed as either
Thread advances. Checkout checks the Thread ID and the causal fork boundary
independently.

Each Thread owns one append-only [DeltaLog](src/history.rs) in SQLite.
The log starts empty. A mutation or import appends the Deltas admitted on
this Thread in the same transaction as the publication. Each Delta has one
origin and one local position. A fork stores no inherited Delta rows.

For a history query, `Thread::history_at` follows the parent pins and finds
the last local position visible at each checkout. It places these ranges
in root-to-child order. Memory replays the same ranges and checks every
citation against them. This walk reads fork metadata without opening the
ancestors' Loro documents. The child's Loro snapshot still retains causal
history for document checkout.

`inherited_through` is the sum of the ancestor range lengths. If a child
inherits three Deltas and publishes two, its local positions 1 and 2 appear
at sequences 4 and 5 in `thread.history`. `thread.read` reports
`inherited_through = 3` and `through = 5`. Pass `after = 3` to read just
the two child Deltas. Each item retains its original ID and version tokens.

[projection.rs](src/projection.rs) orders local content publications on
one branch. A single import can merge concurrent operations into one
publication. Use Delta metadata to inspect the actor, method, authored base
and affected entities. A local publication sequence alone cannot recover
the causal structure of concurrent edits.

## How a mutation becomes visible

Follow `Workspace::request` and `Thread::admit` in
[workspace.rs](src/workspace.rs) for a document or annotation write.

1. Route by `thread_id` and validate identifiers. Look up the operation
   fingerprint before mutating. A matching local receipt returns the saved
   response. An operation known only through replication can return
   `already_applied`. Different input with the same key fails with
   `idempotency_conflict`. Receipt keys must be canonical UUIDs.
2. Save a rollback checkpoint. [mutation.rs](src/mutation.rs) parses typed
   commands and [crdt.rs](src/crdt.rs) applies text changes. Local writes
   create a Delta. Imports retain the original Deltas so repeated sync
   does not manufacture more replicated work.
3. Commit operation metadata to Loro, validate the proposed projection
   and bound the response size. Export the checkpoint and incremental update.
4. In an immediate SQLite transaction, update the head only if the previous
   version still matches. Persist the receipt, retained views, change record,
   Deltas and any client chain or approval records.
5. Publish the new in-memory projection after SQLite commits. On failure,
   restore changed Loro state from the checkpoint. Restoration can reset
   ephemeral undo stacks.

### Concurrent edits and undo

A strict edit or proposal checks `validate_text_base`. An intervening text
edit followed by undo can invalidate the base even when the bytes match.
For an offline editor chain, `document.edit_local` instead supplies the
next sequence, before and after hashes, and either a retained base or the
preceding operation. Loro can author the edit at that historical checkout
and rejoin the latest state. `authored_version` identifies the client's
own result. `version` identifies the merged result including metadata.

Use [coordinates](../coordinates/README.md) for all byte ranges. Selective
undo is scoped to client and document. The resulting edits persist across
restart while the undo stacks are session-local.

## Finding discussions and related code

- [anchor.rs](src/anchor.rs) combines a document UUID, original path,
  version, byte range, quote and Loro anchors. The selection limit is
  64 KiB. The original evidence survives a rename or deletion.
- [annotation.rs](src/annotation.rs) indexes original and rebound targets.
  Concurrent rebindings can remain ambiguous until a later claim explicitly
  supersedes them. A concurrent reply can reopen a resolved discussion.
- [context.rs](src/context.rs) accepts a version with either a document
  range or an annotation ID. Preserve the returned handle for `context.page`
  and `context.read`. Its digest binds the seed to the retained version.
- [memory.rs](src/memory.rs) implements `memory.for_file`,
  `memory.for_thread` and `memory.related`. The default scope is active.
  A selected scope adds one to three distinct pinned Threads. Retain the
  active version and index revision when paging. Changing a pin replaces
  that view's search corpus.

## Reviewing a child Thread

Use `thread.fork` for an independent branch. `stage_fork` lets the store
include a fork in a larger transaction. The owner calls
`Workspace::integrate_threads`. Its `integration.list` query discovers
unintegrated children by file Delta without reading task tables. On a private owner
socket, `review_drafts: true` selects `Workspace::integration` with a job
store to include eligible task drafts. Human approval still requires a
verified candidate for the current parent.

1. `integration.prepare` compares the fork base, current parent and direct
   child, optionally using a completed task run's pending draft.
   [integration_merge.rs](src/integration_merge.rs) performs a line-based
   three-way merge and preserves overlapping alternatives.
2. Inspect the candidate with `integration.get`. Resolve conflicts with
   `integration.resolve` before verification.
3. `integration.verify` applies the candidate to a temporary Loro fork,
   exports and reopens it, then compares the path, text and hash. This
   checks storage fidelity. Build and test the code separately.
4. `integration.commit` accepts identifiers for the target, candidate,
   verification and operation. [integration.rs](src/integration.rs) rejects
   a stale review if either head advanced. Prepare a fresh comparison in
   that case. Once integrated, further work needs a new fork.

## Verification

Run from the repository root. The process suite uses local grammar sources
and independent replicas.

```sh
cargo test --locked -p workspace
cargo test --locked -p workspace thread_id_and_fork_ancestry_are_independent_checks
cargo test --locked -p workspace failed_checkpoint_keeps_the_published_projection
cargo build --workspace --locked
python3 tests/workspace.py
```

See [the wire reference](../../docs/protocol.md) for request fields and
[the service guide](../service/README.md) for client enrollment and replay.
