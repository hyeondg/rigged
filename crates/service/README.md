# service

The workspace owner serializes document, Thread and review mutations.
Language lookups run asynchronously. Every entry point works without an
agent registry or model credentials. The [CLI](../teammates/README.md) owns the database lock and supplies the
initialized state. The [wire reference](../../docs/protocol.md) describes
the public methods.

## Entrypoints and trust boundaries

| Entry point | Caller | Scope |
| --- | --- | --- |
| `shared::workspace_owner` | A local provider or private socket clients | Workspace synchronization, pinned evidence and checked review. No administrative API. |
| `serve` | One stdio JSONL client | Local [stdio](src/standalone.rs) with editor journals and parser binding. |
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
Socket clients share normalization and issuer-qualified journal IDs. A
delegated connection receives only the source read and staging operations.
The [automation client](../automation/README.md) enrolls on the provider
and listens separately for editor job controls. Only a private client of
the normal owner can opt into draft integration with `review_drafts`.
The provider forces Thread-only comparisons. The owner never loads the
agent registry, admits a job or polls plans.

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
2. `run_owner` admits calls and completed language jobs on the same writer.
   It verifies the active connection, separates guests and administration,
   removes supplied attribution and qualifies operation IDs by UID and client.
3. [Evidence preparation](src/evidence.rs) returns a pinned result or starts
   a language lookup. Completion rechecks the connection before delivery.
   [Shared review](src/shared.rs) verifies source grants and accepts only
   shared Thread heads as integration sources.
4. The owner sends the correlated reply. A change to the primary cursor
   triggers `workspace.available`. A client should treat it as a signal
   to fetch changes. Notifications can interleave with replies.

After subscribing, page documents and annotations at the returned version.
For `workspace.changes`, resume from the last contiguous event consumed.
The reported head can be ahead of the page. On `resnapshot` acquire a
fresh pinned view. A successful mutation receipt acknowledges only that
operation.

## Selection context

All transports use [evidence.rs](src/evidence.rs) for the [ACP v2 evidence
methods](../../docs/acp-provider.md#pinned-evidence). The owner resolves
the Thread before a lookup. A pending language request retains immutable
documents and exclusive access to one server mirror while other clients
continue editing. Completion rechecks the connection, version, paths,
process generation and mirror revisions before projecting a result.

`LanguageServices::new` pairs the [semantic index](../semantic/README.md)
with optional trusted language-server commands.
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
cargo build --locked --workspace
python3 tests/shared.py
python3 tests/lsp.py
```
