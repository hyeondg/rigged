# A Neovim agent workspace with durable causal history

Architecture specification · 13 December 2026

This historical design predates the [ACP agent registry](../../README.md#agent-review). Its Rig runtime discussion is superseded. See the repository README for the implemented first milestone; the schema in this directory is a design reference, while runtime migrations live in `migrations/`.

## 1. Objective and selected scope

Build a Neovim plugin that can execute coding tasks, preserve the context behind changes, and retrieve earlier work with evidence. The principal object is a **programming session**: a conversation, one or more workspace timelines, executable agent runs, and the observations that connect them.

The proposed first release has a Lua editor frontend, a Rust sidecar, a local SQLite history store, immutable content snapshots, and a Rig runtime adapter. The design supports independent local operation. Integration with the actual Delta application is optional.

This document and the accompanying schema are a design and reference model. They are not a running plugin, a tested Rig integration, or an implementation of DeltaDB's CRDT algorithms.

The central invariant is:

> An agent action identifies its originating run, the observations supplied to that run, its proposed effect, and the result actually observed after execution.

This leads to four different records: **what was observed, what was proposed, what was applied, and what was verified**. These records must not collapse into a single assistant message.

## 2. Evidence and dependency baseline

### DeltaDB

Delta's engineering account describes CRDT state in SQLite, a causal DAG, frontier-based versions, and timelines that fork from a frontier. Historical reconstruction uses cached snapshots and structurally shared B+ trees. This is a documented implementation account, not an independent audit of a public DeltaDB codebase. [D1]

Its public integration surface includes a coding-agent CLI contract. The guide currently documents contract version 8 and directs integrations to use the CLI rather than access internal database tables. The CLI depends on the Delta application and an account. [D2, D3]

The architectural lesson adopted here is to retain the relationship between conversation and code versions. The first implementation uses snapshots and optimistic edit validation; it does not reproduce DeltaDB's convergent text representation.

### Rig

Concrete source observations in this specification refer to commit `c34234eca87bf4bb30b3c8b1c49749148c59c896`, whose workspace manifest declares `0.48.0-rc.1`. This is a research baseline, not a recommendation to ship an untested release candidate. [R1]

At that revision, `AgentRun` is a serializable state machine with model, tool, and completion steps. Its checkpoint envelope uses `RUN_FORMAT = 7`; pending tool calls are answered through typed answers. Website examples describe a different format and API, so implementation must follow the chosen pinned release. [R2, R3]

Rig also has a complete executable with persistent JSONL control and incremental session persistence. That is a credible frontend prototype or reusable harness. Its current ACP adapter uses Rig's own filesystem tools; an editor integration still needs an explicit bridge to unsaved buffers. [R7–R9]

### Neovim and SQLite

The design relies on documented Lua buffer notifications, editor APIs, asynchronous process communication, and SQLite transactions. Neovim's online help tracks development; select and test a minimum supported release before implementation. SQLite WAL permits concurrent readers with one writer, and its database should remain on a local filesystem. [N1–N5, S1]

## 3. Process boundaries and ownership

```mermaid
flowchart TD
    UI["Neovim UI"] --> Broker["Lua buffer broker"]
    UI <--> Protocol["Versioned local protocol"]
    Broker <--> Protocol
    Protocol <--> Service["Rust workspace service"]
    Service --> Runtime["Rig runtime adapter"]
    Service --> History["SQLite history and snapshots"]
    Service --> Workers["Command workspaces"]
    History --> Search["Derived search indexes"]
    History --> Outbox["Optional Delta export"]
    Runtime --> Models["Model providers"]
```

| Component | Owns | Main rule |
| --- | --- | --- |
| Lua frontend | Commands, transcript, tool activity, diffs, selection and diagnostics | UI remains responsive during model and tool activity |
| Lua buffer broker | Live Neovim buffer reads and mutations | Validate and apply a proposal in one editor callback |
| Rust workspace service | Run supervision, version capture, scheduling, storage transactions | Serialize mutations for each controlled workspace |
| Rig adapter | Model/tool protocol and structured conversation projection | Preserve structured content and the selected runtime version |
| History store | Immutable facts, snapshots, effect records, checkpoints | Durable application schema remains independent of Rig's internal format |
| Command workspace | Materialized files for builds and shell tools | Record the exact snapshot supplied to the command |
| Search layer | Lexical and semantic indexes over selected evidence | Indexes can be rebuilt from authoritative records |

Use one service owner for each live workspace. A second Neovim instance editing the same filesystem location must attach to that owner or enter an explicitly unsupported/read-only mode in the first release. Two independent sidecars with unrelated edit policies would invalidate the ownership model.

Within Rust, use an actor-like workspace task with a bounded command queue. The task owns mutable run and workspace state; handles send messages and receive replies. Network requests and command processes execute outside the owner task and return tagged results. Do not hold the workspace state lock while awaiting a provider response or user decision.

The serialization boundary is per workspace, not one global lock for every project. Immutable reads and work in isolated workspaces can proceed concurrently.

## 4. Three distinct histories

### 4.1 Execution history

Execution history records requests, model attempts, tool calls, decisions, cancellation, and observed outcomes. A failed run still has execution history. An interrupted command may have an unknown outcome.

### 4.2 Workspace history

Workspace history records versioned content and path mappings. It includes captured unsaved buffer text. A workspace snapshot is a durable description of the code available for a particular operation, whether or not that text has a Git commit.

### 4.3 Memory projections

Memory projections contain selected decisions, observations, summaries, code excerpts, and searchable metadata. They reference execution and workspace evidence. A summary is a derived assertion, with source references and applicability conditions; it is not an authoritative replacement for the original events.

Use a single durable database for the local model while retaining these distinct semantics. A transcript is one projection of the records. It cannot serve as the complete execution journal.

## 5. Core identities and Rust data structures

These are **proposed application types**. They are not claims about Delta's or Rig's public APIs. UUIDs and hashes below are opaque wrapper types, and serialized counters use decimal strings at the Lua/JSON boundary.

```rust
struct EventKey {
    producer: ProducerId, // fresh identity for a producer incarnation
    sequence: u64,       // never reused for different content
}

struct EventEnvelope {
    id: EventId,
    key: EventKey,
    project: ProjectId,
    session: Option<SessionId>,
    actor: ActorId,              // author is distinct from producer
    parents: Vec<EventId>,      // explicit causal dependencies
    schema_version: u32,
    payload: BlobHash,
}

struct Frontier(Vec<EventId>); // minimal, pairwise non-ancestral tips

struct WorkspaceSnapshot {
    id: SnapshotId,
    workspace: WorkspaceId,
    capture_event: EventId,
    frontier: Frontier,
    manifest: BlobHash,
    git_base: Option<GitObjectId>,
}

struct FileVersion {
    document: DocumentId,       // survives a known rename
    content: BlobHash,
    text_format: TextFormat,    // encoding, EOL, final newline
}

struct ManifestEntry {
    path: RelativePath,
    version: FileVersion,
    kind: EntryKind,            // regular file or symbolic-link target
    executable: bool,
}

enum EntryKind { Regular, Symlink }
```

Separate `ProjectId` from `WorkspaceId`. A project identifies the logical repository; different workspaces may contain different branches or snapshots of it. A Git worktree path is one physical implementation of a workspace, not the project's identity.

Separate `SessionId` from `RunId`. A session can contain many user turns, retries, forks, and child agents. A run is one controlled execution attempt with its own cancellation state and checkpoints.

Separate `ActorId` from `ProducerId`. The actor is the attributed human, agent, or tool. The producer is the component emitting a durable record. An editor notification without an instrumented origin should be attributed to `editor/unknown`: formatters and other plugins can also modify text.

### Context must identify the actual material sent

```rust
struct ContextManifest {
    request: ModelRequestId,
    workspace: SnapshotId,
    messages: Vec<MessageRevisionId>,
    observations: Vec<ObservationRef>,
    tool_schema: BlobHash,
    instructions: BlobHash,
    logical_request: BlobHash,
    provider_model: ModelIdentity,
    preparation_version: String,
}

enum ObservationRef {
    FileSlice {
        document: DocumentId,
        version: BlobHash,
        byte_range: ByteRange,
        supplied_text: BlobHash,
    },
    ToolResult { invocation: InvocationId, supplied_text: BlobHash },
    Memory { item: MemoryId, revision: BlobHash },
    Diagnostic { document: DocumentId, version: BlobHash, data: BlobHash },
}
```

A broad workspace snapshot is insufficient to explain what the model saw. Record selected ranges, truncation, summarization, and transformations. The provider-neutral request is authoritative for intended input; store a redacted provider request body as an additional record where the transport makes it observable. Do not claim a logical request is necessarily byte-identical to the provider wire request.

### Edit proposals are versioned operations

```rust
struct BufferLease {
    editor_instance: EditorInstanceId,
    buffer_number: u32,
    attachment_generation: u64,
    changedtick: u64,
}

struct EditProposal {
    id: ProposalId,
    invocation: InvocationId,
    base_snapshot: SnapshotId,
    files: Vec<ProposedFileEdit>,
}

struct ProposedFileEdit {
    document: DocumentId,
    expected_before: BlobHash,
    proposed_after: BlobHash,
    lease: Option<BufferLease>,
    edits: Vec<ByteRangeEdit>,
}

enum ApplyOutcome {
    Applied { observed_after: BlobHash, event: EventId },
    StaleRevision { current: BlobHash },
    Rejected { reason: String },
    Failed { detail: String },
    OutcomeUnknown,
}
```

The content hash is a durable content identity. `BufferLease` identifies one editor observation and becomes invalid on reload, detach, or reattachment. A local change counter cannot substitute for a durable version.

Use an internal validated type to distinguish a received proposal from one admitted by the broker. This prevents accidental misuse inside the service. Validation must still happen again when applying to a live editor: Rust types cannot prevent another process or the user from changing external state.

## 6. Causality is explicit metadata

Maintain three relations:

| Relation | Representation | Meaning |
| --- | --- | --- |
| Recorded before | SQLite local insertion order | The store received one record first |
| Causally depends on | Parent edges and their transitive closure | A later operation builds on earlier state |
| Supplied to a model | Context manifest references | Particular content was included in a request |

These relations are different. A provider response received after a human edit does not imply that the provider saw that edit. An event's presence among causal ancestors also does not prove its text was included in a model context.

For example, a model reads snapshot `S0`; while it is generating, the user produces `H1`; the model returns proposal `A1`, still based on `S0`. `H1` and `A1` are concurrent with respect to their workspace inputs. The proposal must not be relabeled as based on `H1` merely because it arrived later. A broker operation that examines both can create an integration event depending on both.

```mermaid
flowchart TD
    S["Captured snapshot S0"] --> H["Human or editor change H1"]
    S --> Q["Recorded model request"]
    Q --> A["Proposal A1 based on S0"]
    H --> V["Validate or rebase"]
    A --> V
    V --> R["Recorded integration result"]
```

A frontier is a compact set of tips naming a causal closure. Reducing a frontier removes tips that are ancestors of other tips. Do not use wall-clock timestamps to determine this relation. Content hashes identify equal bytes; identical bytes do not imply identical histories.

The reference schema supports immutable events and explicit parents. It does not make arbitrary events commute. A DAG with timestamps and text patches is not, by itself, a text CRDT. The first release rejects stale edits or creates a separately reviewed three-way merge. Full replicated editing requires defined operation semantics, stable text identities or equivalent translation, duplicate delivery handling, and convergence tests.

## 7. Snapshot capture and storage

### 7.1 Capture boundary

For a loaded document, capture its buffer text and lease together. For a document without a buffer, capture the selected workspace bytes. Persist the snapshot before providing its content to an agent operation.

A multi-file snapshot assembled from mutable disk files is not automatically an instantaneous filesystem snapshot. Define the capture procedure: serialize plugin-controlled writes, capture relevant editor buffers, read disk inputs, and revalidate their identities. If arbitrary external writers remain active, record that the manifest is a collected observation or materialize and verify a controlled workspace before claiming a consistent build input.

In the first version, support UTF-8 text explicitly. Represent line endings, final newline, executable mode, and known path identity separately. Distinguish normalized editor text hashes from on-disk byte hashes. File renames change manifest paths while preserving known document identity. Binary files are opaque blobs until dedicated edit semantics are implemented. A symlink's content is its target bytes, captured and materialized without following it as a regular file. Submodules/gitlink entries require a separate materialization policy; reject unsupported entries explicitly in the first release rather than silently changing the represented workspace.

### 7.2 Persistence layout

Use SQLite transactions for domain records, current projections, run checkpoints, and durable outbox entries. Store immutable blob bytes in the database initially, keyed by an application-verified content hash. This keeps initial persistence within one transaction domain. Move large blobs to external storage only after defining write-before-reference, garbage collection, and crash recovery.

The companion `schema.sql` is the executable reference schema. It includes comments specifying obligations that require host logic. In particular, content hashing, correct causal parent selection, sealed manifests, request construction, and editor-side compare-and-apply are not supplied by SQLite alone.

The first implementation can use whole-file content deduplication and serialized manifests. This is easier to verify than immediately implementing persistent trees. Its cost is explicit: each changed file may require a complete new content blob. Chunked text and structurally shared trees are later optimizations when measured workloads justify them.

Capture editor notifications with monotonic producer sequence numbers. If capturing all text mutations, copy changed text immediately and enqueue observations; microbatch durable commits without silently dropping history. The UI can distinguish observed changes from durably acknowledged changes. Indexing and display updates may be coalesced independently.

### 7.3 Mutable projections use compare-and-swap

Session heads, run checkpoints, and current proposal status are projections, while the events recording their changes are immutable. Update a projection only if its stored generation equals the expected generation, and append the corresponding event in the same transaction. An update affecting zero rows is a conflict requiring reload or reconciliation.

This protects the database projection. It does not extend an ACID transaction into Neovim or a shell process.

## 8. Integrating Rig without surrendering history ownership

### 8.1 Available approaches

| Approach | Appropriate purpose | Additional application work |
| --- | --- | --- |
| Drive `rig --json` | Rapidly validate the Neovim interaction model | Bridge live buffers and reconcile stock tool writes |
| Extend the Rig harness | Reuse its sessions and execution lifecycle | Add editor-aware tools and provenance integration |
| Drive `AgentRun` in a dedicated service | Own storage, edit protocol, and recovery semantics directly | Implement request preparation, streaming, effect supervision, and checkpoints |

The architecture here selects a dedicated service using `AgentRun` because control over versioned observations and durable application state is a principal requirement. A harness extension remains a sensible implementation alternative. Keep the local protocol and storage contracts independent of that choice.

Driving `AgentRun` manually does not automatically execute an `AgentRunner`'s hooks. The host driver must apply its own request preparation and policy. Avoid invoking both a separate automatic conversation store and the application transcript projection as independent authorities.

The pinned source's automatic agent memory persists completed runs with an optimistic append; failed or cancelled runs do not use that path to save partial activity. Consequently, application effects and partial execution need their own records. This differs from the complete Rig executable's richer session journaling. [R4, R8]

### 8.2 History evolution

Let `H` be the prior conversation, `U` the new user prompt, `A1` an assistant message containing tool calls, `T1` the corresponding tool-result message, and `A2` the final assistant answer.

| Stage | Prior history | This run's committed messages | Pending state |
| --- | --- | --- | --- |
| Created | `H` | `[U]` | Model request |
| Tool calls accepted | `H` | `[U, A1]` | Tool batch |
| Some calls answered | `H` | `[U, A1]` | Partial answers in batch |
| All calls answered | `H` | `[U, A1, T1]` | Next model request |
| Complete | `H` | `[U, A1, T1, A2]` | Final response |

At the inspected revision, the prior history and the run's committed log are distinct. The complete tool batch projects results in call order. Preserve this structure and append the completed suffix once; do not concatenate already persisted messages a second time. [R5, R6]

Record tool outcomes when they occur even before the batch becomes a committed conversation message. The execution journal can therefore explain a partially completed batch that the conversation projection does not yet contain.

### 8.3 Driver lifecycle

1. Persist the user request, chosen session branch, and captured workspace snapshot.
2. Select conversation messages and retrieved evidence, producing a context manifest.
3. Create or restore the Rig state machine with an explicitly tagged checkpoint format.
4. Before a model call, persist the prepared request and a unique transport attempt ID.
5. Stream temporary UI updates; preserve finalized structured model content and supported provider metadata.
6. Feed the model result to Rig, then persist its resulting state and pending tool invocations.
7. Dispatch each tool through the workspace broker under the current run generation.
8. Persist each observed result and updated checkpoint together when possible.
9. Continue until completion, cancellation, an explicit pause, or failure.
10. Index completed evidence and present the result with links to changes and verification.

Preserve exposed reasoning blocks and provider-required opaque fields where applicable. Do not infer hidden reasoning, and do not reduce the durable conversation to the displayed final string. Authentication material remains outside ordinary history records.

## 9. Neovim integration and the edit protocol

### 9.1 Relevant API behavior

Buffer attachments provide line/byte notifications; reload and detach require their own handling. Partial-line edits use `nvim_buf_set_text`, whose positions use byte columns. Extmarks are useful display anchors but cannot validate a proposal's original text. Buffer update callbacks run under `textlock`, so mutation must be scheduled elsewhere. [N1]

`changedtick` is a local change token, including changes other than new text. Pair it with editor identity, attachment generation, and content identity. [N2]

### 9.2 Narrow transport

Use JSONL over a child process's stdin/stdout for the first adapter. Keep diagnostics on stderr. Implement framing across partial reads; a process callback need not correspond to one complete protocol record. Use asynchronous process APIs rather than waiting inside a UI command. [N3, N4]

Example application envelope:

```json
{
  "protocol_version": 1,
  "request_id": "request-uuid",
  "workspace_id": "workspace-uuid",
  "run_id": "run-uuid",
  "run_generation": "4",
  "method": "patch.apply",
  "params": {
    "proposal_id": "proposal-uuid",
    "expected_before": "sha256:...",
    "editor_instance": "editor-uuid",
    "attachment_generation": "3",
    "changedtick": "281"
  }
}
```

Specify handshake capabilities, monotonic event cursors, request deduplication, and maximum frame sizes. Large content can be transferred by content reference or bounded chunks. Reconnect using a committed event cursor, then reconcile open buffer leases.

Core methods can be `session.open`, `session.resume`, `run.start`, `run.cancel`, `buffer.snapshot`, `buffer.changed`, `proposal.review`, `patch.apply`, `memory.search`, and `history.lookup`. Names here are proposed, not upstream protocol names.

### 9.3 Validate and apply

1. The Rust service persists the proposal, base snapshot, and before/after content.
2. The UI displays the proposed diff; configured policy or a user decision authorizes that specific proposal version.
3. The service sends an apply request with the run generation and buffer lease.
4. In one non-yielding Lua callback, verify that the run is still admitted, the correct document is loaded and modifiable, the attachment generation and tick match, the content matches, and every range is valid.
5. Apply non-overlapping edits in descending position order and observe the resulting content.
6. Return a result carrying the proposal ID, mutation ID, new lease, and content identity.
7. Persist the application event and resulting snapshot.

Do not perform validation in one request and application in a later request. The user could type between them. This editor critical section is still not a crash-atomic transaction. For multiple files, preflight the set and record individual outcomes. A failure after the first file can leave a partial application.

Keep agent changes in a predictable undo unit without absorbing the user's preceding edit. Undo creates a new observation in the history; it does not delete the original application event. [N5]

On a stale revision, preserve the proposal and return a typed conflict to the run. A later implementation may compute a three-way merge from base, proposal, and current content. The merged patch becomes a new proposal with its own review and preconditions.

### 9.4 Capture origin without suppressing updates

Install the buffer attachment, assign its generation, capture the initial text/tick, and publish the observation-stream baseline in one non-yielding Lua operation. The Rust service establishes that baseline before consuming later sequenced observations. A reload or reconnect starts a new baseline epoch. If an interval was unobserved, record the gap and a fresh snapshot instead of inventing continuous edit history.

Set an in-process mutation ID while applying an admitted agent patch. Associate emitted buffer notifications with that mutation. Continue consuming those notifications: suppressing them would make the service's mirror diverge from the editor.

Tree-sitter results and LSP diagnostics are observations tied to a document revision. Use only results whose version is known to match the relevant snapshot, or display their uncertainty. Convert position encodings explicitly at the boundary.

## 10. Commands, tests, and multiple agents

A model may read unsaved text while a compiler reads only disk. To avoid attributing a test result to the wrong code, materialize the selected workspace snapshot, including dirty-buffer overlays, into an isolated command workspace before running tests.

Capture command arguments, working directory, relevant environment identity, input snapshot, exit status, output references, and observed file changes. A successful test result applies to that tested snapshot. If later integration changes its contents, verification must be evaluated again.

Git worktrees provide separate working directories while retaining shared repository state. Treat them as a convenient materialization mechanism, not as a process or network sandbox. [G1]

For the first release, allow read-only analysis against immutable snapshots in parallel. Give a modifying worker an independent workspace. Integrate its changes through the same edit broker used by the primary agent. Repository refs, credentials, network services, and build caches may still be shared resources and need explicit coordination when used.

Represent child work as a new run and optional timeline rooted at a recorded snapshot. A parent receiving a child result sees a versioned result with its evidence; it does not silently inherit all of the child's internal transcript. Integrating patches and integrating conversation context are separate operations.

## 11. Durable effects, cancellation, and recovery

```rust
struct InvocationIdentity {
    invocation: InvocationId,       // stable logical operation
    run: RunId,
    model_request: ModelRequestId,
    call_position: u32,
    provider_call_id: Option<String>,
}

enum EffectState {
    Prepared,
    WaitingForDecision,
    Started,
    Succeeded,
    Failed,
    CancelledBeforeStart,
    OutcomeUnknown,
}

struct RunLease {
    run: RunId,
    generation: u64,                // fences replaced/cancelled work
}
```

The provider's tool-call ID is not the application's only primary key. Retain request identity and call position, plus a host-generated invocation ID. Retries have separate attempt IDs while retaining the stable logical operation identity.

Persist intent before an effect can start. After the effect returns, persist the result and advanced checkpoint. A crash between those operations remains possible; represent it explicitly.

| Recovery evidence | Allowed conclusion |
| --- | --- |
| Durable success result exists | Reuse that result when reconstructing the run |
| Live content matches proposed after-image | Desired postcondition is currently observed; authorship may remain uncertain |
| Live content matches before-image | Effect is not visible in current content; revalidate before considering a retry |
| Content matches neither image | Reconcile the divergence |
| External command began, no outcome was stored | Outcome is unknown unless the external system provides a durable receipt |

Do not promise exactly-once shell effects. A cancelled stream does not roll back an earlier filesystem change or network request.

Cancellation is a durable command: increment the run generation, refuse subsequent admission under the old generation, cancel transport tasks, stop owned subprocesses where possible, and record partial results. Send the new generation to the Lua broker, which records and acknowledges the fence. Cancellation becomes effective for new editor admissions at that acknowledged broker boundary; a database update alone does not fence a queued request in another process. An apply already admitted before that boundary may complete and remains recorded. If the editor is unavailable, retain a pending fence and require it during reconnect. A late response from an obsolete model attempt must not schedule new tools.

Recovering a transcript is deterministic projection over recorded events. Rerunning a model or shell command is a new execution and may produce a different result. Use these terms distinctly in the UI.

## 12. Searchable project memory

Begin with a lexical index over useful documents and add vector retrieval when required. SQLite FTS5 is a suitable embedded lexical mechanism. [S2]

```rust
struct MemoryItem {
    id: MemoryId,
    project: ProjectId,
    kind: MemoryKind,
    content: BlobHash,
    evidence: Vec<EventId>,
    scope: Applicability,
    asserted_by: ActorId,
    supersedes: Option<MemoryId>,
}

struct Applicability {
    source_snapshot: SnapshotId,
    relevant_files: Vec<(DocumentId, BlobHash)>,
    branch_scope: Option<TimelineId>,
    status: EvidenceStatus, // proposed, observed, verified, superseded
}

struct EmbeddingKey {
    memory: MemoryId,
    content_hash: BlobHash,
    model: EmbeddingModelId,
    dimensions: u32,
    chunker_version: String,
}
```

Useful memory units include design decisions, identified invariants, unsuccessful approaches, dependency constraints, test findings, and code-linked explanations. An unsupported model claim remains a proposed assertion. Verification refers to concrete evidence such as a test result or reviewed change.

Retrieval procedure:

1. Filter by project, access scope, and relevant timeline.
2. Retrieve lexical candidates and, when available, semantic candidates.
3. Resolve candidate evidence and compare file dependencies with the current snapshot.
4. Separate current evidence from historical or superseded evidence.
5. Rank and diversify the remaining candidates.
6. Supply bounded excerpts with source identifiers and applicability labels.
7. Record the chosen excerpts in the model request's context manifest.

An embedding is a derived index entry. It does not encode authoritative causality or decide whether two edits can be combined. Version the embedding model and chunking strategy so that changing either invalidates the appropriate index entries without rewriting history.

A useful first query is: “Why does this function use a mutex?” The answer should return the decision, the relevant code version, the tool or review that produced it, and whether the explanation still applies after subsequent edits.

## 13. Optional Delta integration

Expose Delta as an explicitly selected integration rather than an implicit requirement for local sessions. Keep local execution recovery independent of successful remote export.

The adapter owns a durable outbox, stable session mapping, retry receipts, and conversion of local records into the selected CLI contract. It also supervises any mount/watch lifecycle. Recording a diff and executing an edit remain separate operations. The official guide describes these as recording operations, not a remote tool executor. [D2]

Define file authority when enabling synchronization. Either Delta manages the materialized files and the editor reconciles against that representation, or the local workspace remains authoritative and an explicit export workflow transfers state. Two independent synchronization engines must not both overwrite a dirty buffer.

Private visibility is an access setting, not a claim that no remote storage exists. Delta's documented setup involves its application and service infrastructure. Keep independent local operation a separate product mode. [D3]

The CLI route is verified. A redistributable standalone DeltaDB Rust SDK and its licensing terms were not established in this investigation; internal type names in engineering articles should not be assumed to be a public integration API.

## 14. Extension to replicated state

If independent clients must edit offline and later merge, introduce a replicated data model deliberately. The following is a proposed decomposition, not a description of Delta's internal schema.

| State | Candidate replicated representation | Additional semantic decision |
| --- | --- | --- |
| Immutable historical events | Set union keyed by stable event identity | Reject identity reuse with different payloads; validate dependencies |
| Timeline tips | Explicit frontier updates or a register preserving concurrent values | Preserve competing branch heads until an integration decision |
| Document text | Sequence CRDT or an equivalent version-aware text algorithm | Translate old coordinates and deterministically resolve concurrent insertions |
| File namespace | Observed-remove map from paths to document identities | Specify concurrent rename, create, delete, and name-collision behavior |
| Discussion annotations | Versioned records with stable document anchors | Preserve edits to comments and applicability after code changes |
| External-effect admission | Fenced ownership with explicit coordination | Prevent two replicas from executing the same external action |

History replication and effect execution need different guarantees. Replicating a tool-intent event to two machines must not authorize both machines to execute it. A local integer generation only fences one owner; a distributed owner requires a real authority or coordination protocol whose tokens all effect brokers enforce.

When integrating concurrent changes, text convergence establishes that replicas eventually agree on bytes. It does not establish that the combined program is correct. Record semantic verification against the integrated snapshot independently of the merge operation.

Preserve current application event identities when adopting a CRDT implementation. The storage adapter can change the document representation while retained context manifests and effect evidence continue to explain prior work.

## 15. Implementation modules and milestones

| Area | Proposed module | Main responsibility |
| --- | --- | --- |
| Neovim | `lua/agent_workspace/init.lua` | Setup and user commands |
| Neovim | `lua/agent_workspace/transport.lua` | Framing, requests, reconnect |
| Neovim | `lua/agent_workspace/buffers.lua` | Attachments, captures, leases |
| Neovim | `lua/agent_workspace/patches.lua` | Diff review, compare-and-apply |
| Neovim | `lua/agent_workspace/ui.lua` | Sessions, tools, evidence links |
| Rust | `protocol` | Versioned application messages |
| Rust | `workspace` | Snapshot capture and mutation ownership |
| Rust | `history` | Events, graph, blobs, projections |
| Rust | `runtime` | Rig adapter and run supervision |
| Rust | `tools` | Reads, search, proposals, command workspaces |
| Rust | `memory` | Evidence extraction and retrieval |
| Rust | `delta` | Optional adapter and outbox |

### Milestone 1: one complete local task

Support a prompt, captured dirty buffer, model call, tool-mediated patch proposal, review/application, and session reopen. Persist failed and cancelled attempts. Provide a clear diff and provenance lookup for an applied edit.

### Milestone 2: reliable verification and retrieval

Materialize snapshot-based command workspaces, associate test results with input versions, add lexical memory search, and implement interrupted-effect reconciliation. Track multi-file partial application.

### Milestone 3: independent workers and history exploration

Fork runs from recorded snapshots, integrate their proposed changes, browse earlier conversation/code states, and revalidate historical evidence.

### Milestone 4: selected collaboration capability

Implement either the Delta adapter or a defined replicated operation model according to product requirements. Full text replication is a separate engineering commitment; the event DAG alone does not supply it.

## 16. Acceptance properties

1. A human edit after model input capture invalidates an old proposal without changing the current buffer.
2. Reloading a buffer invalidates an earlier lease even if its number is reused.
3. Multibyte text and newline metadata survive capture and application.
4. Unsaved content is included in both agent observations and the appropriate test workspace.
5. A cancelled run cannot admit new effects through a delayed response.
6. Duplicate protocol requests and producer event keys do not duplicate effects or history.
7. Restart reconstructs recorded state without automatically rerunning an ambiguous external effect.
8. Partial tool batches and multi-file applications remain visible as partial outcomes.
9. A retrieved assertion links to its evidence and code version.
10. The displayed conversation can be rebuilt from durable records without a provider call.

The accompanying schema checks exercise database-level constraints. They do not verify Neovim scheduling, provider behavior, CRDT convergence, or crash consistency across processes; those require integration and fault-injection tests in the implementation phase.

Reference validation completed with Python's standard-library SQLite binding (SQLite 3.53.1): all 30 checks passed. The schema contains 18 application tables and one FTS5 virtual table. The checks cover duplicate events, causal cycles, immutable records, sealed manifests, stale workspace generations, run fencing, per-file partial outcomes, receipt requirements, and search-index rebuilding. Run `python3 schema_checks.py` from this directory to repeat the database validation.

## 17. Primary references

- **D1:** [Delta engineering architecture](https://delta.dev/blog/fine-grained-version-control-for-agents).
- **D2:** [Delta coding-agent plugin contract](https://delta.dev/docs/cli/build-a-plugin).
- **D3:** [Delta CLI setup](https://delta.dev/docs/cli/get-started).
- **D4:** [Delta and Git](https://delta.dev/docs/concepts/delta-and-git).
- **R1:** [Rig pinned workspace manifest](https://github.com/0xPlaygrounds/rig/blob/c34234eca87bf4bb30b3c8b1c49749148c59c896/Cargo.toml).
- **R2:** [Rig pinned AgentRun implementation](https://github.com/0xPlaygrounds/rig/blob/c34234eca87bf4bb30b3c8b1c49749148c59c896/crates/rig-agent/src/run/mod.rs).
- **R3:** [Rig pinned stepping example](https://github.com/0xPlaygrounds/rig/blob/c34234eca87bf4bb30b3c8b1c49749148c59c896/examples/agent_run_stepping/src/main.rs).
- **R4:** [Rig pinned automatic agent memory](https://github.com/0xPlaygrounds/rig/blob/c34234eca87bf4bb30b3c8b1c49749148c59c896/crates/rig-agent/src/agent/memory.rs).
- **R5:** [Rig pinned committed log](https://github.com/0xPlaygrounds/rig/blob/c34234eca87bf4bb30b3c8b1c49749148c59c896/crates/rig-agent/src/run/committed.rs).
- **R6:** [Rig pinned tool batch](https://github.com/0xPlaygrounds/rig/blob/c34234eca87bf4bb30b3c8b1c49749148c59c896/crates/rig-agent/src/run/batch.rs).
- **R7:** [Rig pinned scripting guide](https://github.com/0xPlaygrounds/rig/blob/c34234eca87bf4bb30b3c8b1c49749148c59c896/docs/agent/scripting.md).
- **R8:** [Rig pinned session guide](https://github.com/0xPlaygrounds/rig/blob/c34234eca87bf4bb30b3c8b1c49749148c59c896/docs/agent/sessions.md).
- **R9:** [Rig pinned ACP adapter](https://github.com/0xPlaygrounds/rig/blob/c34234eca87bf4bb30b3c8b1c49749148c59c896/plugins/rig-acp/README.md).
- **N1:** [Neovim API](https://neovim.io/doc/user/api/).
- **N2:** [Neovim expression variables](https://neovim.io/doc/user/vimeval/).
- **N3:** [Neovim asynchronous channels](https://neovim.io/doc/user/channel/).
- **N4:** [Neovim Lua process API](https://neovim.io/doc/user/lua/).
- **N5:** [Neovim undo model](https://neovim.io/doc/user/undo/).
- **S1:** [SQLite WAL](https://www.sqlite.org/wal.html).
- **S2:** [SQLite FTS5](https://www.sqlite.org/fts5.html).
- **G1:** [Git worktree](https://git-scm.com/docs/git-worktree).
