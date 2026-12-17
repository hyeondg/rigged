# Implemented replicated workspace

This document describes the code in this repository. The earlier architecture
and reference SQL files describe broader research directions; they are not the
runtime schema. Runtime tables are created by `migrations/001_initial.sql`,
`migrations/002_workspace.sql`, the local execution coordinator, `003_shared.sql` and `004_execution_publications.sql`.

## Ownership and communication

```mermaid
flowchart TD
    V[VS Code client] --> O
    N[Neovim client] --> O[Workspace owner]
    A[ACP client] --> B[ACP adapter]
    B --> O
    P[Peer replica] --> I[Validated packet import]
    I --> O
    O --> W[Loro project state]
    O --> R[ACP agent process]
    R --> T[Tools and durable receipts]
    T --> O
    R --> Q[Reviewed proposal]
    Q --> C[Version and permission check]
    C --> W
    W --> D[SQLite checkpoint and journal]
    W --> X[Rope and syntax projections]
    X --> N
```

The JSONL service is the single owner of local workspace and run state. It holds
an external database ownership lock, services requests serially, and executes
model futures in supervised tasks. Model tasks communicate through channels;
they do not borrow SQLite connections or mutate text directly. A durable tool
result or prepared model request includes a one-shot acknowledgement. The
producer waits until the owner has committed its event.

The ACP adapter owns a separate JSON-RPC stdio connection. With `--socket`
it connects to the persistent owner. The standalone `--db` option retains
the child transport for compatibility. ACP is the editor/agent session boundary.
Replicated text and annotations remain Teammates extension operations.

## Identities and versions

