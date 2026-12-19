# agent

For [automation jobs](../automation/README.md), `native` runs Teammates’
Rig agent in process. The `stdio` backend starts an external ACP v2 agent
and communicates over its stdin and stdout.

The standalone `teammates-rig` program also speaks ACP v2 over standard I/O.
It accepts only `native` profiles because it serves Teammates’ own Rig agent.

## Native execution

One accepted prompt starts one **user turn**. The same turn can span several
**model calls**. For example, an initial call can request a read and a peer
opinion. The next call sees the two results in request order and can answer.
This costs two model calls and two tool calls.

```mermaid
classDiagram
    class Endpoint
    class NativeAgent
    class NativeConversation
    class RunningTurn
    class ModelExecutionLoop {
        RunSpec spec
        ModelHandle model
        AgentRun run
        drive()
    }
    class AgentThread
    class ToolBroker
    class AgentRun
    Endpoint *-- NativeAgent : shared configuration
    Endpoint "1" *-- "*" NativeConversation
    NativeConversation "1" *-- "0..1" RunningTurn
    NativeAgent ..> ModelExecutionLoop : creates per prompt
    ModelExecutionLoop *-- AgentRun : owns run state
    ModelExecutionLoop --> ToolBroker : submits batches
    NativeAgent ..> AgentThread : reports task output
```

- [`NativeAgent`](src/native_agent.rs) builds a reusable Rig `Agent` on
  the profile's first live request. A [`PromptPlan`](src/prompt.rs)
  keeps user text separate from authorized evidence and the model-call
  limit. Automation uses the same plan to produce its audit request and
  the input for the model.
- For automation, [`AgentThread`](src/agent_thread.rs) tracks acceptance,
  activity and the final answer for one job. The workspace Thread continues
  to identify the checked-out CRDT branch.
- The [stdio endpoint](src/stdio.rs) shares its native agent across
  [conversations](src/conversation.rs). Each has a queue and at most one
  active `RunningTurn`. The endpoint persists the conversation text in
  SQLite. Tool results and raw model responses stay out of that transcript.
  If a cancelled turn completes after its successor starts, the endpoint
  discards the late answer by checking the active message ID.

### Model execution invariants

