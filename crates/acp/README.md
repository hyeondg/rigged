# acp

This crate serves two ACP v2 endpoints over bounded stdio. They share the Rust
SDK transport. Their capabilities and authority differ.

## Workspace provider

[provider.rs](src/provider.rs) advertises a revisioned method list in
`capabilities._meta` and omits `capabilities.session`. For a single local
editor, run `teammates provider --root "$PWD" --db /private/state.db`. With
a running private owner use `teammates provider --socket /private/owner.sock`.
The editor attaches with its stable journal UUID. A delegated connection
requires `--delegated` and an expiring single-use grant. It can only read the
pinned file and stage one draft after attachment.

Editors can query [pinned evidence](../../docs/acp-provider.md#pinned-evidence)
using `teammates/memory`, `teammates/context`, `teammates/treesitter` and
`teammates/lsp`. [evidence.rs](src/provider/evidence.rs) checks issued
continuations and cumulative expansion limits per connection. Session
history, arbitrary parser queries and LSP commands remain private.

The [extension reference](../../docs/acp-provider.md) lists requests,
notifications, approval rules and a complete review sequence. The owner
serializes the writes. An interrupted client retries with the same operation
ID. Unrelated session traffic never crosses the provider connection.

## Starting the compatibility adapter

`teammates acp` translates editor conversation requests to the existing v1
owner. The owner uses the [ACP client](../agent/README.md) for each run.

Build with `cargo build --locked` from the repository root. With the
[shared owner](../teammates/README.md) already running, configure the ACP
client to launch the following command using the same root and socket.

```sh
./target/debug/teammates acp --root "$PWD" \
  --socket "$HOME/.local/state/teammates/demo/owner.sock" --agent-id review
```

Use an ID registered on the owner or omit `--agent-id` to use its default.
With `--socket`, [serve](src/acp.rs) opens a Unix connection and sends
`hello`. With `--db` instead, it spawns the current executable in standalone
`serve` mode. Only the standalone form accepts local Tree-sitter and LSP
configuration. Keep stdout available for the ACP transport.

## Session and prompt lifecycle

Teammates implements the [v2 session protocol](https://agentclientprotocol.com/protocol/v2/overview).
The editor and owner can share a process tree, but their protocols have
independent version numbers. A client offering only ACP 1 receives `-32022`.

1. Send `initialize` with `protocolVersion: 2`, `info` and `capabilities`.
   The initialization example below enables reads of unsaved linked files.
2. Use `session/new` with the absolute project `cwd` and an empty `mcpServers`
   list. The adapter ignores additional directories and rejects client
   system prompts. `session/list` returns the owner’s editor sessions.
3. Send `session/prompt` with nonblank text up to 256 KiB and exactly
   one document target. The adapter holds subsequent prompts in arrival
   order while a turn is active. It supports 64 active sessions at once.
4. Keep handling callbacks during admission and execution. The owner
   persists the run before the adapter acknowledges insertion with
   `{"messageId":"<run-id>"}`. A failed admission returns a request error.
   A failure after insertion appears on the idle update as `stopReason`
   set to `error` with a JSON-RPC error object.
5. Observe `state_update` through `running`, any `requires_action`
   transitions and the final `idle`. An initial idle snapshot only signals
   readiness. A decision on `session/request_permission` applies to the
   specific `subject.toolCall`. A review diff includes `changes` and a
   `git_patch` with absolute paths.

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "initialize",
  "params": {
    "protocolVersion": 2,
    "info": {"name": "example-editor", "version": "1.0"},
    "capabilities": {"_meta": {"teammates/read_text_file": true}}
  }
}
```

Replace the two IDs in these prompt parameters with the
session returned by ACP and a document registered on the owner.

```json
{
  "sessionId": "11a468a8-20cc-4b4c-bc60-78c80f2fb1d3",
  "prompt": [{"type": "text", "text": "Explain the cancellation path."}],
  "_meta": {
    "teammates": {
      "document_id": "ea7a062b-65bd-45e6-a28a-446c8f85f43e",
      "agent_id": "review"
    }
  }
}
```

The per-prompt `agent_id` overrides the launch setting. To pin a selection,
add `selection` under `_meta.teammates` with the owner's `version` and
half-open UTF-8 byte offsets `start` and `end`. This requires a canonical
document and an owner that supports selection runs.

## Retrying, closing and resuming

For retries, supply a fresh `idempotencyKey` per logical prompt and reuse it
with a new JSON-RPC request ID for that same prompt. The [store](../store/README.md)
records a digest of the key with the run. A retry in that session returns
the same `messageId`, including after restarting the adapter and resuming.

Use `$/cancel_request` with `requestId` to withdraw a held prompt.
`session/cancel` stops foreground work and cancels held prompts. A prompt
cancelled before insertion receives `-32800`. `session/close` also releases
the session after outstanding permission requests have been withdrawn and
active work has reached idle. The owner retains history.

Send `session/resume` with `sessionId` and `cwd`. Include
`"replayFrom":{"type":"start"}` to replay conversation events in pages
of up to 100. The adapter sends `replay_complete` after the last page,
then synchronizes session information and state before replying. Omitting
`replayFrom` requests only the current snapshot. Replay never runs tools
or requests permission.

## Choosing an attachment

| Target | Capture path | Effect of approving a draft |
| --- | --- | --- |
| `_meta.teammates.document_id` | `document.read` followed by `document.capture` at the returned version | Request `proposal.commit` against that document and version. |
| `_meta.teammates.path` or a resource link | Read text with `_teammates/read_text_file`, then issue `buffer.capture` | Retain the draft for explicit application. |
| Embedded text resource | Split the supplied text into lines and capture its newline metadata | Retain the draft for explicit application. |

A prompt containing both a linked resource and a document ID has two
targets and fails validation. Use a project-local file URI for resources.
The adapter checks path containment. An approved external draft reports
`awaiting_explicit_document_attach`. To apply it, attach the matching shared
document and use `_teammates/proposal.commit` with the required version
and operation ID. Approval never writes an external file directly.

## Reviewing and debugging a turn

In [acp.rs](src/acp.rs), follow `Adapter::prompt`, `capture`, `owner_reply`
and `notice`. `Pending` correlates asynchronous owner replies. `Turn` holds
the session's run, document binding, outstanding tools and review state.
An owner tool confirmation applies to that request alone. Proposal review
presents a diff and handles approval, rejection or cancellation separately.

Keep JSON-RPC request IDs unique. Identical in-flight retries can share a
reply. Reusing an ID with different content or after its cached reply
expires produces an error. Only the seven [compatibility extensions](../../docs/protocol.md#acp-transport)
are forwarded. Unrelated owner events are discarded.

## Verification

Run from the repository root. The process suite uses a local agent and
the [parser fixture](../../tests/parser_fixtures.py), which needs a C
compiler and cached Rust grammar sources.

```sh
cargo test --locked -p acp
cargo test --locked -p semantic
cargo build --locked
python3 tests/acp.py
```

[The process tests](../../tests/acp.py) drive the adapter as an independent
JSON-RPC client. Unit tests also check URI handling, diff content, late
replies and isolation between concurrent session replays.
