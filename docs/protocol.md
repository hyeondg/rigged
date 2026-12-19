# Teammates workspace protocol v1 and ACP v2

This reference covers the private owner protocol and its workspace workflows.
For the separate workspace and agent connections see the [ACP v2 provider reference](acp-provider.md).
The [migration plan](design/acp-v2-provider.md) and [method inventory](design/acp-v2-methods.md)
record the cutover criteria for existing clients.

For ACP reads of Thread Memory, context and language information, use the
[versioned extension methods](acp-provider.md#pinned-evidence). The provider
uses the same owner projections and restricts queries to the attached Thread.
Use `teammates archive` to search historical conversation records locally.

## Endpoint availability

`teammates serve` accepts workspace, Thread, discussion, Memory, language
and review operations. The socket also supports administration and scoped
guest projections when enabled. The command never starts a registry or
recovers execution jobs. Older execution publications appear as
`workspace.checkpoint` with their original sequence and version.

## Private ACP v2 jobs

Connect separately to the [automation endpoint](../crates/automation/README.md).
Neovim and VS Code use its private Unix socket. A local controller may use
stdio. Both use newline-delimited JSON-RPC 2.0 with an 8 MiB frame limit.
The endpoint provides a jobs extension only. Use the selected agent for
interactive ACP sessions and the [workspace provider](acp-provider.md) for
scoped source and language requests.

Send these requests in order, waiting for each result. Replace the sample
IDs with the editor's persistent UUID and the two IDs from workspace enrollment.

```json
{"jsonrpc":"2.0","id":"init","method":"initialize","params":{"protocolVersion":2,"info":{"name":"editor","version":"1"},"capabilities":{}}}
{"jsonrpc":"2.0","id":"attach","method":"_teammates/jobs.attach","params":{"client_instance_id":"f63d46ef-301a-4ff8-a243-9429db16ccf9","workspace_id":"07fb6287-e80d-472c-b74b-b18bfac9f7dd","stream_id":"0c597c3b-160d-4e55-979f-d9611a186f81"}}
```

Require `protocolVersion: 2` and `capabilities._meta["teammates/jobs"]`.
The extension advertises revision `1` and lists supported `methods` and
`notifications` without the `_teammates/` prefix. Check for `jobs.attach`
before attaching. Verify `workspace_id`, `stream_id` and `primary_thread_id`
in the attachment result. A new attachment with the same client ID fences
requests from the previous connection. On failure, keep the workspace
connection and disable job commands. Never retry a job on the workspace socket.

[The command list](../crates/automation/README.md#request-boundaries) covers
assignments, file and selection tasks, permissions, handoffs and schedules.
Notifications carry their data in `params`. Application errors have a numeric
JSON-RPC error code and a symbolic `error.data.code`. Preserve `op_id` on retry.
The job receipt identifies an execution Thread and a local audit record.
Automation opens a separate ACP v2 session for each agent and dispatches
`session/prompt` only after the job transaction commits.

The [negative surface tests](../tests/acp.py) check that the workspace
provider rejects private commands. Its `_teammates/document.capture` issues
a scoped source grant. Use the [local archive](../crates/teammates/README.md#historical-sessions)
to read old transcripts.

On the private workspace socket set `review_drafts: true` on integration
requests to include eligible child proposals from automation. The owner
checks task eligibility again on approval. Guest, delegated and public ACP
provider connections cannot select execution records.

## Workspace identifiers

Use canonical lowercase, hyphenated, non-nil UUIDs for routing, storage
and retries. A document keeps its UUID across edits and renames. A retry
reuses the exact operation UUID. Requests and stored records must use the same UUID format.

Use `thread_id` to select a history and `frontiers` to select a causal
checkout within it. Keep them together when saving a pin outside the
request. A connection bound to one Thread already supplies its identity.
SQLite publication sequences order the local history. Configuration and
scheduling revisions retain their numeric types.

| Purpose | Rust representation | Protocol fields |
| --- | --- | --- |
| Route to a Thread | `ThreadId` | `thread_id` |
| Select a parent checkout | `ThreadId` and `Frontiers` | `parent.thread_id`, `parent.frontiers` |
| Reopen a document | `Identifier<DocumentId>` | `document_id`, `thread_id` and `frontiers` |
| Read the content node | `Thread::head_frontiers()` and `ThreadSnapshot` | A service-only Delta can advance the `frontiers` returned by `thread.read` while files and annotations retain their previous content version. |

A standalone `Identifier<DocumentId>` serializes as
`{"uuid":"…","thread_id":"…","frontiers":"…"}`. The same document UUID
may appear in several Threads. Reopening a pin checks the owner before
resolving the checkout.

The owner uses UUIDv4 for new entities and derives reproducible UUIDv8
values from domain-separated SHA-256 inputs for deterministic identities.
The JSONL envelope still uses `v: 1` and per-connection request IDs.
Encoded frontiers, content hashes, native Loro cursors, actor principal names
and provider aliases retain their own formats. See [supported database versions](../crates/store/README.md#opening-a-database).

## Shared owner

Start `teammates serve --socket PATH --db FILE --root DIR`. VS Code, Neovim
and `teammates provider --socket PATH` connect to this one owner. See
[deployment and recovery](shared-server.md). All use UTF-8 JSONL, with the
same v1 envelope and 8 MiB limit as the stdio transport below.

The Unix listener requires a private owner directory and a matching Linux peer
UID. Each local editor has workspace and review authority. The server supplies author and origin. Private
service records and executable configuration are unavailable
on the endpoint. SSH stream-local forwarding preserves the wire protocol.

For [WebSocket access](shared-server.md#websocket-access), upgrade
`GET /rpc` with `Authorization: Teammates-GitHub` for device sign-in.
The endpoint rejects browser Origin headers, other credentials and disabled
sign-in. Use one v1 JSON object
per UTF-8 text message without newlines, up to 8 MiB. Answer ping frames.

GitHub connections receive an `auth.github` event with `user_code`,
`verification_uri` and `expires_in` in seconds. Display only the code and
direct the user to the fixed GitHub device page. Wait for `auth.ready`
before sending hello. The server closes the connection on denial or timeout.
The `teammates connect` bridge handles this exchange before forwarding JSONL
and emits the prompt to the editor.

WebSocket hello returns `principal_id` as `github:<numeric-id>` with
`username` for the verified login. Guests have the `shared_discussions` capability and receive no workspace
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
WebSocket reply authors are `github:<login>`.

The private socket provides `access.list` to list verified accounts,
`access.grant {id, access: {threads, sessions, reply}}` to replace a
numeric account ID's grants and `access.revoke {id}` to remove them.
The owner checks item IDs before saving. A new login has no grants.

### Subscriptions

The connection subscribes to bounded invalidation notices before hello.
`workspace.subscribe {}` returns a pinned snapshot token
`{workspace_id,stream_id,sequence,frontiers}`. Read its contents with
`workspace.page {frontiers,kind,offset}` where kind is `documents` or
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
   `root_id`, `thread_id`, `parent`, `frontiers`, `stream_id`, `inherited_through` and `through`.
   The default Thread has a null parent. Each owner and Thread has its own stream.
2. Pass that snapshot as the parameters to `thread.history`. The required
   keys are `thread_id` and `stream_id`. The inclusive upper bound `through`
   defaults to the current head. The exclusive lower bound `after` defaults
   to zero. The page size `limit` defaults to 64 and is clamped to 1–64.
3. Read `items`. Until `done` is true, set `after` to `next`, preserving the
   original `through`. On `resnapshot`, request a new snapshot. Keep this
   cursor separate from the publication cursor used by `workspace.changes`.
4. To inspect an edit, pass the item's `file_id` as `document_id` to
   `document.read` with the desired version. Pass the item's `annotation_id`
   directly to `annotation.read`. Delta records use `annotation_id` exclusively.
   A file may first exist at the authored result of its creation.

| Item field | Meaning |
| --- | --- |
| `delta_id`, `method` | Stable identity across retries and restarts, and the originating Workspace method. New local mutation receipts include the ID. |
| `thread_id` | Thread that published this Delta. Use this ID with the item's frontiers. The enclosing response identifies the selected Thread. |
| `parent_delta_id` | Previous visible publication, including across forks and page boundaries. Null only for the first entry in the full history. |
| `origin_thread_id`, `inherited` | The same ID as the item's `thread_id` and whether the Delta belongs to the inherited prefix. |
| `actor` | An identity with `kind` (role), `id` (UUID), `name` and effective `grants`. A spawned agent also has `parent_id` (the delegating actor’s ID). Unknown authorship and server status events use null. |
| `file_id`, `annotation_id`, `task_id`, `run_id` | Optional links to the document incarnation, annotation, assignment and execution. |
| `base_frontiers` | The source version used for the mutation. An offline chain resolves `previous_op` to its preceding authored version. Commands without an explicit source use the owner head at admission. |
| `authored_frontiers` | The result of the author's operation before the owner adds its operation metadata. A detached edit can exclude concurrent changes already present at the owner. |
| `before_frontiers`, `after_frontiers` | The owner's versions immediately before and after admitting this Delta. |
| `sequence` | Position in the selected history, including the inherited prefix. Use the native versions for causal relationships. |

Every history item includes non-null `base_frontiers`, `authored_frontiers`,
`before_frontiers` and `after_frontiers`. The operation record supplies
the first two fields. The Delta's publication transition supplies the last
two. The first local `before_frontiers` equals the Thread origin. Later
entries start at the preceding local `after_frontiers`, including service
records. The receipt's `frontiers` equals `after_frontiers`.
For an offline chain, `previous_op` selects the preceding
edit's `authored_frontiers`, which can differ from `before_frontiers`.

The `kind` field carries one of two roles, `human` or `agent`. Only an agent
can have a parent. Actors without a parent omit `parent_id`.
The parent link describes delegation. It grants no permissions. Historical
records cannot confer local authority.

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

### Thread trees and Worktrees

The owner advertises `thread_tree`. The primary has `parent: null`.
A child's immutable `parent` contains `thread_id` and a nullable `delta_id`.
A null Delta selects the parent's initial checkout, even if that checkout
already inherits history. A non-null Delta selects the parent immediately
after that local mutation. The response includes the corresponding
`parent.frontiers` for document reads. The child commits a fork marker
before exposing its own origin. Its frontiers therefore differ from
the parent's even when the text is identical.

Keep the `thread_id` and `frontiers` returned by `thread.read` together.
The primary ID derives from `ThreadId::derive("thread", workspace_id.to_string())`.
The `frontiers` string contains standard base64 of `loro::Frontiers::encode()`.
Clients pass it through unchanged. The owner rejects UUID-prefixed tokens,
noncanonical encodings, unavailable history and checkouts predating the
selected Thread's origin. A historical read can select a retained authored
checkout. A fork requires a published checkout.

For example, if B forks at A's second Delta, `thread.history` for B
can contain an entry with `origin_thread_id` equal to A. Use A with
that entry's `after_frontiers` to inspect its published content. Use B
with B's `origin` to inspect the inherited content in the child.

An operation record contains `thread_id`. The owner derives its Delta ID
with `DeltaId::derive("delta", format!("{thread_id}/{operation}"))` using the
admitted operation UUID after any branch qualification. For example, the
following inputs reproduce the primary Thread test in
[thread.rs](../crates/workspace/src/thread.rs).

| Field | Value |
| --- | --- |
| Workspace ID | `10000000-0000-4000-8000-000000000001` |
| Primary Thread ID | `637e13af-85ee-8bda-a3c5-5eb1ada6f1b6` |
| Operation ID | `815b6a67-9450-55f4-b152-99850cdf8f00` |
| Delta ID | `cfa0b971-39b9-8242-9c6d-d2845ab9c4ba` |

Each new mutation publishes one Delta on the selected Thread. A fork creates
an empty local sequence. The owner reconstructs inherited prefixes by following
the stored parent links. Retrying a completed operation returns its original
receipt without appending anything. An offline edit can merge with concurrent
text and still occupies exactly one local position.

| Method | Parameters | Result |
| --- | --- | --- |
| `thread.list` | Optional `include_subagents`, `limit`, `revision`, `offset` | Workspace-wide recent Threads, most recently updated first. Requires an unbound owner connection. |
| `thread.read` | Optional `thread_id` | Current Thread metadata and an inclusive history bound. |
| `thread.ancestry` | Optional `thread_id`, `limit` | Immutable fork edges from the selected Thread toward the primary Thread. The primary has an empty chain. |
| `thread.fork` | Parent `thread_id` (defaults to the root), optional published `frontiers` (defaults to the head on first execution), stable `op_id` | Child ID, parent link, initial child version, Workspace ID, Root ID and initiating Actor. Repeating the request returns the original receipt after the child advances. |
| `thread.children` | Optional parent `thread_id`, `after`, `through`, `limit` | Direct children in creation order, with their original fork receipts. Use the returned `next` as `after` and keep `through` fixed. |
| `worktree.list` | Optional `thread_id`, `root_id`, `frontiers`, `offset`, `limit` | A logical directory manifest. Each file carries its ID, path candidates, content hash, byte length and retirement state. Reuse the returned version and pass `next` as the offset until `done`. |

The owner advertises `thread_list` and `thread_ancestry`. Each listing entry
includes `thread_id`, nullable `parent_id`, `kind`, `frontiers`,
and creation and update times (`created_at`, `updated_at`) in Unix milliseconds.
The default list includes `primary`, `fork` and `scheduled` entries. Set
`include_subagents` to true to include `subagent` entries. Preserve this filter
and `revision` and pass `next` as `offset` until `done`. A fork or publication
changes the revision. On `resnapshot`, restart at offset zero.

Each `thread.ancestry` item contains the child's `thread_id`, `origin`,
`parent` link (`thread_id`, `delta_id`, `frontiers`) and `inherited_through`.
`origin` contains the frontiers returned by `thread.fork` immediately
after the marker commit. It stays fixed as the child advances. Use the
child ID and `origin` to reopen its files before the first local Delta.
Use `parent.thread_id` and `parent.frontiers` for the source checkout.

When `done` is false, pass `next` as the next `thread_id` on an
unbound owner connection. Both methods default to 64 items and clamp
`limit` to 1–64.

`inherited_through` is the last inherited sequence, or zero for an empty
prefix. The owner follows the parent pins and sums the visible local Delta
counts. The boundary stays fixed as the child publishes Deltas. Use
`thread.read` to get it for a listed Thread.

For example, suppose B forked from A after Delta 3 and C forked from B
after Delta 5. Reading C's ancestry yields C → B at 5, followed by B → A
at 3. Neither edge follows later edits. `thread.read` and `thread.history`
on C return the direct parent and `inherited_through: 5`. Set `after` to 5
to read only changes made in C. To access an inherited Delta at its own
checkpoint, use its `origin_thread_id` and `after_frontiers`. Each Delta identifies one publication. A history
sequence is relative to the selected view and cannot serve as a version.

For example, to compare a proposed edit with its source, read the parent
with `thread.read`, then call `thread.fork` with that version. Historical
forks can also use the originating Thread's `after_frontiers` from a history
entry. Detached `authored_frontiers` values alone may lack the corresponding
operation record. Only published checkpoints can serve as fork points.

Use the returned child ID on every child document, annotation and
synchronization call. Pass the **child** version to `document.edit_local`.
The first edit in a client, Thread and file chain uses sequence 1.
Subsequent edits can use `previous_op` from that same chain. Keep queued
commands with the original binding, including during disconnection.
The owner scopes receipts, undo state and streams separately. A fork never
advances the parent's version or publication cursor.

A new child owns an empty Delta log. History pages concatenate each
ancestor's visible log range with the selected Thread's local log. The
one-based `sequence` is a position in that combined view. For example, a
child's first local Delta has sequence 6 if it inherited five Deltas.
That Delta’s `parent_delta_id` points to entry 5 even when the page starts
at 6 or intermediate Threads have no local entries. Its `before_frontiers`
identifies the child origin. Inherited items retain their original Thread IDs,
Delta IDs, parent links and frontiers. Publication order includes service events
and offline edits. Integrations follow the destination history. Use Loro
frontiers to determine causal dependencies.
To read historical evidence, send the item's
`origin_thread_id` and `after_frontiers` on an unbound owner connection.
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
out files during a fork. An offline editor resubmits `document.edit_local`
on the original Thread. To move a reviewed child change to its parent,
use the integration workflow.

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
published `frontiers` from `thread.read` to pin the view, or omit it to
use that Thread's head. The owner checks optional `workspace_id` and
`root_id`. A detached authored version alone cannot prove which history
entries were visible. An unpublished version returns `unavailable_history`.

The default `scope` is `active`. An unbound owner can request
`"scope":"selected"` and supply `threads` as an array of one to three
additional, distinct `{"thread_id":"693d64aa-645c-5128-a17b-bc608b9546e2","frontiers":"…"}` pairs. Each
pair needs its own published version. A socket bound to a child must
include that child's ID on each request and omit `threads`. An inherited
citation can identify a parent checkpoint without searching its later work.

**Read a result.** Each entry in `items` identifies a File–Thread pair
at a specific `frontiers`. Inspect `match`, `path_candidates` and `retired`.
A reused path can yield multiple IDs. When `memory.for_file` returns
`ambiguous: true`, inspect all pages and select by ID. A query by ID also
preserves concurrent path candidates. Never use the first path as proof
of identity.

- Open a hit with `document.read` using its `thread_id`, `frontiers` and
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
  by Delta ID per hit. For the complete sequence use `thread.history`.
- The response includes `coverage` for each requested view with the
  inclusive history bound `through`. For search, compare `indexed_files`,
  `definition_coverage` and `reference_coverage` with `active_files`.
  Coverage counts files. Missing or incomplete syntax queries leave
  lexical lookup available. A `name_only` symbol link is a candidate.
  Reopen both byte ranges before relying on a cross-file connection.

**Page and replay.** The default `limit` is 10, clamped to 1–30. While
`done` is false, resubmit the same query and scope with the returned
`frontiers`, `index_revision` and `next` as `offset`. A nonzero offset
requires a version. A changed parser revision returns `resnapshot` when
the caller supplies the old revision.

The owner caches one view per selected Thread, up to four at a time.
Changing the pinned version replaces that Thread's view. Revisiting an
older pin reconstructs its files and evidence from the committed Loro
checkout and the local Delta ranges selected by the fork chain. Each file
records its current and historical paths. Filename searches inspect those same paths. Reply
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
provider, instructions or policy. A selection request uses `_teammates/jobs.submit`
with `op_id`, `thread_id`, `selection`, `prompt` and optional `agent_id`
and `source_hash`. The selection contains `document_id`, `frontiers`, `start` and
`end` in UTF-8 bytes. `_teammates/jobs.assign` accepts review mode only.
Both return the actual execution Thread, which may be a new child.
Use the following steps for a file task.

1. Call `_teammates/jobs.actors` to get `actors` with `actor_id`, `name`, `id`, `model`, `profile_revision`,
   `allow_read_file`, `allow_read_context` and `allow_drafts`. The revision hashes the profile without the secret.
2. Use `thread.read` to get `thread_id` and `frontiers`. Take the `file_id`
   from `memory.for_thread` or the `document_id` of a known document.
3. Send one task as a prompt. Replace the example IDs with the returned values.

```json
{
  "jsonrpc": "2.0",
  "id": "request-17",
  "method": "_teammates/jobs.submit",
  "params": {
    "op_id": "bb4787c6-a6fb-5c57-8ed0-a24942da81ac",
    "actor_id": "review",
    "thread_id": "2462e2e0-5c56-5c0b-a964-418de3e52c31",
    "frontiers": "retained-frontiers",
    "file_id": "d2fef2e1-7d4f-58e6-89da-5319ce0ce6ee",
    "prompt": "Check whether the latest change preserves retry behavior.",
    "limits": { "max_model_calls": 4, "max_tool_calls": 6 }
  }
}
```

The owner can set a display `name` on an agent profile. It defaults to the
profile key. Send the profile route in `actor_id` (for example, `review`)
for routing and permission checks. The `id` field is the actor ID. The start
receipt and `_teammates/jobs.get` include the `actor` captured at launch. An approved
draft retains that identity even if the profile changes before approval.

The start receipt includes `run_id`, `session_id`, `generation` (initially
`"0"`), `status` (initially `running`), the pinned identifiers and the profile
revision. Each run has a dedicated session. The local audit session cannot be resumed as an ACP conversation. Save the handle or retry the original start
command. The session, pinned capture, manifest and command receipt commit
before the first ACP prompt.

| Request | Parameters | Result |
| --- | --- | --- |
| `_teammates/jobs.get` | `thread_id`, `run_id` | Current handle, limits, answer and optional `draft` with base snapshot, replacement lines and reason |
| `_teammates/jobs.events` | `thread_id`, `run_id`, optional decimal string `after_sequence` and integer `limit` from 1 to 100 | Ordered `events`, `next_sequence` and `done` for the current tail |
| `_teammates/jobs.cancel` | `thread_id`, `run_id`, `generation`, fresh `op_id` | Cancellation receipt with incremented generation |

Retry `_teammates/jobs.submit` or `_teammates/jobs.cancel` with identical parameters and a fresh
transport ID. Reusing an operation ID in the same Thread and client journal
with different input fails with `idempotency_conflict`. Replays return the
original receipt even after a restart. Use `_teammates/jobs.get` for current status.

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

`_teammates/jobs.progress` is a notification with `thread_id`, `default_thread`,
`run_id` and `kind`. Use `_teammates/jobs.events` to inspect `acp.request_prepared`,
`acp.request_outcome`, tool receipts and terminal events. The Rig server
also sends `_teammates/model_event` with `sessionId`, `kind` and `payload`.
It records `model.requested` before inference and `model.responded` with
text, calls and usage before tool dispatch. These events confer no grants.
`run.failed` carries a diagnostic code. Cancellation signals `session/cancel` on an active prompt and fences late results
before aborting the worker. An outstanding provider call may still incur
charges. Restart marks unfinished runs `interrupted` and never resends them.

Inspect the `draft` field of `_teammates/jobs.get`. Use
[reviewed Thread integration](#reviewed-thread-integration) on the private
workspace connection to verify, approve or reject a child draft. Automation
cannot apply a replacement to an editor buffer.

### Agent coordination

The automation client advertises `agent_coordination`. A new `_teammates/jobs.submit`
receipt contains a stable `task_id` and integer `revision` starting at zero.
Older runs may have null values. Existing clients can continue to run a
single reviewer. Configure eligible recipients on the owner and explicitly
enable additional runs in the start request.

```json
{
  "jsonrpc": "2.0",
  "id": "request-18",
  "method": "_teammates/jobs.submit",
  "params": {
    "op_id": "a79327f9-19ec-55f5-9875-525b583431fb",
    "actor_id": "review",
    "thread_id": "c1635e96-bbef-54ad-849c-68f79d6c4dc6",
    "file_id": "fd8f0076-6fa3-5ab5-9056-044b52ad98cd",
    "frontiers": "retained-frontiers",
    "prompt": "Ask two peers about the retry condition. Delegate a minimal correction to a writer.",
    "limits": { "max_delegations": 3 },
    "delegate_drafts_only": true
  }
}
```

`_teammates/jobs.actors` returns the configured `peers`, `subagents` and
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

Use `_teammates/jobs.get` on the parent to inspect `dependents` and the active run IDs
in `waiting_for`. Each dependent has a handle, `kind`, `call_id` and
`profile_actor_id`. Inspect its own `_teammates/jobs.get` with its Thread and run IDs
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

1. Send `_teammates/jobs.handoff` with the active `thread_id`, `run_id`, `generation`,
   `task_id`, `revision`, the proposed recipient `actor_id` and a fresh
   `op_id`. Save the returned `offer_id`. Another offer supersedes it.
   The original run remains active while the offer is pending.
2. Send `_teammates/jobs.accept` with the same identifiers, the selected `offer_id`
   and a new `op_id`. The owner checks the current run, generation, revision,
   latest offer and recipient profile revision. The transaction cancels the
   predecessor and its live dependents and records the successor before
   dispatch. Stale acceptance cannot replace a newer assignee.
3. Use the returned handle. The successor keeps the task ID, original
   prompt, file and version. Its revision increases by one. It receives a
   fresh per-run budget, no delegation, and draft permission only if both
   runs allow it. `_teammates/jobs.get` exposes `handoff` on the old run and
   `predecessor` on the successor. Dependent runs cannot transfer tasks.
   Retry either command with its original operation ID for the saved receipt.

### Recurring responsibilities

The private owner advertises `responsibilities` over JSONL and its local
socket. WebSocket members cannot create, inspect or activate rules. A rule
belongs to one Thread, one File ID and one configured Agent. Forking
a Thread carries no schedule or credential.
Set `allow_schedules` on the owner profile to opt in. It defaults to false.
`_teammates/jobs.actors` reports this permission, `allow_drafts` and the profile revision.

Save a definition with `expected_revision: 0`. This example uses Friday
at 09:00 in Seoul. Substitute the IDs from `thread.read` and `document.read`.

```json
{
  "jsonrpc": "2.0",
  "id": "save-1",
  "method": "_teammates/jobs.responsibility.set",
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
| `_teammates/jobs.responsibility.templates` | Returns `items` with `template_id` and `prompt` for `reliability` and `explain_change`. |
| `_teammates/jobs.responsibility.set` | Save an inactive revision. Include `responsibility_id` to replace an existing definition. Supply exactly one template ID or a nonblank `prompt` of at most 64 KiB. The file must be live, unambiguous and at most 256 KiB. Drafts default to disabled. |
| `_teammates/jobs.responsibility.run` | Run once at the current head, including while inactive. Returns the admission or denial receipt. Leaves the automatic cursor and activation unchanged. |
| `_teammates/jobs.responsibility.activate` | Activate an inactive interval, weekly or change rule. Sets its next time or begins observing future committed edits. |
| `_teammates/jobs.responsibility.pause` | Create an inactive revision. Atomically cancel any active run and fence late completions, including manual runs. |
| `_teammates/jobs.responsibility.approve_feedback` | Supply a finished or denied `occurrence_id` of the current revision and the full replacement `prompt`. Records `feedback_from` and preserves activation, next time, cursor and any blocker. The model cannot approve feedback. |
| `_teammates/jobs.responsibility.get` | Supply Thread and responsibility IDs. The current definition includes `next_at`, `running_run_id`, `blocked` and the latest notification when available. Add `revision` to read an immutable definition with action and change time. |
| `_teammates/jobs.responsibility.list` | Supply `thread_id` and optional `file_id`. Returns up to 16 current definitions. |
| `_teammates/jobs.responsibility.events` | Supply `thread_id` and optional `responsibility_id`. Returns up to 32 durable notifications. |

For either list, start with `after: 0` and pass `next` as `after` until `done`.
Retain the event cursor for the same filter after reconnecting. Use
`_teammates/jobs.schedule_progress` as a live hint on the source Thread. A notification
identifies the occurrence, Task, revision, slot, scheduled and admission
times, pinned `source_frontiers`, optional `delta_id` and `coalesced` count.
It also includes `sequence`, `status`, and either `denial` or a Run handle.
For the answer, use `_teammates/jobs.get` with `run_id` and `run_thread_id` as its
`thread_id`. Its `responsibility` field links back to the source Thread.

| Trigger kind | Policy |
| --- | --- |
| `manual` | Only supervised runs. |
| `interval` | Positive integer `every_seconds` up to 4,294,967,295. First due one interval after activation. Later times stay aligned to that anchor. |
| `weekly` | IANA `timezone`, ISO `weekday` from Monday 1 to Sunday 7, `hour` 0–23, `minute` 0–59. Skip a nonexistent local time and use the first instant of a repeated one. |
| `on_change` | `debounce_seconds` from 0 to 86,400. Observe local edits, replacements, renames, undo, redo and retirement on the selected Thread and File ID. The newest matching Delta pins the input. Ignore historical indexing, other files, forks and duplicate deliveries. Retirement blocks dispatch, even if a replacement uses the old path. |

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
receipt stays on the owner. Reading the target text grants no access
to the source or its approval.

### Shared mutations and source references

| Request | Shared behavior |
| --- | --- |
| `document.open {op_id,path,text}` | Explicit logical path and UTF-8 seed. Serial registration returns a document, `created`, `path_incarnation` and `seed_conflict`. The ID also identifies this incarnation. |
| `document.retire {op_id,document_id,base_frontiers}` | Requires an unambiguous current head. Retains old reads and releases the path for a fresh registration. |
| `document.edit_local` | Requires `op_id,document_id,sequence,before_hash,after_hash,edits` and exactly one of `base_frontiers` or `previous_op`. Sequence starts at one per client and document. The preceding external operation must have been admitted for that chain. |
| `document.undo`, `document.redo` | Transform the inverse of this client's recorded text interval over intervening operations. The ledger is bounded and session-local. |
| `annotation.create`, `annotation.rebind` | Pin the authored document version. Optional `source_hash` and `quote` are checked. Creation can include client-observed `index` and `git_head` as provenance. |
| `annotation.set_status`, `annotation.rebind`, `document.rename` | Require `observed_frontiers`. Predecessors and observed replies come from that retained view. Rebinding uses a separate `frontiers` for the selected target. |
| `semantic.bind` | A language hint returns the effective server profile, `binding_revision` and `hint_accepted`. Server manifest path and filename rules determine the interpretation. |
| `document.capture {session_id,document_id,frontiers}` | Capture a retained canonical source and persist the explicit association with the resulting snapshot. |

New canonical text uses LF, preserves the final newline and applies no Unicode
normalization. Hash the exact canonical UTF-8 bytes with SHA-256, lowercase
hex. Edits use disjoint half-open byte ranges at scalar boundaries and address
one captured preimage. A local edit returns the merged document at `frontiers`
and a separate `authored_frontiers` for reading the exact authored prefix.
The owner uses Loro detached editing with a fresh peer on historical checkout
and rejoins the latest frontier before writing operation metadata. Strict
edits and proposal application still check intervening operations, including
an edit followed by undo.

## Standalone stdio

The standalone server applies the same local username when a request omits
`author`. Explicit authors in this transport are preserved.

The sidecar command is `teammates serve --db <absolute SQLite file> --root <project root>`.
Pass `--treesitter-config <local manifest>` to load native Tree-sitter grammars
and declaration queries. For an ACP provider attached via socket, configure
the owner that loads the grammars. With no manifest, semantic
indexing is unconfigured and positional annotation operations remain available.
stdin/stdout are UTF-8 JSON lines; stderr is diagnostics. Each frame is limited to
8 MiB. Client requests have `{"v":1,"id":"request-id","method":"...","params":{}}`.
Responses have `{"v":1,"id":"...","result":...}` or
`{"v":1,"id":"...","error":{"code":"...","message":"..."}}`.
Notifications have `{"v":1,"event":"...","data":...}`. The frontend must frame
partial reads, schedule UI work, and fail pending requests on sidecar exit.
Request IDs are deduplicated within one connection. The client never retries an
uncertain mutation automatically after reconnect. It resumes durable state.
Workspace mutations additionally use durable `op_id` receipts, permitting exact
retries across connections without executing the operation twice.
## Job evidence and authority

Each task pins a complete LF-normalized document to a document UUID and
Thread version. The stored snapshot, actor, prompt and `run.context_pinned`
event preserve the evidence available at admission. Inspect them with
`_teammates/jobs.events`. The `context_hash` covers the exact stored context.
The 2 MiB context limit applies before dispatch. Narrow the selection if needed.
The `acp` field of `_teammates/jobs.attach` and `_teammates/jobs.agents` expose the same registry.
The `actors` map associates each configured agent key with its display name,
role, UUID and effective grants.
At admission the owner pins the actor in the manifest and run context.
Agents must have explicit grants in the persisted actor record. Later registry
changes leave the recorded permissions intact.
The automation process loads [agent profiles](../README.md#agent-tasks).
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
scoped file Memory and annotation assignments. This
can expose source excerpts. The `allow_read_file` grant enables snapshot reads.
The `allow_drafts` grant also requires file access and a successful read.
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
known child as `_teammates/jobs.subagent_update` events. Each event includes the parent
ACP session ID, the ACP update and a local delegated actor. A child session
keeps its actor UUID within one run, including across title changes.
Child sessions cannot invoke tools or contribute to the root answer. `session/request_permission` returns a cancelled outcome.
`_teammates/read_text_file` accepts the full captured path. After reading it,
`_teammates/propose_edit` accepts `{sessionId,path,content}` and stages one
full replacement for review. The reply is `{"status":"draft","applied":false}`.
The `_teammates/context` callback accepts `memory_for_file` for the
assigned file. All managed callbacks pass through the same task broker
and receipt checks. Direct file writes are disabled.

## Shared workspace values

`DocumentView = {document_id,thread_id,path,text,frontiers,content_hash,byte_length,line_count,
path_candidates,retired}`. Text is UTF-8, ranges are half-open byte ranges, and hashes
cover the entire canonical text, including any final LF. Neovim's adapter
uses normalized LF coordinates and retains local fileformat for disk saves.

Clients treat `frontiers` as opaque within the selected Thread.
The former `version` field and compound tokens are rejected. Update the
owner, agents and editor clients together.
Workspace schema 12 requires a fresh database and editor journals. Earlier
schemas are rejected. Native Loro checkpoints remain private to the owner.
Do not compare versions as timestamps or ordered counters. A frontier covers
the local project's text and immutable discussion records at one view.

All mutating methods below require a unique `op_id` and canonical JSON params.
An exact retry returns the persisted result. Changed parameters under the
same ID fail. After a lost acknowledgement, resend the original operation
and its ID to the same owner and Thread.

### Document and synchronization methods

| Method | Params | Result/behavior |
| --- | --- | --- |
| `workspace.status` | `{}` | Identity, frontier, engine/index, retention, undo scope and `sync: "editor-journal"` |
| `document.open` | `{op_id,path,text?}` | Create an unseen path or join its existing document; supplied text never overwrites an existing document |
| `document.list` | `{}` | Document metadata and current frontier |
| `document.read` | `{document_id,frontiers?}` | Current or historical `DocumentView` |
| `document.edit` | `{op_id,document_id,base_frontiers,edits:[{start,end,text}]}` | Validated nonoverlapping splices against the observed text base |
| `document.replace` | `{op_id,document_id,base_frontiers,text,origin?:"agent"}` | Refined native diff; agent origin uses a distinct peer and is excluded from local user undo |
| `document.rename` | `{op_id,document_id,path,author?}` | Append a path claim acknowledging observed renames; logical identity is preserved |
| `document.undo` / `document.redo` | `{op_id,document_id}` | Selective local text effect within the current service session |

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
| `context.selection` | `{frontiers,document_id,start,end,max_depth?}` or `{frontiers,annotation_id,max_depth?}` | Pinned source, first direct discussion page and optional syntax and language server context |
| `context.page` | The previous page's `next` object | Next discussions at the same frontier |
| `context.read` | `{context,annotation_id}` | Full thread and evidence for a member of that selection |

Use UTF-8 byte ranges and the desired Thread frontier. Depth 0 requests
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
For `ready` or `partial`, `lsp.frontiers` identifies the Thread frontier.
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
| `annotation.create` | `{op_id,document_id,frontiers,start,end,body,author?,intent?:"fragment"|"symbol"|"historical",part?:"declaration"|"body"|"signature"}` | Immutable original quote/cursors, host-derived semantic selector, and projected thread |
| `annotation.list` | `{document_id?}` | Threads attached originally or currently to that document, including semantic candidates |
| `annotation.read` / `annotation.resolve` | `{annotation_id,frontiers?}` | Full thread at one observed view; `resolve` is a read operation |
| `annotation.reply` | `{op_id,annotation_id,body,author?}` | Append a reply; does not execute mentions |
| `annotation.rebind` | `{op_id,annotation_id,document_id,frontiers,start,end,supersedes:[claim_id],evidence?,author?}` | Append an atomic target claim acknowledging observed predecessors |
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

For `Confirm`, automation suspends the invocation and emits
`_teammates/jobs.permission` to private editor connections. The payload includes
`request_id`, `session_id`, `run_id`, `generation`, `actor_id`, `agent_id`,
`name`, `tool`, `target` and `detail`. The ID is the stored request event ID.
Send `_teammates/jobs.decide` with the received ID and either `allow_once` or `deny`.

```json
{"jsonrpc":"2.0","id":"reply-1","method":"_teammates/jobs.decide","params":{"request_id":"<request UUID>","decision":"allow_once"}}
```

The first valid response consumes that request. Automation records
`permission.resolved` before it resumes the invocation. No response within
90 seconds means denial. Cancelling a run invalidates its pending requests.
Replays and restarts cannot reauthorize calls. Shared guests cannot answer.
For managed tasks, automation obtains approval over the jobs connection.
A generic agent permission request cannot replace the configured policy.
In direct Rig sessions the agent requests permission through
`session/request_permission`. A tool decision never approves integration.

### Assignment and cancellation

| Method | Input | Effect |
| --- | --- | --- |
| `_teammates/jobs.assign` | `op_id`, `annotation_id`, optional `agent_id`, optional `mode: "review"` | Pin the resolved annotation and create a review task. |
| `_teammates/jobs.assignment` | `task_id` | Read a single local assignment. |
| `_teammates/jobs.assignments` | Optional `offset` | Return up to 50 recent assignments. |

An editor converts a recognized mention into a separate assignment after
the discussion write succeeds. Reading a comment cannot start an agent.
The `_teammates/jobs.assignment_updated` notification includes the task ID,
run ID, Thread ID, status and draft availability. Recover details through
`_teammates/jobs.get`. A cancellation advances the generation and invalidates
pending tool decisions. Restart interrupts unfinished runs without replay.

## ACP transport

Use a configured ACP v2 agent directly for chat. For Rig, run
`teammates rig --agent-id <id> --state <private-session-db>` with a separate
session database. Use `teammates provider --socket <workspace-socket>` for
[workspace extensions](acp-provider.md). Both speak newline-delimited
JSON-RPC 2.0 and negotiate ACP v2. The endpoints have separate capabilities.

| Agent method | Rig behavior |
| --- | --- |
| `session/new` | Require an absolute working directory and reject additional directories, MCP servers and system prompt overrides. |
| `session/list` | Page through the selected profile's sessions, optionally filtered by working directory. |
| `session/resume` | Check the profile and directory. Replay from the start ends with `replay_complete` and current state. |
| `session/prompt` | Acknowledge a message with `messageId`. The same `idempotencyKey` and input recover the original receipt after restart. |
| `session/update` | Identify messages and tools by ID. A terminal idle update completes a turn. |
| `session/request_permission` | Ask about a specific operation. A tool decision cannot approve integration into the parent Thread. |
| `session/cancel` | Cancel foreground work and pending prompts in the session. |
| `session/close` | Release the session and retain its history. |

Workspace access requires an explicit provider attachment. A scoped client
forwards only the negotiated callbacks. Read receipts bind a proposed
change to its captured source. The editor verifies and commits a candidate
through its own attachment. For automation, `_teammates/jobs.events` returns the
pinned selection in `run.context_pinned`. Durable job events remain local
to the automation client.

The [endpoint tests](../tests/acp.py) cover negotiation, scope, session
replay, cancellation and verified review. The [command fixture](../tests/acp_agent.py)
checks outbound ACP v2 frames independently.
