# VS Code client and automatic workspace synchronization

Status: proposed implementation plan, 2026-12-14. Baseline inspected:
`2203067e9e5c789199caefa114ac0d46964dfe88`.

This document specifies new work. It does not describe an already implemented
VS Code extension or automatic synchronization service. See
[the implemented workspace](replicated-workspace.md) and
[the local protocol](../protocol.md) for the existing runtime contracts.

## 1. Release contract

VS Code and Neovim are equal clients of one replicated Rigged workspace. The
first VS Code release must include automatic synchronization of text, document
identity, annotations, replies, rebinding decisions, and discussion status.
Manual packet exchange is useful for diagnostics and fixtures, but does not
meet the release requirement.

The primary interaction is:

1. Select one nonempty, contiguous span in a Git-tracked working-tree file.
2. Invoke **Rigged: Add Comment** from the editor context menu.
3. Compose and submit a native inline comment.
4. Preserve the selected source view, even if typing continues during composition.
5. Show the comment automatically in other clients joined to the same workspace.
6. Continue editing and submitting comments while disconnected; synchronize after
   reconnection without duplicating the submission.

Comments use the existing annotation data model and remain available to agent
tools. An explicit assignment or a locally submitted `@rigged` mention starts
agent work. Reviewed proposals remain the default; direct editing requires an
explicit scoped grant. Receiving a remote comment never starts another run.

The initial UI uses native VS Code comments, one selection per invocation, and
the current UTF-8 regular-text-file limits. Existing registered documents remain
usable offline. Previously unseen documents can retain edits and submitted
comment intent locally while awaiting coordinated registration.

## 2. Existing implementation and required changes

| Area | Existing implementation | Required work |
| --- | --- | --- |
| Text ownership | Rust service, native Loro history, Ropey projections | Add concurrent editor admission against retained source views |
| Annotation identity | Immutable original quote, native cursors, insertion identities | Reuse for exact VS Code selections |
| Historical capture | `annotation.create` reads its supplied historical version | Pin the editor snapshot represented by that version |
| Mutation recovery | Durable operation IDs and receipts | Extend to submitted client outbox and sync delivery |
| Synchronization | Validated full-history export/import packets | Automatic transport, enrollment, recovery, incremental updates |
| Document creation | Locally created UUID and initial text | Coordinate first registration in connected workspaces |
| Semantic interpretation | Runtime Tree-sitter grammar/query manifest | Add VS Code language mapping and host configuration |
| Editor integration | Neovim JSONL adapter | Add TypeScript adapter and update both clients for automatic sync |
| Agent sessions | ACP adapter and canonical proposal admission | Preserve this separation from editor replication |

These findings follow from [workspace.rs](../../src/workspace.rs),
[service.rs](../../src/service.rs), and
[the Neovim adapter](../../lua/rigged/workspace.lua).

Three backend details require particular attention:

- `document.open` initializes an unseen path locally. Two replicas can create
  different document identities for that path and later produce `ambiguous_path`.
- `document.edit` rejects intervening text operations, including edit/undo ABA
  changes. Connecting a relay alone therefore does not provide smooth concurrent
  editor admission.
- `annotation.create` currently receives host-derived semantic evidence before
  its request fingerprint is computed. An exact external retry after a parser
  configuration change can consequently produce an idempotency conflict.

## 3. Ownership, identity, and enrollment

Use one Rust sidecar and one private SQLite replica per active client/workspace
attachment. Each sidecar connects automatically to a common Rust synchronization
service. The service stores durable updates and coordinates enrollment and first
document registration. Frontends continue using the local JSONL protocol.

```mermaid
flowchart TD
    V[VS Code] <--> A[Local Rust replica A]
    N[Neovim] <--> B[Local Rust replica B]
    A <--> S[Sync service and document catalog]
    B <--> S
    A --> DA[Private SQLite A]
    B --> DB[Private SQLite B]
    S --> DS[Durable update store]
```

