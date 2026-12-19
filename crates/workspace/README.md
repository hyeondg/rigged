# workspace

A `Workspace` owns the shared project state. It opens a primary
`Thread` and loads child Threads on demand. Each Thread has a Loro
document, a local Delta log and an undo history. The workspace caches
immutable views of the published files and annotation bindings. Editing the workspace leaves project files and editor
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
use workspace::Workspace;

fn read_selection(project: &mut Workspace) -> anyhow::Result<()> {
    let result = project.request(Method::DocumentOpen, json!({
        "op_id": protocol::OperationId::random(),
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

[DocumentView](src/document.rs) holds an `Arc<Document>` and a scoped `Version`.
Cloning a view shares the buffer. Keeping only `Identifier<DocumentId>`
lets the buffer go and retains a way to reopen it while history is available.
Use `pin.version.thread_id` for routing. A path can be
renamed, disputed or reused after retirement.

## Identity and scope

The owner scopes a shared operation to its issuer before a child Thread
qualifies it with the branch UUID. Admission uses this final `OperationId`
for retries, the immutable operation record and Delta derivation. Claims and
replies preserve its UUID through `ClaimId::from_operation` and
`ReplyId::from_operation`. Their types distinguish claim supersession from
observed replies. A preview rename derives its claim from the integration
candidate and cannot consume an operation receipt.

Each typed Loro map binds its name to its key type. Document, annotation,
reply and operation maps have distinct keys. Bindings, statuses and renames
all use `ClaimId`. Dynamic wire pages validate their keys separately.
The record projection still checks embedded IDs against map keys.

The primary stream uses the replica UUID. Child streams derive from the
`stream` domain and `<replica>/<thread>`. A cursor belongs to one stream.
The primary syntax index uses the document UUID so editor overrides apply.
Child index keys derive from `semantic-file` and `<thread>/<document>`,
keeping each branch independent of live language bindings.

## Choosing a view of history

| Question | API | Detail |
| --- | --- | --- |
| Which branch? | `Workspace::primary`, `thread` or `child` | Each returns a `ThreadView`. Only `child` requires a nonprimary Thread. |
| Which version identifies the latest content? | `Thread::head_frontiers()` | The latest indexed publication, or the Thread origin if the index is empty. |
| How do I reconstruct content? | `Thread::snapshot()` or `snapshot_at(&frontiers)` | Build an owned `ThreadSnapshot` from retained Loro history. |
| How do I share current content? | `ThreadView::cached_snapshot()` | Get an `Arc<ThreadSnapshot>` from the workspace, rebuilding on a miss. |
| What is the current Loro checkout? | `current_frontiers` | Includes service records that may leave the content head unchanged. |
| How do I walk back? | `Thread::previous_frontiers(&frontiers)` and `Thread::snapshot_at(&frontiers)` | The local chain ends at the branch origin. Continue through `parent` at its pinned version. |
| Which files can be addressed by path? | `unambiguous_documents` | Use `documents` to include disputed and retired items. |

[WorkspaceId::primary_thread_id](../protocol/src/identity.rs) derives the
primary Thread UUID. A [Thread](src/thread.rs) derives its ID from its
immutable origin. The origin, parent and Delta endpoints are all
`Identifier<Publication>` values. Each identifies one vertex. A `DeltaId`
identifies the edge produced by one admitted operation.

### Publication invariants

- `Version` scopes Loro frontiers to one Thread. Detached authorship and
  selective undo use `Transition<Version>` and have no publication ordinal.
- `Identifier<Publication>` pairs a deterministic UUID with the checkout
  and its Thread-local `u64` revision. The UUID derives from the Thread
  and canonical frontiers. `Thread::validate_publication` checks the entire
  pin at the claimed revision, including both the UUID and the frontiers.
- Revision zero follows the identity marker. Each Delta advances exactly
  one revision and strictly advances Loro causality. Metadata writes count.
  An exact retry reuses the original receipt and creates no vertex.
- A fork pins the parent publication, then creates its own origin. Ancestor
  revisions never enter the child's local numbering. Content positions,
  paginated sequences and scheduler cursors have separate meanings.

`Thread::origin()` identifies the checkout immediately after the workspace
identity or child fork marker commits. The live `LoroDoc` retains the
operations needed to reopen it. Each local Delta records the transition from the
previous local head to the new publication.

| Observation | Empty child | After an edit | After a service record |
| --- | --- | --- | --- |
| `origin()` | B0 | B0 | B0 |
| `deltas().last().map(Delta::transition)` | `None` | B0 → B1 | B1 → B2 |
| `current_frontiers()` at rest | B0 | B1 | B2 |
| `head_frontiers()` for files and annotations | B0 | B1 | B1 |

B0, B1 and B2 stand for opaque versions on the same child. The parent
checkout lives on a different Thread. Forking from B0 therefore links
the new child to B’s revision-zero publication. At B2, `snapshot_at(B2.frontiers())`
returns the B1 content. Use B2 as the current revision for write
preconditions. A document read at B2 carries B2 even if it shares B1's buffer.

A Thread owns a `Vec<Delta>` in admission order. `Thread::deltas()` borrows
this local sequence. A new Thread starts empty, even when its initial
snapshot includes the parent's files and discussions. The initial checkout
has no Delta. `Thread::parent()` encodes the entire edge.

| Parent link | Meaning |
| --- | --- |
| `None` | Primary Thread |
| `Some(pin)` with `pin.revision() == 0` | Parent origin, including any inherited history |
| `Some(pin)` with `pin.revision() == n` for positive `n` | Parent after its first `n` local Deltas |

The parent may advance later without changing any child's prefix.

[WorkspaceStore](src/workspace.rs) owns the SQLite connection. For writes,
`Workspace::edit_primary()` or `Workspace::select(id)` borrows the store and
one Thread along with the projection cache in a `WorkspaceSession`.
Use `session.view()` for reads during the command. On load, the store reconstructs the
local sequence and checks its positions, identities and version chain
against the checkpoint. It rebuilds the content index from consecutive
publications, beginning at the Thread origin. The Thread holds no database
handle.

For a history query, [WorkspaceStore::history_at](src/history.rs) follows
the parent links and finds the length of each included local prefix. It places these ranges
in root-to-child order. Memory replays the same ranges and checks every
citation against them. This walk reads fork metadata without opening the
ancestors' Loro documents. The child's Loro snapshot still retains causal
history for document checkout.

`inherited_through` is the sum of the ancestor range lengths. If a child
inherits three Deltas and publishes two, its local positions 1 and 2 appear
at sequences 4 and 5 in `thread.history`. `thread.read` reports
`inherited_through = 3` and `through = 5`. Pass `after = 3` to read just
the two child Deltas. Each endpoint retains its original publishing Thread,
local revision, UUID and frontiers.

## What a Delta records

[Delta::transition()](src/thread.rs) borrows a
`Transition<Identifier<Publication>>`. Both endpoints belong to one Thread.
The first
local transition starts at `Thread::origin()`. Every subsequent transition
starts at the preceding local transition's `after`. Its result includes
the owner's operation record, even when the files and annotations are unchanged.

```rust
let mut previous = thread.origin();
for delta in thread.deltas() {
    let change = delta.transition();
    assert_eq!(&change.before, previous);
    previous = &change.after;
}
```

Use `transition().before` to inspect the previous publication.
`Thread::previous_frontiers` walks the content index and can skip service
records. Use `transition().after` to reopen the published result.

Use `transition().after.thread_id()` for the publishing Thread. If A
publishes D, B forks at D's result and C forks at B's origin, C's first
local Delta starts at C's origin. The two parent pins preserve the path
back to D. A history page boundary cannot change these endpoints.

An offline edit follows the last admitted publication even when its author
worked from an older checkout. An integration follows the destination Thread’s
last visible publication. Use `thread.history` to inspect the author's source
and result and Loro frontiers to determine causality.

Suppose both clients start with `ab`. Neovim inserts `N` and publishes `aNb`.
VS Code appends `V` to its offline copy and reconnects. Its history item
identifies four checkouts.

| History field | Text | Source |
| --- | --- | --- |
| `authored.before.frontiers` | `ab` | The operation record identifies the source VS Code edited. |
| `authored.after.frontiers` | `abV` | The operation record captures the result before reconciliation. |
| `transition.before.version.frontiers` | `aNb` | The preceding publication includes Neovim's edit. |
| `transition.after.version.frontiers` | `aNbV` | The published checkout at `delta.transition().after` includes both edits and the operation record. |

## Finding content changes

A Thread keeps a sorted `content_positions: Vec<usize>` of zero-based offsets
into its local Delta log. For example, a file creation, a second open of that
file, a task event and an annotation yield four publications. The content
positions are `[0, 3]`. A new child starts with an empty index even when its
origin contains files and annotations inherited from its parent.

[Projection](src/projection.rs) compares consecutive published frontiers
in the Thread's Loro document. It inspects the changed containers for text,
file records, renames, retirements, annotations, replies, bindings and status
changes. Replacing text with identical bytes can change insertion identities.
A second open of an existing file only adds an operation record. Both
operations advance the published frontiers.

`head_frontiers()` reads the last indexed position in constant time.
For a historical checkout, the Thread locates the requested publication
by searching its local log backwards. It then uses binary search on the
index to find the applicable content prefix. A service-only checkout selects
the most recent content at or before that publication. Walking back from
there skips the entire run of service records and stops at the Thread origin.

To measure reopening and navigation with 64 content publications followed
by 192 task events, run the opt-in benchmark from the repository root.

```sh
cargo test --locked -p workspace content_history_cost -- --ignored --nocapture
```

## Rebuilding and sharing snapshots

The [Delta log](src/thread.rs) identifies published checkouts. The Loro
history supplies the text, insertion identities, path claims and discussions
at those frontiers. Use the published frontiers to reconstruct merged content.

The workspace [projection cache](src/projection.rs) keeps at most one
content snapshot per loaded Thread and builds annotation range indexes
on demand. The snapshot contains the Thread ID, content frontiers, shared documents
and a directory of annotation bindings. Historical reads leave the current
cache intact. A child may share an unchanged document with a resident
parent after checking the child's own text, path claims and retirement
state. The child always resolves annotations against its own Loro history.

`Workspace::evict_projections()` releases the workspace's references and
indexes. Retained snapshots and document views remain valid. The next read
reconstructs the same content even if the parent has advanced or is absent.

## How a mutation becomes visible

Follow `Workspace::request` and `WorkspaceSession::admit` in
[workspace.rs](src/workspace.rs) for a document or annotation write.

1. Route by `thread_id` and validate identifiers. Look up the operation
   fingerprint before mutating. A matching local receipt returns the saved
   response without appending a Delta. Different input with the same key fails with
   `idempotency_conflict`. Receipt keys must be canonical UUIDs.
2. Save a rollback checkpoint. [mutation.rs](src/mutation.rs) parses typed
   commands and [crdt.rs](src/crdt.rs) applies text changes. Capture the
   base and authored frontiers while both are available.
3. [Commit the operation record](src/mutation.rs) to Loro. Only then can
   the owner capture the published frontiers and determine whether content
   changed. Construct one complete Delta, validate the proposed projection
   and bound the response size. Export the checkpoint and incremental update.
4. In an immediate SQLite transaction, update the head only if the previous
   version still matches. Persist the receipt, retained views, change record,
   Delta and any client chain or approval records.
5. After SQLite commits, append the Delta and index its position if a new
   content projection was built. Publish that projection. On failure, restore
   changed Loro state from the checkpoint. Restoration can reset ephemeral
   undo stacks.

SQLite stores `AppliedMutation::authored` as a `Transition<Version>`
in the `authored` field of `thread_deltas.metadata`. The operation record
cannot contain the version of its own commit. The linked `workspace_changes`
row supplies `before_frontiers` and `after_frontiers` for the publication.
Content positions exist only in memory and survive projection cache eviction.

[History restoration](src/history.rs) and [Memory citations](src/memory.rs)
decode the authoring checkouts temporarily. They verify that the base includes
the Thread origin, the authored result includes the base, and the publication
includes the authored result. The publication must strictly advance the
Thread. Restoration also checks continuity against the last local publication
or origin. A missing, null or malformed endpoint fails validation. The
in-memory Delta retains the publication transition only.

### Concurrent edits and undo

A strict edit or proposal checks `validate_text_base`. An intervening text
edit followed by undo can invalidate the base even when the bytes match.
For an offline editor chain, `document.edit_local` instead supplies the
next sequence, before and after hashes, and either a retained base or the
preceding operation. Loro can author the edit at that historical checkout
and rejoin the latest state. `authored_frontiers` identifies the client's
own result. `frontiers` identifies the merged result including metadata.
The editor receipt and `shared_operations.authored_frontiers` use the same
token from the operation record. After a restart, `previous_op` resolves
against that client's saved chain on the same Thread and document.

Use [coordinates](../coordinates/README.md) for all byte ranges. Selective
undo is scoped to client and document. Each client stack stores a separate
`Transition<Version>` from the current head to the merged text before the owner
commits metadata. Undo computes the inverse from `after` to `before`,
transforms it over intervening changes, and records the applied transition
for redo. Inverting the full Delta would also undo its operation record.
The resulting edits persist across restart while the stacks are session-local.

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
and restarts the owner with a pending editor journal entry.

```sh
cargo test --locked -p workspace
cargo test --locked -p workspace thread_id_and_fork_ancestry_are_independent_checks
cargo test --locked -p workspace projection::tests
cargo build --workspace --locked
python3 tests/workspace.py
```

See [the wire reference](../../docs/protocol.md) for request fields and
[the service guide](../service/README.md) for client enrollment and replay.
