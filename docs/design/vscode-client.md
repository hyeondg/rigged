# VS Code client and automatic workspace synchronization

The central architecture below is the accepted release plan. The shared
Linux endpoint, Node workspace extension, Neovim journal and ACP socket
adapter are implemented. See [the operational guide](../shared-server.md)
for tested workflows and remaining limits, and [protocol v1](../protocol.md)
for the shipped request fields. The following design describes target
behavior, including acceptance cases beyond current verification. The
implementation uses SSH socket forwarding, full retained history and
transformed text inverses on the owner's Loro document.

Architecture decision: retain one authoritative Rust server binary, with VS Code
and Neovim as clients. The server owns canonical workspace state and persistence.
Clients retain editor views, cached source snapshots, and durable offline journals.

## 1. Release contract

VS Code and Neovim are equal clients of one server-owned Teammates workspace. The
first VS Code release must include automatic synchronization of text, document
identity, annotations, replies, rebinding decisions, and discussion status.
Manual packet exchange is useful for diagnostics and fixtures, but does not
meet the release requirement.

The primary interaction is:

1. Select one nonempty, contiguous span in a Git-tracked working-tree file.
2. Invoke **Teammates: Add Comment** from the editor context menu.
3. Compose and submit a native inline comment.
4. Preserve the selected source view, even if typing continues during composition.
5. Show the comment automatically in other clients joined to the same workspace.
6. Continue editing and submitting comments while disconnected; synchronize after
   reconnection without duplicating the submission.

Comments use the existing annotation data model and remain available to agent
tools. An explicit assignment or a locally submitted `@agent-id` mention starts
agent work after server admission. Reviewed proposals remain the default; direct
editing requires an explicit scoped grant. Receiving a server event never starts
another run. While disconnected, assignments remain queued until the server can
admit them; clients continue local editing and retain submitted discussion intents.

The initial UI uses native VS Code comments, one selection per invocation, and
the current UTF-8 regular-text-file limits. Existing registered documents remain
usable offline. Previously unseen documents can retain edits and submitted
comment intent locally while awaiting coordinated registration.

## 2. Existing implementation and required changes

| Area | Existing implementation | Required work |
| --- | --- | --- |
| Text ownership | Rust service, native Loro history, Zed buffer snapshots | Add concurrent editor admission against retained source views |
| Annotation identity | Immutable original quote, native cursors, insertion identities | Reuse for exact VS Code selections |
| Historical capture | `annotation.create` reads its supplied historical version | Pin the editor snapshot represented by that version |
| Mutation recovery | Durable operation IDs and receipts | Scope receipts to client identity and recover durable client journals |
| Synchronization | Single-owner JSONL service and explicit export/import | Multiple connections, subscriptions, committed event replay, recovery |
| Document creation | UUID and initial text created by the workspace owner | Route every client's registration through the same workspace actor |
| Semantic interpretation | Runtime Tree-sitter grammar/query manifest | Add VS Code language mapping and host configuration |
| Editor integration | Neovim JSONL adapter | Add TypeScript adapter and update both clients for automatic sync |
| Agent sessions | ACP adapter and canonical proposal admission | Connect adapters to the same server and centralize task admission |

These findings follow from [workspace.rs](../../crates/workspace/src/workspace.rs),
[service.rs](../../crates/service/src/service.rs), and
[the Neovim adapter](../../lua/teammates/workspace.lua).

Five backend details require particular attention:

- `document.open` initializes an unseen path inside its workspace owner. All
  clients must use that same owner so simultaneous first-open requests serialize.
- `document.edit` rejects intervening text operations, including edit/undo ABA
  changes. A multi-client transport also needs retained-base editor admission.
- `annotation.create` currently receives host-derived semantic evidence before
  its request fingerprint is computed. An exact external retry after a parser
  configuration change can consequently produce an idempotency conflict.
- Current undo state is keyed by document, assuming one local user per service.
  A shared server must partition it by client authoring identity and document.
- `semantic.bind` changes a process-wide document binding. Reconnecting clients
  must not independently overwrite that shared interpretation.

## 3. Central server ownership and client sessions

Run a shared `teammates` Rust server and connect both editor types to its endpoint.
Inside the server, one serialized workspace actor owns each workspace's native
text history, document catalog, SQLite transactions, annotation records, semantic
index, operation receipts, and task admission. A single-workspace process is
sufficient initially; the ownership boundary also permits several isolated
workspace actors in one server later.

```mermaid
flowchart TD
    V[VS Code client] <--> S[Central Rust server]
    N[Neovim client] <--> S
    S --> W[Workspace actor]
    W --> D[SQLite and retained native history]
    W --> P[Rope and Tree-sitter projections]
    W <--> A[Agent runtime and proposal admission]
    V --> JV[Offline journal and source cache]
    N --> JN[Offline journal and source cache]
```