The frontend owns presentation and captures editor observations. Rust owns
replicated text, source anchors, receipts, semantic interpretation, and sync.
There is no second TypeScript CRDT implementation. A shared SQLite file is not
the transport: the current service has one database owner, local undo state,
execution ownership, and permission state.

| Identity | Meaning |
| --- | --- |
| `workspace_id` | Shared collaboration identity and native history |
| `document_id` | Stable text-document identity independent of the current path |
| `replica_id` | Persistent identity of one local replica/executor |
| `native_peer_id` | Native operation-producing identity with unique counters |
| `client_instance_id` | Recoverable local client installation/instance binding |
| `editor_session_id` | Fresh connection/window incarnation |
| `attachment_epoch` | Rejects callbacks for a closed or rebound document |
| `checkout_epoch` | Rejects work belonging to an invalidated checkout binding |
| `op_id` | Stable identity of one immutable mutation request |

Enrollment explicitly associates a local worktree with a Rigged workspace.
Git remotes, paths, branch names, and commit hashes can assist discovery, but do
not establish collaboration membership or common CRDT ancestry. A new replica
imports the joined workspace and catalog before opening shared documents. It
keeps its own replica identity; cloning a live database is not enrollment.

Each running editor window needs an exclusively owned replica store. Reopening
can recover an inactive store and its outbox. Two simultaneous windows must
acquire separate stores rather than reuse the same workspace-storage filename.
Use the existing ownership lock to enforce this invariant.

### Coordinated first registration

Add an idempotent registration transaction to the sync service:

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

For a given active path incarnation, the service admits one document identity
and one native text-initialization operation. Every client imports that operation
before authoring changes. A deterministic UUID derived from the path alone is
insufficient: independently inserting initial text can still duplicate content.
The service owns the active `(workspace_id, path)` mapping and assigns its
incarnation; two first-open requests cannot bypass admission by inventing separate
incarnations. Concurrent replicated rename claims can still produce explicit
path ambiguity, which must be resolved before registration at that path proceeds.

A registration request includes its proposed seed and provenance. If another
client already registered a different seed, preserve the caller's local text and
reconcile its base. Do not overwrite the first document or pretend the second
caller observed its history. A shared Git blob can be an agreed seed, but a dirty
editor snapshot must remain distinguishable from that blob.

For a known document, offline editing proceeds normally. For an unknown path,
keep local edits and submitted comment intent in a pending-registration record.
After reconnecting, import the agreed initialization, reconcile the local base,
and admit the preserved operation sequence. Deletion followed by path reuse
requires an explicit new incarnation. The backend enforces this rule for Neovim
as well as VS Code in relay-managed workspaces.

## 4. VS Code interaction and Git eligibility

