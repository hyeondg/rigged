# acp

This crate exposes Teammates as an **Agent Client Protocol v1 agent** over
stdio. An editor sends ACP JSON-RPC requests. The adapter translates them
to the owner's [v1 protocol](../../docs/protocol.md) and turns owner
events into ACP session updates. The owner routes each assigned review through the
[outbound ACP client](../agent/README.md), including reviews delegated to Rig.

## Starting the adapter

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

1. Send `initialize` once. Advertise `fs.readTextFile` if the client will
   provide linked files. The adapter supports ACP v1.
2. Send `session/new` or `session/load` with the absolute project `cwd`
   and an empty `mcpServers` list. Additional directories and client
   system prompts are unsupported. Loading replays conversation events
   in pages of up to 100 before the session becomes active.
3. Send `session/prompt` with nonblank text up to 256 KiB and exactly
   one document target. A session can have one active turn. An adapter
   accepts up to 64 active turns across sessions.
4. Process `session/update` notifications and respond to permission or
   file-read requests while the prompt is outstanding. Send
   `session/cancel` to stop the active turn.

For example, replace the two IDs in these prompt parameters with the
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

## Choosing an attachment

| Target | Capture path | Effect of approving a draft |
| --- | --- | --- |
| `_meta.teammates.document_id` | `document.read` followed by `document.capture` at the returned version | Request `proposal.commit` against that document and version. |
| `_meta.teammates.path` or a resource link | Ask the client for text, then issue `buffer.capture` | Retain the draft for explicit application. |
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
expires produces an error. Extension requests prefixed with `_teammates/`
forward recognized owner methods subject to the owner's access checks.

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