The frontend captures editor observations, journals uncommitted work, and presents
server projections. The Rust server owns canonical state and all native CRDT
operations. Clients do not run independent Rust replicas or exchange native
replication packets with one another. The existing SQLite ownership lock remains
at the server. Cached text and local journals are recovery data, not another
canonical database.

Evolve the existing request envelope into a transport-independent API. Support a
shared local IPC endpoint and an authenticated persistent connection for remote
clients, such as WebSocket. Local launch convenience may start the shared server
once; startup races must converge on the same endpoint and database owner. An
editor disconnect does not terminate the server or its admitted agent tasks.
The ACP adapter connects to that owner as another frontend instead of starting
a competing owner for the same database.

Each connection has its own request namespace and bounded output queue. Requests
enter the workspace actor with server-validated client and principal context.
Mutation receipts and subscription events are persisted before delivery. A slow
or disconnected subscriber must not block the workspace actor or other clients.

| Identity | Meaning |
| --- | --- |
| `workspace_id` | Shared server-owned collaboration identity and native history |
| `document_id` | Stable text-document identity independent of the current path |
| `client_instance_id` | Stable owner of one recoverable client journal and undo scope |
| `principal_id` | Server-established user or agent identity for authorization |
| `connection_id` | Fresh transport connection identity; scopes request IDs |
| `native_peer_id` | Server-allocated native authoring identity with unique counters |
| `attachment_epoch` | Rejects callbacks for a closed or rebound document |
| `checkout_epoch` | Rejects work belonging to an invalidated checkout binding |
| `op_id` | Stable identity of one immutable mutation request |
| `stream_id` and `sequence` | Identify a durable server event stream and recovery position |

Enrollment explicitly associates a client worktree with a server workspace.
Git remotes, paths, branch names, and commit hashes can assist discovery, but do
not establish workspace membership. The server supplies document identities,
snapshots, and subscription positions. The client retains its own local root and
sends normalized project-relative paths; its absolute paths are not server paths.

Each concurrently active editor instance has a distinct journal owner and client
identity. Reopening can recover an inactive journal after acquiring its ownership.
Connection replacement fences stale callbacks without changing committed operation
identities. A claimed client ID alone is not an authorization credential.

### Centralized document registration

Serialize registration inside the workspace actor. The existing `document.open`
behavior can be extended to return a registration and client attachment:

```typescript
interface DocumentRegistration {
  workspaceId: string;
  path: string;
  pathIncarnation: string;
  documentId: string;
  initializationVersion: string;
  initialContentHash: string;
  registrationId: string;
}
```

For an active `(workspace_id, path)`, the actor admits one document identity and
one initial text history. Simultaneous first-open requests return that identity.
The server allocates path incarnations and handles explicit deletion/recreation.
Queued rename claims can still conflict; an ambiguous path must be resolved before
a new registration at that path proceeds.

A registration request includes its proposed seed and provenance. If another
client already registered a different seed, preserve the caller's local text and
reconcile its base. Do not overwrite the first document or pretend the second
caller observed its history. A shared Git blob can be an agreed seed, but a dirty
editor snapshot must remain distinguishable from that blob.

For a known document, offline editing proceeds normally. For an unknown path,
keep local edits and submitted comment intent in a pending-registration record.
After reconnecting, the server registers or locates the document, reconstructs
the client's observed base, and admits the preserved edit sequence. Both editor
types use this same path. Offline clients never mint canonical document IDs.

## 4. VS Code interaction and Git eligibility

