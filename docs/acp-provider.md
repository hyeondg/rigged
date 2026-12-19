# Workspace access over ACP v2

Use separate ACP v2 connections for workspace operations and agent conversations.
The client starts a selected agent directly and binds its tool callbacks to
a restricted provider. Only an editor or trusted controller can authorize a
workspace change. A conversation ID has no meaning to the provider.

| Endpoint | Purpose | State |
| --- | --- | --- |
| `teammates provider --socket PATH` | Local editor extensions | Private socket to the existing owner |
| `teammates provider --socket PATH --delegated` | One agent's restricted callback route | Single-use grant bound to one connection |
| `teammates provider --db FILE --root DIR` | Exclusive workspace access over stdio | In-process workspace owner. Also supports `--delegated` |
| `teammates rig --agent-id ID --state FILE` | Standalone agent with a [`native` backend](../crates/agent/README.md#profile-and-backend) | Private SQLite transcript scoped to the profile and its revision |
| [`teammates-automation`](../crates/automation/README.md) | Trusted ACP client for background jobs | Private editor control socket and separate provider attachment |

Run `teammates serve --root DIR --db FILE --socket PATH`
for a shared owner without registry lookup, agent startup or scheduling.
Add `--workspace-only` to disable access administration and the WebSocket listener.
Its socket directory must be owned by the server user with mode 0700.
The same owner serializes local editor requests, approvals and revocations.
It initializes the shared SQLite schema for compatibility without reconciling
execution jobs. The exclusive stdio form uses the same handlers and lock.
Only one process may own a workspace database. Use the socket form when the
editor and delegated connection must stay open together.

**Trust boundary.** The launcher chooses the mode. The normal provider and
private owner socket are trusted local editor interfaces. Give models neither
the editor connection nor the socket or database path. A command running
with unrestricted access as the same operating-system user can bypass
application policy. Run untrusted agents under separate isolation and proxy
only authorized callbacks. This phase has no guest provider endpoint.

## Initialization and attachment

Use standard ACP v2 JSON-RPC framing, one object per line up to 8 MiB.
The provider omits `capabilities.session`. Its `capabilities._meta` lists
supported groups, each with `version: 1` and `methods`. Match the exact revision
and method before calling it. A client can request notifications as follows.

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"editor","version":"1"},"capabilities":{"_meta":{"teammates/workspace":{"version":1,"notifications":["workspace.available"]},"teammates/thread":{"version":1,"notifications":["thread.available"]}}}}}
```

Then attach once with a canonical UUID identifying this local journal.

```json
{"jsonrpc":"2.0","id":2,"method":"_teammates/workspace.attach","params":{"client_instance_id":"f63d46ef-301a-4ff8-a243-9429db16ccf9"}}
```

Omit `thread_id` for the primary checkout. Supply a child UUID to bind the
connection to that child. Reconnect to switch checkouts. Attachment returns
`workspace_id`, `thread_id`, `stream_id`, `principal_id` and `connection_id`.
The owner determines identity. Reusing the same journal UUID fences its previous
connection. Distinct concurrently active editors need distinct journal UUIDs.

Call `_teammates/workspace.subscribe` before paging the snapshot. Fetch
`workspace.page` with the returned version, `kind` and `offset`. Fetch the
individual documents at that version. A negotiated `_teammates/workspace.available`
or `_teammates/thread.available` carries a cursor. Read `workspace.changes` with
the stream ID and last accepted sequence in `after`. On a gap or an unknown
stream, resubscribe and rebuild the projection while keeping unacknowledged edits.
Polling uses the same cursors. Raw owner events are never forwarded.

## Editor method registry

Prefix each method with `_teammates/` and pass its parameter object directly.
The [v1 domain reference](protocol.md) defines edit, range, page and receipt
formats. The provider rejects forged identity fields. It never accepts a v1
envelope as a command.

| Capability suffix | Published requests |
| --- | --- |
| `workspace` | `workspace.attach`, `workspace.status`, `workspace.subscribe`, `workspace.page`, `workspace.changes` |
| `workspace` | `document.list`, `document.read`, `document.open`, `document.rename`, `document.retire`, `document.edit`, `document.edit_local`, `document.replace`, `document.undo`, `document.redo` |
| `workspace` | `annotation.create`, `annotation.list`, `annotation.read`, `annotation.resolve`, `annotation.reply`, `annotation.rebind`, `annotation.set_status` |
| `workspace` | `document.capture`, `source.revoke` |
| `thread` | `thread.read`, `thread.list`, `thread.history`, `thread.ancestry`, `thread.children`, `thread.fork`, `worktree.list` |
| `thread` | `integration.list`, `integration.prepare`, `integration.get`, `integration.resolve`, `integration.verify`, `integration.commit`, `integration.reject` |
| `memory` | `memory.for_file`, `memory.for_thread`, `memory.related` |
| `context` | `context.selection`, `context.page`, `context.read` |
| `treesitter` | `treesitter.status`, `treesitter.symbols`, `treesitter.references`, `treesitter.enclosing` |
| `lsp` | `lsp.status`, `lsp.definition`, `lsp.declaration`, `lsp.type_definition`, `lsp.implementation`, `lsp.references`, `lsp.hover`, `lsp.symbols`, `lsp.code_lenses` |
| `candidate` | `candidate.read`, `candidate.seal`, `candidate.commit`, `candidate.reject` |

`document.read` requires `document_id` and `frontiers`. `document.list` accepts a
historical checkout. Keep `thread_id` with the opaque base64 frontiers
when retaining a result. A bound connection supplies the Thread for the
request. The capability group's numeric `version` is independent of Loro.
The checkout field change requires matching clients and owner binaries. The provider uses the same issuer-qualified operation
UUIDs as local shared v1 clients. If an acknowledgement is lost, submit the
identical command with the same `op_id` and journal identity, using a new
JSON-RPC ID. A changed payload conflicts. This rule covers edits and commits.
A capture issues a fresh credential. It is never replayed as an edit.

Unknown, unpublished and wrong-direction calls return `-32601`. Malformed
parameters return `-32602`. Workspace errors include `error.data.code`,
for example `thread_mismatch`, `permission_denied`, `stale_version`,
`idempotency_conflict` or `resnapshot`. A denied operation must never be
retried through a connection with greater authority.

`integration.list` takes `file_id` and an optional numeric `after` offset.
It returns `items` containing only `source_thread_id`, plus `done` and `next`.
These are unintegrated direct children with document changes to the given
file. Preparing a candidate independently validates both heads.

Existing mixed publication logs retain their cursors. A `workspace.checkpoint`
entry carries only the old sequence and version. Advance the cursor over
that entry without looking up a task or inferring a text change.

## Pinned evidence

These read-only methods are available to a trusted editor after attachment.
The single-source delegated grant does not authorize wider evidence queries.
No request takes an agent ID, session ID, language-server command, raw LSP
method or parser query. The advertised methods describe the interface.
Inspect coverage to learn which providers can serve a particular document.

Supply the optional [Tree-sitter manifest](../crates/semantic/README.md)
and [language-server manifest](../README.md#cross-file-selection-context) to the process
owning the database. For example, a standalone client can launch the following
command and communicate over stdio.

```sh
teammates provider --root "$PWD" --db "$state/workspace.db" \
  --treesitter-config "$state/grammars.json" --lsp-config "$state/lsp.json"