[`ModelExecutionLoop`](src/model_execution_loop.rs) drives Rig's
[`AgentRun`](https://rig.rs/docs/concepts/runs) directly. The run owns the
working history, pending calls, usage and model-call count. The loop has a
single owner. It awaits each step before advancing because polling Rig again
while a request is pending can return that same request.

| Rig step | Invariant |
| --- | --- |
| `CallModel` | The first request and every follow-up consume the model budget. Advertise only authorized tools. In automation, wait for durable acknowledgement of `model.requested` before inference and `model.responded` before tool execution. Reject malformed calls, incomplete responses and empty final answers. |
| `CallTools` | The [tool broker](src/tools.rs) checks the whole batch against the remaining tool budget before any dispatch. Submit all admitted task calls before awaiting replies. Pair each reply with its original `ExecCall` and call `answer_all` only with a complete batch. |
| `Done` | Publish the final text once. A cancelled or failed invocation has no successful completion. Automation fences late effects by run generation. |

Automation submits peer calls concurrently. If two calls compete for a
single remaining slot, neither runs. Within an admitted batch, a fabricated
call to a known, withheld tool gets a denial receipt. Authorized siblings
can still succeed. Unknown names fail the turn. Model output cannot
register a new tool or expand the actor's permissions.

## Direct Rig sessions

Build with `cargo build --locked -p agent`. The executable can run independently.
The `teammates rig` shorthand executes the adjacent `teammates-rig` binary.
Launch `teammates-rig --agent-id review --state /private/review.db` with
the [native review profile](../../README.md#agent-tasks). A `stdio` profile
already names an ACP endpoint. Launch it directly. Rig accepts ordinary
text prompts without workspace metadata.
The endpoint never opens a workspace or polls a schedule.

The session database is private to one endpoint process. Sessions are scoped
to the profile ID and configuration digest. A changed profile cannot resume an
old conversation. A keyed user message and its insertion ID occupy one SQLite
row. Closing the connection stops live model work. Resume with the same cwd
and `replayFrom: {"type":"start"}` to recover ordered messages, a completion
marker and the current state. Replay requires no provider credential and
never calls the model or a tool.

Concurrent sessions run independently. Within a session the endpoint holds
busy submissions in order. `$/cancel_request` removes one pending request.
`session/cancel` withdraws held prompts and interrupts the active model or
callback. `session/close` does the same before detaching. A retained submission
key always identifies the original inserted message in that session.

To delegate a file, follow the [provider callback contract](../../docs/acp-provider.md).
A negotiated callback and a configured grant are both required. Prompt
metadata cannot grant automation rights. The agent keeps `ReadReceiptId`
outside model arguments and checks that the read occurred in an earlier
model call for this submission. Confirmation uses `session/request_permission` with a 90-second timeout. An allow-once
decision never commits an edit.

## Registering an agent

[Registry::load](src/registry.rs) reads `TEAMMATES_ACP_CONFIG` when set.
Otherwise it looks for `$HOME/.config/teammates/agents.json`. Without a
default file, the registry can be empty and editing still works. An
explicitly configured unreadable file produces an error. Restart
`teammates-automation` and any affected standalone endpoints after changing
the configuration.

### Profile and backend

Each entry in `agents` defines a [profile](src/registry.rs). The required
`backend.kind` selects exactly one configuration.
The registry rejects missing or mixed backends, unknown fields and the
old flat provider or command fields. Keep `name`, grants, `allow_schedules`,
`peers`, `subagents` and `accept_handoffs_from` on the profile itself.

```mermaid
classDiagram
    class Profile {
        name
        allow_schedules
        peers
        subagents
        accept_handoffs_from
    }
    class Backend {
        <<enumeration>>
        Native
        Stdio
    }
    class NativeConfig {
        model
        base_url
        api_key_env
        instructions
    }
    class StdioConfig {
        executable
        args
    }
    class Grants {
        allow_read_file
        allow_read_context
        allow_drafts
        tool_permissions
    }
    Profile "1" *-- "1" Backend : backend
    Profile "1" *-- "1" Grants : flattened fields
    Backend ..> NativeConfig : native variant
    Backend ..> StdioConfig : stdio variant
```

| `backend.kind` | Required fields inside `backend` | Execution |
| --- | --- | --- |
| `native` | `model`, `base_url`, `api_key_env`, `instructions` | Rig uses the provider key from the named environment variable. The URL requires HTTPS except for HTTP on a loopback IP address. Redirects and automatic retries are disabled. |
| `stdio` | `executable` | Teammates starts the external ACP v2 agent with the optional `args` array. Omitting `args` passes no arguments. |

An executable can be an absolute path, a path relative to the configuration
file such as `./bin/review`, or a bare name resolved on `PATH`. Teammates
launches it directly without shell parsing, variable expansion or globbing.
Put each argument in its own string. For example, `["--label", "Code Review"]`
passes two arguments, preserving the space in the second one.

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
    "reader": {
      "name": "Read-only Reviewer",
      "backend": {
        "kind": "stdio",
        "executable": "/opt/agents/reviewer",
        "args": ["--stdio"]
      },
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
128 entries. Every coordination target must name a different configured
profile. See the [mixed registry](../../README.md#agent-tasks) for a native
reviewer consulting a stdio peer.

### Profile revisions

The profile key identifies the actor within a replica. `profile_revision` captures
the resolved profile, including its backend and policy. For native profiles
it includes the environment variable's name and excludes the secret value.
Changing the backend preserves the actor ID under the same registry key
but changes the revision. `_teammates/jobs.actors` returns the configured
model name for `native` and JSON `null` for `stdio`.

Converting a flat profile changes the revision even when the destination
and permissions stay the same.

- [Native session resume](src/stdio.rs) requires the original profile
  ID, revision and working directory. Start a fresh session after conversion.
  Previous transcript rows stay in the private database.
- [Schedules](../automation/src/schedule.rs) pin the revision at save time.
  A mismatch blocks automatic dispatch with `profile_changed`. Review and
  save the definition with the new profile, then activate it explicitly.

## Following one automation job

1. [run](src/agent.rs) verifies the actor's grants against the `Profile`
   scoped to the snapshot path. Sending pinned workspace context can
   require confirmation.
2. A `native` profile receives a typed plan in process. For `stdio`, the
   [command client](src/command.rs) starts a child process in the project
   root with piped stdin and stdout, discarded stderr and Teammates socket
   and token variables removed. Trust the executable with the automation
   client's OS privileges. For commands, `initialize` and `session/new` share
   a 30-second timeout and require ACP v2 with `capabilities.session`.
3. `record` waits for the automation client's durable acknowledgement of
   `acp.request_prepared` before dispatch. The job ID is the prompt
   idempotency key. `acp.prompt_accepted` links the session and message IDs.
4. The client waits for both the prompt’s `messageId` and a transition from
   active work to idle. Either can arrive first. A ready-state notification
   after `session/new` cannot finish the run.
5. `agent_message_chunk` appends to the indicated message. A complete
   `agent_message` replaces its content, an omitted field preserves it
   and `null` clears it. The client combines root messages in first-seen
   order. Child messages cannot contribute text or invoke tools.
6. Command sessions close after the final update. Both execution paths
   record `acp.request_outcome` when the result is available.
   An explicit stop reason other than `end_turn` fails the run. The
   [v2 lifecycle](https://agentclientprotocol.com/protocol/v2/prompt-lifecycle)
   permits an idle update with no reported reason. `AgentOutput` carries
   the answer and the turn’s user and assistant messages. The automation
   store records any draft separately with its tool receipt.

## Callback contract

This wire contract applies to `stdio` profiles. Native jobs submit typed
calls to the same [task broker](src/task.rs) in process. Direct Rig sessions
use the separate [delegated source contract](../../docs/acp-provider.md).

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
and pairs replies in request order. A draft requires an `InvocationReceiptId`
from a successful read in an earlier batch in the same run and generation.
An identical retry of a call ID reuses the recorded receipt. Reusing an ID
with different arguments fails the run. Each approved peer question or delegation starts an
independent job through the automation client.

## Integrating an event consumer

Drain `AgentEvent` concurrently with `run`. `Confirm`, `Invoke` and
`Durable` carry one-shot reply channels. Waiting for the run to finish
before replying can block the run itself.
Child session updates receive stable actors within the connection. An
unknown parent or a change of parent fails validation.

## Verification

Run from the repository root.

```sh
cargo test --locked -p agent
cargo test --locked -p teammates-automation --test rig_acp
cargo test --locked -p store task_draft_and_receipt_roll_back_together_and_cancellation_fences_retries
cargo build --locked
python3 tests/protocol.py AgentTaskTests
python3 tests/acp.py
```

The [task tests](../../tests/protocol.py) exercise mixed permissions,
parallel replies, prior reads, audit ordering and cancellation.
[acp_agent.py](../../tests/acp_agent.py) implements the command fixture.
The [ACP tests](../../tests/acp.py) cover standalone sessions, replay,
delegated source grants and review.
