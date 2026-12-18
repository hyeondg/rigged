# teammates-legacy

This opt-in executable keeps v1 agent jobs available to existing installations.
It is excluded from the default build. For new clients, connect directly to
an [ACP agent](../agent/README.md) and the [workspace provider](../acp/README.md).

## Operating an existing deployment

Build with `cargo build --locked -p teammates-legacy`. Select the binary
explicitly for installations using assignment, peer delegation, historical
proposal review or recurring plans. The ordinary owner never selects it.

```sh
state="$HOME/.local/state/teammates/demo"
install -d -m 700 "$state"
./target/debug/teammates-legacy serve --root "$PWD" \
  --db "$state/state.sqlite3" --socket "$state/owner.sock"
```

Both owners take the same exclusive lock. Before switching, pause plans,
drain or cancel outstanding work, reconcile pending proposals and editor
receipts, and back up the stopped database with its WAL. Starting this
executable opens the job store for recovery and can dispatch due plans.
For read-only inspection use [archive](../teammates/README.md#historical-sessions).
Never resubmit an uncertain prompt to another agent.

[shared.rs](src/shared.rs) owns the compatibility event loop. It reuses
the [service](../service/README.md) for enrollment, discussion access,
workspace edits, language queries and candidate checks. [selection.rs](src/selection.rs)
pins evidence for a job. [legacy.rs](src/legacy.rs) handles v1 dispatch
and converts runtime events to stored outcomes.

## Agent execution

Every run uses `Service::launch_acp` in [legacy.rs](src/legacy.rs).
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

## Starting the compatibility adapter

`teammates-legacy acp` translates editor conversation requests to the existing v1
owner. The owner uses the [ACP client](../agent/README.md) for each run.

Build with `cargo build --locked --workspace` from the repository root. With the
compatibility owner already running, configure the ACP
client to launch the following command using the same root and socket.

```sh
./target/debug/teammates-legacy acp --root "$PWD" \
  --socket "$HOME/.local/state/teammates/demo/owner.sock" --agent-id review
```

Use an ID registered on the owner or omit `--agent-id` to use its default.
With `--socket`, [serve](src/bridge.rs) opens a Unix connection and sends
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

In [bridge.rs](src/bridge.rs), follow `Adapter::prompt`, `capture`, `owner_reply`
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
cargo test --locked -p teammates-legacy
cargo test --locked -p semantic
cargo build --locked --workspace
python3 tests/acp.py
```

[The process tests](../../tests/acp.py) drive the adapter as an independent
JSON-RPC client. Unit tests also check URI handling, diff content, late
replies and isolation between concurrent session replays.