Use `comments.createCommentController` and native comment threads. The controller
projects backend annotation IDs into editor markers and the Comments panel.
Draft UI objects are local; opening a composer creates no empty backend record.
Replies, resolve/reopen, explicit rebind, and assignment are separate actions.
The [official comment sample](https://github.com/microsoft/vscode-extension-samples/tree/main/comment-sample)
provides the relevant presentation and submitted-reply pattern.

Contribute `rigged.addComment` to `editor/context`, with a condition such as:

```text
editorTextFocus && editorHasSelection && rigged.selectionCommentable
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
batches may be coalesced, but not across this barrier. The sidecar must return a
retained source version `V0` whose document text is exactly canonical `S0`.
Verify the full content hash and selected quote before pinning the draft.

Continue accepting typing while the composer is open. On Post, send the original
`document_id`, `V0`, and byte range to `annotation.create`. The existing backend
already captures anchors at a historical version. A new draft-anchor RPC is not
necessary merely to keep a composer open.

If the client cannot reconstruct the clicked view, preserve the draft and report
that its source requires reconciliation. Relabeling the old offsets with a newer
version is incorrect. A current merged view may contain text the user had not
seen when selecting the source.

### Coordinates and text representation

VS Code positions use UTF-16 code units; Rigged ranges use UTF-8 bytes. See the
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
  pinnedVersion?: WorkspaceVersion;
}

interface DocumentMirror {
  documentId: string;
  attachmentEpoch: string;
  checkoutEpoch: string;
  acknowledgedVersion: WorkspaceVersion;
  acknowledgedText: string;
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
Pending registration is a durable user intent, distinct from a ready wire
mutation. Finalize its annotation parameters and operation ID only after its
document identity and exact historical source version are available.

The native comment input exposes its body to submission commands. The stable API
does not provide a general per-keystroke draft-body event. Thus first-release
durability starts at submission; do not claim crash recovery of unsubmitted text
inside that input. Persist capture metadata separately and avoid destroying live
composer objects during background refreshes.

Add optional, versioned source-observation metadata to the backend annotation if
Git provenance must be visible in other clients. Its repository/HEAD/index fields
are evidence about the capture, not authority to resolve a current source range.
An editor snapshot hash is not a Git blob ID.

## 7. Automatic synchronization and durability

Implement the transport in Rust, reused by both editors. A persistent WebSocket
connection is a practical initial transport; local deployment can use loopback,
while remote deployment uses authenticated TLS. Workspace enrollment binds the
endpoint and workspace identity. Store credentials through host credential
storage, separate from repository configuration.

Proposed frame families:

```typescript
interface SyncHello {
  protocolVersion: number;
  workspaceId: string;
  replicaId: string;
  connectionGeneration: string;
  knownVersionVector: string;
  receivedThrough?: { relayStreamId: string; cursor: string };
}

interface SyncUpdate {
  workspaceId: string;
  packetId: string;
  senderReplicaId: string;
  format: string;
  payloadHash: string;
  payload: Uint8Array;
}

interface SyncReceipt {
  workspaceId: string;
  senderReplicaId: string;
  packetId: string;
  payloadHash: string;
  relayStreamId: string;
  durableCursor: string;
  integratedVersion?: WorkspaceVersion;
}
```

Native causal versions determine missing operations. A relay cursor orders
transport delivery and replay; it does not replace causal history. Bootstrap from
a validated snapshot, then exchange missing native updates. Loro's
[synchronization documentation](https://loro.dev/docs/tutorial/sync) describes
version-vector exchange and dependencies that may remain pending after import.

Required persistence sequence:

1. Commit a local mutation, its native update, and durable receipt in SQLite.
2. Record pending delivery transactionally or derive it reliably from the durable
   change journal and acknowledged native frontier.
3. Send the update; retry after disconnect or an unknown acknowledgement.
4. The relay validates workspace membership and payload identity, persists the
   packet, and acknowledges durable receipt.
5. A recipient validates and imports against an isolated state, then commits its
   state and inbox receipt before acknowledging integration.
6. Publish local invalidations after commit; refresh document and thread views.

Packets awaiting causal dependencies require their own durable queue. A normal
native snapshot alone must not be treated as preserving all unintegrated input.
Distinguish received, integrated, and rejected states. A duplicate packet with
the same bytes is harmless; reuse of its ID with different bytes is rejected.
Receipt lookup is scoped by workspace and authenticated sender/packet identity.
The receive watermark is a contiguous durably retained prefix of one relay stream,
not the largest cursor seen. Record packets beyond a gap separately. A receipt
for a client's own outgoing packet does not advance its receive watermark past
unreceived peer packets. Keep both watermarks separate from the integrated native
version vector, including when a packet is retained but awaits dependencies.

Prevent echo through native operation identity and known version vectors. Do
not compare serialized snapshot bytes: equivalent histories need not serialize
identically. Imported updates do not become new locally authored mutations.

Expose `sync.status` and `sync.changed` with connectivity, pending local count,
dependency backlog, latest durable relay receipt, and an actionable error. A
relay acknowledgement means the relay retained the update. It does not prove
that every disconnected peer has received it.

Use bounded queues, reconnect backoff with jitter, and batching that preserves
capture barriers. Keep frame and document limits explicit. Larger bootstrap
snapshots need bounded, hashed chunk transfer; do not silently truncate history
to fit the existing 8 MiB JSONL frame.

## 8. Concurrent editor admission and selective undo

Retain strict compare-and-swap admission for `document.edit`, reviewed proposals,
and permission-checked agent writes. Add a distinct collaborative editor method:

```text
document.edit_local {
  op_id,
  document_id,
  attachment_id,
  client_sequence,
  authored_base_version,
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
their operations into current canonical state. `authored_version` must reproduce
the submitted local snapshot. `document.version` describes the merged result;
it may contain concurrent effects. Selection capture pins the former.

This method requires a feasibility milestone. Reusing a native peer on a fork
that omits its later operations can collide with native counters. Conversely,
creating a fresh fork for every change and importing its effects does not
automatically make those effects local entries in the canonical undo manager.
Rigged already excludes canonical agent-fork imports from user undo.

One concrete candidate is a bounded authoring-segment design:

```text
AuthoringSegment {
  segment_id, logical_replica_id, attachment_id, document_id,
  native_peer_id, base_frontier, authored_frontier,
  next_client_sequence, state: active | sealed
}

UndoGroup {
  group_id, attachment_id, document_id, segment_id,
  operation_ids, native_counter_spans, state
}
```

An active segment owns a fresh native fork and its undo manager. Successive local
batches are genuinely local operations on that segment. Export their updates
into canonical state. When the editor adopts a merged base, seal the segment and
start another fresh-peer segment, requiring the new base to include previously
admitted local edits.

For undo on an older segment, import current canonical updates into that segment,
invoke its manager, and durably merge the resulting inverse operations. A logical
ledger coordinates undo/redo ordering across segments; peer and agent edits never
enter that ledger. Retain bounded segments and group editing gestures, rather
than allocating a full fork per keystroke. Restart can end the in-memory undo
session, consistent with the current implementation.

Before fixing this approach as the production contract, prove overlapping-edit
convergence, exact authored views, local-only undo across segments, collision-free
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
retain updated replica state until their editor attaches.

There is no general extension-origin field on document changes. Buffer events
while an apply is unresolved and suppress only a positively matched successful
projection. A blanket `ignoreChanges` flag can discard user typing. If application
fails, process intervening changes and recompute from the new view.

Native editor undo and Rigged selective undo have distinct behavior. Undo-stop
flags group native edits; they do not remove remote changes from native history.
Expose dedicated Rigged Undo/Redo and test that they preserve peer effects.

Separate three thread states:

| Dimension | Examples |
| --- | --- |
| Delivery | Saved locally, waiting for sync, acknowledged by relay |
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

The VS Code client uses the existing runtime grammar/query manifest. Map the
editor language ID to a configured grammar through `semantic.bind`; provide
configuration and diagnostics for unavailable parsers. Maintain parser and query
fingerprints. No fixed Rust/Python/JavaScript list is introduced.
Complete the binding barrier before annotation creation or assignment capture,
and restore it after sidecar restart or language changes. Explicit manifest
path/filename associations take precedence over an inferred unavailable grammar.
Binding completion may report unavailable semantic support; positional commenting
still proceeds with that status visible.

TextMate highlighting does not supply the native Tree-sitter artifact required
by this backend. Parser availability is a capability, not a prerequisite for
positional comments. Missing semantic support must leave exact selection capture
and ordinary discussion usable. Optional LSP enrichment can remain a later layer.

The source capture defaults to the existing fragment intent. Symbol/body intent
can be offered where parsing supports it. Original positional evidence remains
immutable even when semantic resolution follows a refactor.

On explicit assignment or a submitted `@rigged` mention, queue
`annotation.assign` after the annotation creation receipt, with its own stable
operation ID. The originating executor admits one durable task. Imported records,
rehydration, and background rendering never dispatch work. A submitted reply can
offer a separate assignment action; storing its text alone does not execute it.
Agent activity and reviewed proposals can use the existing runtime/ACP boundary.
Accepted proposals commit through `proposal.commit` before ordinary projection
updates the editor.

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

Replicated buffer synchronization is separate from writing physical files.
Rigged comment creation and projection do not call save, stage, or commit.
User-enabled editor autosave can still write a projected buffer. Independent
worktrees are the preferred deployment for independent replicas. If concurrent
saves to one physical worktree must be coordinated, add a cooperative
materialization owner; CRDT convergence alone cannot serialize arbitrary external
filesystem writers.

Ship a Node workspace extension so the sidecar, Git, and parser artifacts execute
on the checkout host, including supported remote extension hosts. Browser-only
virtual workspaces need a separate native-runtime alternative. See
[extension-host placement](https://code.visualstudio.com/api/advanced-topics/extension-host)
and [remote extension guidance](https://code.visualstudio.com/api/advanced-topics/remote-extensions).
Declare Workspace Trust support and avoid starting repository-configured
executables or native grammars in Restricted Mode.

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
| `extensions/vscode/src/transport/` | JSONL framing, pending requests, process lifecycle |
| `extensions/vscode/src/outbox.ts` | Durable submitted mutations and dependency ordering |
| `src/sync/` | Transport, enrollment, registration, native update validation and recovery |
| `src/workspace.rs` and `src/service.rs` | Representation, source admission, authored versions, retry fix |
| `lua/rigged/` | Shared join/sync contract, projection changes, user-visible sync state |
| `tests/` and extension tests | Multi-replica and real editor-host verification |

Share versioned JSON schemas or generated wire types between Rust and TypeScript.
Capability negotiation must identify automatic sync and collaborative admission;
an older binary should produce a clear compatibility diagnostic. Do not silently
downgrade the release experience to manual packets.

### Milestone A: freeze and validate the source contract

Implement LF representation admission, pre-enrichment idempotency, retained source
receipts, and the concurrent admission/undo prototype. Prove that a captured
selection can be reconstructed after overlapping local and remote edits.

### Milestone B: implement shared synchronization

Build explicit enrollment, coordinated first registration, durable relay storage,
incremental transport, recovery, and sync status. Demonstrate two independent Rust
replicas exchanging text and annotations automatically across disconnect/restart.

### Milestone C: build the VS Code vertical slice

Implement Git eligibility, exact selection capture, native composer, durable
submission, hydration, replies, and resolution. Connect it to the real sidecar
and relay, including offline submission.

### Milestone D: complete both editor adapters

Update Neovim enrollment/admission/projection to the same contracts. Validate
VS Code-to-Neovim and Neovim-to-VS Code propagation, concurrent typing, comments,
semantic movement, assignments, and local-only undo.

### Milestone E: package and enforce release gates

Produce compatible sidecar/VSIX artifacts and setup instructions for both clients.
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
| Known document edited/commented offline | Local durability and automatic later convergence |
| Unknown path used offline | Preserve pending work without a competing identity |
| Concurrent overlapping edits | Converged replicas plus correct authored source receipts |
| User types during remote projection | Preserve the local edit; reject/recompute stale projection |
| Duplicate, reordered, interrupted transport | No duplicate annotations, text effects, or dispatch |
| Pending causal dependency followed by restart | Retain dependency queue and complete integration |
| Lost mutation response and parser configuration change | Exact retry returns the original committed result |
| Reply and concurrent resolve | Preserve backend workflow/conflict semantics |
| Cross-file move or deleted selection | Retain original evidence and truthful attachment state |
| Move a thread while its reply composer is open | Preserve the existing composer during relocation |
| Immediate comment after restart/language change | Complete semantic binding before evidence capture |
| Explicit assignment retried or imported elsewhere | One admitted task at its executor; no import dispatch |
| Undo after peer or agent changes | Remove only the intended local effect |
| Multi-root, submodule, linked worktree | Correct repository, replica, and checkout binding |
| Checkout during queued work | Preserve work; do not publish it into an invalidated scope |
| Comment creation and normal projection | No Rigged-initiated save, stage, or commit |

The first complete demonstration is two differently typed clients, in distinct
replica stores, joined to the same workspace: select and post in VS Code, observe
the thread in Neovim without manual import, reply from Neovim, disconnect one
client, edit and comment on both, reconnect, and verify converged source and
discussion with preserved original evidence.
