# Teammates protocol v1

This reference covers the private owner protocol and its compatibility workflows.
For the separate workspace and agent connections see the [ACP v2 provider reference](acp-provider.md).
The [migration plan](design/acp-v2-provider.md) and [method inventory](design/acp-v2-methods.md)
record the cutover criteria for existing clients.

For ACP reads of Thread Memory, context and language information, use the
[versioned extension methods](acp-provider.md#pinned-evidence). The provider
uses the same owner projections and restricts queries to the attached Thread.
The private `memory.search` method searches conversation history and has no
workspace extension.

## Endpoint availability

`teammates serve` accepts workspace, Thread, discussion, Memory, language
and review operations. The socket also supports administration and scoped
guest projections when enabled. The command never starts a registry or
recovers execution jobs. Older execution publications appear as
`workspace.checkpoint` with their original sequence and version.

The private [automation client](../crates/automation/README.md) reuses
the local JSONL envelope for editor controls. Enroll separately with
`hello`, sending the editor's `client_instance_id`, `workspace_id` and
`stream_id` from the workspace connection. Require `acp_automation` and
matching IDs. Send `agent.list`, `actor.list`, `agent.start/get/events/cancel`,
`annotation.assign`, `task.get/list/handoff/accept`, `permission.respond` and
`responsibility.*` only to this endpoint. These operations reference jobs.
Every actual agent connection, prompt, update, cancellation and close uses
ACP v2. No profile or provider command can be supplied by a job request.

The original `session.*`, `run.*`, `buffer.*`, `proposal.*`, `document.capture`,
`memory.search` and direct-edit commands below are historical contracts for
[regression tests](../tests/compat/README.md). Start conversations on the chosen
ACP agent. The provider's `_teammates/document.capture` issues a scoped source
grant. Use the [local archive](../crates/teammates/README.md#historical-sessions)
to read old transcripts.

On the private workspace socket set `review_drafts: true` on integration
requests to include eligible child proposals from automation. The owner
checks task eligibility again on approval. Guest, delegated and public ACP
provider connections cannot select execution records.

## Workspace identifiers

Use canonical lowercase, hyphenated, non-nil UUIDs for routing, storage
and retries. A document keeps its UUID across edits and renames. A retry
reuses the exact operation UUID. New requests reject `uuid@number` IDs.

A pinned entity pairs its UUID with the observed `Version`. The version
contains a scope UUID and Loro state frontiers. It selects a causal checkout.
SQLite publication sequences order the local history. Configuration and
scheduling revisions remain numeric where their own contracts require it.

| Purpose | Rust representation | Protocol fields |
| --- | --- | --- |
| Route to a Thread | `ThreadId` | `thread_id` |
| Select a parent checkout | `Identifier<ThreadId>` | `parent.thread_id`, `parent.version` |
| Reopen a document | `Identifier<DocumentId>` | `document_id`, `version` on the selected Thread |
| Read the content node | `ThreadSnapshot` | Pin the corresponding version for file and annotation reads. |

A standalone `Identifier` serializes as `{"uuid":"…","version":"…"}`.
Existing endpoints keep their field names. The owner verifies the version
against the selected Thread and its fork boundary. A document UUID can
appear in several Threads, each with its own version namespace.

Earlier builds accepted operation keys such as `uuid@1` and `uuid@2`.
When reading retained Loro history the owner maps those keys to distinct,
deterministic UUIDs for replies, claims and operation references. Use the
UUID returned by the owner. The original Loro operations, Delta IDs and
SQLite receipts remain intact. The owner compares retries against the
original request fingerprint.

The owner uses UUIDv4 for new entities and derives reproducible UUIDv8
values from domain-separated SHA-256 inputs for deterministic identities.
The JSONL envelope still uses `v: 1` and per-connection request IDs.
Version tokens, content hashes, native Loro cursors, actor principal names
and provider aliases retain their own formats. Existing v2 workspaces need
no migration. The owner rejects v1 workspace databases and sync packets.

## Shared owner

Start `teammates serve --socket PATH --db FILE --root DIR`. VS Code, Neovim
and `teammates provider --socket PATH` connect to this one owner. See
[deployment and recovery](shared-server.md). All use UTF-8 JSONL, with the
same v1 envelope and 8 MiB limit as the compatibility transport below.

The Unix listener requires a private owner directory and a matching Linux peer
UID. Each local editor has workspace and review authority. The server supplies author and origin. Native
import, export, service records and executable configuration are unavailable
on the endpoint. SSH stream-local forwarding preserves the wire protocol.

For [WebSocket access](shared-server.md#websocket-access), upgrade
`GET /rpc` with `Authorization: Teammates-GitHub` for device sign-in or
`Authorization: Bearer <token>` for legacy members. Browser Origin headers,
unknown tokens and disabled methods are rejected. Use one v1 JSON object
per UTF-8 text message without newlines, up to 8 MiB. Answer ping frames.

GitHub connections receive an `auth.github` event with `user_code`,
`verification_uri` and `expires_in` in seconds. Display only the code and
direct the user to the fixed GitHub device page. Wait for `auth.ready`
before sending hello. The server closes the connection on denial or timeout.
The `teammates connect` bridge handles this exchange before forwarding JSONL
and emits the prompt to the editor. Bearer connections start with hello.

WebSocket hello returns `principal_id` as `github:<numeric-id>` with
`username` for verified GitHub accounts, or `member:<name>` for tokens.
Both have the `shared_discussions` capability and receive no workspace
notifications. The server checks grants on every request.

| Method | Parameters and result |
| --- | --- |
| `shared.list` | Returns `items` with `id`, `kind`, `title` and optional `reply`. |
| `shared.read` | Send `kind` (`session` or `thread`) and `id`. Append the returned `text`. Optional `author_lines` contains zero-based line numbers within each page for user avatars. Until `done` is true, pass `next` as `after`. |
| `shared.reply` | Send a shared thread's `id`, `body` and stable `op_id`. Requires explicit reply permission. Returns `posted`. |

The owner socket methods below are unavailable on WebSocket connections.

Send a fresh request ID per connection. The first frame is

```json
{"v":1,"id":"1","method":"hello","params":{"client_instance_id":"0ec9ef73-8eea-531b-8385-086724607428"}}
```

The response includes `workspace_id`, `stream_id`, `principal_id`, `username`,
`connection_id` and the capabilities `automatic_sync`, `edit_local` and
`normalized_lf_v1`. A new hello fences the previous connection for the same
journal. A client ID is a routing identity, never a credential. Mutations
use stable external `op_id` values. The actor qualifies IDs with UID and
client identity before SQL, Loro, claim, assignment and commit admission.
Use returned opaque claim IDs unchanged in `supersedes`. Retry the exact
request under a fresh transport ID after losing an acknowledgement.
Ephemeral connection and attachment metadata do not enter a fingerprint.
An annotation retry checks public inputs before consulting the parser.
The first receipt retains its derived evidence. Reads can report a different
current semantic projection.

The local `username` is a display name resolved once per owner process from
GitHub CLI's OAuth login, then Git `user.name`, then the Unix principal. The
server ignores client-supplied `author` and `username` on the socket. New
thread records store the resolved name. The stable principal remains in the
request fingerprint so a retry after a login change returns the first receipt.
WebSocket reply authors are `github:<login>` or `member:<name>`.

The private socket provides `access.list` to list verified accounts,
`access.grant {id, access: {threads, sessions, reply}}` to replace a
numeric account ID's grants and `access.revoke {id}` to remove them.
The owner checks item IDs before saving. A new login has no grants.

### Subscriptions

The connection subscribes to bounded invalidation notices before hello.
`workspace.subscribe {}` returns a pinned snapshot token
`{workspace_id,stream_id,sequence,version}`. Read its contents with
`workspace.page {version,kind,offset}` where kind is `documents` or
`annotations`. Start at zero and advance by the number of IDs returned
until a page has fewer than 128. Read each ID with the same version.
`annotation.list` optionally accepts a pinned version for smaller views.

`workspace.available` carries a newer head. Fetch
`workspace.changes {stream_id,after}` for up to 64 ordered events after
the last contiguous received sequence. Each event carries its sequence,
method and native version. Workspace events can include the originating
client, external op, document and annotation IDs. A subject identifies
a session, task, grant or proposal for other domain invalidations.
The enclosing sequence is the head, which may exceed the last event
on the page. Resume from the last received event. On a gap or
`resnapshot` reacquire a pinned view. Check workspace and stream identity
before resuming the journal. Slow readers can be disconnected after
falling behind the 64-event broadcast ring or a 15-second write timeout.
The publication log remains available across reconnects.

An operation receipt only acknowledges that operation. Clients persist
receive progress independently and refresh affected views, including
after restart. Projection can lag while an edit or capture is pending.
The native version is opaque and never compared numerically.

### Default Thread history

The owner advertises `thread_history` over local JSONL and the private
socket. Each Workspace has one default Thread containing its files and
discussions. Existing `annotation_id` values identify discussions within
that Thread. Existing clients can omit `thread_id`. An unknown Thread
returns `thread_mismatch`. Restricted guests retain their existing
discussion grants and cannot enumerate the owner's history.

1. Call `thread.read {}` for a pinned snapshot. It returns `workspace_id`,
   `root_id`, `thread_id`, `parent`, `version`, `stream_id`, `inherited_through` and `through`.
   The default Thread has a null parent. Each owner and Thread has its own stream.
2. Pass that snapshot as the parameters to `thread.history`. The required
   keys are `thread_id` and `stream_id`. The inclusive upper bound `through`
   defaults to the current head. The exclusive lower bound `after` defaults
   to zero. The page size `limit` defaults to 64 and is clamped to 1–64.
3. Read `items`. Until `done` is true, set `after` to `next`, preserving the
   original `through`. On `resnapshot`, request a new snapshot. Keep this
   cursor separate from the publication cursor used by `workspace.changes`.
4. To inspect an edit, pass the item's `file_id` as `document_id` to
   `document.read` with the desired version. Use `discussion_id` as
   `annotation_id` with `annotation.read`. A file may first exist at the
   authored result of its creation.

| Item field | Meaning |
| --- | --- |
| `delta_id`, `method` | Stable identity across retries and replication, and the originating Workspace method. New local mutation receipts include the ID. |
| `origin_thread_id`, `inherited` | The originating Thread and whether the Delta belongs to the inherited prefix. Use the origin for historical version tokens. |
| `actor` | An identity with `kind` (role), `id` (UUID), `name` and effective `grants`. A spawned agent also has `parent_id` (the delegating actor’s ID). Unknown authorship and server status events use null. |
| `file_id`, `discussion_id`, `task_id`, `run_id` | Optional links to the document incarnation, annotation, assignment and execution. |
| `base_version` | The source version used for the mutation. An offline chain resolves `previous_op` to its preceding authored version. Commands without an explicit source use the owner head at admission. |
| `authored_version` | The result of the author's operation before the owner adds its operation metadata. A detached edit can exclude concurrent changes already present at the owner. |
| `before_version`, `after_version` | The owner's versions around local integration. Multiple imported Deltas can share this pair. |
| `sequence`, `source` | Local admission order and provenance (`local`, `imported` or `legacy`). Use the native versions for causal relationships. |

The `kind` field carries one of two roles, `human` or `agent`. Only an agent
can have a parent. Actors without a parent omit `parent_id`.
The parent link describes delegation. It grants no permissions. Imported
identities and historical records cannot confer local authority.

Editor access is separate from tool permissions. The private owner can
invoke editor methods. Shared connections can list and read shared resources.
Only a human with reply access to a specific thread can forward a reply
to the editor dispatcher. Tool grants cannot authorize editor methods.

The owner configures [agent grants](../README.md#actor-permissions)
per ACP profile. Without a policy, missing grants default to false.
Human actors carry all three grants. The owner checks tool requests
independently of advertised capabilities. A forwarded
task, peer question or spawned run can use only the read grants common to
the source and destination profiles.

An Actor's `name` records its display name at the time of the operation.
Use `actor.id` for identity across renames. This is the UUID previously
returned in `actor.uuid`. Records with the old string ID and separate `uuid`
field must be converted before deserialization.
The owner derives a stable UUID from the principal or configured agent key.
Each spawned agent gets a fresh UUID and uses its delegator’s `actor.id`
as `parent_id`. In Memory evidence, `actor_id` equals the author’s `actor.id`.

Two local editors running under the same UID share a Human Actor and retain
separate edit journals. GitHub replies use the numeric account ID. Changing
a display name or supplying an `actor` parameter cannot change attribution.
For a committed proposal the Agent is the author of the edit. Follow its
`run_id` to the task events and their `task_id` to the Human assignment.

Migration keeps earlier receipts unchanged and leaves unverifiable fields
null. A historical bulk import remains a single receipt. On new imports,
previously unseen operations are indexed once. Imported identities describe
the sender's claims and confer no local authority. Reading or importing
history never dispatches work.

### Thread trees and Worktrees

The owner advertises `thread_tree`. The default Thread adopts the original
version format and keeps its existing change feed. A child has an immutable
`parent` link containing the parent Thread ID and fork version. The owner
issues a new version token for the child, even when both views contain
identical text. Versions from another Thread are invalid.

Keep the `thread_id` and `version` returned by `thread.read` together. The
ID selects a history. The token identifies a checkout in that history.
For compatibility, the primary Thread uses the full Workspace ID as its token
prefix and a separate, derived ID for routing. A child uses its Thread ID
for both. Clients should pass tokens through unchanged. Replacing the prefix
cannot supply the fork marker required to read a child checkout.

On import, each new operation must declare the selected Thread's version
namespace. The owner verifies its Delta ID, base and authored versions, and
their causal order. Inherited operations retain their original namespace.
The token format and deterministic Delta IDs remain unchanged.

| Method | Parameters | Result |
| --- | --- | --- |
| `thread.list` | Optional `include_subagents`, `limit`, `revision`, `offset` | Workspace-wide recent Threads, most recently updated first. Requires an unbound owner connection. |
| `thread.read` | Optional `thread_id` | Current Thread metadata and an inclusive history bound. |
| `thread.ancestry` | Optional `thread_id`, `limit` | Immutable fork edges from the selected Thread toward the primary Thread. The primary has an empty chain. |
| `thread.fork` | Parent `thread_id` (defaults to the root), optional published `version` (defaults to the head on first execution), stable `op_id` | Child ID, parent link, initial child version, Workspace ID, Root ID and initiating Actor. Repeating the request returns the original receipt after the child advances. |
| `thread.children` | Optional parent `thread_id`, `after`, `through`, `limit` | Direct children in creation order, with their original fork receipts. Use the returned `next` as `after` and keep `through` fixed. |
| `worktree.list` | Optional `thread_id`, `root_id`, `version`, `offset`, `limit` | A logical directory manifest. Each file carries its ID, path candidates, content hash, byte length and retirement state. Reuse the returned version and pass `next` as the offset until `done`. |

The owner advertises `thread_list` and `thread_ancestry`. Each listing entry
includes `thread_id`, nullable `parent_id`, `kind`, `version`, `inherited_through`,
and creation and update times (`created_at`, `updated_at`) in Unix milliseconds.
The default list includes `primary`, `fork` and `scheduled` entries. Set
`include_subagents` to true to include `subagent` entries. Preserve this filter
and `revision` and pass `next` as `offset` until `done`. A fork or publication
changes the revision. On `resnapshot`, restart at offset zero.

For ancestry, each item contains the child's `thread_id`, its `initial_version`,
the exact `parent` pair (`thread_id`, `version`), and `inherited_through`.
When `done` is false, use `next` as the next `thread_id` on an unbound owner
connection. Both methods default to 64 items and clamp `limit` to 1–64.

For example, suppose B forked from A after Delta 3 and C forked from B
after Delta 5. Reading C's ancestry yields C → B at 5, followed by B → A
at 3. Neither edge follows later edits. `thread.read` and `thread.history`
on C return the direct parent and `inherited_through: 5`. Set `after` to 5
to read only changes made in C. To access an inherited Delta at its own
checkpoint, use its `origin_thread_id` and `after_version`. A publication
can contain several Deltas, so a sequence number alone cannot identify a
forkable checkpoint.

For example, to compare a proposed edit with its source, read the parent
with `thread.read`, then call `thread.fork` with that version. Historical
forks can also use the originating Thread's `after_version` from a history
entry. Detached `authored_version` values alone may lack the corresponding
operation record. Only published checkpoints can serve as fork points.

Use the returned child ID on every child document, annotation and
synchronization call. Pass the **child** version to `document.edit_local`.
The first edit in a client, Thread and file chain uses sequence 1.
Subsequent edits can use `previous_op` from that same chain. Keep queued
commands with the original binding, including during disconnection.
The owner scopes receipts, undo state and streams separately. A fork never
advances the parent's version or publication cursor.

The inherited prefix shares the original Delta IDs. Its version tokens
remain scoped to the origin. To read historical evidence, send the item's
`origin_thread_id` and original version on an unbound owner connection.
To read current child text use the child's ID and version instead. A reply
on the child creates a new local Delta. It leaves inherited records intact.

**Private socket.** To bind an editor, include the child `thread_id` in
`hello`. Require the echoed ID and `thread_tree` capability before sending
any queued mutation. Repeat that ID on every request. Missing or different
IDs fail with `thread_mismatch`. Reconnect to switch bindings. An unbound
owner may instead address each request explicitly. `workspace.subscribe`
selects one notification stream per connection. Child changes emit
`thread.available`. Resume with `workspace.changes` using the same Thread
and stream. Default subscriptions continue to receive `workspace.available`.

**Scope.** The initial Worktree covers one root and registered text only.
Provide an explicit seed for child `document.open`. The owner never checks
out files during a fork. Child execution, shared guest grants, default
language services and merge approval remain unavailable. Offline
administration can exchange snapshots between replicas of the same child
with a common fork checkpoint. The envelope and native ancestry must agree.
A child packet cannot bootstrap a sibling or publish into its parent.

### Thread Memory

The local JSONL service and private socket advertise `thread_memory`.
These methods read registered files, Discussions and committed history.
They make no model calls, scan no checkout files and never advance a
publication cursor. The separate `memory.search` method still returns
private session events. WebSocket guests cannot query either index.

| Method | Required input | What a match means |
| --- | --- | --- |
| `memory.for_file` | Exactly one of `file_id` or `path` | The File ID exists in this view, or the full relative path is a current, historical or retired spelling. |
| `memory.for_thread` | None | Each registered File ID in the selected view, including inherited and retired files. |
| `memory.related` | Nonblank `query` up to 4096 UTF-8 bytes | A File ID, path, filename, Actor ID, Discussion ID, symbol, source text, comment or reply matched, or a syntax link led to this file. |

For example, after `src/client.rs` moves to `src/transport.rs`, these
requests can find the original File ID by either path or by a discussion
about cancellation.

```jsonl
{"v":1,"id":"m1","method":"memory.for_file","params":{"path":"src/client.rs"}}
{"v":1,"id":"m2","method":"memory.for_file","params":{"path":"src/transport.rs"}}
{"v":1,"id":"m3","method":"memory.related","params":{"query":"cancellation backoff","limit":5}}
```

**Select a view.** Omit `thread_id` for the default Thread. Supply a
published `version` from `thread.read` to pin the view, or omit it to
use that Thread's head. The owner checks optional `workspace_id` and
`root_id`. A detached authored version alone cannot prove which history
entries were visible. An unpublished version returns `unavailable_history`.

The default `scope` is `active`. An unbound owner can request
`"scope":"selected"` and supply `threads` as an array of one to three
additional, distinct `{"thread_id":"693d64aa-645c-5128-a17b-bc608b9546e2","version":"…"}` pairs. Each
pair needs its own published version. A socket bound to a child must
include that child's ID on each request and omit `threads`. An inherited
citation can identify a parent checkpoint without searching its later work.

**Read a result.** Each entry in `items` identifies a File–Thread pair
at a specific `version`. Inspect `match`, `path_candidates` and `retired`.
A reused path can yield multiple IDs. When `memory.for_file` returns
`ambiguous: true`, inspect all pages and select by ID. A query by ID also
preserves concurrent path candidates. Never use the first path as proof
of identity.

- Open a hit with `document.read` using its `thread_id`, `version` and
  `file_id` as `document_id`. Spans use UTF-8 byte offsets. The first 16
  Discussion IDs and spans are included with independent overflow flags.
  Use `annotation.list` at that version for the complete association list.
- When an `excerpt` names a Discussion, pass its `discussion_id` as
  `annotation_id` to `annotation.read` at the hit's version. The optional
  `reply_id` identifies the matching reply. A Discussion can associate
  both its original file and a later binding.
- Each `evidence` entry has its own origin Thread, File ID, path, Delta ID
  and publication version. Use that tuple to reopen the source. After
  rebinding, the cited File ID may differ from the hit's. The owner
  includes available matching, latest and creation receipts, deduplicated
  by Delta ID per hit. Legacy authors may be null. Imported attribution
  remains a claim. For the complete sequence use `thread.history`.
- The response includes `coverage` for each requested view with the
  inclusive history bound `through`. For search, compare `indexed_files`,
  `definition_coverage` and `reference_coverage` with `active_files`.
  Coverage counts files. Missing or incomplete syntax queries leave
  lexical lookup available. A `name_only` symbol link is a candidate.
  Reopen both byte ranges before relying on a cross-file connection.

**Page and replay.** The default `limit` is 10, clamped to 1–30. While
`done` is false, resubmit the same query and scope with the returned
`version`, `index_revision` and `next` as `offset`. A nonzero offset
requires a version. A changed parser revision returns `resnapshot` when
the caller supplies the old revision.

The owner caches one view per selected Thread, up to four at a time.
Changing the pinned version replaces that Thread's view. Revisiting an
older pin reconstructs its files and evidence from the committed Loro
checkout and SQLite history prefix. Each file records its current and
historical paths. Filename searches inspect those same paths. Reply
citations resolve the operation at the pinned checkout.

Only `memory.related` builds the view's in-memory FTS5 corpus and symbol
index. A parser configuration change invalidates that index. Each Thread
has independent BM25 statistics.
Exact lookup includes retired file identities. Full-text and syntax
indexing cover live files, with a 16 MiB source and message budget per
view. `index_truncated` signals a budget omission. Search treats up to
32 alphanumeric terms as literal alternatives. Ranking adds reciprocal
ranks with offset 60 and weights 3 for exact identity, 2 for syntax and
1 for lexical hits. One step from a definition to a possible reference
or vice versa earns half the seed score. The owner uses up to 30 seeds
and examines up to 100 links per view. `results_truncated` signals that
a retrieval limit was reached. Pagination covers the resulting set.

### Agent tasks

The automation socket advertises `agent_tasks`. Each [configured profile](../README.md#agent-tasks)
selects an ACP endpoint. Requests cannot override credentials, command,
provider, instructions or policy. A selection request uses `agent.start`
with `op_id`, `thread_id`, `selection`, `prompt` and optional `agent_id`
and `source_hash`. The selection contains `document_id`, `version`, `start` and
`end` in UTF-8 bytes. `annotation.assign` accepts review mode only.
Both return the actual execution Thread, which may be a new child.
Use the following steps for a file task.

1. Call `actor.list` to get `actors` with `actor_id`, `name`, `id`, `model`, `profile_revision`,
   `allow_read_file`, `allow_read_context` and `allow_drafts`. The revision hashes the profile without the secret.
2. Use `thread.read` to get `thread_id` and `version`. Take the `file_id`
   from `memory.for_thread` or the `document_id` of a known document.
3. Send one task as a prompt. Replace the example IDs with the returned values.

```json
{
  "v": 1,
  "id": "request-17",
  "method": "agent.start",
  "params": {
    "op_id": "bb4787c6-a6fb-5c57-8ed0-a24942da81ac",
    "actor_id": "review",
    "thread_id": "2462e2e0-5c56-5c0b-a964-418de3e52c31",
    "version": "retained-version",
    "file_id": "d2fef2e1-7d4f-58e6-89da-5319ce0ce6ee",
    "prompt": "Check whether the latest change preserves retry behavior.",
    "limits": { "max_model_calls": 4, "max_tool_calls": 6 }
  }
}
```

The owner can set a display `name` on an agent profile. It defaults to the
profile key. Send the profile route in `actor_id` (for example, `review`)
for routing and permission checks. The `id` field is the actor ID. The start
receipt and `agent.get` include the `actor` captured at launch. An approved
draft retains that identity even if the profile changes before approval.

The start receipt includes `run_id`, `session_id`, `generation` (initially
`"0"`), `status` (initially `running`), the pinned identifiers and the profile
revision. Each run has a dedicated session. Task sessions are omitted from
`session.list` and `memory.search`. Save the handle or retry the original start
command. The session, pinned capture, manifest and command receipt commit
before the first ACP prompt.

| Request | Parameters | Result |
| --- | --- | --- |
| `agent.get` | `thread_id`, `run_id` | Current handle, limits, answer and optional `draft` with base snapshot, replacement lines and reason |
| `agent.events` | `thread_id`, `run_id`, optional decimal string `after_sequence` and integer `limit` from 1 to 100 | Ordered `events`, `next_sequence` and `done` for the current tail |
| `agent.cancel` | `thread_id`, `run_id`, `generation`, fresh `op_id` | Cancellation receipt with incremented generation |

Retry `agent.start` or `agent.cancel` with identical parameters and a fresh
transport ID. Reusing an operation ID in the same Thread and client journal
with different input fails with `idempotency_conflict`. Replays return the
original receipt even after a restart. Use `agent.get` for current status.

A request accepts one live, unambiguous file of up to 256 KiB at a retained
version and a prompt of up to 64 KiB. The optional limits default to 8 model
calls and 16 tool calls. Clients may lower either limit, with a minimum of
one model call and zero tools. The worker has a 180-second deadline.
The Rig endpoint enforces the model call limit and requests at most
8,192 output tokens per turn. The owner can enforce callback limits
for any endpoint. It cannot observe private inference inside a command.

#### ACP task callbacks

The owner advertises `_meta["teammates/tools"]` in the client capabilities.
`session/prompt.params._meta.teammates.task` carries `limits`, `peers`,
`subagents` and, when file or context access permits, `file_id`.
Only the active root session may send requests. A batch looks like this.

```json
{
  "jsonrpc": "2.0",
  "id": 4,
  "method": "_teammates/tools",
  "params": {
    "sessionId": "session-from-session-new",
    "calls": [
      {
        "call_id": "read-1",
        "name": "read_file",
        "arguments": { "file_id": "d2fef2e1-7d4f-58e6-89da-5319ce0ce6ee" }
      }
    ]
  }
}
```

Each batch must contain at least one call with a distinct, nonempty ID
of at most 256 bytes. The client assigns a turn to the batch and checks
the remaining turn and tool budgets before dispatch. Results form an
array in call order. The single-file callbacks `_teammates/read_text_file` and
`_teammates/propose_edit` use the same receipt checks. For task context
send `_teammates/context` with `name: "memory_for_file"` and the assigned
`file_id` in `arguments`.

| Tool | Arguments | Owner response |
| --- | --- | --- |
| `read_file` | `file_id` | Pinned LF text, path, hash and version |
| `memory_for_file` | `file_id` | Pinned edit evidence and discussion IDs for the assigned file |
| `propose_patch` | `read_receipt`, `text`, `reason` | A single review proposal with full replacement text, at most 256 KiB |

The `read_file` and `memory_for_file` tools require `allow_read_file` and
`allow_read_context` respectively. Each tool result carries a `receipt_id`, including denials with an `error`.
Drafts require `allow_drafts: true` and a successful `read_file` receipt
from an earlier turn of that run and generation. An identical repeated call
ID returns the saved result. Changed arguments fail the run. The draft,
result event and receipt commit together. No tool applies edits.

`agent.progress` is a notification with `thread_id`, `default_thread`,
`run_id` and `kind`. Use `agent.events` to inspect `acp.request_prepared`,
`acp.request_outcome`, tool receipts and terminal events. The Rig server
also sends `_teammates/model_event` with `sessionId`, `kind` and `payload`.
It records `model.requested` before inference and `model.responded` with
text, calls and usage before tool dispatch. These events confer no grants.
`run.failed` carries a diagnostic code. Cancellation signals `session/cancel` on an active prompt and fences late results
before aborting the worker. An outstanding provider call may still incur
charges. Restart marks unfinished runs `interrupted` and never resends them.

Inspect `agent.get.draft` and use `proposal.reject` to decline. For a
completed default Thread run, send `proposal.commit` with `proposal_id`,
`document_id`, `expected_version` equal to the draft's `base_version` and
a fresh `op_id`. The owner rechecks the generation, Thread, file identity,
path and text history. Approval updates the shared document. Disk remains
unchanged. Editor-side `proposal.prepare` is disabled for task drafts.
Use the reviewed integration path below for a child draft.

### Agent coordination

The automation client advertises `agent_coordination`. A new `agent.start`
receipt contains a stable `task_id` and integer `revision` starting at zero.
Older runs may have null values. Existing clients can continue to run a
single reviewer. Configure eligible recipients on the owner and explicitly
enable additional runs in the start request.

```json
{
  "v": 1,
  "id": "request-18",
  "method": "agent.start",
  "params": {
    "op_id": "a79327f9-19ec-55f5-9875-525b583431fb",
    "actor_id": "review",
    "thread_id": "c1635e96-bbef-54ad-849c-68f79d6c4dc6",
    "file_id": "fd8f0076-6fa3-5ab5-9056-044b52ad98cd",
    "version": "retained-version",
    "prompt": "Ask two peers about the retry condition. Delegate a minimal correction to a writer.",
    "limits": { "max_delegations": 3 },
    "delegate_drafts_only": true
  }
}
```

`actor.list` returns the configured `peers`, `subagents` and
`accept_handoffs_from` arrays of agent IDs. All three default to
empty. The owner validates each name on startup and rejects self references.
Only listed targets are eligible. Allow a provider only when it may receive
the question or task, the pinned file and its evidence. A recipient starts
with its own instructions and the submitted question or task. The owner
does not copy the caller's transcript.

| Task tool | Arguments | Scope and result |
| --- | --- | --- |
| `message` | `actor_id`, `question` | A read-only peer answers on the same Task, file, Thread and version. The assignee remains unchanged. |
| `spawn_agent` | `actor_id`, `task`, optional `name` | A newly spawned agent and Task work on the same file in an isolated direct child. Both profiles must allow drafts. The response may include a `proposal_id`. |

The orchestrator can provide a readable `name` such as `Retry reviewer`.
Omitting it uses the recipient profile's name. Both kinds of display name
must contain non-whitespace text, have no control characters and fit in
256 UTF-8 bytes. The owner supplies the UUID. The result includes the
child's `actor` and the routing ID of its profile in `profile_actor_id`.

Questions and tasks must be nonempty and at most 16 KiB. The owner supplies
the Thread, version, file and permissions. The model cannot pass overrides.
`delegate_drafts_only` disables the coordinating run's own draft tool. Both
editors use this flag on the default Thread for coordinated reviews, so a
spawned agent's proposal appears in the direct child's usual review path.

`limits.max_delegations` is a lifetime cap of 0–3 additional runs, default
zero, shared by the two tools. Each recipient gets at most four model calls
and four tool calls, capped further by the caller's per-run limits.
Recipients cannot start other runs. A coordinator with default per-run
limits and three slots can therefore issue up to 20 model requests and
28 tool calls across the group. The coordinator's 180-second timeout
includes waiting. No worker holds a database transaction during inference.

For each admission, a single transaction records `tool.called`, the new
run and its capture, the link keyed by caller, generation and call ID,
`coordination.started` and any new Thread. The owner dispatches after commit.
Calls in one response can run concurrently. The event log records reply
arrival order. The ACP client returns paired results in request order.
Identical retries reuse the receipt without consuming another slot.
A changed call body under the same ID fails the run.

Use `agent.get` on the parent to inspect `dependents` and the active run IDs
in `waiting_for`. Each dependent has a handle, `kind`, `call_id` and
`profile_actor_id`. Inspect its own `agent.get` with its Thread and run IDs
for the `parent` link. Cancelling a dependent returns a `dependent_cancelled`
tool error to the caller. Cancelling or failing a coordinator fences every
running dependent in the same transaction. A restart interrupts active
runs without repeating provider requests. The owner retains partial
results. A delegated proposal enters `integration.list` only after both
runs complete. A clean approval attributes the Delta to the spawned agent and
records the delegator, run and task. A human resolution keeps human authorship.

#### Transfer an active task

Handoff uses two explicit owner requests. The receiving profile must list
the current Actor in `accept_handoffs_from`. For example, put
`"accept_handoffs_from": ["review"]` on `writer`. The private
owner accepts on behalf of that configured profile. Neither tool calls
nor WebSocket guests can authorize a transfer.

1. Send `task.handoff` with the active `thread_id`, `run_id`, `generation`,
   `task_id`, `revision`, the proposed recipient `actor_id` and a fresh
   `op_id`. Save the returned `offer_id`. Another offer supersedes it.
   The original run remains active while the offer is pending.
2. Send `task.accept` with the same identifiers, the selected `offer_id`
   and a new `op_id`. The owner checks the current run, generation, revision,
   latest offer and recipient profile revision. The transaction cancels the
   predecessor and its live dependents and records the successor before
   dispatch. Stale acceptance cannot replace a newer assignee.
3. Use the returned handle. The successor keeps the task ID, original
   prompt, file and version. Its revision increases by one. It receives a
   fresh per-run budget, no delegation, and draft permission only if both
   runs allow it. `agent.get` exposes `handoff` on the old run and
   `predecessor` on the successor. Dependent runs cannot transfer tasks.
   Retry either command with its original operation ID for the saved receipt.

### Recurring responsibilities

The private owner advertises `responsibilities` over JSONL and its local
socket. WebSocket members cannot create, inspect or activate rules. A rule
belongs to one Thread, one File ID and one configured Agent. Forking
a Thread or exporting a workspace carries no schedule or credential.
Set `allow_schedules` on the owner profile to opt in. It defaults to false.
`actor.list` reports this permission, `allow_drafts` and the profile revision.

Save a definition with `expected_revision: 0`. This example uses Friday
at 09:00 in Seoul. Substitute the IDs from `thread.read` and `document.read`.

```json
{
  "v": 1,
  "id": "save-1",
  "method": "responsibility.set",
  "params": {
    "op_id": "6b46a005-7373-5420-a7a9-ef1c63bcabce",
    "expected_revision": 0,
    "thread_id": "b00b766c-f323-510f-8d0b-bf753bc2d25e",
    "file_id": "30fb6bb7-a8c4-5031-bca3-01182b1f456e",
    "actor_id": "review",
    "template_id": "reliability",
    "trigger": { "kind": "weekly", "timezone": "Asia/Seoul", "weekday": 5, "hour": 9, "minute": 0 },
    "allow_drafts": false
  }
}
```

Use the returned `responsibility_id`, `thread_id` and current revision
for subsequent commands. Each mutation needs a fresh `op_id` and
`expected_revision`. An identical retry in the same client journal returns
its original receipt. A conflicting reuse fails. An outdated revision
fails with `stale_revision`. All times are Unix seconds unless noted.

| Method | Input and effect |
| --- | --- |
| `responsibility.templates` | Returns `items` with `template_id` and `prompt` for `reliability` and `explain_change`. |
| `responsibility.set` | Save an inactive revision. Include `responsibility_id` to replace an existing definition. Supply exactly one template ID or a nonblank `prompt` of at most 64 KiB. The file must be live, unambiguous and at most 256 KiB. Drafts default to disabled. |
| `responsibility.run` | Run once at the current head, including while inactive. Returns the admission or denial receipt. Leaves the automatic cursor and activation unchanged. |
| `responsibility.activate` | Activate an inactive interval, weekly or change rule. Sets its next time or begins observing future committed edits. |
| `responsibility.pause` | Create an inactive revision. Atomically cancel any active run and fence late completions, including manual runs. |
| `responsibility.approve_feedback` | Supply a finished or denied `occurrence_id` of the current revision and the full replacement `prompt`. Records `feedback_from` and preserves activation, next time, cursor and any blocker. The model cannot approve feedback. |
| `responsibility.get` | Supply Thread and responsibility IDs. The current definition includes `next_at`, `running_run_id`, `blocked` and the latest notification when available. Add `revision` to read an immutable definition with action and change time. |
| `responsibility.list` | Supply `thread_id` and optional `file_id`. Returns up to 16 current definitions. |
| `responsibility.events` | Supply `thread_id` and optional `responsibility_id`. Returns up to 32 durable notifications. |

For either list, start with `after: 0` and pass `next` as `after` until `done`.
Retain the event cursor for the same filter after reconnecting. Use
`responsibility.progress` as a live hint on the source Thread. A notification
identifies the occurrence, Task, revision, slot, scheduled and admission
times, pinned `source_version`, optional `delta_id` and `coalesced` count.
It also includes `sequence`, `status`, and either `denial` or a Run handle.
For the answer, use `agent.get` with `run_id` and `run_thread_id` as its
`thread_id`. Its `responsibility` field links back to the source Thread.

| Trigger kind | Policy |
| --- | --- |
| `manual` | Only supervised runs. |
| `interval` | Positive integer `every_seconds` up to 4,294,967,295. First due one interval after activation. Later times stay aligned to that anchor. |
| `weekly` | IANA `timezone`, ISO `weekday` from Monday 1 to Sunday 7, `hour` 0–23, `minute` 0–59. Skip a nonexistent local time and use the first instant of a repeated one. |
| `on_change` | `debounce_seconds` from 0 to 86,400. Observe local edits, replacements, renames, undo, redo and retirement on the selected Thread and File ID. The newest matching Delta pins the input. Ignore imports, historical indexing, other files, forks and duplicate deliveries. Retirement blocks dispatch, even if a replacement uses the old path. |

The owner checks once a second while serving. It allows one active Run per
responsibility and four concurrent responsibility Runs overall. Each uses
at most eight model calls and sixteen tool calls. Delegation and handoff
are disabled. Drafting requires explicit permission in both the definition
and profile. Every draft-capable Run uses a fresh child of the source
Thread. Only human approval through reviewed integration can apply it.

After downtime or overlap, admit only the latest eligible slot. `coalesced`
counts earlier slots or edits combined into it. A single SQLite transaction
records the unique occurrence, Task ID, notification, cursor advance and
any child, session, snapshot and Run before provider I/O. A crash after
admission interrupts the Run on startup. Recovery never retries that slot.
This guarantees unique local admission. A provider may have processed an
interrupted request.

Automatic denial consumes the slot, records a reason and blocks automatic
dispatch without creating a child or contacting a model. Check the profile,
credential, file and path. Restore authorization, pause and reactivate.
Changed profiles require a newly saved definition or restoration of the
original profile. A manual check leaves any automatic blocker in place.

### Reviewed Thread integration

The owner advertises `thread_integration` over local JSONL and its private
socket. Every request supplies `thread_id` for the **target parent**. Select
a direct child by `source_thread_id`. An editor enrolled in a child must
reconnect to the parent to approve a change into that parent. WebSocket
members cannot call these methods.

| Method | Other parameters | Result |
| --- | --- | --- |
| `integration.list` | `file_id`, optional integer `after` | Direct children with pending completed task proposals or document history for the file. Follow `next` until `done`. Each live page has up to 50 entries. |
| `integration.prepare` | `source_thread_id`, `file_id`, optional `proposal_id` | Immutable three-way comparison and deterministic UUID `candidate_id` |
| `integration.get` | `candidate_id` | Original comparison with verification and commit receipt when available |
| `integration.resolve` | `candidate_id`, `text` | New candidate from the complete LF resolution, with `resolver` and `resolved_from` |
| `integration.verify` | `candidate_id` | `verification_id` and evidence from a scratch Loro snapshot round trip |
| `integration.commit` | `candidate_id`, `verification_id`, `op_id` | Durable receipt with approver, source version, target version, file ID, path, content hash and target Delta ID |
| `integration.reject` | `candidate_id` | Reject the associated task proposal. For ordinary child edits simply close the review. |

A typical review uses `thread.read` and the current document ID to locate the
parent and file. Run `integration.list`, then pass the selected item to
`integration.prepare` using its source and proposal IDs. Omit `proposal_id`
to consider only the child's published edits. Including it overlays the
draft on the child in memory after checking its original file, path, text
history, generation and run status. No child data is mutated.

The comparison contains `base_text` at the original fork, `target_text` at
the current parent, `source_text`, all three paths and versions, the
destination `path`, `source_delta_ids`, optional `draft` metadata, proposed
`text`, `result_hash`, `status` and `conflicts`. The candidate UUID derives from those fields.
A rename in either Thread follows the File ID. A missing or retired file,
ambiguous path, occupied destination or divergent rename requires separate
reconciliation. The first release handles one existing file up to 256 KiB
and up to 1,024 child document Deltas. No child discussions or unrelated
files enter the parent. Candidate snapshots are private to the owner database.

Clean changes use a line-based three-way merge preserving LF boundaries.
The unmatched region of each comparison is limited to two million LCS
matrix cells. Conflicts include one-based `start_line` and `end_line_exclusive`
in the base plus competing text. Edit the marker-filled `text` and call
`integration.resolve`. Review and verify the new ID. The old verification
cannot authorize a resolution. `integration.verify` stages the edit on a fork,
exports a snapshot, reopens it and checks the file identity, path and text
digest. The check covers representability and integrity. It runs no project
commands and makes no claim about compilation or test outcomes.

After explicit approval, send the two IDs from the verified preview with
a stable operation ID. For example, the final JSONL request has this shape.

```json
{"v":1,"id":"approve-1","method":"integration.commit","params":{"thread_id":"c1635e96-bbef-54ad-849c-68f79d6c4dc6","candidate_id":"122c1644-a850-5338-84d7-fe8f8abfdb08","verification_id":"a6d08615-cb26-5118-bfab-8fd756b05fac","op_id":"2ed3b532-3645-5063-a76b-534db9348e18"}}
```

Any advance of either Thread, including a change followed by undo, requires
a fresh comparison. The owner rechecks the heads and draft status, then
commits the parent CRDT change, Delta, publication, receipt and any task
proposal transition in one SQLite transaction. A failed commit restores
the previous in-memory state. Retry the same operation and IDs after a lost
acknowledgement. The original receipt survives restart. After success the
source remains readable and editable but cannot be integrated a second
time. Fork again for further integrations.

Follow `candidate_id` in the parent `thread.history` or `memory.for_file`
evidence to `integration.get` for the reviewed change. The target Delta
attributes a clean task change to the agent and a manual resolution to
the Human, with the approving Human recorded separately. The trusted
receipt stays on the owner. Replication of the target text cannot grant
access to the source or import an approval.

### Shared mutations and source references

| Request | Shared behavior |
| --- | --- |
| `document.open {op_id,path,text}` | Explicit logical path and UTF-8 seed. Serial registration returns a document, `created`, `path_incarnation` and `seed_conflict`. The ID also identifies this incarnation. |
| `document.retire {op_id,document_id,base_version}` | Requires an unambiguous current head. Retains old reads and releases the path for a fresh registration. |
| `document.edit_local` | Requires `op_id,document_id,sequence,before_hash,after_hash,edits` and exactly one of `base_version` or `previous_op`. Sequence starts at one per client and document. The preceding external operation must have been admitted for that chain. |
| `document.undo`, `document.redo` | Transform the inverse of this client's recorded text interval over intervening operations. The ledger is bounded and session-local. |
| `annotation.create`, `annotation.rebind` | Pin the authored document version. Optional `source_hash` and `quote` are checked. Creation can include client-observed `index` and `git_head` as provenance. |
| `annotation.set_status`, `annotation.rebind`, `document.rename` | Require `observed_version`. Predecessors and observed replies come from that retained view. Rebinding uses a separate `version` for the selected target. |
| `semantic.bind` | A language hint returns the effective server profile, `binding_revision` and `hint_accepted`. Server manifest path and filename rules determine the interpretation. |
| `document.capture {session_id,document_id,version}` | Capture a retained canonical source and persist the explicit association with the resulting snapshot. |

New canonical text uses LF, preserves the final newline and applies no Unicode
normalization. Hash the exact canonical UTF-8 bytes with SHA-256, lowercase
hex. Edits use disjoint half-open byte ranges at scalar boundaries and address
one captured preimage. A local edit returns the merged document at `version`
and a separate `authored_version` for reading the exact authored prefix.
The owner uses Loro detached editing with a fresh peer on historical checkout
and rejoins the latest frontier before writing operation metadata. Strict
edits and proposal application still check intervening operations, including
an edit followed by undo.

## Standalone stdio compatibility

The standalone server applies the same local username when a request omits
`author`. Explicit authors in this transport are preserved.

The sidecar command is `teammates serve --db <absolute SQLite file> --root <project root>`.
Pass `--treesitter-config <local manifest>` to load native Tree-sitter grammars
and declaration queries. This option is also accepted by `teammates-legacy acp`; the ACP
adapter forwards it to the database-owning service. With no manifest, semantic
indexing is unconfigured and positional annotation operations remain available.
stdin/stdout are UTF-8 JSON lines; stderr is diagnostics. Each frame is limited to
8 MiB. Client requests have `{"v":1,"id":"request-id","method":"...","params":{}}`.
Responses have `{"v":1,"id":"...","result":...}` or
`{"v":1,"id":"...","error":{"code":"...","message":"..."}}`.
Notifications have `{"v":1,"event":"...","data":...}`. The frontend must frame
partial reads, schedule UI work, and fail pending requests on sidecar exit.
Request IDs are deduplicated within one connection. The client never retries an
uncertain legacy mutation automatically after reconnect; it resumes durable state.
Workspace mutations additionally use durable `op_id` receipts, permitting exact
retries across connections without executing the operation twice.
Proposal and completion admission also checks encoded JSON size, with envelope
headroom. An oversized result fails its run without terminating the sidecar.

## Shared values

`BufferLease = {editor_id:string, bufnr:integer, generation:string, changedtick:string}`.
The two counters use decimal strings. `generation` is an attachment epoch.

Snapshot IDs and session IDs are canonical, non-nil UUID strings. A proposal's
`base` contains `id`, `session_id`, `path`, `lines`, `content_hash`, `endofline`
and `fileformat`. Editor captures also contain `lease`. Workspace captures carry
`document_id` and `version` instead. The compact `document.capture` response
remains `{id,document_id,version,content_hash}`.

`path` is normalized relative to the service root. `lines` is a nonempty list of
UTF-8 lines with no LF or NUL characters. SHA-256 hashes `lines.join("\n")` as UTF-8,
without an implicit final newline. Final newline and fileformat are separate
preconditions. MVP supports UTF-8, unix/dos line endings and regular named files.
Symlinks, binary buffers, non-UTF-8 encodings, unnamed and special buffers are
rejected.

A snapshot pins the input to a run. Each capture gets a fresh ID in its session,
even if the store reuses a content blob. A proposal retains that capture as its
base. The store can reload the base after the editor closes or the document changes.

| Capture method | Representation of `"a\n"` | Application checks |
|---|---|---|
| `buffer.capture` | `lines=["a"]`, `endofline=true` | Neovim checks the live lease, path, exact lines, final newline and file format. |
| `document.capture` | `lines=["a",""]`, `endofline=false` | The store binds the capture to a document ID and version. The canonical broker checks the requested base and current text and path. |

Workspace captures use `unix`. The store recognizes older workspace records by
their `snapshot_sources` binding and ignores their synthetic lease. Approval
requires the bound document ID and version. The two examples reconstruct identical LF text but hash
different blobs. Conversely, changing only the flag preserves the blob hash and
changes the text. Use `Snapshot::text()` and `Proposal::replacement_text()` for LF
text. The snapshot field `content_hash` and the ACP `base_hash` identify the stored
body (`Snapshot::blob_hash()`). The `text_hash` in newly recorded capture events,
request manifests and pinned context covers the complete LF text
(`Snapshot::text_hash()`). Neither a digest nor a path alone establishes that an
edit is safe to apply.

Rust callers use `Store::capture(CaptureParams)` for editor input and
`Store::capture_workspace(SessionId, WorkspaceCapture)` for retained documents.
`Store::snapshot(&SnapshotId)` loads both text and provenance. Use
`Snapshot::source()` to distinguish the two variants, `binding()` for a workspace
document and version, or `lease()` for an editor attachment. The store validates
paths against the root at capture time. Loading a capture never rereads the file.

`Session = {id,title,root,created_at}`.
`Grants = {allow_read_file:bool,allow_read_context:bool,allow_drafts:bool}`.
The v1 `access` object reports the role and three capability flags. A true
flag can still require approval. `actor.grants` additionally carries the
optional `tool_permissions` policy and any `inherited_permissions` from
delegation or handoff. A run pins the effective policy to its snapshot.
`Run = {id,session_id,snapshot_id,prompt,agent_id,actor?,access?,status,generation,answer}`.
`generation` is a decimal string. `Proposal = {id,session_id,run_id,run_generation,
base:Snapshot,replacement_lines,reason,status,apply_token}`. Nullable fields use null.
`Event = {sequence,id,session_id,run_id,kind,payload,created_at}`; sequence is a decimal
string for reconnect/display, not causal order. Parent event identities are stored
separately. An agent request identifies its actual snapshot, prompt and prior messages.

## Requests

| Method | Params | Result |
| --- | --- | --- |
| `hello` | `{}` | `{name:"teammates",protocol_version:1,version,root,username,acp}` |
| `agent.list` | `{}` | `{agents:[string],default:string|null,actors:{[agent_id]:Actor},access:{[agent_id]:Access}}` |
| `session.open` | `{title?:string}` | Session |
| `session.list` | `{}` | `{sessions:[Session]}` |
| `session.resume` | `{session_id}` | `{session:Session,events:[Event],proposals:[Proposal]}` |
| `session.events` | `{session_id,after_sequence?:string,limit?:1..100,conversation_only?:bool}` | `{events,next_sequence,done}`; oldest-first, untruncated selected events |
| `buffer.capture` | `{session_id,path,lines,endofline,fileformat,lease}` | Snapshot |
| `run.start` | `{session_id,snapshot_id,prompt,selection?,agent_id?:string}` | Run; execution continues asynchronously |
| `run.context` | `{run_id}` | Exact stored context at run admission, including the selection page when available |
| `run.cancel` | `{run_id}` | Run, with incremented generation and durable cancellation |
| `proposal.get` | `{proposal_id}` | Proposal |
| `proposal.prepare` | `{proposal_id}` | Proposal, with persisted `applying` state and fresh apply_token |
| `proposal.record` | `{proposal_id,apply_token,status:"applied"|"stale"|"failed"|"unknown",observed_hash?:string,detail?:string}` | Proposal |
| `proposal.reject` | `{proposal_id}` | Proposal |
| `proposal.commit` | `{op_id,proposal_id,document_id,expected_version}` | `{proposal,document}`; checked canonical application |
| `memory.search` | `{query,limit?:integer}` | `{events:[Event]}` using project-scoped FTS |

`session.resume` returns a bounded recent view (at most 200 events and 16 proposals,
subject to a byte budget), with `events_truncated` and `proposals_truncated` flags.
Very large event payloads are summarized in that view. Original records remain in
SQLite. `proposal.get` retrieves the exact proposal, including its captured base.

Check private `hello` for `run_selection_context` before a selected run.
For `run.start`, pass `selection` as `{document_id,version,start,end}` with
half-open UTF-8 byte offsets in the canonical document. The owner checks
the complete captured path and materialized text, including the final LF.
A `document.capture` also fixes the document ID and version. A conflicting
selection fails with `source_mismatch`. Without an explicit selection the
owner uses the whole bound document or an unambiguous current path and text
match. Unmatched buffers retain `captured_buffer_only` scope.

The owner pins the first `context.selection` page and its continuation handles
at admission. The request manifest and stored `run.started` event carry `context_hash`,
the SHA-256 digest of the stored `run.context_pinned` event payload. SQLite
commits the run, manifest, evidence and events together. The context limit
is 2 MiB. Use a narrower selection if it exceeds that limit. `run.context`
returns the stored payload even after an edit, cancellation or restart.
The `selection` field holds the native page, and `annotations` mirrors its first
page of direct thread summaries. Additional tool results are available in
`session.events`. Replaying evidence makes no new language server requests.

Private clients receive the same registry through `hello.acp` and `agent.list`.
The `actors` map associates each configured agent key with its display name,
role, UUID and effective grants. The `access` map mirrors those permissions.
At admission the owner pins the actor in the manifest and run context.
For older records the store recovers missing actor grants from the ACP
manifest’s `access.grants` or the historical task context’s `grants`. Later changes
to names or grants leave the run's attribution and recorded permissions intact.
Older runs may omit `access`. Historical values confer no authority.
Only the owner loads [agent profiles](../README.md#agent-tasks).
Omitting `agent_id` selects the default, implicit for a single agent. An empty
registry or missing choice returns `agent_configuration`. Unregistered IDs
return `unknown_agent`. Grants are scoped to the resolved ID and document.

Each run opens an ACP v2 connection, initializes it, creates a session and
sends the user's prompt. The owner supplies the same `access` value in
`initialize.params.capabilities._meta["teammates/access"]` and
`session/prompt.params._meta.teammates.access`. Teammates uses ACP v2 metadata
for these extensions. Agents can ignore them.

| Permission | Advertised client capability | Callback |
| --- | --- | --- |
| `ReadFile` | `_meta["teammates/read_text_file"]` | `_teammates/read_text_file` |
| `ReadContext` | `_meta["teammates/context"]` when granted | `_teammates/context` |
| `ProposeEdit` | `_meta["teammates/propose_edit"]` | `_teammates/propose_edit` |

The owner checks every callback against the registered profile's policy.
The `allow_read_context` grant enables pinned context,
earlier completed turns, context queries and annotation assignments. This
can expose source excerpts. The `allow_read_file` grant enables snapshot reads.
The `allow_drafts` grant also requires file access and a successful read.
Direct assignments additionally require a live document-specific grant.
`acp.request_prepared` records the prompt before dispatch. The subsequent
`acp.request_outcome` records success or failure if a result is available.
The client requires ACP v2 with `capabilities.session`
before it sends a prompt. A command and the embedded Rig endpoint use
the same protocol. The client waits for prompt acceptance and a transition
from active work back to idle, then closes the session. The initial idle
snapshot cannot complete a run. An explicit stop reason other than `end_turn`
fails the run. The client accepts an idle transition without a stop reason.

The client assembles root text by `messageId`. Chunks append to that message,
and a snapshot with `content` replaces its accumulated content. The client
records `subagent_update` notifications from the root or a
known child as `acp.subagent_update` events. Each event includes the parent
ACP session ID, the ACP update and a local delegated actor. A child session
keeps its actor UUID within one run, including across title changes.
Child sessions cannot invoke tools or contribute to the root answer. `session/request_permission` returns a cancelled outcome.
`_teammates/read_text_file` accepts the full captured path. After reading it,
`_teammates/propose_edit` accepts `{sessionId,path,content}` and stages one
full replacement for review. The reply is `{"status":"draft","applied":false}`.
Agents previously using `fs/write_text_file` for drafts must migrate to this
extension. Direct file writes are disabled. The optional
`_teammates/context` request accepts `{sessionId,name,arguments}` for
`query_threads`, `read_thread`, `find_symbols`, `read_context_region` and
`expand_symbol` at the captured version.

`conversation_only:true` selects conversation/tool/proposal lifecycle events for
ACP replay, excluding large internal prepared-request manifests. The default
includes all event kinds. A single event that cannot fit a frame produces an
explicit error rather than a silently truncated payload.

## Replicated workspace values

`DocumentView = {document_id,path,text,version,content_hash,byte_length,line_count,
path_candidates,retired}`. Text is UTF-8, ranges are half-open byte ranges, and hashes
cover the entire canonical text, including any final LF. Unlike legacy snapshots,
the shared text does not store its final LF outside the text. Neovim's adapter
uses normalized LF coordinates and retains local fileformat for disk saves.

A `version` is opaque: a workspace UUID plus an encoded native causal frontier.
Do not compare versions as timestamps or ordered counters. A frontier covers
the local project's text and immutable discussion records at one view.

All mutating methods below require a unique `op_id` and canonical JSON params.
An exact local retry returns the persisted result; changed parameters under the
same ID fail. A replicated operation already observed from another peer returns
`already_applied`; read current state to obtain its local projection.

### Document and synchronization methods

| Method | Params | Result/behavior |
| --- | --- | --- |
| `workspace.status` | `{}` | Identity, frontier, engine/index, retention and undo scope |
| `document.open` | `{op_id,path,text?}` | Create an unseen path or join its existing document; supplied text never overwrites an existing document |
| `document.list` | `{}` | Document metadata and current frontier |
| `document.read` | `{document_id,version?}` | Current or historical `DocumentView` |
| `document.edit` | `{op_id,document_id,base_version,edits:[{start,end,text}]}` | Validated nonoverlapping splices against the observed text base |
| `document.replace` | `{op_id,document_id,base_version,text,origin?:"agent"}` | Refined native diff; agent origin uses a distinct peer and is excluded from local user undo |
| `document.rename` | `{op_id,document_id,path,author?}` | Append a path claim acknowledging observed renames; logical identity is preserved |
| `document.undo` / `document.redo` | `{op_id,document_id}` | Selective local text effect within the current service session |
| `workspace.export` | `{version?}` | `{format,workspace_id,version,data}`; base64 full-history native snapshot |
| `workspace.import` | `{op_id,envelope}` | Validate and merge; return version and document metadata |

Metadata-only changes do not invalidate a document edit base. Intervening text
operations do, even when later undo restores the same bytes. Missing history,
workspace mismatch, invalid UTF-8 boundaries, overlapping splices, or conflicting
immutable records fail before a durable effect. The service never publishes
`workspace.record` as a caller mutation method.

### Selection context

The local owner advertises `native_selection_context` and `local_symbol_context`.
These calls are read-only and are unavailable to shared WebSocket members.

| Method | Parameters | Result |
| --- | --- | --- |
| `context.selection` | `{version,document_id,start,end,max_depth?}` or `{version,annotation_id,max_depth?}` | Pinned source, first direct discussion page and optional syntax and language server context |
| `context.page` | The previous page's `next` object | Next discussions at the same frontier |
| `context.read` | `{context,annotation_id}` | Full thread and evidence for a member of that selection |

Use UTF-8 byte ranges and the desired workspace frontier. Depth 0 requests
native discussions only. The default depth of 1 adds Tree-sitter declarations
and captures from `@reference.<kind>` patterns in the trusted query. Other
depths are rejected. `semantic.references[].targets` and `semantic.enclosing`
index `semantic.regions`. Name matches are local candidates and have no edit
authority. Each region supplies a depth-zero `seed` for `context.selection`
and, within budget, a `preview` with source and its own context handle,
threads and continuation. See [selection context](design/selection-context.md)
for limits, fallback behavior and examples.

#### Language server results

An owner with [configured servers](../README.md#cross-file-selection-context)
adds `lsp_selection_context` to private `hello` replies. For depth-one
selections with a source range, inspect `coverage.lsp` first.

| Status | Meaning |
| --- | --- |
| `ready` | The server completed the supported lookups. Results may be empty. |
| `partial` | Some results were invalid, unavailable or over budget. Use the available links and seeds. |
| `historical`, `stale` | The request used a past version or the snapshot changed during lookup. |
| `busy`, `timeout`, `unavailable` | The server was occupied, exceeded its deadline or failed. |
| `unconfigured`, `unavailable_path` | The source has no server or cannot be mirrored safely. |
| `mirror_limit`, `frame_limit` | Mirroring or encoding the extra data would exceed a limit. |

The direct selection and local syntax results remain available independently.
For `ready` or `partial`, `lsp.version` identifies the workspace frontier.
`lsp.provider` records the language ID, process generation, position encoding,
source document ID, hash and server document version. All returned positions
and half-open ranges use UTF-8 bytes.

Each `lsp.links[]` entry identifies the method, query position and optional
origin range. Its zero-based `target` points into `lsp.regions`. The raw
`target_range` and `target_selection_range` can be narrower than the expanded
region. Regions carry a document ID, path, hash, server document version,
range and depth-zero seed. Read `preview.text` and `preview.threads` together.
Use that preview's `context` for `context.read` and its `next` for `context.page`.
If the preview is absent, send its region's `seed` to `context.selection`.

A lookup admits up to 24 positions, 96 links, eight target documents, 48
regions and 128 KiB of previews. `lsp.symbols` and `lsp.hover` describe the
source. `lsp.code_lenses` contains up to 16 ranges with optional titles.
Treat all provider text as untrusted data. Teammates never executes lens commands.

### Annotation methods

| Method | Params | Result/behavior |
| --- | --- | --- |
| `annotation.create` | `{op_id,document_id,version,start,end,body,author?,intent?:"fragment"|"symbol"|"historical",part?:"declaration"|"body"|"signature"}` | Immutable original quote/cursors, host-derived semantic selector, and projected thread |
| `annotation.list` | `{document_id?}` | Threads attached originally or currently to that document, including semantic candidates |
| `annotation.read` / `annotation.resolve` | `{annotation_id,version?}` | Full thread at one observed view; `resolve` is a read operation |
| `annotation.reply` | `{op_id,annotation_id,body,author?}` | Append a reply; does not execute mentions |
| `annotation.rebind` | `{op_id,annotation_id,document_id,version,start,end,supersedes:[claim_id],evidence?,author?}` | Append an atomic target claim acknowledging observed predecessors |
| `annotation.set_status` | `{op_id,annotation_id,status:"open"|"resolved",supersedes?,author?}` | Record workflow decision and observed replies |
| `semantic.symbols` | `{document_id?}` | Parse metadata and versioned occurrences in registered documents |
| `semantic.status` | `{}` | Local grammar configuration, load status, fingerprints, and diagnostics |
| `semantic.bind` | `{document_id,language:string\|null}` | Select a configured parser for this document locally and return its parsed projection; null clears the override |

`semantic.bind` changes only a process-local interpretation of the document.
It does not change a CRDT frontier, replicate a binding, or load an executable
parser. Neovim uses it to apply the editor's filetype-to-language mapping and
restores bindings when reconnecting. Standalone clients can instead configure
exact document paths, filenames, and extensions in the manifest. Parser and
query configuration is read only at service startup and is never accepted from
annotation records or agent tool arguments.

Parsed documents include `index_status`, `diagnostic`, `extraction_mode`,
`coverage`, `parser_fingerprint`, and the existing source/version/occurrence
fields. `index_status` is `ready`, `unconfigured`, `parser_unavailable`,
`parser_error`, `query_error`, or `parse_error`. A configured parser with no
query uses limited generic grammar-field extraction. Query captures use
`@definition.<kind>` and `@name`, with optional `@body`; unsupported query
predicates or directives are diagnosed rather than silently ignored. Parser
artifact, query, and adapter fingerprints govern compatibility with stored
selectors. Historical evidence is retained when the local index changes.

A thread returns `original`, `semantic`, `claims`, `replies`, `status`,
`status_claims`, `resolution`, and (when available) `semantic_resolution`.
The native resolution reports `present_unchanged`, `present_modified`,
`partially_deleted`, `deleted`, `ambiguous`, or `unavailable_history`.
Semantic resolution adds evidence confidence, method, target candidates, and
index coverage. It may report `present`, `pending`, `ambiguous`, or `deleted`.
Inferred candidates are not automatic authority for direct writes.

The original range is never rewritten by rebinding. A resolution decision does
not hide a newly observed reply; such a reply derives an open thread and its
`reopened_by_reply_ids`. Concurrent binding or workflow decisions remain visible.

### Tool confirmation

Use [actor policies](../README.md#actor-permissions) to configure the five
operations. Rust callers use `Actor::decision(permission, target)` to distinguish
`Allow`, `Deny` and `Confirm`. `Grants::enabled` checks the capability ceiling
only. `Actor::fork()` creates an independent agent with the same name and policy,
a fresh ID and a link to its immediate parent. `delegated_agent(name)` calls
`fork()` and validates the new name. Human actors cannot fork. Forking never
copies pending requests, prior approvals, access to a connection or a run.

For `Confirm`, the owner suspends the invocation and emits
`permission.requested` to private editor connections. The payload includes
`request_id`, `session_id`, `run_id`, `generation`, `actor_id`, `agent_id`,
`name`, `tool`, `target` and `detail`. The ID is the stored request event ID.
Send `permission.respond` with the received ID and either `allow_once` or `deny`.

```json
{"v":1,"id":"reply-1","method":"permission.respond","params":{"request_id":"<request UUID>","decision":"allow_once"}}
```

The first valid response consumes that request. The owner records
`permission.resolved` before it resumes the invocation. No response within
90 seconds means denial. Cancelling a run invalidates its pending requests.
Replays and restarts cannot reauthorize calls. Shared guests cannot answer.
The ACP adapter uses `session/request_permission` for each confirmation,
including the initial disclosure of context when required. Rejecting that
disclosure stops the run before the outbound ACP session starts. Approval of
a tool call and approval of a final edit are independent.

### Assignment and permission methods

| Method | Params | Result/behavior |
| --- | --- | --- |
| `annotation.assign` | `{op_id,annotation_id,agent_id?:string,mode?:"review"|"direct",grant_id?}` | Durable local task and run identity; explicit dispatch only |
| `task.get` | `{task_id}` | Local execution state. New assignments retain the `assignee` Actor selected at dispatch alongside the routing `agent_id`. |
| `task.list` | `{}` | Local tasks and replicated immutable assignment records |
| `permission.grant` | `{op_id,document_id,agent_id?:string,ttl_seconds?:1..86400}` | Explicit local direct-edit grant, default TTL 3600 seconds |
| `permission.revoke` | `{grant_id}` | Revoke that local grant |

The frontend submits an assignment separately when a user creates a comment
or reply containing a registered `@agent-id`. The storage API does not parse or execute text mentions.
Imported assignment records never dispatch runs and never import local grants.
Review is the default mode. Direct permission is checked again at application.

Assigned-run proposals additionally return `document_id`, `base_version`,
`task_id`, and `mode`. They use `proposal.commit` with the captured document binding. The canonical broker accepts Unix/canonical snapshots, verifies
the materialized base including final LF, and checks the retained text frontier.
Its prepare token and intent are atomically journaled, then its native operation
ID provides recovery across a later crash. An explicit exact retry may finish
the journal; reconnect alone never applies it.

## Notifications

`run.started` => Run; `tool.called` and `tool.result` =>
`{run_id,session_id,name,arguments|result}`; `run.proposal` => Proposal;
`run.completed` => Run; `run.failed` => `{run_id,session_id,message}`;
`run.cancelled` => Run. Persist domain events before emitting corresponding
notifications. No notifications should be required to recover a completed session.
Oversized tool arguments/results are summarized in live notifications with a
`truncated` marker, encoded byte count, and hash; the complete event remains in SQLite.

`workspace.changed` carries `{version}` and invalidates local document/thread
projections. It is not an edit operation and must not be echoed as one.
`task.updated` carries the execution record. Clients refresh canonical text only
when their local observation sequence permits safe projection.

## Apply and cancellation

The frontend obtains `proposal.prepare` before touching a buffer. In a single
non-yielding Lua callback it verifies active run generation, editor identity,
attachment epoch, valid/loaded/modifiable buffer, path, tick, exact base lines,
endofline and fileformat. It then applies the replacement and reports a receipt.
It never saves the file automatically. Agent edits form one undo operation.
Use a local set of admitted apply tokens to prevent an identical request applying
twice. A lost receipt leaves an unknown outcome; startup must never reapply it.

The frontend fences its run locally before sending `run.cancel`; the sidecar
updates durable generation and cancels the active ACP session. Apply already admitted
before cancellation may complete. Cancellation does not undo edits.

On sidecar startup, unfinished agent runs become interrupted; applying proposals
become unknown. Session resume restores history and proposals but never reruns
an ambiguous effect. Completed turns persist the prompt, agent ID and
answer for later requests in the same session.

## ACP transport

Select an upstream agent with `--agent-id` or override it per prompt with
`_meta.teammates.agent_id`. Without either, the owner resolves its default.
The edit permission tool call and terminal idle update include the selected
actor under `_meta.teammates.actor` and its effective permissions under
`_meta.teammates.access` when the owner supplies them. The private adapter
reports the human editor's access separately in
`capabilities._meta["teammates/editorAccess"]`. The owner resolves the
selected agent from its registry on every turn. Client capabilities, supplied
roles, grants and display names cannot change that decision. Each approval
applies only to the specific tool call or proposal under review.

`teammates-legacy acp --db <file> --root <root> [--agent-id <id>]`
speaks [ACP v2](https://agentclientprotocol.com/protocol/v2/overview) using
newline-delimited JSON-RPC 2.0. Both peers supply `info` and `capabilities`
at initialization. A v1-only peer cannot establish an agent session. The
[adapter guide](../crates/acp/README.md) includes example frames.

| Method | Behavior |
| --- | --- |
| `session/new` | Require the project `cwd` and reject nonempty `mcpServers`. |
| `session/list` | List editor sessions in most recent activity order, optionally filtering by `cwd`. |
| `session/resume` | Synchronize session information and state. With `replayFrom: {"type":"start"}`, first replay stored events and send `replay_complete`. |
| `session/prompt` | Return `messageId` after insertion. A matching `idempotencyKey` in that session recovers the original ID, including across restarts. |
| `session/update` | Identify messages and tool calls by ID. Report `running`, `requires_action` and `idle` through `state_update`. An error after insertion appears on the terminal idle update. |
| `session/request_permission` | Supply a title, options and a `subject` of type `tool_call`. Only selection of the offered `allow-once` option authorizes the operation. |
| `$/cancel_request` | Withdraw a pending request by `requestId`. A prompt cancelled before insertion receives `-32800`. |
| `session/cancel` | Cancel foreground work and pending prompts in the session. |
| `session/close` | Cancel outstanding work, release the session and retain durable history. |

For a linked file the editor must advertise `"teammates/read_text_file":true`
in `capabilities._meta`. The adapter sends `_teammates/read_text_file` with
`sessionId` and the absolute `path`. The editor returns `{"content":"..."}`.
Embedded resources and registered documents need no file callback.

The compatibility adapter accepts only `_teammates/document.open`,
`_teammates/document.edit`, `_teammates/document.read`, `_teammates/semantic.symbols`,
`_teammates/context.selection`, `_teammates/run.context` and `_teammates/session.list`.
It discards unrelated owner events. Use the dedicated provider for synchronization.
`session/prompt` accepts `_meta.teammates.document_id` as a registered-document
target. For a versioned range, set `_meta.teammates.selection` alongside it.

```json
{
  "_meta": {
    "teammates": {
      "document_id": "dbb8c2f9-468a-5aef-b4db-30e30fb0bb1d",
      "selection": { "version": "<workspace-version>", "start": 12, "end": 24 }
    }
  }
}
```

The adapter advertises `teammates/selectionContext` and reads that document at
the requested version before capture. Use `_teammates/context.selection` and `_teammates/run.context` with
their owner API parameters. Allowing a document-bound edit invokes the canonical broker. An attachment
without a document binding yields a retained reviewed proposal for explicit
application. Replay never requests permission or applies edits.

The [Rust SDK](https://crates.io/crates/agent-client-protocol) handles ACP v2
dispatch, request IDs for client calls, responses and notifications. Teammates
uses the SDK's line transport with an 8 MiB limit. Teammates retains its own
owner protocol, request deduplication and review policy. For the outbound
agent connection, see the [ACP client](../crates/agent/README.md).

This adapter does not implement MCP servers, terminals or every optional
ACP method. Replication remains a Teammates extension.
