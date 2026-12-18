# agent

Teammates acts as an **ACP client** here. For each run it launches a
configured external agent, supplies a pinned input and handles callbacks
until the agent finishes. The reverse direction, where an editor launches
Teammates as its ACP agent, lives in [acp](../acp/README.md). The
[service](../service/README.md) also has a separate native model runtime.

## Registering a process

[Registry::load](src/registry.rs) reads `TEAMMATES_ACP_CONFIG` when set.
Otherwise it looks for `$HOME/.config/teammates/agents.json`. Without a
default file, the registry can be empty and editing still works. An
explicitly configured unreadable file produces an error. Restart the
owner after changing the configuration.

For a local test, point the owner at the repository's
[fixture registry](../../tests/agents.json) before starting it.

```sh
export TEAMMATES_ACP_CONFIG="$PWD/tests/agents.json"
```

The following example shows the shape of a single read-only profile.
Replace the executable path with a trusted ACP v1 program.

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

## Following one run

1. [run](src/agent.rs) receives the project root, `Command`, `AgentInput`
   and a Tokio event sender. It verifies that the root agent's grants match
   the configured policy scoped to the snapshot path. Including history
   and pinned context can require confirmation.
2. The child starts in the project root with piped stdin and stdout,
   discarded stderr and `TEAMMATES_TOKEN` removed. The process runs with
   the owner's OS privileges. Callback permissions only govern access
   through Teammates. Use trusted executables.
3. `initialize` and `session/new` share a 30-second timeout. Each process
   starts a new ACP session. Earlier completed messages travel in the
   context when access permits.
4. The prompt contains instructions, serialized context and the user's
   text. `record` waits for the owner's durable acknowledgement of
   `acp.request_prepared` before sending `session/prompt`.
5. The connection handles updates and callbacks while awaiting the reply.
   It records `acp.request_outcome` and requires `EndTurn` for success.
   `AgentOutput` contains the answer, an optional `Draft` and the user and
   assistant messages for this turn.

## Callback contract

| Agent request | Conditions and result |
| --- | --- |
| `fs/read_text_file` | Read the entire captured path. Omit `limit` and use line 1 or omit `line`. The owner supplies the captured text, including unsaved changes. |
| `_teammates/context` | Supply `name` and `arguments` for `query_threads`, `find_symbols`, `read_thread`, `read_context_region` or `expand_symbol`. The service resolves the lookup. |
| `_teammates/propose_edit` | After a successful read, send the same path and complete replacement `content`. The first valid draft occupies the run's only proposal slot. |
| `session/request_permission` | The external agent's generic permission request receives a cancelled outcome. Teammates handles its own policy confirmations separately. |

A replacement is normalized to the snapshot's line representation. An
invalid draft leaves the slot available. A successful callback returns
`applied: false`. [Assignment policy](../assignment/README.md) and the
proposal broker determine what happens after the run.

## Integrating an event consumer

Drain `AgentEvent` concurrently with `run`. `Confirm`, `Lookup` and
`Durable` carry one-shot reply channels. Waiting for the run to finish
before replying can block the run itself. `ToolCalled` reports invocation.
Child session updates receive stable actors within the connection. An
unknown parent or a change of parent fails validation.

## Verification

Run from the repository root.

```sh
cargo test --locked -p agent
cargo test --locked -p agent proposal_requires_a_read_and_cannot_replace_an_accepted_draft
```

The tests cover registry selection, capability advertisement, parentage
and immutable reads. [acp_agent.py](../../tests/acp_agent.py) implements
the subprocess side of the process tests.
