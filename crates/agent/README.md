# agent

This crate implements an ACP v2 client for [automation jobs](../automation/README.md) and an independent
Rig agent. [rig_session.rs](src/rig_session.rs) owns session state and request
ordering. [rig_agent.rs](src/rig_agent.rs) drives model calls and tool execution.

## Direct Rig sessions

Build with `cargo build --locked -p agent`. The executable can run independently.
The `teammates rig` shorthand executes the adjacent `teammates-rig` binary.
Launch `teammates-rig --agent-id review --state /private/review.db` with a Rig
profile. A command profile is already an ACP endpoint. Launch that command
directly. Rig accepts ordinary text prompts without workspace metadata.
The endpoint never opens a workspace or polls a schedule.

The session database is private to one endpoint process. Sessions are scoped
to the profile ID and configuration digest. A changed profile cannot resume an
old conversation. A keyed user message and its insertion ID occupy one SQLite
row. Closing the connection stops live model work. Resume with the same cwd
and `replayFrom: {"type":"start"}` to recover ordered messages, a completion
marker and the current state. Replayed messages never run a tool. Turn-local
model calls and tool results stay out of the persisted text history.

Concurrent sessions run independently. Within a session the endpoint holds
busy submissions in order. `$/cancel_request` removes one pending request.
`session/cancel` withdraws held prompts and interrupts the active model or
callback. `session/close` does the same before detaching. A retained submission
key always identifies the original inserted message in that session.

To delegate a file, follow the [provider callback contract](../../docs/acp-provider.md).
A negotiated callback and a configured grant are both required. The agent
keeps the read receipt outside model arguments and checks its turn. Confirmation
uses `session/request_permission` with a 90-second timeout. An allow-once
decision never commits an edit.

## Registering an agent

[Registry::load](src/registry.rs) reads `TEAMMATES_ACP_CONFIG` when set.
Otherwise it looks for `$HOME/.config/teammates/agents.json`. Without a
default file, the registry can be empty and editing still works. An
explicitly configured unreadable file produces an error. Restart the
automation after changing the configuration.

For a local test, point the automation client at the repository's
[fixture registry](../../tests/agents.json) before starting it.

```sh
export TEAMMATES_ACP_CONFIG="$PWD/tests/agents.json"
```

The following example shows the shape of a single read-only profile.
Replace the executable path with a trusted ACP v2 program.

```json
{
  "agents": {
    "review": {
      "name": "Code Reviewer",
      "command": "/opt/agents/reviewer",
      "args": ["--stdio"],
      "allow_read_file": true,
      "allow_read_context": true,
      "allow_drafts": false
    }
  }
}
```

A single entry becomes the implicit default. With multiple entries, set
`default` to an existing ID or select one explicitly. IDs contain 1–64
ASCII letters, digits, underscores or hyphens. The registry accepts up to
128 entries. A path such as `./bin/review` resolves relative to the
configuration file. A bare executable name uses process command lookup.
`info_for` exposes actor and access metadata without command arguments.

