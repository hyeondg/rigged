# service

This crate runs the Teammates owner. It serializes changes to the shared
workspace, sessions and execution grants while handling connections,
language-server queries and agent tasks asynchronously. The
[CLI](../teammates/README.md) owns the database lock and supplies the
initialized state. The [wire reference](../../docs/protocol.md) describes
the public methods.

## Entrypoints and trust boundaries

| Entry point | Caller | Scope |
| --- | --- | --- |
| `shared::workspace_owner` | A local provider or private socket clients | Workspace synchronization, pinned evidence and checked review. Does not construct `Service`. |
| `serve` | One stdio JSONL client | Standalone compatibility mode. |
| `shared::listen` | Local editors and ACP adapters | Private Unix socket with an optional loopback WebSocket endpoint. |
| `shared::debug_server` | Development host | Temporary owner that reports a socket and exits on stdin closure. |
| `shared::websocket::connect` | Remote editor bridge | Connects to a configured origin and relays JSONL to the WebSocket. |

[shared.rs](src/shared.rs) checks socket directory ownership and private
permissions. A local client has owner authority. [identity.rs](src/identity.rs)
selects a display name from the local GitHub CLI login, project Git name
or UID. A supplied display name cannot authorize a request.

[websocket.rs](src/websocket.rs) limits members to `shared.list`,
`shared.read` and authorized `shared.reply` operations after enrollment.
[github.rs](src/github.rs) handles device sign-in. GitHub grants are
looked up by numeric ID for each request. Responses for these connections
are excluded from the reply cache so revocation takes effect on subsequent
reads. See [shared-server.md](../../docs/shared-server.md) for deployment.

[domain.rs](src/domain.rs) contains document, discussion and Thread dispatch.
Both owners normalize shared inputs and qualify journal IDs before entering
these handlers. The [workspace-only owner](src/shared.rs) runs without a
registry, scheduler, confirmation queue or conversation store. It checks
delegated grants on the serialized writer. The other entry points below
retain the compatibility job lifecycle during migration.

## Following a shared request

For example, send these two lines, in order, over a new private socket.
Choose a distinct client UUID for each independent editor instance.

```jsonl
{"v":1,"id":"1","method":"hello","params":{"client_instance_id":"a08a8917-4025-4608-8a53-2df8cc60ba22"}}
{"v":1,"id":"2","method":"workspace.subscribe","params":{}}
```

1. `Session::answer` checks the request ID and line digest. The first
   request must be `hello`. Reconnecting with the same client identity
   replaces the active connection. A connection enrolled on a child
   Thread must keep supplying that Thread ID.
2. `Owner::run` selects among calls, runtime messages, scheduling ticks
   and pending language jobs. `Owner::handle` checks the active connection,
   separates guest and access-management requests, and normalizes local
   parameters. The owner removes caller-supplied attribution and scopes
   operation IDs to the UID and client.
3. [selection.rs](src/selection.rs) can produce a local page immediately
   or schedule an LSP job. The owner checks the connection again when the
   job finishes. [service.rs](src/service.rs) routes the prepared request
   to the workspace, store, assignments or task coordinator.
4. The owner sends the correlated reply. A change to the primary cursor
   triggers `workspace.available`. A client should treat it as a signal
   to fetch changes. Notifications can interleave with replies.

After subscribing, page documents and annotations at the returned version.
For `workspace.changes`, resume from the last contiguous event consumed.
The reported head can be ahead of the page. On `resnapshot` acquire a
fresh pinned view. A successful mutation receipt acknowledges only that
operation.

## Selection context

