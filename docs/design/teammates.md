# Teammates in Teammates

**Implementation plan · Proposed · 16 December 2026**

Baseline [b3d0756](https://github.com/hyeondg/rigged/tree/b3d0756981e8b7df2f4fa3586bf7d39dee1c724c) · Rust owner, VS Code and Neovim

A person should be able to select a function, ask a teammate to investigate it every week, leave the editor, and return to a reviewable change. Another person should be able to ask why that function behaves as it does and reach the exact edit, discussion and evidence, even after a rename or a rejected alternative.

**The durable unit of collaboration is the Thread.** Actors contribute to it. A Workspace supplies the directories. Memory finds the relevant Threads. Teammates owns the execution loop and commits every authorized effect. Rig supplies model calls, message formats and tool contracts inside the Rust service. Closing a chat, replacing a model or restarting a worker leaves the work intact.

This document proposes changes. [The current workspace](replicated-workspace.md) and [protocol v1](../protocol.md) describe shipped behavior. Names, wire examples, limits and migration stages below are proposals unless explicitly marked current.

[Walkthrough](#one-change-from-request-to-recall) · [Data model](#domain-model) · [History](#append-only-history) · [Worktrees](#worktrees-and-checkouts) · [Memory](#memory) · [Teammates](#teammate-lifecycle) · [Agent API](#agent-api-and-rig) · [Storage](#storage-and-migration) · [Delivery](#delivery-plan) · [References](#references)

## One change from request to recall

A reviewer asks, “Why did we stop retrying a cancelled request?” Use this as the first end-to-end acceptance scenario.

1. **Human.** Mina selects `retry_request` in `src/client.rs` in Neovim. She posts a Discussion in Thread `T0` and assigns `@reliability` to investigate. Her unsaved edit and the question have separate Delta IDs. The question points to the selected span at the version she actually saw.
2. **AI Agent.** The teammate looks up the file in Memory, finds an earlier timeout decision and cites its source. It asks a peer for a second opinion in `T0`. It gives a Subagent a narrower task to reproduce the cancellation race in a fork `T1`.
3. **Concurrent work.** A colleague renames the file in `T0` from VS Code. The Subagent edits the old path in `T1` and produces a failing test and a fix. The rename follows the same File ID. No child edit reaches `T0` yet.
4. **Review.** The owner prepares a three-way comparison. It matches the rename by identity and shows the new path. A subsequent parent edit touches the same condition. The old approval becomes stale. The UI shows the competing hunks, the original question and the test result. Mina resolves the overlap, reruns the test on the candidate and approves that exact patch.
5. **Recall.** Opening the renamed file retrieves `T0` and the relevant Discussion. Searching “cancelled request retry” also returns the test, the earlier decision and, for an authorized reader, `T1`. The merge links to the Subagent’s original work and Mina’s decision. A reader without access to `T1` sees only the material explicitly published in `T0`.
6. **Ongoing work.** Friday’s scheduled check uses the new accepted version. It reports a regression once, even if the owner restarts while issuing the task. The test remains reproducible from its input version. Its result says nothing about later edits.

## Domain model

| Term | Identity and meaning | Lifetime |
| --- | --- | --- |
| **Actor** | `ActorId` identifies a Human, AI Agent or Subagent that can author writes. Every write requires authority for its target. | Stable across sessions, devices and model changes. Retiring an Actor preserves attribution. |
| **Teammate** | A configured AI Agent Actor with an accountable Human, role, instructions, skills, allowed resources and ongoing responsibilities. | Survives individual tasks. A configuration change creates a revision. |
| **Workspace** | `WorkspaceId` names a collection of directory roots containing text files. A `RootId` identifies each logical root. | Local absolute paths are bindings on one machine. |
| **File** | `FileId` names a logical file incarnation. Reuse the existing `document_id`. Resolve `(RootId, relative_path)` at a version. | Rename preserves identity. Retire and recreate allocates another ID. |
| **Thread** | A `ThreadId` names one edge of the tree, a linear sequence of published snapshots. A child starts at its immutable `ForkPoint`. | The primary starts at the workspace origin. Each child has one pinned parent. |
| **ThreadSnapshot** | A node on one Thread, identified by its scoped content version. Each node after the first has one predecessor on the same Thread. | A file or annotation change advances the sequence. Retained nodes can be reopened. |
| **Discussion** | `DiscussionId` is the existing `annotation_id`. A Discussion anchors comments and replies to evidence inside a Thread. | Keeps the original selection and later binding claims. |
| **Worktree** | `(ThreadId, RootId)` selects a logical directory view inside the Thread. | Follows its Thread or resolves at a pinned version. |
| **Checkout** | A machine-local materialization of a Worktree, with a recorded source version and ownership mode. | A managed copy can be rebuilt. An existing user directory remains user-owned. |
| **Memory** | A versioned, permission-filtered file-to-Thread map with reverse links and query indexes. | Reconstructible from retained records and authorized evidence. |
| **Responsibility / Task / Run** | A standing goal generates discrete obligations. A Run is one execution attempt for one Task by one Actor. | A Task may outlive several Runs and change assignee. |
| **Session** | A bounded interaction with an Actor, linked to a Thread and selected history. | Multiple Sessions can work in the same Thread. A Session can end while the Task continues. |

A person plus two editors is one Actor with two client journals. A teammate plus two simultaneous Runs is one Actor with two execution identities. A spawned Subagent has its own Actor ID and a link to its delegator. A provider name, a Loro peer, an OS process and a display name each serve different purposes. None establishes authorship on its own.

### What forms a tree

The Workspace has one primary Thread. A fork pins a particular parent revision and starts a new Thread. A Thread can include many files and many Discussions. A file may occur in multiple branches. The parent relation supports navigation, ancestry and inherited context.

```mermaid
flowchart TD
    T0["T0 · Cancellation handling"] --> T1["T1 · Reproduce race"]
    T0 --> T2["T2 · Alternative retry policy"]
    T1 --> T3["T3 · Timer experiment"]
```

**Causality is a separate relation.** Within a Thread, concurrent edits can share a base. A later operation can observe both. Across Threads, a reviewed integration cites its source. These edges form a directed acyclic graph. They never reparent a Thread. Delegation and reply relationships also have their own IDs. Sending a message need not fork anything.

#### How history and fork ancestry are stored

The implementation follows Zed's [SQLite metadata query and covering index](https://github.com/zed-industries/zed/blob/856708cfac338492c57521653b22585a462ccdc1/crates/agent/src/db.rs#L417-L513).
Zed [serializes a versioned thread as compressed JSON](https://github.com/zed-industries/zed/blob/856708cfac338492c57521653b22585a462ccdc1/crates/agent/src/db.rs#L528-L609)
and exposes lightweight metadata separately. Its [native thread store](https://github.com/zed-industries/zed/blob/856708cfac338492c57521653b22585a462ccdc1/crates/agent/src/thread_store.rs#L103-L126)
filters subagents using a parent ID derived from the subagent context.
For an ordinary ACP fork, Zed [selects an eligible end cursor](https://github.com/zed-industries/zed/blob/856708cfac338492c57521653b22585a462ccdc1/crates/acp_thread/src/cursors.rs#L47-L56)
and [delegates creation to the agent server](https://github.com/zed-industries/zed/blob/856708cfac338492c57521653b22585a462ccdc1/crates/agent_servers/src/acp/v2.rs#L1580-L1616).
An ordinary fork need not be a subagent.

Teammates owns both sides of this operation. The [metadata index](../../migrations/014_thread_metadata.sql)
stores one current entry per Thread. A change trigger updates the head version,
timestamp and revision in the publication transaction. The revision breaks
millisecond ties and invalidates stale pages. Schema 5 migration derives the
primary creation time from the earliest retained activity, falling back to
migration time for an empty Workspace. The original primary creation time was
never recorded. Fork creation times come from the initial retained views.

[Staging a fork](../../crates/workspace/src/thread.rs) validates the published
parent checkout and uses Loro to create an independent snapshot. [Persistence](../../crates/store/src/fork.rs)
commits the immutable link, child snapshot, initial view, metadata and inherited
Delta references together. Subagent and scheduled forks participate in their
own run transactions. A retry of a head fork looks up the original receipt
before resolving the current head.

[Thread queries](../../crates/workspace/src/thread.rs) read SQLite
without restoring a child's Loro snapshot. For a selected child, `thread.read`,
`thread.history` and `thread.children` check its direct fork with the same
[decoder](../../crates/workspace/src/thread.rs) used by ancestry and restore.
Each edge must have matching parent IDs, correctly scoped versions and a
decreasing ordinal toward the primary. Two indexed lookups check the history
boundary. The last inherited Delta, if present, must originate outside the
child. The next Delta, if present, must belong to the child. History pages
join references to their original publications. The recent-thread list
continues to use only its covering index.
Opening a document still loads the snapshot and checks its native lineage.
The inherited prefix costs one reference per inherited Delta and the snapshot
retains native history. The covering index reduces browsing cost, leaving
fork creation cost proportional to retained history.

#### Snapshots on one Thread

```mermaid
flowchart TD
    P0["Primary origin"] -->|Open file| P1["P1"]
    P1 -->|Human annotation| P2["P2"]
    P2 -->|Rename file| P3["P3"]
    P2 -.->|Fork| C0["Child origin"]
    C0 -->|Agent reply| C1["C1"]
    C1 -->|Edit file| C2["C2"]
```

A [Thread](../../crates/workspace/src/thread.rs) owns its Loro document,
current [ThreadSnapshot](../../crates/workspace/src/projection.rs) and local
undo state. A child also records its immutable fork point. Solid arrows show
local snapshot order. The dashed link records ancestry. The child origin has
no local predecessor, even when its Delta journal includes inherited entries.

A publication creates one node if it changes text, a file record, a path,
retirement, an annotation, a reply, a binding or a status. A single import
can merge several concurrent edits into one node. Replacing identical bytes
still changes insertion identities. Replaying an import, opening an existing
file and recording an assignment leave the content node in place.

Both primary and child writes compare the prior revision in the SQLite
transaction. Only a successful commit advances the in-memory head. On reopen,
the owner follows the local publication records backwards and checks the
changed Loro containers to recover the previous content version. The owner
can reconstruct older nodes on demand without retaining a linked list in memory.

Suppose B forks from A at A4, then C forks from B at B2. A later edit advances
B to B3. C still integrates into B using B2 as the base. C's first checkout
includes a new native marker, so it has a different frontier from B2 even if
all file contents agree. A copy of B2 relabelled with C's UUID would pass a
scope check alone.

| Priority | Invariant and change | Risk |
| --- | --- | --- |
| P0 | Keep the child UUID. `stage_fork` generates it, `persist` keys the head by it and `Thread::id` routes later operations. [Publication](../../crates/workspace/src/workspace.rs) checks the previous revision on both primary and child writes and scopes child writes by ID. [Offline edits](../../crates/workspace/src/crdt.rs), receipts and change streams use the same separation. | Sharing a namespace can replay another child's receipt, advance the wrong cursor or overwrite a newer head. |
| P0 | Keep `parent_id` and `parent_version` together on the fork. Staging writes the parent ID and version into the native marker and SQL receipt. [Integration](../../crates/workspace/src/integration.rs) verifies the direct target and reads the base document at that exact version. | Substituting the live parent head loses the evidence needed to detect overlapping edits. |
| P0 | Keep `initial_version` after the marker commit. Restore checks that the parent frontier strictly precedes it and that it precedes or equals the selected child frontier. Historical reads and imports check the native identity map and child lower bound. | Inherited operations can reconstruct states that predate the child. Version scope alone admits relabelled frontiers. |
| P0 | Keep the history boundary separate from version tokens. `history_bound` selects an admitted checkpoint, then [persistence](../../crates/store/src/fork.rs) copies references through the selected sequence. `inherited_through` reports that fixed prefix. | A later parent edit must stay out of a child. One publication can carry several Deltas, so publication and history sequence numbers cannot be interchanged. |
| P1 | Consolidate edge decoding in `fork_point`. Parent ordinals decrease toward the primary. On first load, `validate_fork_path` checks every native marker against the stored edge and rejects missing or extra markers before caching. | A cold load reads one edge per generation. It opens no ancestor snapshots. Previously tolerated inconsistent snapshots can now fail to open. |
| P1 | Keep the transaction boundary. `fork_thread` checks the operation fingerprint and replays an existing receipt before resolving an omitted version. `StagedFork::persist` lets a caller publish a dependent run and its fork atomically. | Re-resolving the head on retry can create a second fork at a different base. Separate commits can leave a partial run. |
| P2 | Remove `Thread::document_snapshot` and `Thread::capture_range`. Only tests called these wrappers in the repository. | External Rust callers must migrate. The wire protocol and stored schema are unchanged. |

#### Choosing the public thread API

| Intent | Entry point and contract |
| --- | --- |
| Browse | Use [Workspace::request](../../crates/workspace/src/workspace.rs). `thread.list` is workspace-wide and rejects a thread selector. `thread.read` returns the latest replicated revision, including service records. `thread.children` lists direct descendants. For `thread.ancestry`, pass the returned `next` as the next `thread_id`. These queries read SQLite without loading child documents. |
| Page through Deltas | Pass the `thread_id` and `stream_id` from `thread.read` to `thread.history`. Preserve `through` and pass each `next` as `after`. `Thread::cursor` is for workspace change delivery, a separate sequence. |
| Create a child | Send `thread.fork` with a stable `op_id`, the desired parent `thread_id` and optionally a published `version`. Omitting the parent selects the primary. `Thread::stage_fork` only prepares a transaction participant. |
| Open state | `Workspace::primary()` and `primary_mut()` select the primary. `thread(id)` loads either kind. `child(id)` requires a child. `Thread::request_child` dispatches a supported operation on a bound child. |
| Inspect ancestry | `Thread::id()` identifies the selected Thread. `parent()` borrows an `Identifier<ThreadId>` containing the direct parent UUID and its pinned `Version`, or `None` for the primary. |
| Walk snapshots | Start at `Thread::head()`. Resolve each `ThreadSnapshot::previous_version()` with `Thread::snapshot_at(&version)` until the origin. A service-only revision resolves to the preceding content node. Detached edits are excluded. |
| Inspect a node | `ThreadSnapshot::documents()` includes retired and disputed documents. `unambiguous_documents()` selects active files with unique paths. `annotation_bindings()` yields active file and annotation pairs. |
| Read an exact revision | Use `Thread::current_version()` for replication, receipts and write preconditions. `Thread::document(id, version)` and `documents(version)` take an optional revision and return [DocumentView](../../crates/workspace/src/document.rs) values. Pass `None` for the latest revision. Save `view.identifier()` and reopen it with `thread.document_at(&pin)`. `Thread::annotations_in` takes the view's version and a UTF-8 byte range. |

### Authority and authorship

The owner resolves the authenticated principal to an Actor. Keep the current private socket trust model explicit. Two clients under the same local UID cannot claim distinct verified Human identities by changing their username. Require distinct authenticated principals for independently accountable collaborators. Map GitHub accounts by immutable numeric ID. Preserve existing restricted guest access until the owner grants more.

For machine-authored work, the owner binds an Actor to a Task, Run generation and scoped grant. The model supplies arguments only. Store the initiating Human, actual author, delegator, executor and approver separately. A Human approving a patch does not become the author of the Subagent’s original lines. A Human modifying that patch authors the resolution.

Effective permissions are the intersection of Workspace policy, Thread membership, Actor capabilities, task scope, current grant and any delegation limits. Recheck at read, model egress, tool dispatch and commit. Revocation fences pending actions. A fork can narrow visibility. Widening it requires explicit publication of permitted material. A raw historical snapshot may contain retired text and private discussions, so never distribute one to a partially authorized principal.

## Append-only history

### Delta contract

Every admitted text edit, file creation, rename, retirement, message, reply, correction, assignment, proposal, approval, integration and revert produces an immutable Delta. The following sketch describes domain types. It deliberately excludes the provider SDK and transport.

```rust
struct Delta {
    id: DeltaId,
    author: ActorId,
    thread_id: ThreadId,
    base_version: Version,
    cause: Option<DeltaId>,
    run: Option<RunId>,
    evidence: Vec<EvidenceRef>,
    payload: Change,
}

enum Change {
    Edit { file: FileId, before: Digest, edits: Vec<ByteEdit> },
    Catalog(FileOperation),
    Discuss(DiscussionOperation),
    Message(Message),
    Decision(ReviewDecision),
    Integrate {
        source_thread_id: ThreadId,
        source_version: Version,
        base_thread_id: ThreadId,
        base_version: Version,
        patch: PatchId,
    },
    Revert { target: DeltaId, inverse: PatchId },
    Task(TaskFact),
}
```

- Allocate a stable `DeltaId` once per logical change. Use a globally unique ID retained by the origin, independent of wall time, path and content. A command may emit several Deltas. Its durable receipt lists their ordered IDs and the resulting version. Include the transaction ID and ordinal for atomic batches.
- Keep `op_id` for idempotent admission. Qualify it with the authenticated writer, client journal and Thread. Bind it to a canonical fingerprint of public intent. A lost acknowledgement returns the stored receipt. Reuse with different input fails. A replicated Delta ID with different canonical bytes is a hard integrity error.
- `base` describes the view the Actor used. It can be older than the server head. Record the native operation ranges, the authored result, and the integrated before/after versions in a receipt outside the change itself. This avoids a version token referring to its own encoded bytes. A frontier may cover several concurrent tips.
- Use an initial seed record per file with retained bytes or a verified retrievable blob, content hash, encoding and optional Git OID. A root seed has no predecessor and is stored in the genesis record outside the ordinary Delta stream. A fork records its parent version separately and issues a child-scoped initial token. Subsequent writes use the child token.
- A causal predecessor, an explicit reason and a search correlation are different evidence. A message can motivate an edit even if many other changes were visible. Record `cause` for that explicit link. Never infer causation from a timestamp, similarity score or SQLite sequence.

### Admission and convergence

1. Authenticate, authorize the requested scope and check the operation receipt. A retry after revocation must not disclose protected result content.
2. Resolve the exact Thread version or the client’s preceding acknowledged edit. Validate Workspace, Thread, file incarnation, base hash and UTF-8 boundaries. Use half-open byte ranges against normalized source text and preserve file representation metadata separately.
3. For offline Human edits, reuse the detached authoring path in `Workspace::local_edit`. Apply the batch at the observed frontier, preserve native insertion identities and integrate into that same branch. For proposals, destructive catalog operations and reviewed effects, require the specified preconditions. A stale proposal must return to review.
4. Associate the authored operation span with a Delta. Metadata committed at the receiving head must not misrepresent what the author saw. Store append-only domain facts in immutable Loro records. Validate matching origin IDs, payload hashes and causal closure on import.
5. Commit native update bytes, retained view, Delta metadata, receipt and publication atomically through the owner’s SQLite connection. On failure restore or discard the staged in-memory state. Publish after commit. A replayed import never launches a Task.
6. Consumers advance independent cursors. Clocks support display and schedules. The native graph determines causal order. A deterministic display order for concurrent changes confers no priority or authority.

For two edits `a` and `b` authored at `V0`, delivery in either order must converge on their **same native operations**. Regenerating them from offsets against the latest text would alter their identities and semantics. A later edit observing both depends on the joined frontier. A third edit authored offline after seeing only `a` remains concurrent with `b` even if the server received it last.

### Historical operations

| User action | New record | Visible result |
| --- | --- | --- |
| Correct a message | Superseding message referencing the original | Latest text plus accessible revision history |
| Delete a file | Retirement event | Hidden at head, readable at earlier authorized versions |
| Undo an edit | Inverse against surviving insertion identities | Unrelated concurrent edits survive. Ambiguous inverses require review. |
| Revisit a message | Read its retained version or fork there | Parent history stays accessible |
| Restore an earlier state | Reviewed compensating patch against current head | A new head records what was restored and why |
| Archive a Thread | Lifecycle event | Hidden from active lists. Retained history and references remain valid. |

The existing bounded undo ledger is a convenience. Durable reversal requires retained provenance. Full-history checkpoints may accelerate loading. State-only compaction, overwriting a message or moving a head backwards would violate this contract. Quotas must block or defer new admission before data loss. Screen secrets before admission because a later display redaction cannot erase replicated history.

## Worktrees and checkouts

### Branching rules

Start with one owner and one Workspace. Model each root as a directory tree with an independent path namespace. A Thread pins all its roots at one coherent frontier. Preserve a single Loro document per **active Thread** in the first design, with text containers keyed by File ID. The default root Thread adopts the existing project document. A Worktree filters the branch by root. One owner can evict inactive documents from RAM and reconstruct them on demand.

| Operation | Conversation | Files | Execution |
| --- | --- | --- | --- |
| Start independent Thread | Fresh | Explicit seed from selected directories or pinned Git tree | No inherited task |
| Join Thread | Same authorized history | Same replicated Worktrees | Each Actor has its own authority |
| Fork at a message or version | Inherited prefix is read-only | Independent Worktrees at the fork point | No implicit continuation |
| Spawn isolated Subagent | New task brief and selected evidence | Independent child based on a pinned version | Child reports an outcome, integration is explicit |
| Delegate in place | Shared authorized Thread | Same logical Worktrees | Narrow grant, separate Run |
| Ask a peer | Question and linked reply | Read only by default | No ownership transfer |

Use a fresh native writer for each fork. Validate the supplied frontier against the parent, reconstruct it with `LoroDoc::fork_at`, preserve the inherited history and install a distinct branch record. The copied Loro state can contain the entire prefix. Restrict raw access to the owner. A Subagent’s model sees only the authorized projection and task brief. For independent trust domains, create a new root from a reviewed, sanitized export and retain a restricted provenance link. Forks inherit neither scheduled jobs nor credentials.

Store the branch relationship, fork version, initial checkpoint and issuing receipt in one transaction after staging the fork. Reserve a stable child ID for retry. Creating a child must not advance the parent’s **file** state. Never feed a child’s unrestricted Loro export into the parent. A shared Workspace ID alone cannot distinguish sibling packets. Validate Thread identity, ancestry, format and dependency closure before importing branch-local updates.

Initially accept full-history fork cost and measure it by bytes retained, peak memory, creation time and time to first edit. Loro’s ordinary `fork` has linear time and space costs in the pinned implementation. Avoid promising constant-time branches. A later optimization may share immutable checkpoints and replay only child updates after proving identical reads at every retained frontier. Filesystem copy-on-write affects checkout bytes independently of CRDT storage.

### Directory lifecycle

- Bind each `RootId` to a trusted local directory and optional repository identity. For a new Thread record the actual seed, including the Git commit or captured local version and any included unsaved changes. An offline fallback must identify its source. A branch name alone cannot reproduce a file.
- Initially retain the existing registered text scope. Expand to non-ignored UTF-8 text under approved roots through a visible import preview. Exclude secrets, ignored build outputs, binaries, repository metadata and escaping symlinks. Report unsupported sizes, encodings and path collisions without silently dropping tracked entries.
- Materialize a managed checkout only for tools that require a filesystem. Record a manifest of File IDs, relative paths, content hashes, modes, source version and lease. Use separate writable directories for independent workers. Read-only tools should read a pinned projection directly.
- Stage external edits against the manifest, validate paths and compute a bounded patch. Match watcher echoes to published hashes. An unknown edit enters review. When the local editor is dirty, preserve its journal and reconcile before replacing any bytes. File removal or rename requires explicit catalog operations.
- Publish the logical version atomically. Filesystem updates are recoverable projections with per-file receipts. On partial failure mark the checkout dirty, compare old and new hashes, and offer repair. Never advertise an atomic multi-file disk switch in a user-owned directory.
- Release a managed checkout only after pending writes have durable receipts or an explicit recovery copy. Rebuild it from history when reopened. Never remove a user-owned directory. A checkout isolates edits only. Processes, network, secrets and browser sessions require separate controls.
- Keep Git commits, pushes, PR creation and deployments as explicit external actions. No hidden branch switch, commit or push follows a Thread merge.

### Bringing a branch back

**Implemented in milestone 5.** The [review protocol](../protocol.md#reviewed-thread-integration)
supports one existing file per direct child, manual edits or a completed
native draft, conflict resolution, verification and approval in both editors.
Verification stages an isolated Loro snapshot. Project test execution,
per-hunk attribution and multi-file integration remain future work.

Use a reviewed **three-way patch** for the first release. This is an intentional choice for selective disclosure and review. Loro handles same-Thread concurrency. The integration broker handles independent branches.

1. Select source `S`, target `T` and the original fork base `B`. Initially support direct child to parent. Resolve each selected File ID in all three views, including paths, retirements, representation and native edit history.
2. Compute changes from `B` to `S` and `B` to `T`. A target rename plus a source edit can compose by File ID. Flag overlapping edits, edit versus retirement, conflicting renames, ambiguous bindings, duplicate destination paths and incompatible encodings. A clean text merge can still fail semantic checks.
3. Emit a candidate with source Delta IDs, target preconditions, test input digest and resulting patch hash. For each hunk retain origin links. Human conflict resolutions get their own authored Delta. Keep conversations private unless specifically selected for publication.
4. Validate the exact candidate in an isolated checkout. Bind approval to the candidate digest, source version, target file identities and text/catalog versions. Recheck permissions and current preconditions in the owner transaction. Editing and undoing a target back to the same bytes still invalidates the previous review.
5. Commit all selected changes together in the target, plus an integration record referring to the source, approver and verification evidence. Preserve the child. A successful retry returns the same integration receipt. For the first release, close an integrated child to further merges and fork anew for follow-ups. Preserve unselected changes for inspection or a fresh proposal. Repeated partial integrations require per-file integration bases and are deferred.

## Memory

**Implemented in stage 3.** The [owner protocol](../protocol.md#thread-memory)
supports exact traversal, search and source citations. The implementation
replays committed snapshots and Delta prefixes on demand. It caches four
views, partitions full-text search by view and expands one syntax link.
Cross-Thread discovery requires explicit pinned versions. The broader graph,
incremental indexing, embeddings and guest retrieval remain proposals.

Memory answers two different questions. **Which Thread gives this file its current context?** And **which files and Threads explain the entity in this query?** Both must work without a model call.

### Exact traversal

Use a hash map for the active view. Keep a secondary multimap for discovery and a reverse index for walking back from results. All keys are local to a Workspace and an authorization scope. A file participating in three branches must not lose two links when the third is indexed.

```rust
struct MemoryView {
    thread_id: ThreadId,
    version: Version,
    by_file: HashMap<FileId, ThreadRef>,
    related: HashMap<FileId, BTreeSet<ThreadId>>,
    by_thread: HashMap<ThreadId, BTreeSet<FileId>>,
}
```

`by_file` returns the active branch binding, including an inherited, unchanged file. `related` records meaningful associations such as edits, anchored Discussions, citations and integrations. It need not index every untouched file of every fork. `by_thread` reverses those associations. Enumerate the entire file tree from the Worktree catalog. Keep the reason, version interval and supporting Delta IDs in persistent rows behind the maps.

1. Resolve a path in `(WorkspaceId, ThreadId, Version, RootId)` to a File ID. If identity is ambiguous, return candidates. A query by ID bypasses path resolution. An old path can be searched historically but must never select a newly created file by accident.
2. Return the active Thread, visible Discussion spans, last relevant edits, original evidence, other permitted associations and a continuation token. With no active Thread, return the sole authorized match or ask the client to select among matches. Never pick a branch by latest activity.
3. Expected hash lookup cost is constant after resolution. Listing `k` related associations costs at least `O(k)`. Construct maps lazily per pinned view, bound them by memory and authorize each dereference, including cached results.

### Entity traversal

```mermaid
flowchart TD
    Q["Query and optional selection"] --> S["Resolve authorized seeds"]
    S --> L["Names, paths and full text"]
    S --> G["Definitions and references"]
    S --> V["Optional semantic matches"]
    L --> R["Fuse and expand bounded links"]
    G --> R
    V --> R
    R --> E["Verify evidence at pinned versions"]
    E --> F["Ranked File and Thread pairs"]
```

Start with an exact symbol, path, Actor, Discussion ID, error text or natural-language phrase. Preserve qualified identifiers as well as tokenized forms. With an editor selection, seed the enclosing declaration and use existing positional evidence. Tree-sitter supplies definitions and candidate references where configured. An LSP result is stronger only when its document versions match the requested state. Mark name-only matches as ambiguous.

Maintain a typed graph of `defines`, `references`, `edited_by`, `discussed_in`, `cites`, `derived_from` and `integrated_into` edges. Each edge records its producer, version, visibility and evidence. Distinguish a parse-local occurrence from an enduring entity. Where identity across edits is uncertain, emit alternative candidates instead of joining equal names. Attach the old and new spellings to a verified rename.

**Initial retrieval algorithm**

1. Pin the active version, authorized branch versions, policy revision and index generation. Default to active context. Cross-branch discovery is an explicit scope and keeps alternatives labeled. Exclude inaccessible material before scoring, snippets, counts, model calls or graph expansion. Partition search corpora by visibility when global corpus statistics could disclose private material.
2. Combine exact matches, scoped SQLite FTS5/BM25 over current text and Discussions, and symbol matches. Optionally add local or explicitly permitted embedding retrieval over functions, paragraphs and decision summaries. Key vectors by content digest, embedding model revision, dimension and chunker version. Keep access bindings separate from deduplicated content.
3. As starting parameters, take the first 30 hits per channel and expand at most two edges with a cap of 100 distinct evidence nodes. Deduplicate inherited Deltas by origin. Limit high-degree symbols and avoid revisiting nodes. Never traverse from an accessible merge into a restricted source branch.
4. Score each File–Thread pair by reciprocal rank fusion, `sum(weight[channel] / (60 + rank[channel]))` using its best one-based rank per channel. Start with weights 3 for exact identity, 2 for verified structural evidence and 1 each for lexical and vector results. For a graph-only candidate, use the best seed score times `0.5^hops`. Prefer direct evidence on ties, then stable IDs. Treat these values as hypotheses for evaluation.
5. Reopen cited spans at their source versions. Return match reasons, paths at that version, short excerpts, Actor and Delta links, uncertainty, index coverage and a next cursor. Group competing conclusions by branch and decision status. Do not elevate a rejected draft into guidance. A missing index yields an explicit partial result and a direct read fallback.

For “why did cancellation disable retries?”, the active function and its test may share no keywords with the original Discussion. A useful path is `retry_request → definition in File F → edit D → Discussion A → decision M`. The answer should cite `M` and show `D`. Embedding similarity alone cannot justify the claim that `M` caused `D`.

### Example Memory contract

Suppose File `F7` moved from `src/client.rs` to `src/transport.rs`. A later file at `src/client.rs` has ID `F9`. The two calls below use the same pinned view. The first resolves `F7` directly. The second finds it through a related concept. The abbreviated objects show method parameters and one search hit.

```json
{
  "method": "memory.for_file",
  "params": {
    "thread_id": "T0",
    "version": "v14",
    "file_id": "F7"
  }
}
```

```json
{
  "method": "memory.related",
  "params": {
    "thread_id": "T0",
    "version": "v14",
    "query": "why did cancellation disable retries?",
    "scope": "active",
    "limit": 5
  }
}
```

```json
{
  "file_id": "F7",
  "thread_id": "T0",
  "version": "v14",
  "path": "src/transport.rs",
  "match": ["symbol:retry_request", "discussion:A", "decision:M"],
  "evidence": [
    { "delta_id": "D", "version": "v8", "path": "src/client.rs", "actor_id": "reviewer" },
    { "delta_id": "M", "version": "v9", "discussion_id": "A", "actor_id": "mina" }
  ],
  "decision_status": "accepted"
}
```

Opening the first citation resolves the historical path at `v8`. Opening the current result resolves the renamed file at `v14`. Neither action opens `F9`. The editor should let the reader move from either citation back to the originating Discussion and then return to the active buffer without changing its journal.

### Freshness and feedback

Update the exact catalog binding in the write transaction. Feed secondary indexes from the committed publication stream. Each indexer records a contiguous watermark and can replay idempotently. Rebuild into a new generation, validate it, then swap readers. Support exact historical reads even when historical semantic search requires a bounded rebuild. If the current index lags, combine indexed candidates with recently changed authorized files or report incomplete coverage. Never silently use future evidence for an earlier version.

A teammate may propose a reusable rule from feedback. Store it as a versioned decision in a designated policy text file linked to its originating Discussion, with scope, owner and supersession links. Only an authorized approval activates it. A retrieved comment remains evidence. It cannot silently alter instructions or grant access. Revoke access by invalidating the relevant caches, cursors, index partitions and outstanding provider requests where possible.

## Teammate lifecycle

### From a standing responsibility to an accountable result

A Human creates a teammate from a role template or a blank profile. Configure its objective, operating instructions, success criteria, skill revisions, model profile, eligible Threads, paths, tools, schedule, resource budget, reporting destination and escalation owner. Preview the effective permissions, initial context and first proposed action. Start with a supervised run. Recurrence requires an explicit activation decision.

| Product behavior | Teammates implementation | Evidence shown to a Human |
| --- | --- | --- |
| Own ongoing work | Durable responsibility with a trigger, success condition and owner | Next check, last result, blocker and upcoming deadline |
| Monitor a project | A subscription evaluates relevant committed changes against declared conditions | Triggering version and reason for acting or skipping |
| Work alongside people | Shared Thread with attributed edits, questions and references | Live activity with links to affected files |
| Cooperate with peers | Durable mailbox, task transfer and scoped delegation | Sender, recipient, accepted scope and outstanding dependencies |
| Remember feedback | Approved decisions retrieved through Memory | Source quote, approver, scope and effective revision |
| Ask for oversight | Paused effect with a named approver and finite validity | Exact change or external payload, cost, destination and expiry |
| Redirect or take over | Fence the current generation and append new Human instructions | Preserved partial results and a clear next owner |
| Work outside the editor | Owner scheduler and optional connector workers | Auditable inputs, outputs, delivery receipts and failures |

Templates contain no credentials. Adapt the first template to the Teammates domain. A **Reliability Reviewer** watches changes to retry logic, finds related tests, checks prior decisions, drafts a patch in a child Thread and requests review. It may read approved paths and write its child. It cannot merge, contact outside services or deploy unless separately authorized.

### Communication and delegation

**Implemented in milestone 6.** The [coordination protocol](../protocol.md#native-coordination)
supports parallel peer questions, isolated Subagent drafts, explicit
owner-mediated handoff and a shared per-file review inbox in both editors.
Each top-level request authorizes up to three additional runs at one level.
The owner stores the call and reply in its private event log and waits
within the original deadline. Resuming a suspended worker after restart,
independently authenticated recipients and pooled budgets remain future work.

- **`message`** asks an existing peer a question about the same problem. Preserve the Task owner and include a correlation ID, question, permitted evidence references and reply destination. The recipient may reply, decline or request access. A message carries no grant.
- **`spawn_agent`** creates a distinct Subagent and a smaller child Task with a completion contract, parent Task ID, delegated resources, deadline and permitted tools. Default to an isolated child Thread for editing. For a read-only investigation, use a pinned projection. Return evidence and outcome to the parent, with a separate action for integration.
- **`handoff`** transfers responsibility for an existing Task. The recipient explicitly accepts a specific revision. Compare-and-swap the assignee, fence the previous Run and preserve the transfer chain. A pending offer does not create two active owners.
- **Human steering** appends an instruction referring to an observed revision. Pause at a safe boundary or cancel and start a successor Run. Present conflicting directions for resolution by the accountable Human. Do not silently prioritize the most recent speaker.

Track mailbox delivery, acknowledgement and reply separately. Deduplicate by event and recipient. Detect cycles in blocking waits, bound delegation depth and fan-out, reserve child budgets from the parent atomically, and return unused reservations on terminal states. A parent waiting for work releases its worker slot. A child completion can wake a parent once. Cancellation propagates to dependent children and leaves independently accepted handoffs intact.

### Scheduling, supervision and failures

**Implemented in milestone 7.** The [owner protocol](../protocol.md#recurring-responsibilities)
supports manual checks, fixed intervals, weekly local times and monitored
file changes. An owner transaction admits one Task for the latest due
slot, then starts a generation-fenced native Run. The owner lock provides
exclusive dispatch. The current implementation records interrupted Runs
without redispatch and keeps notifications in the owner database. Both
editors expose activation, pause, results and explicit prompt revisions.
Distributed leases, external delivery and connector execution remain open.

A responsibility can be manual, calendar-based or triggered by an admitted event. Record timezone, next occurrence, missed-run policy, debounce window, overlap policy and trigger revision. Use a unique occurrence key such as `(responsibility_id, revision, scheduled_utc)` or `(subscription_id, source_delta_id)`. Coalesce missed intervals by default and show skipped occurrences. Handle daylight-saving folds and gaps with explicit tests. A durable rule evaluates new eligible events only after activation. Reindexing, importing history and replaying editor notifications must never dispatch work.

Store ready Tasks in the owner database. A short transaction claims one using a generation and lease. The owner resumes scheduling after restart. Provider I/O, indexing and tests happen away from the serialized writer. Late completions must match the active generation. A lost lease blocks further writes. The scheduler can run with both editors closed as long as the owner service is alive.

```mermaid
stateDiagram-v2
    [*] --> Queued
    Queued --> Running
    Running --> Waiting
    Waiting --> Running
    Running --> Completed
    Running --> Failed
    Running --> Interrupted
    Waiting --> Interrupted
    Queued --> Cancelled
    Running --> Cancelled
    Waiting --> Cancelled
    Interrupted --> Reconciling
    Reconciling --> Completed
    Reconciling --> Failed
    Reconciling --> Cancelled
```

This diagram describes a Run. `Waiting` records a reason such as approval, a peer, a child or a retry timer. Resume only while the generation and permissions are current. An interrupted attempt is reconciled from receipts. If further execution is required, create a successor Run on the same Task. A completed Run can leave a Task awaiting Human review. A Task is done only when its acceptance criteria are satisfied.

### External integrations

Use the same Actor and Task interfaces for a later Slack or other channel bridge. Bind a channel to an explicit Thread, authenticate the sender, translate message IDs into deduplication keys and filter the reply for that audience. Require explicit grants for channel publication. A mention in imported history cannot activate a teammate.

For browser, terminal or desktop work, allocate a separately isolated execution environment per trust boundary with scoped credentials, network policy, resource limits and an auditable takeover mechanism. A process with an unrestricted shell can bypass a nominally read-only file tool. Disable such capabilities until isolation and revocation tests pass. Keep provider credentials in the owner’s secret store and deliver short-lived capabilities to workers. A Human taking control invalidates outstanding worker leases before changing state.

## Agent API and Rig

**Implemented in milestone 4.** The [native API](../protocol.md#native-teammates)
runs one inline prompt against one pinned file using Rig 0.47.2. Each run
creates a dedicated session. A human can approve a default Thread draft.
Child drafts use the integration path above. The Task-based request below
remains a design target.

### Component ownership

```mermaid
flowchart TD
    UI["Neovim and VS Code"] --> Owner["Teammates owner"]
    Trigger["Schedules and authorized events"] --> Owner
    Owner --> Journal["Thread history and execution journal"]
    Owner --> Memory["Pinned Memory projections"]
    Owner --> Runner["Teammates Run coordinator"]
    Runner --> Model["Rig model calls"]
    Runner --> Tools["Rig typed tools"]
    Tools --> Broker["Owner permission and effect broker"]
    Broker --> Journal
```

Add a native Rust execution path in the existing service. Retain ACP for existing client and external-agent interoperability. The new teammate path must function with no configured ACP command, no child agent binary and no provider key in an editor. Keep native profiles and existing ACP command IDs in distinct namespaces. Ambiguity is an error. Existing ACP agents retain their current behavior.

**Rig boundary.** Evaluate `rig` 0.47.2 against the project toolchain and lockfile as the initial library baseline. Pin the tested revision. The following source links refer to that release’s source commit. The runtime owns its domain records and converts them at a small Rust boundary.

| Requirement | Rig primitive | Teammates responsibility |
| --- | --- | --- |
| Build one turn | [`CompletionRequest`](https://github.com/0xPlaygrounds/rig/blob/681638ff4d5d9dc84b115568947da9396a055a5c/crates/rig-core/src/completion/request.rs#L1550-L1633) | Assemble authorized messages, model profile, tools, constraints and token allowance |
| Invoke a model | [`Model::call` and `Model::stream`](https://github.com/0xPlaygrounds/rig/blob/681638ff4d5d9dc84b115568947da9396a055a5c/crates/rig-core/src/driver.rs#L369-L392) | Select provider, apply timeout and cancellation, record attempts, usage and normalized outcomes |
| Define a tool | [`Tool`, `ToolContext`, `tool_definition` and `DynamicTool`](https://github.com/0xPlaygrounds/rig/blob/681638ff4d5d9dc84b115568947da9396a055a5c/crates/rig-core/src/tool/contextual.rs) | Register typed handlers, validate arguments, inject trusted Run context and enforce side-effect policy |
| Pair requests and results | [`ToolCall` and `ToolResult`](https://github.com/0xPlaygrounds/rig/blob/681638ff4d5d9dc84b115568947da9396a055a5c/crates/rig-core/src/completion/message.rs#L411-L520) | Preserve provider identifiers and order, store receipts, map to durable invocation IDs |

Use one owner-driven loop. A tool implemented with Rig’s `Tool::call` sends a typed request to the owner broker and awaits the recorded result. For runtime registrations, constrain schema and callback origin. Treat declared annotations and footprints as scheduling hints. The owner derives the allowed read and write sets from authenticated state. Keep grants, credentials, run generation and writable root handles out of model-generated arguments. Never let a second autonomous loop issue the same effect.

### Model-facing tools

Define a small vocabulary over the same owner commands used by people. A tool result carries its view, receipt ID and typed outcome. A continuation token can only page the original authorized view.

| Rig tool | Model-supplied arguments | Owner behavior |
| --- | --- | --- |
| `read_file` | File ID, optional range | Resolve in the bound Thread, return source span, digest and observed version |
| `memory_for_file`, `memory_related` | File ID or query, bounded limit | Apply Run scope and return evidence handles |
| `read_discussion`, `thread_history` | Authorized reference, optional cursor | Resolve messages, decisions and original source at the pinned version |
| `message` | Recipient, question, evidence handles | Verify both audiences and append one linked question |
| `spawn_agent` | Profile, subproblem, evidence handles, completion criterion | Validate delegation and create a child with an owner-selected scope and budget |
| `propose_patch` | Read receipts, edits and explanation | Resolve the base from receipts and stage a candidate. No self-approval. |
| `request_review` | Candidate ID and verification references | Route the exact candidate to the permitted approver and suspend dependent work |

A child edit admitted by the broker advances that child’s view. Record the resulting version as an explicit observation before the next model turn. For other Actors’ intervening writes, expose a stale-view signal and require a new read before revising a proposal. Do not mix results from a refreshed view into a manifest that claims a single earlier frontier.

### Protocol surface

Extend the existing v1 JSONL envelope through negotiated capabilities. These method names describe the intended public contract. All mutations require a stable `op_id`. The per-connection `id` correlates a response. Neither is a credential. Use opaque version and pagination tokens on the wire. Keep providers and internal Rust enums out of client payloads.

| Proposed methods | Main inputs | Result or condition |
| --- | --- | --- |
| `actor.list`, `teammate.configure`, `teammate.pause` | Scope, role revision, skill references, tool policy | Visible Actors or a new configuration revision |
| `thread.create`, `thread.fork`, `thread.children` | Roots and seed, or parent and retained version | Thread ID, parent link, initial version, paged children |
| `thread.read`, `thread.history`, `thread.append` | Thread, version, cursor or typed change | Pinned view, evidence page or Delta receipt |
| `worktree.list`, `checkout.prepare`, `checkout.release` | Thread version, Root ID, purpose | Logical manifest or local lease with cleanup status |
| `integration.prepare`, `integration.commit` | Source and target versions, File IDs, then approved candidate ID | Patch, conflicts, preconditions or atomic receipt |
| `memory.for_file`, `memory.related` | File ID or query, view, scope, limit, cursor | Evidence, ranked pairs, coverage and watermark |
| `responsibility.set`, `responsibility.pause` | Goal, trigger, policy, target and expected revision | Schedule and next eligible occurrence |
| `task.create`, `task.delegate`, `task.handoff` | Goal, Actor, parent, view, constraints | Task identity, assignee revision and status |
| `agent.start`, `agent.get`, `agent.events` | Task, view, optional Session and bounded Run policy | Run handle, state, cursor and paged events |
| `agent.steer`, `agent.cancel`, `approval.decide` | Run, generation, instruction or specific decision | Fencing outcome, successor or effect receipt |

`thread.append` accepts only the variants the caller can author directly. Execution facts, integrations, grants and approvals have dedicated owner transitions. Existing `memory.search` continues returning session events. Existing `shared.read` with kind `thread` continues addressing legacy Discussions. A negotiation failure must never redirect a child edit to the default Thread.

**Example request** using abbreviated opaque IDs. The owner resolves the Actor, authorized model profile and scope from the Task.

```json
{
  "v": 1,
  "id": "client-91",
  "method": "agent.start",
  "params": {
    "op_id": "journal-42-run-7",
    "task_id": "task-7",
    "thread_id": "T1",
    "version": "v-child-4",
    "session_id": "session-9",
    "limits": { "max_model_calls": 8, "max_tool_calls": 16 }
  }
}
```

```json
{
  "v": 1,
  "id": "client-91",
  "result": {
    "run_id": "run-12",
    "generation": "g1",
    "status": "queued",
    "event_cursor": "cursor-0"
  }
}
```

Validate that the Session, Task and requested Thread version are compatible. Clients can narrow the budget. Return `permission_denied`, `unknown_version`, `stale_generation`, `idempotency_conflict` or `budget_exceeded` as structured errors with safe recovery guidance. Avoid revealing the existence of inaccessible resources. Support immediate return and continuation by Run ID. An attached client can consume progress through the publication stream and use `agent.events` to recover missed durable events.

### One Run, turn by turn

| Step | Model-visible history | Durable action |
| --- | --- | --- |
| Prepare | Prior authorized history `H` and new prompt `U` | Pin Actor revision, Task, versions, evidence and tool schemas. Record the request manifest and attempt ID. |
| First inference | `H, U` | Rig returns assistant item `A1` requesting `read_file` and `memory_related`. Persist complete calls before dispatch. |
| Reads | `H, U, A1` | Run independent reads against the same view. If the second finishes first, store its receipt immediately. |
| Continue | `H, U, A1, R1, R2` | Assemble both tool results in call order, including any explicit denial. Record the next attempt. |
| Proposal | Prior sequence plus `A2` | `propose_patch` creates a durable draft. The broker returns its ID as `R3`. No target write has occurred. |
| Finish | Prior sequence plus `R3, A3` | Store the final answer and evidence links. Post a scoped summary in the Thread. The review Task remains open. |

Here `R1` and `R2` denote logical results. Encode them using the provider’s required message grouping. With `CompletionRequest::new(last).messages(prefix)`, supply the last message only once. The builder places the prefix before that message. After a tool response, the last message is the tool-result group, never a duplicate of `U`. Preserve the original call identity with `ToolCall::result` and retain provider-required opaque continuation data privately where permitted.

The context manifest records the exact permitted spans, paths and versions supplied, including retrieval ranks and omissions. Reserve space for the response and required call/result pairs before adding optional background. Summaries point to the original IDs. Expose user-visible output, tool inputs after redaction, progress, usage and evidence. Do not rely on access to hidden model reasoning. Keep transient token fragments distinct from durable completed messages. Partial text is inspectable after interruption and cannot trigger a tool.

### Effect policy and recovery

| Effect | Execution rule | Recovery after loss of acknowledgement |
| --- | --- | --- |
| Pinned file, Discussion or Memory read | Parallel within the approved version and quota | Reuse a visible result or repeat at the same version |
| Message, draft or Thread write | Serialize through the owner, validate generation and scope | Look up the durable operation receipt |
| Spawn, handoff or approval | Compare expected task revision and record outcome in one transaction | Return the existing child, transfer or decision |
| Model request | Reserve budget, persist intent, then issue via Rig | Preserve attempt as uncertain if the outcome is unknown. Never claim an unobserved request was free. |
| External write | Require destination-specific authority, approval if needed and a durable outbound intent | Use the provider’s idempotency key or reconcile externally. Otherwise pause for Human confirmation. |

Scope a tool invocation by Run, generation, turn and call identity. Record the argument fingerprint. A reused ID with changed arguments fails. A new model call ID can still describe the same real-world action, so also bind an external write to its approved business operation ID. Record approval, intent and receipt separately. An approval covers only the exact payload and destination until expiry. Denial is a recorded result. Repeated model requests cannot bypass it.

Count every model attempt, including retries, against an explicit model-call budget. Independently bound tool invocations, elapsed time, token usage, concurrent workers and external cost. A final answer requires a reserved call or remaining budget. If exhausted, return `incomplete` as a Task outcome with the available evidence. Never report an incomplete investigation as verified. Use bounded jittered backoff for retryable transport failures, honor provider wait hints, and refuse automatic replay of uncertain external writes. Disconnecting an editor detaches its stream. Cancellation invalidates the generation and records already committed effects.

## Storage and migration

### Current code and proposed changes

For the current Rust crate boundaries, see the [repository guide](../../README.md#repository-guide).
The [workspace](../../crates/workspace/src/thread.rs) builds an isolated Loro checkpoint.
The [store](../../crates/store/src/fork.rs) persists it in the transaction that admits
the dependent Run. The [service](../../crates/service/src/native.rs) dispatches the
worker only after commit. The implementation stages below describe the original plan.

| Existing implementation | Change to make | Invariant to preserve |
| --- | --- | --- |
| [Service](../../crates/service/src/service.rs) initializes the selected ACP command in `start_run` and receives generation-tagged events | Introduce a native coordinator alongside the external route. Move shared policy checks behind one broker. | The writer never waits on model I/O. Late events cannot commit. |
| [Agent](../../crates/agent/src/agent.rs) and [registry](../../crates/agent/src/registry.rs) manage process calls, snapshot reads and drafts | Extract reusable permission, read-before-write and durable result logic from transport callbacks. Keep ACP configuration optional for native profiles. | Existing external agents and proposal reviews still work. |
| [Workspace](../../crates/workspace/src/workspace.rs) holds one `LoroDoc` and uses `at_version`, `local_edit` and `request_with_receipt` | Introduce a Thread catalog, branch-local state handles, scoped version decoder, Delta attribution and batch admission. | Existing insertion identities, historical views, retry receipts and selective undo survive. |
| [Projection](../../crates/workspace/src/projection.rs), [range index](../../crates/workspace/src/annotation.rs) and [context](../../crates/workspace/src/context.rs) resolve attached Discussions | Key caches and context handles by Thread and frontier. Use `AnnotationSpan` for resolved Discussion ranges. | A child cannot borrow a parent’s current spans or parser results. |
| [Semantic index](../../crates/semantic/src/index.rs) and [selection service](../../crates/service/src/selection.rs) compute versioned evidence | Feed Memory from the same projections, including explicit coverage gaps. | Captured-buffer-only scope never expands to Workspace search implicitly. |
| [Store](../../crates/store/src/store.rs) journals Sessions, Runs and FTS5 event search | Add private invocation records and separate Memory projections. Maintain the existing event search response shape. | Private transcripts stay private. |
| [Assignments](../../crates/assignment/src/assignment.rs) separates grants and execution from replicated records | Add scoped grants, Task revisions, leases, schedules, mailbox receipts and multi-file integration intents. | Imported records cannot authorize execution. |
| [Shared owner](../../crates/service/src/shared.rs) and [WebSocket access](../../crates/service/src/websocket.rs) separate owner and guest rights | Derive Actor from connection identity and enforce capabilities on reads, streams, search and effects. | Guests retain only the items and operations explicitly shared. |
| [VS Code](../../extensions/vscode/src/core.ts) and [Neovim](../../lua/teammates/workspace.lua) keep client state and offline journals | Namespace attachments, undo, pending operations and cursors by Workspace, Thread and file incarnation. | Switching branches cannot relabel queued edits. |

### Proposed persistence boundaries

Keep Loro, SQLite and the existing serialized owner. Use separate tables for immutable facts, mutable projections and local execution authority. Suggested names below are a schema design, not a migration to apply manually.

| Relation | Key or constraint | Contents and recovery |
| --- | --- | --- |
| `actors`, `actor_revisions` | Actor ID and unique revision | Stable identity and immutable role revisions. Keep personal credentials out of replicated facts. |
| `thread_roots`, `thread_forks` | Unique child, existing parent and retained fork token | Genesis, ancestry and seed references. No reparenting or cycles. |
| `thread_state`, `thread_views` | Thread ID, then Thread ID with frontier | Mutable latest checkpoint and retained historical views. Validate scope on every decode. |
| `delta_batches`, `delta_origins` | Unique batch, Delta ID and ordinal within batch | Immutable actor, dependencies, native update ranges, patch or blob digest, authoring and integration receipts. |
| `thread_operations` | Unique qualified operation ID and branch-scoped client chain | Fingerprint, receipt and authored version for offline retries. Prevent sequence reuse across clients. |
| `thread_publications` | Monotonic local cursor plus Thread ID and version | Post-commit invalidation and index feed, independent of causal order. |
| `file_thread_edges`, `entity_edges`, `evidence_fts` | Index both `(file, thread)` and `(thread, file)` and edge endpoints | Rebuildable relationships, source evidence, visibility scope and index revision. |
| `responsibilities`, `occurrences`, `task_transitions` | Unique occurrence key and expected Task revision | Durable triggers, reassignment and wake-up conditions. Mutable ready queues derive from these records. |
| `run_bindings`, `model_attempts`, `tool_invocations` | Run ID, generation and per-attempt or per-call key | Pinned profile, input manifest, private provider data, usage and pending calls. |
| `approvals`, `effect_intents`, `effect_receipts`, `outbox` | Unique effect and destination-specific deduplication key | Local authority, payload digest, expiry, reconciliation and delivery outcome. |

Treat native Loro history as authoritative for file contents and shared records. The owner adds immutable attribution records in the same admission path. Derived SQL indexes must be reproducible from retained facts. Keep provider attempts, secrets, unpublished answers, leases and grants local. A shared status update contains an explicit safe projection. A capability to read the final answer must never imply access to all of its inputs.

**Transaction boundary.** The current Store, Assignments and Workspace use separate connections. A transaction started on one cannot commit writes on another. Refactor the new write path to pass one `rusqlite::Transaction` through branch admission, receipts, policy validation and publication. Stage CRDT updates privately until commit. For work that crosses a transaction boundary use a durable intent, stable effect ID and reconciliation receipt. Never hold the transaction while awaiting a network call, disk checkout or Human decision.

### Upgrade sequence

1. **Inventory and back up.** Acquire the existing exclusive owner lock, stop writers and make a consistent SQLite backup including committed WAL state. Record Workspace ID, native frontier, document hashes, cursor samples, outstanding grants and interrupted operations. Test restore before enabling upgrades.
2. **Separate migration counters.** [Initial storage](../../migrations/001_initial.sql) and [ACP migration](../../migrations/006_acp_agents.sql) use `PRAGMA user_version`. [Workspace storage](../../migrations/002_workspace.sql) checks its own schema marker. [Publications](../../migrations/003_shared.sql) refer to a singleton state. Introduce explicit version gates for both stores and fail closed with older writers. Do not edit historical migrations.
3. **Adopt the root.** Create a deterministic default Thread ID from the Workspace identity and a fixed migration namespace. Map the current directory to its first Root ID. Retain all existing Loro bytes, document IDs, version tokens, annotations, replies and source anchors. Accept old tokens only on the default Thread. Expose existing annotations as Discussions. Never merge distinct objects by title or path.
4. **Backfill honestly.** Index historical changes by stable source identity using a migration namespace. Preserve known authors and mark unknown or unverified attribution explicitly. A bulk import with insufficient attribution remains an import record. Never fabricate one Human per native peer or one Delta per keystroke. Preserve legacy Run sources. Leave inherited grants confined to their original scope.
5. **Make branch scope explicit.** Include Thread IDs in the client operation namespace, previous-operation chain, per-document sequence, undo ledger, view token, subscriptions, snapshot bindings, grants, proposals and cache keys. Keep v1 clients on the default Thread. Expose a separate scoped change feed for new clients. Avoid placing child records or counts into legacy feeds.
6. **Verify before activation.** Compare replayed old and new default views at multiple historical versions, including retired files, concurrent rebindings and pending proposals. Rebuild secondary indexes. No trigger may fire during backfill. Enable capabilities separately for reads, forks, native model calls, effects and scheduling.
7. **Rollback.** Disable new dispatch, fence workers, reconcile pending effects and preserve all new history. Before any new writes, restore the verified backup if needed. After new writes, keep a compatible reader and use forward repair or verified lossless export. Restoring only the pre-upgrade backup would discard accepted Deltas.

### Synchronization and editor experience

Both editors provide a Thread tree, fork-at-message, active Worktree label, Discussion view, file history, search results with reasons, teammate activity and an approval inbox. An Actor can follow a teammate, inspect its evidence, interrupt work, or open the exact version behind a finding. Show stale, local-only, pending and integrated states distinctly. A local unsent draft stays local when forking.

Use the existing pinned snapshot and catch-up pattern. The owner publishes committed cursors and minimal identifiers. Fetch authorized details at a specified version. On gaps, acquire a fresh snapshot and replay remaining journal entries against their original branch. An acknowledgement for one mutation does not advance the receive cursor. If access is lost while offline, keep an explicit local recovery copy under the client’s policy and reject remote admission.

Bound transport by the existing [protocol limits](../../crates/protocol/src/protocol.rs). Keep the 1 MiB document limit and 8 MiB frame ceiling for the first release. Page history, evidence and diffs. For a larger branch transfer, use a checksummed manifest and bounded resumable chunks, validate the full causal closure in staging and publish only after verification. Until this exists, reject oversized transfers explicitly. Server-side branch storage must not depend on fitting the entire history in a single JSONL response.

## Delivery plan

Build a narrow working path first. The first demonstration ends when a Human can ask a native Rig-backed teammate to explain an earlier edit, inspect a proposed alternative in a child Thread and approve it from the other editor. Delay autonomous scheduling until the same workflow survives interruption and duplicate delivery.

| Order | Changes to land together | Acceptance gate |
| --- | --- | --- |
| 0. Baseline and dependency spike | Lock down current v1 fixtures. Verify the pinned Rig release with a loopback model and one typed tool. Test Loro fork isolation and measure history growth. | No ACP subprocess or provider key required for the fixture. Existing server and client suites remain green. |
| 1. Actor and Delta attribution | Add identity resolution, default Thread, schema gates, durable origin links and historical reader. | Reopen an upgraded database twice. Old IDs and evidence resolve. New Human writes from two editors carry one Actor and distinct journal scopes. |
| 2. Thread tree and Worktrees | Fork at retained versions, branch-scoped state, subscriptions, offline edits and read-only inherited history. | A three-level tree survives restart. Parent, siblings and children advance independently. Reordered same-branch operations converge. |
| 3. Memory without embeddings | Add exact maps, reverse associations, FTS5, symbol expansion, source citations and index replay. | From an old name and a fresh path reach the same File ID. A same-path replacement stays distinct. Restricted edges never appear. |
| 4. Native teammate | Introduce Actor profiles, `agent.start`, the Rig model boundary, typed reads, activity events, cancellation and drafts. | A deterministic provider requests two reads and a draft. The owner records all receipts and stops a late write after cancellation. |
| 5. Review and integration | Add candidate preview, three-way merge, stale approval fencing, verification and both editor surfaces. | Complete the opening walkthrough through recall, including rename, conflict, review and restart. |
| 6. Multi-Actor coordination | Add peer messaging, scoped Subagents, handoff, waiting, bounded parallel work and a shared review inbox. | Two peers reply in parallel. A child reports a patch. Parent integration remains explicit. A revoked child cannot publish. |
| 7. Recurring work | Add templates, schedule activation, monitored events, missed-run behavior, notifications and feedback revisions. | Restart across a scheduled occurrence, produce one Task, handle denial and apply an approved correction on the next run. |
| 8. Scale and connectors | Evaluate vector retrieval, checkpoint sharing, chunked replication, channel bridges and isolated execution. | Ship each feature only after retrieval, isolation, recovery and resource measurements justify it. |

### Verification matrix

| Suite | Cases to add | Required observation |
| --- | --- | --- |
| [Workspace tests](../../crates/workspace/src/workspace.rs) and [hardening](../../crates/workspace/src/thread.rs) | Random causal histories, duplicate deliveries, Unicode boundaries, undo, concurrent rename, rename versus retirement, fork and revert | Equal native operation sets yield equal visible states. Every earlier authorized view still opens. |
| [Upgrade](../../tests/upgrade.py) and [workspace](../../tests/workspace.py) | Legacy imports with unknown authors, process kill before and after commit, duplicate operation with changed body | Stable provenance, one receipt per intent, zero dispatch during replay |
| [Shared server](../../tests/shared.py) and [protocol](../../tests/protocol.py) | Two clients, stale connection, concurrent branch switch, offline journals and invalidation gaps | No cross-branch writes, duplicate edits or lost acknowledged changes |
| New native Run fixtures | Stream fragmentation, malformed arguments, reversed tool completion order, retry budget, interrupted model call, reused ID, cancellation during approval | Valid call/result pairs, bounded retries, explicit ambiguity and no late effect |
| New Memory fixtures | Same identifier in multiple roots, missing parser, renamed symbol, stale LSP, rejected fork, access revocation and delayed index | Explainable ranked evidence or explicit uncertainty. Zero unauthorized snippets, counts or graph paths. |
| New scheduling fixtures | Fake clock, duplicate event, cyclic delegation, lease loss, crash after external dispatch and resume after denial | At most one admitted occurrence per key. Irreversible uncertain outcomes require reconciliation. |
| [Cross-editor tests](../../tests/cross.lua) and [Neovim recovery](../../tests/neovim_offline.lua) | Comment in VS Code, fork in Neovim, approve in VS Code, reconnect and inspect authorship | Both clients agree on text, branch, author, source version and decision. |

Measure p50 and p95 for admission, file lookup, entity search, fork, materialization and restart. Record peak RAM, checkpoint bytes per edit, index lag, model calls, tool latency, cost per completed Task and approval wait. Break results down by history depth, file count and concurrent Actors. Use repeated independent runs and report uncertainty alongside the hardware, fixture and revision.

For Memory, create a reviewed query set of known File–Thread–Delta triples. Include paraphrases without shared keywords, ambiguous names, hard negatives and renamed files. Compare lexical-only, lexical plus graph, and hybrid retrieval on the same queries. Track Recall@5, reciprocal rank, citation correctness and unauthorized disclosures. Require exact lookup correctness and zero permission leaks. Enable embeddings only after measured improvement justifies their latency, cost and data exposure.

### Decisions to revisit with evidence

| Decision for the first implementation | When to reconsider |
| --- | --- |
| One owner and a Loro document per active Thread | Fork and recovery measurements show unacceptable duplication or a requirement for independent offline owners emerges. |
| One active file binding with multiple authorized related Threads | Usage shows a need for multiple simultaneous active views in one editor. Scope maps per pane before changing identity. |
| Whole candidate approval and one integration per child | Real review workflows need partial integration. Add per-file bases and duplicate-hunk detection first. |
| Existing registered files first, multi-root catalog from the start | Both editors can preview additional roots, exclusion rules and checkout collisions safely. |
| Native model calls and bounded tools first | A particular workflow requires browser or desktop effects and has a tested isolation boundary. |

## References

These sources describe product behavior and library contracts. The Teammates schema, authorization model, naming, ranking algorithm, protocol and roadmap are design choices. No claim is made about Perplexity’s private service topology or database implementation.

- [Perplexity Teammates](https://www.perplexity.ai/teammates) and [product overview](https://www.perplexity.ai/en-GB/hub/products/teammates) — ongoing ownership and monitoring.
- [Ongoing work](https://www.perplexity.ai/en-GB/hub/blog/teammates-are-agents-for-complex-ongoing-work), [multiplayer projects](https://www.perplexity.ai/en-GB/hub/blog/multiplayer-teammates) and [prebuilt roles](https://www.perplexity.ai/en-GB/hub/blog/pre-built-teammates-get-work-started-faster) — handoffs, shared deliverables, feedback, role setup, schedules and oversight.
- [Perplexity Agent API](https://docs.perplexity.ai/docs/agent-api/quickstart) and [run configuration](https://docs.perplexity.ai/docs/agent-api/building-agents/define-the-run) — public execution controls. Teammates counts attempts explicitly and does not promise wire compatibility.
- [DeltaDB](https://delta.dev/deltadb), [Worktrees](https://delta.dev/docs/concepts/worktrees), [Threads](https://delta.dev/docs/agents/threads), [Subagents](https://delta.dev/docs/agents/subagents) and [Review and sync](https://delta.dev/docs/agents/review-and-sync) — attributed change history, separate logical Worktrees and physical checkouts, branching, isolation and explicit integration.
- [Zed windows and projects](https://zed.dev/docs/windows-and-projects) — directory roots and the distinction between an editor view and project contents.
- [Rig](https://github.com/0xPlaygrounds/rig) and [the inspected release source](https://github.com/0xPlaygrounds/rig/tree/681638ff4d5d9dc84b115568947da9396a055a5c) — library primitives for calling models and implementing tools.
- [Loro 1.20.0 source](https://docs.rs/crate/loro/1.20.0/source/src/lib.rs), [Current Teammates context design](selection-context.md), [shared server](../shared-server.md) and [historical architecture proposal](architecture.md) — implementation baseline and earlier alternatives. The historical proposal predates the current ACP registry.