Use `comments.createCommentController` and native comment threads. The controller
projects backend annotation IDs into editor markers and the Comments panel.
Draft UI objects are local; opening a composer creates no empty backend record.
Replies, resolve/reopen, explicit rebind, and assignment are separate actions.
The [official comment sample](https://github.com/microsoft/vscode-extension-samples/tree/main/comment-sample)
provides the relevant presentation and submitted-reply pattern.

Contribute `teammates.addComment` to `editor/context`, with a condition such as:

```text
editorTextFocus && editorHasSelection && teammates.selectionCommentable
```

The computed context includes supported resource, Git membership, one selection,
and a valid workspace binding. The command handler revalidates these properties.
Menu visibility is an optimization, not admission authority. Preserve remote
resource authorities instead of assuming every supported URI has a local `file`
scheme. See [VS Code contribution points](https://code.visualstudio.com/api/references/contribution-points).

The context-menu command receives the source URI. Capture the matching editor
and selection immediately; a later read of `activeTextEditor` could refer to a
different file. Palette invocation can deliberately fall back to the active
editor. If several visible editor instances share a URI, require the active
matching instance or an unambiguous editor context; do not select an arbitrary
instance with a potentially different selection. Multiple selections receive an
explanation rather than silently becoming one bounding range.

### Define tracked through the owning worktree's index

Use the built-in Git extension API to discover repositories, their Git executable,
and lifecycle changes. Its changed-file arrays do not enumerate clean tracked
files. Verify membership with an argv-based process equivalent to:

```text
git --literal-pathspecs -C <worktree-root> ls-files --cached --stage --full-name --error-unmatch -z -- <relative-path>
```

Parse NUL-delimited records, require the exact requested path, and retain stage,
mode, and object ID. Literal path handling matters for names containing pathspec
metacharacters. Do not interpolate a path into a shell command. Git documents
index membership and these output fields in
[`git ls-files`](https://git-scm.com/docs/git-ls-files).

| File state | New comment policy |
| --- | --- |
| Clean tracked file | Allow |
| Tracked file with staged, unstaged, or unsaved changes | Allow on the captured editor snapshot |
| Staged addition, including an unborn branch | Allow |
| Intent-to-add index entry | Allow; do not describe its absent staged content as the selected source |
| Tracked file matching an ignore rule | Allow |
| Untracked file or staged removal | Reject creation; keep existing discussion readable |
| Unmerged index | Keep all observed stages; require a reconciled live document binding before posting |
| Historical `git:` view, untitled buffer, binary file, symlink, gitlink | Outside the initial live-text creation path |

Resolve the actual owning repository for nested repositories and submodules.
Cache membership by worktree and index generation; invalidate on relevant Git
events. Recheck at submission. The cache must discard results belonging to an
old URI or checkout epoch.

## 5. Exact selection capture

The central invariant is:

> The document version, byte range, quote, and semantic evidence must describe
> the same immutable source view.

At command invocation, synchronously capture:

- Source URI, document instance, attachment and checkout epochs.
- VS Code document version and local observation sequence `q0`.
- Complete editor text `S0`, including unsaved changes and final newline.
- Ordered selection endpoints and the selected quote.
- The current Git observation, subject to later eligibility validation.

Insert a `flushThrough(q0)` barrier into the document queue. Ordinary typing
batches may be coalesced, but not across this barrier. When connected, the server
returns a retained source version `V0` whose document text is exactly canonical
`S0`. Verify the full content hash and selected quote before pinning the draft.

While disconnected, persist a local source identity and the journal prefix through
`q0`; no server version is invented. This pending-source state also applies to
already registered documents. Submission remains saved on the client until the
server reconstructs that exact source prefix and returns `V0` after reconnect.

Continue accepting typing while the composer is open. After the source is pinned,
send the original `document_id`, `V0`, and byte range to `annotation.create` for a
submitted comment. Offline Post first saves the intent and pending capture in the
client journal. The existing backend already captures anchors at a historical
version. A new draft-anchor RPC is not necessary merely to keep a composer open.

If the client cannot reconstruct the clicked view, preserve the draft and report
that its source requires reconciliation. Relabeling the old offsets with a newer
version is incorrect. A current merged view may contain text the user had not
seen when selecting the source.

### Coordinates and text representation

VS Code positions use UTF-16 code units; Teammates ranges use UTF-8 bytes. See the
[Position and TextDocument API](https://code.visualstudio.com/api/references/vscode-api).
Convert against the immutable captured string, using line-prefix measurements
for the same normalized representation. Reject boundaries within a surrogate
pair or malformed scalar sequences. Do not rely on position clamping to repair
an invalid source claim.

Specify a `normalized_lf_v1` canonical representation for new shared documents:

- CRLF line endings become LF; editor disk EOL preference remains local.
- Preserve the final newline exactly.
- Preserve Unicode scalar values; perform no NFC/NFD normalization.
- Calculate source hashes, Tree-sitter positions, and annotation bytes from that
  same canonical text.

The current backend can read a raw CRLF file when `document.open` omits `text`.
Admission therefore needs a uniform representation contract. Existing history
with CRLF cannot be silently rewritten during an ordinary read; detect it and
perform an explicit versioned migration or reconciliation.

## 6. Concrete client records

These are proposed adapter records. Wire versions remain opaque strings; local
editor counters are never substituted for a CRDT frontier.

```typescript
type WorkspaceVersion = string;
type Utf8Offset = number;

type CaptureTarget =
  | { kind: "registered"; documentId: string }
  | { kind: "pending_registration"; path: string; registrationRequestId: string };

type SourceRef =
  | { kind: "server_version"; version: WorkspaceVersion }
  | { kind: "client_operation"; clientInstanceId: string; opId: string };

type CapturedSource =
  | { kind: "pinned"; version: WorkspaceVersion }
  | {
      kind: "pending_source";
      localSourceId: string;
      base: SourceRef;
      throughSequence: string;
    };

interface LocalEditBatch {
  opId: string;
  clientInstanceId: string;
  documentId: string;
  sequence: string;
  base: SourceRef;
  preimageHash: string;
  resultHash: string;
  edits: Array<{ start: Utf8Offset; end: Utf8Offset; text: string }>;
}

interface GitObservation {
  worktreeId: string;
  relativePath: string;
  checkoutEpoch: string;
  headOid?: string;
  indexEntries: Array<{ mode: string; oid: string; stage: number }>;
}

interface SelectionCapture {
  captureId: string;
  workspaceId: string;
  clientInstanceId: string;
  target: CaptureTarget;
  uri: string;
  attachmentEpoch: string;
  editorVersion: number;
  localSequence: string;
  sourceSnapshotRef: string;
  canonicalContentHash: string;
  startByte: Utf8Offset;
  endByte: Utf8Offset;
  quote: string;
  git: GitObservation;
  source: CapturedSource;
}

interface DocumentMirror {
  documentId: string;
  attachmentEpoch: string;
  checkoutEpoch: string;
  knownServerVersion: WorkspaceVersion;
  knownServerText: string;
  editorSource: SourceRef;
  observedEditorVersion: number;
  nextLocalSequence: string;
  pending: LocalEditBatch[];
  inFlight?: { opId: string; throughSequence: string };
  projection?: ProjectionAttempt;
}

interface SubmittedMutation {
  opId: string;
  method: string;
  exactParams: unknown;
  dependencies: string[];
  state: "pending" | "sent" | "acknowledged" | "needs_attention";
  receipt?: unknown;
}

interface CommentDraft {
  draftId: string;
  capture: SelectionCapture;
  state: "capturing" | "editing" | "submitting" | "saved" | "needs_attention";
  submittedBody?: string;
  submissionOpId?: string;
}
```

Persist submitted body, source capture, operation ID, and exact parameters before
sending a mutation. A lost response retries the identical request. Changing the
body while its first submission has an unknown outcome requires reconciling that
outcome; it must not reuse the same operation ID with different parameters.
Pending registration and pending source materialization are durable user intents,
distinct from ready annotation wire mutations. Give each intent a stable local
identity, then finalize its annotation parameters and operation ID after its
document identity and historical source version are available. Persist that
transition before transmission so a crash cannot produce another submission ID.

The journal retains its acknowledged base snapshot/version, every unadmitted edit
batch, before/after hashes, capture barriers, and submitted discussion intents.
Each batch's source is a known server version or a previous operation in the same
client/document chain. The server resolves that dependency to its stored authored
version. A new server snapshot never replaces an outstanding journal's original
base. Complete snapshot bytes support verification, while retained ancestry and
the edit sequence establish original character identities.

Use client-owned persistent storage: the VS Code extension's workspace storage
and Neovim's state directory. A local append-only journal with atomic checkpoints
is sufficient; no native CRDT process is needed on the client. Report a submission
as saved on this client only after the journal write is durable. Surface storage
failure and preserve the current editor contents instead of dropping queued work.

The native comment input exposes its body to submission commands. The stable API
does not provide a general per-keystroke draft-body event. Thus first-release
durability starts at submission; do not claim crash recovery of unsubmitted text
inside that input. Persist capture metadata separately and avoid destroying live
composer objects during background refreshes.

Add optional, versioned source-observation metadata to the backend annotation if
Git provenance must be visible in other clients. Its repository/HEAD/index fields
are evidence about the capture, not authority to resolve a current source range.
An editor snapshot hash is not a Git blob ID.

## 7. Automatic server-to-client synchronization and durability

Both clients maintain a persistent connection to the same server endpoint, send
editor/application commands, and consume committed workspace events. Keep local
IPC and remote WebSocket framing behind one versioned application protocol.
Remote connections use authentication and TLS; local endpoints are restricted to
their intended workspace users. Store connection credentials in host credential
storage, separate from repository configuration.

Proposed connection and subscription records:

```typescript
interface ClientHello {
  protocolVersion: number;
  workspaceId: string;
  clientInstanceId: string;
  receivedThrough?: { streamId: string; sequence: string };
}

interface SubscriptionBootstrap {
  connectionId: string;
  workspaceId: string;
  streamId: string;
  snapshotVersion: WorkspaceVersion;
  snapshotThrough: string;
  subscriptionId: string;
}

interface ServerEvent {
  workspaceId: string;
  streamId: string;
  sequence: string;
  version: WorkspaceVersion;
  kind: string;
  changedDocumentIds: string[];
  origin?: { clientInstanceId: string; opId: string };
}

interface MutationReceipt {
  workspaceId: string;
  clientInstanceId: string;
  opId: string;
  requestHash: string;
  committedVersion: WorkspaceVersion;
  eventSequence: string;
  result: unknown;
}
```

Acquire a snapshot and subscription in one ordered server operation: return the
workspace view at cursor `C` and guarantee delivery of every subsequent committed
event. A separately timed snapshot read followed by subscription can lose updates.
An alternative implementation subscribes first, buffers events, and obtains a
snapshot with an exact cursor. Large snapshots can be paged or chunked at the
same pinned version.

The native version identifies a source view; the server sequence orders durable
notifications. Keep both. A workspace-wide event stream can initially use compact
invalidation records and pinned reads for affected documents/annotations, avoiding
per-client native-update encoding. Filters must retain correct cursor semantics;
they must not create unexplained gaps in a supposedly contiguous stream.

Required persistence sequence:

1. The client durably journals an edit or submitted discussion intent.
2. It sends the ready mutation with its stable operation ID and original source.
3. The workspace actor validates client authority, source/dependencies, and receipt.
4. In one transaction, the server commits native state, the request/result receipt,
   and the corresponding durable event-log position.
5. It acknowledges the mutation and publishes events through independent
   subscriber queues. Delivery failure does not roll back a committed mutation.
6. Each client durably records its received stream prefix or equivalent checkpoint
   and safely projects the server view into the editor.

Deduplicate with workspace, stable client identity, operation ID, and a canonical
request fingerprint. Derive the acting principal from the connection; an author
string in a comment remains provenance. Ephemeral connection IDs and transport
generations must not enter the immutable mutation fingerprint. Exact retries
return the original committed receipt; changed parameters under the same key fail.

On reconnect, fence the old connection and recover unknown receipts before
reconstructing the unadmitted journal suffix. A lost response can follow a
successful commit. Do not compute a replacement edit from snapshot differences
until that uncertainty is resolved. A missing receipt alone is not proof an old
in-flight request cannot commit; atomic admission, connection fencing, and
same-ID retry handle that race.

Resume from a contiguous durably received event prefix, not the largest sequence
seen. A receipt for the client's own command does not advance its receive cursor
past other unseen events. Keep separate progress for received events and editor
projection. On a stream reset, expired cursor, or unrecoverable gap, obtain a new
snapshot/subscription while retaining outstanding journals and their original
bases. Slow clients can be marked for resynchronization instead of blocking the
workspace actor.

Expose connectivity, pending local submissions, latest server commitment,
subscription catch-up, projection progress, and actionable errors. Distinguish
saved on this client, committed by the server, and displayed by this client. A
server receipt does not prove every disconnected editor has received the change.

Use bounded queues, reconnect backoff with jitter, and batches that preserve
capture barriers. Keep frame and document limits explicit. Chunk larger initial
views with a pinned version and integrity checks; do not silently discard history
or exceed the existing 8 MiB frame limit.

## 8. Concurrent editor admission and selective undo

Retain strict compare-and-swap admission for `document.edit`, reviewed proposals,
and permission-checked agent writes. Add a distinct collaborative editor method:

```text
document.edit_local {
  op_id,
  document_id,
  authoring_scope_id,
  client_sequence,
  authored_base: SourceRef,
  expected_source_hash,
  edits
}

result {
  authored_version,
  authored_content_hash,
  document: DocumentView
}
```

Apply the user's observed edits against retained native identities, then merge
their operations into current canonical state inside the server.
`authored_version` must reproduce the submitted local snapshot.
`document.version` describes the merged result; it may contain concurrent effects.
Selection capture pins the former.

This method requires a feasibility milestone. Reusing a native peer on a fork
that omits its later operations can collide with native counters. Conversely,
creating a fresh fork for every change and importing its effects does not
automatically make those effects local entries in the canonical undo manager.
Teammates already excludes canonical agent-fork imports from user undo.

One concrete candidate is a bounded authoring-segment design:

```text
AuthoringSegment {
  segment_id, client_instance_id, authoring_scope_id, document_id,
  native_peer_id, base_frontier, authored_frontier,
  next_client_sequence, state: active | sealed
}

UndoGroup {
  group_id, client_instance_id, document_id, segment_id,
  operation_ids, native_counter_spans, state
}
```

The server owns every segment, native peer, and undo manager. An active segment
holds a fresh native fork; successive batches from its client are local operations
on that segment. The workspace actor merges their effects into canonical state.
When the editor adopts a merged base, seal the segment and start another fresh
native peer, requiring the new base to include that client's admitted local edits.
For an offline journal, reconstruct its chain from the retained acknowledged base
and preserve every capture barrier before returning authored versions. Clients
only send edit descriptions and source references; all native history work remains
inside the centralized server.

For undo on an older segment, import current canonical updates into that segment,
invoke its manager, and durably merge the resulting inverse operations. A logical
ledger coordinates undo/redo ordering across segments; other clients' and agents'
edits never enter that client's ledger. Scope it by workspace, client instance, and document;
derive ownership from the authenticated session. Retain bounded segments and group
editing gestures, rather than allocating a full fork per keystroke. Connection
loss does not transfer undo ownership. In the initial release, server restart may
end the in-memory undo session; report this explicitly. Durable text history and
client journals remain recoverable, but do not imply durable native undo stacks.

Keep full native history for the initial offline-support contract. Any future
compaction policy must account for outstanding offline source bases. If a required
base is unavailable, preserve the journal and submitted comment evidence and
require explicit reconciliation. Exact source bytes alone do not restore native
ancestry, so old offsets must never be relabelled with the latest server version.

Before fixing this approach as the production contract, prove overlapping-edit
convergence, exact authored views, client-scoped undo across segments, collision-free
restart/retry, and acceptable memory/latency. If these checks fail, allocate work
for a different native admission/undo adapter. Conservative reconciliation is a
safe error path, but does not satisfy the smooth concurrent-editing milestone.

### Idempotency before semantic enrichment

Fingerprint the public method and canonical client parameters before computing
host semantic evidence. Look up the durable receipt first. On first admission,
derive and persist semantic evidence in the mutation transaction. On exact retry,
return the original result without recomputing it. Parser/query changes must not
change the identity of an already submitted request. Client-supplied semantic
claims remain untrusted input and must not bypass host derivation.

## 9. Applying shared state to editor buffers

Maintain one ordered local-edit stream per document and a separate remote
projection record. Read current backend state on invalidation, but never replace
dirty editor text merely because a newer shared view exists. Reconcile or admit
pending local effects before projecting the resulting shared text.

A projection record includes the attachment epoch, source editor version,
preimage hash, exact edits, expected target hash, and result status. Check these
preconditions and call `TextEditor.edit` without an asynchronous gap. The inspected
VS Code implementation captures a model version and refuses application after
that model changes; see
[`extHostTextEditor.ts`](https://github.com/microsoft/vscode/blob/dc6e0ed014772e6a32e778abb24be0316dc4cf9b/src/vs/workbench/api/common/extHostTextEditor.ts)
and
[`mainThreadEditor.ts`](https://github.com/microsoft/vscode/blob/dc6e0ed014772e6a32e778abb24be0316dc4cf9b/src/vs/workbench/api/browser/mainThreadEditor.ts).
Test this behavior against supported editor versions. Hidden/unopened files can
retain server state and client cache metadata until their editor attaches.

There is no general extension-origin field on document changes. Buffer events
while an apply is unresolved and suppress only a positively matched successful
projection. A blanket `ignoreChanges` flag can discard user typing. If application
fails, process intervening changes and recompute from the new view.

Native editor undo and Teammates selective undo have distinct behavior. Undo-stop
flags group native edits; they do not remove remote changes from native history.
Expose dedicated Teammates Undo/Redo and test that they preserve other clients' effects.

Separate three thread states:

| Dimension | Examples |
| --- | --- |
| Delivery | Saved on this client, waiting for server admission, committed by server |
| Discussion | Open, resolved, concurrent status decisions |
| Attachment | Unchanged, modified, partially deleted, deleted, ambiguous |

An unresolved workflow status must not disguise an unavailable source attachment.
Keep the original quote and history visible when no reliable live range exists.
For a confirmed cross-file move, recreate the UI thread at the new URI while
preserving its annotation identity. Keep the previous UI thread temporarily,
labelled as moved, or defer disposal to an explicit action/submission: background
disposal could erase an unsubmitted reply whose text the extension cannot inspect.
Inferred semantic candidates require visible qualification and explicit rebinding
where necessary.

## 10. Tree-sitter and agent integration

The centralized server loads the runtime grammar/query manifest and owns document
interpretation. Clients supply language hints when attaching documents. Explicit
server configuration and approved document bindings take precedence; contradictory
hints produce a diagnostic and deterministic server policy, not last-writer-wins
overwriting of another client's binding. The existing global `semantic.bind` path
must be scoped or replaced for client use before both adapters share one process.

Return the effective interpretation profile, binding revision, and parser/query
fingerprints. Include these in cache/evidence identities and complete the relevant
binding decision before annotation creation or assignment capture. Restore hints
and obtain the server's decision on reconnect; do not replay an old client's
unscoped binding into shared state. Parser configuration changes preserve original
evidence and exact committed receipts. Missing semantic support remains visible
while positional commenting proceeds. No fixed language list is introduced.

Native grammars and queries reside on the server host. A Neovim runtime path on
another machine is not an executable parser path on that server. Same-host
deployments may reuse installed parser artifacts through trusted server startup
configuration; network clients advertise hints and fingerprints without implicitly
uploading or loading native libraries.

TextMate highlighting does not supply the native Tree-sitter artifact required
by this backend. Parser availability is a capability, not a prerequisite for
positional comments. Missing semantic support must leave exact selection capture
and ordinary discussion usable. Optional LSP enrichment can remain a later layer.

The source capture defaults to the existing fragment intent. Symbol/body intent
can be offered where parsing supports it. Original positional evidence remains
immutable even when semantic resolution follows a refactor.

On explicit assignment or a submitted `@agent-id` mention, queue
`annotation.assign` after the annotation creation receipt, with its own stable
operation ID. The server admits one durable task for that assignment. Event replay,
rehydration, and background rendering never dispatch work. A submitted reply can
offer a separate assignment action; storing its text alone does not execute it.
Agent activity and reviewed proposals can use the existing runtime/ACP boundary.
Accepted proposals commit through `proposal.commit` before ordinary projection
updates the editor. Task cancellation, direct-edit grants, and proposal application
are scoped to authorized principals and workspace/document targets. A disconnected
client does not transfer those permissions or create another executor.

Agent tools read server-held shared snapshots. Any filesystem tool or working
directory belongs to an explicitly configured server-side materialization; a
client URI must never implicitly select a remote filesystem location for the
server. Existing proposals continue to target canonical document identities.

## 11. Checkout changes, materialization, and deployment

Use per-worktree Git directories and explicit workspace bindings. Linked
worktrees share objects while retaining their own HEAD/index state, as described
in [`git worktree`](https://git-scm.com/docs/git-worktree). The common Git directory
alone is therefore insufficient as a client routing key.

On checkout replacement, workspace rebinding, or an ambiguous external reload,
invalidate the affected binding epoch, suspend publication/application, and retain
unsent edits and submitted bodies for reconciliation. Ordinary commits that leave
the attached source consistent can update provenance without changing identity.

Git/file notifications are observation hints and may arrive after document
reloads. Treat unexplained clean-buffer reloads and large external replacements
conservatively. Do not label every document event as a human-authored edit, and
do not claim that watching HEAD alone makes an external checkout atomic.

Server-driven buffer synchronization is separate from writing physical files.
Teammates comment creation and projection do not call save, stage, or commit.
User-enabled editor autosave can still write a projected buffer. Clients may use
the same checkout or separate worktrees attached to the shared server workspace.
If concurrent saves to one physical checkout must be coordinated, add a cooperative
materialization owner; centralized text admission alone does not serialize
arbitrary external filesystem writers.

Ship a Node workspace extension so editor integration, Git eligibility, and the
offline journal execute on the client's checkout host, including supported remote
extension hosts. The Rust server, SQLite state, parsing, and agent execution run
on the server host. These may be the same machine for local deployment. Remote
clients send source text and logical paths; the server never assumes its checkout
matches the client's disk. A registration supplies an explicit seed unless the
workspace deliberately selects a configured server checkout as its source.

Browser-only virtual workspaces need an alternative Git/journal integration. See
[extension-host placement](https://code.visualstudio.com/api/advanced-topics/extension-host)
and [remote extension guidance](https://code.visualstudio.com/api/advanced-topics/remote-extensions).
Declare Workspace Trust support for client execution and server-launch settings.
Server configuration controls native grammar loading and agent execution.

## 12. Implementation boundaries and milestones

| Proposed location | Responsibility |
| --- | --- |
| `extensions/vscode/package.json` | Commands, menus, capabilities, settings, supported host versions |
| `extensions/vscode/src/extension.ts` | Activation and disposal |
| `extensions/vscode/src/repositories.ts` | Worktree discovery, enrollment, checkout epochs |
| `extensions/vscode/src/gitTracking.ts` | Literal index membership and cache invalidation |
| `extensions/vscode/src/documentMirror.ts` | Local sequence, barriers, admission, projection |
| `extensions/vscode/src/coordinates.ts` | Frozen-snapshot UTF-16/UTF-8/LF conversion |
| `extensions/vscode/src/comments/` | Native threads, captures, submission, workflow actions |
| `extensions/vscode/src/transport/` | Shared-server connection, framing, requests, subscriptions and reconnect |
| `extensions/vscode/src/outbox.ts` | Durable offline journal, pending captures and dependency ordering |
| `crates/service/src/shared.rs` and `crates/service/src/websocket.rs` | Listener, authenticated client contexts, workspace actor routing and connection lifecycle |
| `crates/service/src/shared.rs` and `crates/workspace/src/thread.rs` | Atomic snapshot/subscription, committed event fan-out, resume cursors and backpressure |
| `crates/workspace/src/workspace.rs` and `crates/service/src/service.rs` | Representation, centralized registration, authored views, per-client undo and retry fix |
| `migrations/` | Durable server events, issuer-scoped receipts and client authoring metadata |
| `lua/teammates/` | Shared-server transport, journal recovery, projection and sync state |
| `crates/acp/src/acp.rs` | Agent-session adapter connected to the same canonical owner |
| `tests/` and extension tests | Multi-client server and real editor-host verification |

Share versioned JSON schemas or generated wire types between Rust and TypeScript.
Capability negotiation must identify automatic sync and collaborative admission;
an older binary should produce a clear compatibility diagnostic. Do not silently
downgrade the release experience to manual packets.

### Milestone A: expose the central server to multiple clients

Separate the workspace actor from stdin/stdout ownership. Implement a shared
listener, connection identity, per-client request routing, committed event log,
atomic snapshot/subscription, and reconnect. Serialize registration in that actor.
Prove that one client disconnecting or falling behind does not stop another client
or the server, and that events cannot be lost between snapshot and subscription.

### Milestone B: implement concurrent and offline source admission

Implement LF admission, pre-enrichment idempotency, client journals, unknown-receipt
recovery, authored source views, server-owned semantic binding, and per-client undo.
Validate the authoring-segment prototype with overlapping connected edits and
offline journal replay. A comment capture must reproduce its exact intermediate
source after reconnect; parser hints and undo must remain isolated across clients.

### Milestone C: build the VS Code vertical slice

Implement Git eligibility, exact selection capture, native composer, durable
submission, hydration, replies, and resolution. Connect it to the central Rust
server, including offline capture and later admission.

### Milestone D: complete both editor adapters

Update Neovim's process-bound transport into a persistent server connection and
apply the same enrollment, journal, admission, and projection contracts. Connect
ACP sessions to the same workspace owner. Validate
VS Code-to-Neovim and Neovim-to-VS Code propagation, concurrent typing, comments,
semantic movement, assignments, and client-scoped undo.

### Milestone E: package and enforce release gates

Produce the central server binary, VSIX, and Neovim setup instructions. Document
shared local startup, endpoint discovery, and remote connection configuration.
Run real extension-host tests on the minimum supported VS Code and current stable,
using the [official extension-testing tools](https://code.visualstudio.com/api/working-with-extensions/testing-extension).
Exercise remote host placement and multi-root routing. These milestones can have
parallel implementation tracks, but all required synchronization gates precede
the first release.

## 13. Acceptance matrix

| Scenario | Required result |
| --- | --- |
| Select an exact fragment inside a line | Persist that fragment, not the entire line |
| Korean, emoji, combining marks, CRLF, final newline | Quote and UTF-8 boundaries match the frozen snapshot |
| Switch editor or type while composing | Submission retains the clicked source version |
| Same URI open in two editor groups | Capture the focused view's exact selection |
| Close/reopen same URI during an async request | Stale attachment callbacks are rejected |
| Clean/dirty/staged-new/ignored-but-tracked files | Eligibility matches index policy |
| Spaces, tabs, newlines, pathspec metacharacters in names | Exact-path membership is preserved |
| Two clients first-open the same path | One document and one text initialization |
| Different first-registration seeds | Preserve both observations and reconcile explicitly |
| Known document edited/commented offline | Persist its local source and journal; materialize its authored version on reconnect |
| Unknown path used offline | Preserve pending work without a competing identity |
| Concurrent overlapping edits | One canonical server result, correct authored views, and converged client projections |
| User types during remote projection | Preserve the local edit; reject/recompute stale projection |
| Duplicate, reordered, interrupted transport | No duplicate annotations, text effects, or dispatch |
| Same request ID on two client connections | Responses stay within the correct connection namespace |
| Snapshot acquired while another client commits | Subscription covers every subsequent event without a gap |
| Slow or disconnected subscriber | Server and other clients continue; that subscriber can resume or resnapshot |
| Unknown receipt while an old connection is retiring | Atomic same-ID retry resolves the outcome without applying a second edit |
| Journal dependency or pending capture followed by restart | Preserve source ancestry and complete admission in order |
| Server restart | Recover committed text/receipts; report the scoped undo-session reset |
| Lost mutation response and parser configuration change | Exact retry returns the original committed result |
| Reply and concurrent resolve | Preserve backend workflow/conflict semantics |
| Cross-file move or deleted selection | Retain original evidence and truthful attachment state |
| Move a thread while its reply composer is open | Preserve the existing composer during relocation |
| Immediate comment after restart/language change | Complete semantic binding before evidence capture |
| Conflicting language hints from two clients | Server policy selects interpretation without one client overwriting the other |
| Explicit assignment retried or event replayed | One admitted server task; event consumption never dispatches another |
| Undo after another client or agent changes text | Remove only the intended client's effect |
| Multi-root, submodule, linked worktree | Correct repository, client journal, and server workspace binding |
| Client and server on different hosts | Use logical paths, client Git provenance, and server-local parser configuration |
| Checkout during queued work | Preserve work; do not publish it into an invalidated scope |
| Comment creation and normal projection | No Teammates-initiated save, stage, or commit |

The first complete demonstration uses one Rust server and two differently typed
clients connected to the same workspace. Select and post in VS Code, observe the
thread automatically in Neovim, reply from Neovim, disconnect one client, edit
and comment on both, reconnect, and verify canonical server state and converged
client projections with preserved original source evidence. Stop both editor
connections and verify that the server retains its workspace and admitted tasks.