For the [mixed configuration example](../../README.md#agent-tasks), each
key names one endpoint. A command accepts `args`. A Rig profile requires
`model`, `base_url`, `api_key_env` and `instructions`. The registry rejects
ambiguous entries and unknown peers. Provider URLs require HTTPS except
for HTTP on loopback IP addresses. The HTTP client disables redirects
and automatic retries. Credentials remain outside ACP frames.

## Following one automation job

1. [run](src/agent.rs) verifies the actor's grants against the `Profile`
   scoped to the snapshot path. Sending session history and pinned
   workspace context can require confirmation.
2. The transport supplies a reader and a writer to `exchange`. A child
   process starts in the project root with piped stdin and stdout,
   discarded stderr and `TEAMMATES_TOKEN` removed. Trust the executable
   with the automation client's OS privileges. The embedded server uses a bounded
   Tokio duplex stream and has no workspace or store handle.
3. `initialize` and `session/new` share a 30-second timeout. The agent
   must select version 2 and advertise `capabilities.session`. Each run
   starts a new ACP session. Earlier completed messages travel in the
   context when access permits.
4. The prompt contains instructions, serialized context and the user's
   text. `record` waits for the automation client's durable acknowledgement of
   `acp.request_prepared` before sending `session/prompt`. The durable job ID is the prompt idempotency key. The acceptance receipt links the ACP session and message IDs.
5. The client waits for both the prompt’s `messageId` and a transition from
   active work to idle. Either can arrive first. A ready-state notification
   after `session/new` cannot finish the run.
6. `agent_message_chunk` appends to the indicated message. A complete
   `agent_message` replaces its content, an omitted field preserves it
   and `null` clears it. The client combines root messages in first-seen
   order. Child messages cannot contribute text or invoke tools.
7. The client closes the session and records `acp.request_outcome`.
   An explicit stop reason other than `end_turn` fails the run. The
   [v2 lifecycle](https://agentclientprotocol.com/protocol/v2/prompt-lifecycle)
   permits an idle update with no reported reason. `AgentOutput` carries
   the answer, an optional `Draft` and the turn’s user and assistant messages.

## Callback contract

The client advertises granted extensions under `capabilities._meta` at
initialization. For example, `"teammates/read_text_file":true` permits
the snapshot callback. The run’s scoped actor remains authoritative.

| Agent request | Conditions and result |
| --- | --- |
| `_teammates/read_text_file` | Read the entire captured path. Omit `limit` and use line 1 or omit `line`. The automation client supplies the captured text, including unsaved changes. |
| `_teammates/context` | Task callbacks accept `memory_for_file` for the assigned file at the pinned version. |
| `_teammates/propose_edit` | After a successful read, send the same path and complete replacement `content`. The first valid draft occupies the run's only proposal slot. |
| `session/request_permission` | The agent's generic permission request receives a cancelled outcome. Teammates handles its own policy confirmations separately. |

A replacement is normalized to the snapshot's line representation. An
invalid draft leaves the slot available. A successful callback returns
`applied: false`. An eligible draft can be reviewed through
[child integration](../workspace/src/integration.rs) after the job succeeds.

### Thread tasks

The client advertises `teammates/tools` in the capabilities metadata
and supplies `_meta.teammates.task` with the allowed destinations,
limits and file ID when authorized. The [broker](src/task.rs) maps
`_teammates/read_text_file` to a receipted read and `_teammates/propose_edit` to
a draft citing that read. Task context uses `memory_for_file`.

For multiple calls in one turn, send [`_teammates/tools`](../../docs/protocol.md#agent-tasks).
The client assigns the batch number, charges its budget before dispatch
and pairs replies in request order. A draft requires a read from an
earlier batch in the same generation. Each approved peer question or
delegation starts a new ACP exchange through the automation client.

### Rig completion loop

[rig_agent.rs](src/rig_agent.rs) derives tools from the negotiated grants
and task metadata. Each iteration reports `model.requested` and
`model.responded` through `_teammates/model_event`. The server appends
the current input and assistant message to history, then uses the
corresponding tool results as the next input. The final answer arrives as
an `agent_message` update followed by idle with `stopReason` set to `end_turn`. Cancellation sends `session/cancel`
and closes the transport after a bounded wait.

## Integrating an event consumer

Drain `AgentEvent` concurrently with `run`. `Confirm`, `Invoke`, `Lookup` and
`Durable` carry one-shot reply channels. Waiting for the run to finish
before replying can block the run itself. `ToolCalled` reports invocation.
Child session updates receive stable actors within the connection. An
unknown parent or a change of parent fails validation.

## Verification

Run from the repository root.

```sh
cargo test --locked -p agent
cargo test --locked -p teammates-automation --test rig_acp
cargo test --locked -p agent proposal_requires_a_read_and_cannot_replace_an_accepted_draft
```

The tests cover registry selection, capability advertisement, parentage
and immutable reads. [acp_agent.py](../../tests/acp_agent.py) implements
the subprocess side of the process tests.