Both owners use [evidence.rs](src/evidence.rs) for the [ACP v2 evidence
methods](../../docs/acp-provider.md#pinned-evidence). The owner resolves
the Thread before a lookup. A pending language request retains immutable
documents and exclusive access to one server mirror while other clients
continue editing. Completion rechecks the connection, version, paths,
process generation and mirror revisions before projecting a result.

`LanguageServices::new` pairs the [semantic index](../semantic/README.md)
with optional trusted language-server commands. A selection for `run.start`
must agree with the capture's session, path, text and any canonical binding.
A depth-zero `context.selection` avoids the LSP query. Child requests skip
the primary checkout's LSP preparation.

- [lsp.rs](src/lsp.rs) validates the manifest, prepares document mirrors
  and checks the version and source paths again on completion.
- [lsp_transport.rs](src/lsp_transport.rs) manages the server process
  and framed messages. [lsp_query.rs](src/lsp_query.rs) interprets
  locations using the negotiated encoding.
- Inspect `coverage.lsp` before relying on cross-file results. A changed
  checkout can yield `stale`. A large expansion can yield `frame_limit`.
  The local page remains useful when enrichment is unavailable.

## Agent execution

Every run uses `Service::launch_acp` in [service.rs](src/service.rs).
The [registry](../agent/src/registry.rs) provides the same profile for a
given ID across all entry points. The request determines which evidence
and approval rules apply.

| Request | Admission and review |
| --- | --- |
| `run.start` or `annotation.assign` | `start_run` checks the session and captured path, scopes grants and gathers permitted history and workspace context. |
| `agent.start` | [coordinator.rs](src/coordinator.rs) pins a Thread, file and version. The store commits the run and command receipt together. |
| `message`, `spawn_agent` or accepted handoff | The coordinator checks the destination, intersects permissions and commits the dependent run or transfer before opening another ACP session. |
| Scheduled responsibility | [schedule.rs](src/schedule.rs) validates the plan revision and current grants. The occurrence receipt prevents duplicate dispatch. |

The worker calls the [ACP v2 client](../agent/src/agent.rs). The client
waits for both prompt insertion and the end of foreground work. The
worker tags each notice with a run ID and generation and drains queued
notices before reporting completion. `runtime_message` handles confirmations, lookups,
tool invocations, durable events and terminal results. Cancellation fences
the generation and signals the active ACP session. The owner never calls
a model provider directly.

[confirmation.rs](src/confirmation.rs) records a permission request and
gives it a 90-second deadline. `permission.respond` accepts `allow_once`
or `deny`. Resolution rechecks the generation and active run. A one-time
decision is separate from a [direct-edit grant](../assignment/README.md).

`annotation.assign` defaults to review. Direct application checks the
grant again when the draft arrives. `commit_proposal` checks the source
binding, path, text and generation, prepares a durable intent and applies
the shared edit through the workspace. It records the proposal receipt and
journal result. A failed automatic application can return to human review
with a reason in the task detail.

### Task callbacks

The [task broker](../agent/src/task.rs) translates ACP callbacks into
`AgentEvent::Invoke` messages. The owner checks arguments, generation,
scope and permissions. Calls can be pending concurrently. The owner
serializes admission and returns results in request order.

| Tool | Scope |
| --- | --- |
| `read_file` | Read the assigned snapshot and obtain a receipt. |
| `memory_for_file` | Retrieve evidence for that file at the pinned checkout. |
| `propose_patch` | Submit replacement text and a read receipt for review. |
| `message` | Ask an allowed peer on the same Thread without draft access. |
| `spawn_agent` | Create a delegated actor, task and child Thread at the pinned version. |

A task draft must cite a successful `read_file` receipt from an earlier
tool batch in the same run and generation. A read and a proposed change
in one parallel batch cannot satisfy that requirement. The
[invocation transaction](../store/src/task.rs) also limits each run to
one draft.

A default Thread draft requires `proposal.commit`. A child draft follows
the [workspace integration process](../workspace/README.md). The store
identifies task runs by durable membership, independent of the agent ID.

## Troubleshooting and tests

- `fenced` means the connection was superseded. Reconnect and enroll.
- `request_id_reused` means the line changed under an existing transport ID.
  For `response_expired`, send a fresh request ID while retaining the same
  client, operation ID and mutation parameters.
- `source_mismatch` calls for checking the selected document, version and
  captured bytes together. Refresh the selection if they disagree.

Run from the repository root. The [shared suite](../../tests/shared.py)
uses the owner socket. The [LSP suite](../../tests/lsp.py) provides its
own deterministic server.

```sh
cargo test --locked -p service
cargo build --locked
python3 tests/protocol.py AgentTaskTests
python3 tests/shared.py
python3 tests/lsp.py
```