[Entity IDs](../protocol.md#workspace-identifiers) are stable UUIDs. A
typed `Identifier` couples one entity with its observed checkout. The
`Version` carries the owning scope and Loro state frontiers. A file edit
advances the frontier and preserves the document ID. A metadata write may
advance the replication version while the latest content node stays fixed.

`DocumentView::identifier()` captures a pin without retaining a buffer.
`Thread::document_at(&pin)` reopens it after scope and lineage checks.
The original document can be shared by several views.

| Value | Meaning | Persisted representation |
| --- | --- | --- |
| Workspace ID | Identity shared by a replication group | Workspace ID in the envelope and an immutable Loro identity record |
| Document ID | Logical file identity, independent of path | Document ID in the document catalog |
| Replica ID | Durable identity of one local executor/database | Replica ID in `workspace_meta` |
| Loro peer ID | Native operation-producing identity | Fresh native peer on startup and on canonical agent forks |
| Version | One local causal view of the whole project | Workspace or child Thread ID plus encoded Loro frontiers |
| Annotation ID | Immutable discussion root | Annotation ID in the annotation map |
| Claim ID | One immutable rebinding or status decision | Operation ID |
| Operation ID | Idempotency identity for one mutation | Operation ID bound to the request fingerprint and result receipt |
| Occurrence ID | A declaration in one parse and view | Digest of document, version, syntax kind, and byte range |
| Tracked symbol ID | Identity introduced for an annotation's tracked owner | Introduction-operation identity, independent of name/path/body hashes |
| Assignment ID | Explicit execution request with one executor | UUID and immutable replicated assignment record |

The tracked symbol ID currently belongs to an annotation's tracking record.
The implementation does not yet maintain a project-wide canonical registry
that unifies independently introduced symbol identities.

Replica IDs, authors, native peer IDs, and run IDs have different roles. An
`author` string is provenance data, not a credential or a direct-edit grant.
Never copy a live database to create a second executor: bootstrap a distinct
database using a replication packet, which preserves its distinct replica ID.

An acknowledged version describes the operations known to that replica. It is
not a claim that every disconnected peer's latest operation has been observed.

## Authoritative and derived data

One `LoroDoc` represents a project. Named text containers store document text;
named maps store immutable catalog and discussion records. Cross-file reads can
therefore pin a single retained project frontier.

```rust
struct DocumentView {
    document: Arc<Document>,
    version: String,
}
```

A view pins the immutable document at a workspace frontier. Unrelated edits
can advance the frontier while the view and the new head share the same
document. The [wire representation](../protocol.md) exposes the document
fields directly. Serialization reads text from the Rope and obtains byte
and line counts from the buffer summary.

The Loro operation graph establishes insertion identity and causal history.
A [Document](../../crates/workspace/src/document.rs) binds the full document
ID to a Zed `BufferSnapshot`. Zed’s local buffer ID is a nonzero 64-bit
handle scoped to that document. The full ID addresses the Loro container.
The snapshot’s Rope shares unchanged SumTree nodes across local edits.
On restart, import or checkout, the owner projects the visible Loro text
at the requested frontier. Identical text can reuse the previous snapshot.
Parser nodes, rope leaves, SQLite sequences, paths, and
Neovim changedticks never serve as durable annotation identities.

The workspace stores project-relative paths as `PathBuf` and borrows them
as `&Path`. Protocol messages retain UTF-8 strings with slash separators.
The annotation directory indexes attachments by document ID so that a new
file at a previously used path cannot inherit the old file’s discussions.

`document.rename` appends a catalog decision. The document ID and its text
container stay intact. Concurrent path decisions are exposed as candidates;
independently created documents with the same path are not silently conflated.
This operation does not rename filesystem materializations.

## Text mutation and durability

Mutation ranges are UTF-8 byte offsets with half-open intervals. Every boundary
must fall between Unicode scalar values. A batch's ranges address its captured
base text and must not overlap. The owner passes byte ranges and borrowed
replacement strings to Zed’s `Buffer::snapshot_with_edits`. For replacements
containing a lone carriage return, the owner edits the Zed Rope directly
to preserve the original bytes. The [replication layer](../../crates/workspace/src/crdt.rs) applies
the same ranges in descending order to Loro and verifies the postimage.
Whole-file replacements use Loro’s refined diff to retain insertion IDs.
After a detached edit rejoins the head, the merged text determines the
published snapshot. Loro frontiers remain the version tokens.

`document.edit` requires a retained base version. Metadata-only operations do
not invalidate its text base. Intervening text operations do invalidate it,
including an edit/undo sequence that happens to restore the same bytes. This
avoids treating an ABA change as an unchanged preimage.

Each accepted operation records:

```text
workspace_state:   full native snapshot, current frontier, workspace ID
workspace_changes: operation ID, method, before/after frontiers, native update
workspace_receipts: operation ID, canonical request fingerprint, exact result
workspace_views:   retained observed frontiers
```

These writes share one SQLite transaction. A failure restores the in-memory
checkpoint; a retry with the same ID and parameters returns the durable receipt.
The same ID with different parameters fails. Text-only export is insufficient
for these guarantees and is not used as a replication format.

Full-history packets are explicit JSON envelopes containing a native snapshot.
Import validates the embedded workspace identity, causal completeness,
document/cursor ownership, immutable-record preservation, and claim dependencies
on an isolated fork before changing live state. An empty database may join an
existing workspace. A nonempty unrelated workspace cannot be overwritten by an
import. Import receipts remain local and do not generate synchronization loops.

## Positional annotations

An annotation separates original evidence, live attachment, and discussion state:

```rust
struct OriginalRange {
    document_id: Uuid,
    path: PathBuf,
    version: String,
    start: usize,
    end: usize,
    quote: String,
    start_cursor: String,
    end_cursor: String,
    origins: Vec<OriginSpan>,
}

struct AnnotationRecord {
    annotation_id: Uuid,
    body: String,
    author: String,
    original: OriginalRange,
    semantic: serde_json::Value,
    created_at: String,
}
```

The encoded native cursors survive serialization and replication. Compressed
original insertion spans establish whether original characters survive.
The live selected span begins and ends at surviving original characters:
insertions outside its two boundaries are excluded, while insertions inside it
remain in the span. Complete and partial deletion are explicit. A deleted
target's original quote and frontier remain readable.

Replies are separate append-only records. Rebinding adds an immutable claim
containing an entire target range and an explicit set of superseded claims.
Concurrent claims remain simultaneously visible and produce ambiguity. The
implementation never merges a start position from one decision with an end
position from another.

Workflow status is separate from attachment. Resolution decisions record the
reply IDs they observed. A newly visible reply absent from that observation
reopens the thread, retaining the earlier resolution as evidence. Concurrent
conflicting status decisions remain visible.

## Semantic attachment

The Rust adapter loads native Tree-sitter grammar libraries from a local startup
manifest. Neovim builds that manifest from installed runtime parsers and resolves
document languages using its filetype mappings. Standalone and ACP clients can
provide the same manifest with exact-path, filename, and extension associations.
There is no production table of languages or syntax-node kinds and no embedded
language grammar. Only local startup configuration can load a native library;
replicated records and agent tools cannot introduce executable parsers.

Definition queries use Tree-sitter's `@definition.<kind>` and `@name` tagging
convention, with an optional `@body` capture. Neovim discovers `teammates.scm` or
`tags.scm` queries for each parser, and users can override their contents or file
paths. Without a query, the generic grammar-field adapter exposes limited
coverage explicitly. Missing libraries, incompatible parser ABIs, invalid queries,
and unsupported query predicates produce per-language diagnostics while native
positional annotation operations continue. Malformed manifest structure fails
startup rather than partially interpreting configuration.

The index parses immutable text at an identified frontier and fingerprints the
parser artifact, query, and adapter. A different fingerprint cannot silently
reinterpret stored structural evidence; incompatible semantic comparisons remain
pending. Historical quotations and native anchors remain available. Every parse
produces declaration occurrences containing:

- Document, path, version, language, capture kind, native syntax kind, name, and
  parent name. Query mode takes `kind` from the `@definition.<kind>` suffix;
  `syntax_kind` retains the grammar's node type.
- Declaration, name, and body byte ranges.
- Signature, body-token, and complete-token fingerprints.
- Complete or provisional parse quality; missing nodes and parse errors remain visible.

A bounded cache reuses syntax within a loaded grammar. The engine derives
one exact replacement from the old and new text and incrementally parses
the edited tree. It runs capture queries over the changed document and
splices changed symbol spans into a SumTree. See the
[selection context design](selection-context.md) for query examples,
coverage and range semantics.
Literal and operator tokens remain in evidence fingerprints. Equal fingerprints
are candidate evidence, not a semantic equivalence proof.

Each semantic selector has an explicit `fragment`, `symbol`, or `historical`
intent. A symbol target can select its declaration, body, or signature. A fragment
retains its exact original quote and owner. Resolving a function does not expand
an expression comment to cover the whole function.

Resolution proceeds conservatively:

1. Native surviving anchors plus a compatible syntax owner provide current continuity.
2. A surviving original owner is preferred over a newly copied declaration.
3. Unique structural matches can suggest a renamed or moved owner across registered files.
4. Fragment matching occurs within the owner; a unique fragment in an extracted helper may be suggested separately.
5. Several candidates produce ambiguity. Parse errors, missing parsers, and
   incomplete extraction coverage produce pending results. Absence is qualified
   by the recorded index scope.

Results expose `status`, `method`, `confidence`, targets, evidence status, and
coverage. `semantic_equivalence_proven` is always false. Structural relocation
is labelled `inferred`; it never silently creates an authoritative binding.
`annotation.rebind` is the explicit confirmation path. Direct assignments require
confirmed attachment. Historical reads resolve against the requested historical
project view, not a mixture of historical text and today's index.

The index covers registered documents, not an automatic scan of all disk files.
A private owner can use [language servers](selection-context.md#language-servers)
to include definitions and related discussions in selection context.
Tracking language-server refactors remains future work.
Moving a comment does not automatically transport concurrent text operations
across a delete-and-insert code move.

## Agent context and execution

A run captures one text snapshot and a [selection page](selection-context.md)
at a single workspace version. Assignments capture the focal thread before
writing task metadata. Explicit searches use that version on demand. An
unmatched buffer has captured-buffer-only scope.

| Tool | Data and authority |
| --- | --- |
| `read_buffer` | Exact immutable captured text and representation metadata |
| `selection_context` | Saved initial page, paired code, coverage, direct discussions and related regions |
| `read_context_region` | Page discussions with `offset` and optional `provider` and `index` from the initial page |
| `expand_symbol` | Read source and discussions for an index in `semantic.regions` or `lsp.regions` |
| `query_threads` | Filtered, paginated discussion records with view and scope |
| `read_thread` | Original evidence, resolution, claims, and replies for one annotation |
| `find_symbols` | Versioned Tree-sitter occurrences in the pinned registered documents |
| `propose_edit` | One proposed replacement after successful text inspection |

Tool results wait for their durable event receipt. Teammates records the prepared
ACP prompt before sending it and records the outcome separately. See the
[protocol](../protocol.md) for ACP file and context requests.

The local frontend turns each registered `@agent-id` into `annotation.assign`.
Ordinary storage, imports, reads, and replay never dispatch mentions. Assignments
record an immutable executor replica, target document/view, instruction, mode,
and optional local grant. A local idempotency receipt prevents repeated execution
of the same assignment request. Other replicas retain assignment data without
executing it. This release runs the configured `teammates` agent identity.

Review mode is the default. A direct grant is explicitly created, scoped to a
document and agent, expires, and can be revoked. It is checked at assignment and
again at application. Late results are checked against the durable run generation
before changing task state. Cancellation does not undo effects already admitted.

## Canonical proposal broker

`proposal.commit` first verifies the exact materialized base, retained text
version, document identity, and current run authority. It currently accepts
Unix/canonical snapshots; legacy DOS buffers use their editor broker or are
recaptured from the shared document.

The proposal admission token and canonical intent are persisted in one SQLite
transaction. The native text mutation then uses a stable operation ID and Loro's
refined text diff, retaining identities in unchanged text. It originates on a
distinct native peer and is imported into the local replica, which excludes it
from user undo. The proposal receipt, task outcome, and cached commit result
complete the local journal.

If a process stops between these stages, startup marks uncertain proposals and
never replays them automatically. An explicit identical commit request resumes
the stored intent. A native receipt proves whether the effect was already
committed, so retry does not duplicate an edit. Failure to insert the intent
rolls back proposal preparation in the same transaction.

## Centralized clients

The [shared protocol](../protocol.md) uses one serialized actor. Both
clients journal ordered edits, frozen source dependencies and immutable
requests. The owner checks out a retained native frontier for stale
collaborative edits and rejoins head before committing metadata. It records
the merged text interval for selective undo, transforms its inverse over
later changes and records the inverse interval for redo. The publication
log spans SQLite connections via triggers and can be resumed separately
from projection. The compatibility behavior below applies to stdio.

## Standalone Neovim projection and undo

The frontend captures callback text immediately, maintains an acknowledged
mirror and local observation sequence, and sends one edit at a time. Remote
projection uses granular UTF-8-safe splices and checks the observed local state.
Expected projection callbacks are recognized; unexpected edits invalidate the
assumption rather than being silently suppressed.

Pending operations and local text are written to an atomic, fsynced outbox.
Disjoint stale edits can be reconciled against a fresh read. Overlapping edits
remain in the buffer and outbox for explicit inspection and reconciliation.
Paths changed remotely pause the old attachment. Files are not automatically
renamed or saved.

`TeammatesUndo` uses per-document Loro undo managers for local user text during the
current service session. Metadata, other documents, imported peer changes, and
canonical agent changes are excluded. Undo effects persist; undo stacks do not
survive restart. Native Neovim undo is an ordinary new text edit and is not
advertised as collaborative selective undo.

## Explicit limits

Documents are limited to 1 MiB. Annotation bodies and selected original evidence
are limited to 64 KiB. Pinned annotation context is limited to 2 MiB. Protocol
frames and full-history packet envelopes must fit 8 MiB. Oversized admission
returns an error rather than terminating the sidecar. Large-history incremental
transport, compaction, network relays, project-wide symbol identity, LSP-assisted
refactor mapping, multi-file proposals, and ACP process resumption are not
implemented in this iteration.

## Primary design references

- [Loro 1.20.0 Rust API](https://docs.rs/loro/1.20.0/loro/)
- [Loro cursor and history model](https://loro.dev/docs/tutorial/cursor)
- [Vendored Zed text and rope sources](../../vendor/zed/README.md)
- [Tree-sitter Rust binding](https://docs.rs/tree-sitter/0.27.2/tree_sitter/)
- [ACP stable v1 protocol](https://agentclientprotocol.com/protocol/v1/overview)
- [ACP extension methods](https://agentclientprotocol.com/protocol/v1/extensibility)
- [DeltaDB](https://delta.dev/deltadb)
- [Zed's rope and sum tree design](https://zed.dev/blog/zed-decoded-rope-sumtree)