```

With `provider --socket`, pass these options to the workspace owner at startup. Native grammars run in the owner process.
A trusted server may receive other eligible files of the same language in
the primary checkout. Omit either manifest to disable that source.

### Selecting and paging evidence

Call `workspace.subscribe` for a version, then `document.list` at that
version to obtain document UUIDs. Use the same opaque version in each
initial request. Offsets are zero-based UTF-8 bytes, and `end` is exclusive.
A single `position` is a caret. Send the following frames separately after
replacing the example ID and version with values from the attached Thread.

```json
{"jsonrpc":"2.0","id":10,"method":"_teammates/memory.for_file","params":{"frontiers":"<frontiers>","file_id":"7bb89cd4-1675-41c9-9e18-10a8524f2c33"}}
{"jsonrpc":"2.0","id":11,"method":"_teammates/treesitter.enclosing","params":{"frontiers":"<frontiers>","document_id":"7bb89cd4-1675-41c9-9e18-10a8524f2c33","position":5}}
{"jsonrpc":"2.0","id":12,"method":"_teammates/lsp.definition","params":{"frontiers":"<frontiers>","document_id":"7bb89cd4-1675-41c9-9e18-10a8524f2c33","position":5}}
```

| Operation | Input alongside `frontiers` | Result and continuation |
| --- | --- | --- |
| `memory.for_file` | Exactly one of `file_id` or `path` | File bindings, rename and retirement evidence, citations and ambiguity. |
| `memory.for_thread` | No selector | Files at the attached checkout, including inherited and retired files. |
| `memory.related` | Nonempty `query` | Ranked results from the pinned file and discussion corpus. Conversation search is excluded. |
| `context.selection` | `document_id`, `start` and `end`, or `annotation_id` | Direct discussions and optional syntax and LSP expansions. Use `max_depth: 0` for direct evidence alone. |
| `treesitter.status` | `document_id` | Language, content hash, parser fingerprint, index status, extraction mode and coverage. |
| `treesitter.symbols`, `treesitter.references` | `document_id` and optional `start` and `end` | Declarations or reference captures intersecting the range. Same-file candidates are syntactic inferences. |
| `treesitter.enclosing` | `document_id` and a position or range | Smallest enclosing declaration, or `null`. |

Memory accepts only `scope: "active"`. Reattach to select another Thread.
For [Memory](protocol.md#thread-memory) pages, keep the query and `limit`
(default 10, maximum 30) unchanged. While `done` is false, send `next` as
`offset` with `index_revision`. For syntax pages use `limit` from 1 to 48
(default 24), then send `next_offset` as `offset` with `parser_fingerprint`
until `next_offset` is null. Syntax pages have a 128 KiB item budget.

For `context.page` send the returned `next` object containing `context` and
`offset`. For `context.read` send `context` and a member `annotation_id`.
The context handle includes its own version. Region previews also issue
handles. Continue on the same connection. On reconnect or cursor eviction,
repeat the original pinned query. A changed parser revision requires a
fresh first page. The provider keeps up to 4,096 cursor digests.

### Language servers

Each request requires `frontiers` and `document_id`. `lsp.status` inspects
the configured provider without starting a process. `configured` indicates
a cold server. A running server reports its generation, encoding, optional
server version and supported methods.

`lsp.definition`, `lsp.declaration`, `lsp.type_definition`, `lsp.implementation`,
`lsp.references` and `lsp.hover` take `position` or use the first byte of a
`start` and `end` range. References require `references: true` in the manifest.
`lsp.symbols` and `lsp.code_lenses` default to the full document and accept a
range. Lenses expose titles and ranges only.

Inspect `coverage.lsp` before using `lsp`. A child returns `child_thread`.
A past primary version with a configured server returns `historical`.
An unsupported lookup returns `unsupported`. The [coverage reference](protocol.md#selection-context)
describes `busy`, `stale`, `partial`, `timeout` and other outcomes. The owner
drops stale locations. Follow `lsp.links[].target` into `lsp.regions` and use
a region's `seed` with `context.selection` for direct evidence.

On one connection, expansions of the same document, version and byte range
share a delivery budget of 24 LSP positions, 96 links, eight target files,
48 regions and 128 KiB of previews. An expansion exceeding the remaining
budget returns `budget_exhausted` for that source and preserves direct
discussions. Open a new connection after 4,096 distinct expanded selections.

## One review

1. On the trusted connection, call `document.capture` with `document_id`,
   `frontiers`, `agent_id`, a human-readable `name` and optional `ttl_seconds`
   from 1 to 3600, default 900. Retain the returned `source`, `grant` and
   Unix expiry privately. A source includes a UUID, workspace and Thread,
   document version, path, hash and attributed actor.
2. Attach a new delegated provider with `{"grant":"<grant>"}` and the same
   child `thread_id` if applicable. It advertises only `workspace.attach`,
   `document.read` and `candidate.stage`. Only a token hash is persisted.
   Binding consumes the credential atomically for the issuing principal and
   Thread before expiry. Reconnection requires a new grant. Revoke the old source
   before issuing a replacement.
3. The ACP client gives Rig `_meta.teammates.source` in the prompt and
   advertises the workspace and candidate groups with `methods` containing
   `document.read` and `candidate.stage` respectively. Keep the grant out of
   the prompt. Bind the session to the delegated provider. Check `sessionId`
   on each callback and remove it before forwarding. Return the result to the
   same ACP request. During a policy confirmation answer the specific
   `session/request_permission`. Each prompt uses a fresh ACP tool call ID.
   The decision applies once to the named tool. Provider call IDs and
   successful read receipts remain independent.
4. A delegated `document.read` at the assigned document and version returns
   `source`, `text` and `read_receipt`. Rig retains the receipt outside model
   arguments. Only a subsequent model turn may call `candidate.stage` with
   `read_receipt` and full LF `text`. A different ACP client implementing
   batch execution must enforce the same earlier-turn rule. A source can
   stage one draft. Staging returns `candidate_id`, `digest` and `pending`.
5. On cancellation, failure or uncertain completion stop admitting callbacks
   and call `source.revoke` with `source_id` on the trusted connection.
   Send `session/cancel` to the agent independently. Wait for the revocation
   acknowledgement before claiming that a future commit is blocked.
   Revocation cannot undo a committed edit.
6. After successful completion and any required ancestor checks, the trusted
   controller can call `candidate.seal` with `candidate_id` and `digest`.
   A reviewer retrieves the exact text with `candidate.read` using the ID.
   Reject with `candidate.reject` and the same ID and digest, or explicitly
   approve with `candidate.commit` carrying the ID, digest, `expected_frontiers`
   and a new `op_id`. Use the original source version. This first release
   requires the entire Thread head to match. Even an unrelated change
   requires a fresh review.
7. The writer checks the source, path, authority, expiry and text again.
   The CRDT replacement, attributed Delta, publication and approval receipt
   share one SQLite transaction. An exact retry returns the saved receipt.
   Automatic application is disabled. A child commit stays in that Thread.
   To merge into its parent, prepare a comparison using `source_thread_id`
   and `file_id` on the parent connection. Verify and approve the exact
   comparison or reject it. Automation drafts remain private until review.

## Regression coverage and remaining work

[ACP process tests](../tests/acp.py) exercise a loopback model, real Rig
sessions, permission responses, same-turn draft denial, revocation,
rollback and replay. [Shared-owner tests](../tests/shared.py) cover journal
transfer between v1 and ACP. [Protocol tests](../tests/protocol.py) exercise
command agents, historical upgrades, interrupted jobs, schedules and child
verification. [The original 92 wire names](../tests/v1-methods.txt) and
[method inventory](design/acp-v2-methods.md) define the compatibility baseline.

The [production CLI](../crates/teammates/README.md) excludes the
automation runtime and Rig from its dependency graph. Build it alone
with `cargo build --locked -p teammates`. Use `cargo build --locked` to
build all three production executables for the process tests. [Automation](../crates/automation/README.md)
owns job policy. It opens a fresh ACP v2 connection to each command agent
or starts the [native Rig loop](../crates/agent/README.md#native-execution)
in process. The standalone `teammates-rig` endpoint runs that same loop
for direct ACP sessions with its own transcript and delegated callbacks.
No job control operation is exposed as a workspace extension.
