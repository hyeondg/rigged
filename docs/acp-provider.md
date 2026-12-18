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
| `teammates rig --agent-id ID --state FILE` | Standalone agent with reusable sessions | Private SQLite transcript scoped to the profile and its revision |
| `teammates acp` | Existing chat and review clients during migration | Legacy owner and its job store |

Run `teammates serve --workspace-only --root DIR --db FILE --socket PATH`
for a shared owner without registry lookup, agent startup or scheduling.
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
| `thread` | `integration.prepare`, `integration.get`, `integration.resolve`, `integration.verify`, `integration.commit`, `integration.reject` |
| `candidate` | `candidate.read`, `candidate.seal`, `candidate.commit`, `candidate.reject` |

`document.read` requires `document_id` and `version`. `document.list` accepts a
historical version. The provider uses the same issuer-qualified operation
UUIDs as local shared v1 clients. If an acknowledgement is lost, submit the
identical command with the same `op_id` and journal identity, using a new
JSON-RPC ID. A changed payload conflicts. This rule covers edits and commits.
A capture issues a fresh credential. It is never replayed as an edit.

Unknown, unpublished and wrong-direction calls return `-32601`. Malformed
parameters return `-32602`. Workspace errors include `error.data.code`,
for example `thread_mismatch`, `permission_denied`, `stale_version`,
`idempotency_conflict` or `resnapshot`. A denied operation must never be
retried through a connection with greater authority.

## One review

1. On the trusted connection, call `document.capture` with `document_id`,
   `version`, `agent_id`, a human-readable `name` and optional `ttl_seconds`
   from 1 to 3600, default 900. Retain the returned `source`, `grant` and
   Unix expiry privately. A source includes a UUID, workspace and Thread,
   document version, path, hash and attributed actor.
2. Attach a new delegated provider with `{"grant":"<grant>"}` and the same
   child `thread_id` if applicable. It advertises only `workspace.attach`,
   `document.read` and `candidate.stage`. Only a token hash is persisted.
   Losing the connection consumes the credential. Revoke the old source
   before issuing a replacement.
3. The ACP client gives Rig `_meta.teammates.source` in the prompt and
   advertises the workspace and candidate groups with `methods` containing
   `document.read` and `candidate.stage` respectively. Keep the grant out of
   the prompt. Bind the session to the delegated provider. Check `sessionId`
   on each callback and remove it before forwarding. Return the result to the
   same ACP request. During a policy confirmation answer the specific
   `session/request_permission`. The decision applies once to the named tool.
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
   approve with `candidate.commit` carrying the ID, digest, `expected_version`
   and a new `op_id`. Use the original source version. This first release
   requires the entire Thread head to match. Even an unrelated change
   requires a fresh review.
7. The writer checks the source, path, authority, expiry and text again.
   The CRDT replacement, attributed Delta, publication and approval receipt
   share one SQLite transaction. An exact retry returns the saved receipt.
   Automatic application is disabled. A child commit stays in that Thread.
   To merge into its parent, prepare a comparison using `source_thread_id`
   and `file_id` on the parent connection. Verify and approve the exact
   comparison or reject it. Legacy execution proposals remain private.

## Regression coverage and remaining work

[ACP process tests](../tests/acp.py) exercise a loopback model, real Rig
sessions, permission responses, same-turn draft denial, revocation,
rollback and replay. [Shared-owner tests](../tests/shared.py) cover journal
transfer between v1 and ACP. [Protocol tests](../tests/protocol.py) exercise
command agents, historical upgrades, interrupted jobs, schedules and child
verification. [The original 92 wire names](../tests/v1-methods.txt) and
[method inventory](design/acp-v2-methods.md) define the compatibility baseline.

The [delivery plan](design/acp-v2-provider.md#delivery-order) keeps v1 editor
workflows available during migration. Dedicated Memory, Tree-sitter and LSP
requests, guest access, scheduling migration and removal of the chat bridge
remain outside this provider release. The binary still links the compatibility
runtime. The provider does not start it.
