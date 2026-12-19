# teammates-automation

This executable is the trusted ACP v2 client for assignments, selection
questions, peer consultation, delegated work, handoff and recurring reviews.
The [workspace owner](../service/README.md) continues to synchronize editors
when automation is stopped. The owner has no model registry or scheduling loop.

## Run a shared installation

Build with `cargo build --locked`. Configure the [agent registry](../agent/README.md#profile-and-backend)
in the automation process environment. Start the owner in one terminal.

```sh
state="$HOME/.local/state/teammates/demo"
install -d -m 700 "$state"
target/debug/teammates serve --root "$PWD" --db "$state/state.sqlite3" \
  --socket "$state/owner.sock"
```

In a second terminal, use the same root and database.

```sh
state="$HOME/.local/state/teammates/demo"
target/debug/teammates-automation --root "$PWD" --db "$state/state.sqlite3" \
  --workspace-socket "$state/owner.sock" --socket "$state/automation.sock"
```

Use normal private `serve` for child draft review. The restricted
`--workspace-only` listener lacks the local proposal store. Only the
automation process needs agent credentials. Closing an editor leaves
scheduled work active. Stopping the owner also breaks the provider connection
and stops automation. Restart automation after restarting the owner.

| Editor | Workspace setting | Automation setting |
| --- | --- | --- |
| VS Code | `teammates.socket` or `teammates.roots` | `teammates.automationSockets` maps each absolute Git root to its automation socket |
| Neovim | `socket` in `setup` | `automation_socket` in the same table |

Use absolute socket paths. Reconnect after changing a setting. Each editor
uses its persistent client UUID and verifies the workspace and replica before
enabling agent commands on the default Thread. Never forward the automation
socket to guests. Any trusted local client can schedule work and answer
permission questions. Command agents run with the user's OS privileges.

## Request boundaries

[main.rs](src/main.rs) serializes job decisions. [provider.rs](src/provider.rs)
opens the [ACP extension provider](../acp/src/provider.rs) over bounded
streams. It negotiates v2, checks provider capabilities, attaches and verifies
the workspace against the database before recovery. A child Memory lookup
gets a fresh attachment to that Thread. Neither the workspace socket nor
the automation control channel is handed to the model.

[jobs.rs](src/jobs.rs) accepts only the [private ACP v2 jobs extension](../../docs/protocol.md#private-acp-v2-jobs)
on the automation socket or stdio. Send `initialize`, check the advertised
`teammates/jobs` methods and call `_teammates/jobs.attach` with the workspace
identity. Check all three returned IDs before submitting work. The endpoint
does not accept workspace requests or chat sessions. A job's `op_id` and
editor identity survive reconnects. The JSON-RPC request ID correlates one
request and response on one connection.

| Editor operation | Effect |
| --- | --- |
| `_teammates/jobs.agents`, `_teammates/jobs.actors` | Inspect local profiles and effective permissions. |
| `_teammates/jobs.assign` | Resolve a single current target and pin the discussion through the provider. Review mode only. |
| `_teammates/jobs.submit` | Submit a pinned file task or a selection question. The response identifies the actual execution Thread. |
| `_teammates/jobs.assignment`, `_teammates/jobs.assignments` | Inspect one assignment or up to 50 recent assignments, starting at `offset`. |
| `_teammates/jobs.get`, `_teammates/jobs.events`, `_teammates/jobs.cancel` | Inspect a job, page its durable events or withdraw it at its current generation. |
| `_teammates/jobs.decide` | Resolve an outstanding one-time tool decision. A late answer or a cancelled job cannot authorize a tool. |
| `_teammates/jobs.handoff`, `_teammates/jobs.accept` | Offer and atomically transfer work to an allowed successor. |
| `_teammates/jobs.responsibility.*` | Manage and inspect plans, occurrences and feedback. |

Editors receive `_teammates/jobs.assignment_updated` after assignment completion, failure or
cancellation. Use its `run_id` and `thread_id` with `_teammates/jobs.get` to read the
answer. The notification itself contains no prompt or response text.

The [coordinator](src/coordinator.rs) derives the allowed path and recipients
from the selected profile. An assignment or selection that permits drafting
creates a child at the pinned version. The [store](../store/src/task.rs)
commits the fork, task and command receipt together. A peer answers on
the original checkout with no draft permission. A spawned agent gets a
separate identity and child Thread. Both use the same [dispatch path](../agent/src/agent.rs)
as the initial job. A `native` profile runs [`NativeAgent`](../agent/README.md#native-execution)
in process. A `stdio` profile opens a fresh ACP v2 session with the configured
executable.
Only a successful read of the assigned snapshot in an earlier turn of the
same run and generation can authorize a draft. The private owner verifies
the proposed change at human review and checks eligibility again before
integration.

The automation client reads a projection of the colocated database to stage
atomic forks and validate pinned text. These SQLite connections are read-only.
The job store writes job receipts and staged forks in its own transactions.
A submitted job ID is also its prompt key. Durable events record the
prepared prompt, accepted message and final outcome. For native work the
event channel also acknowledges each model request before inference and
each response before tools can run. Recovery marks unfinished jobs as
interrupted and never reissues their prompts.

## Migration and recovery

1. Stop the former writer. Reconcile pending editor receipts and prepared
   changes. Back up the stopped database and its WAL. Pause plans first
   if they should remain inactive during deployment.
2. Give every profile a `backend` object with `kind` set to `native` or
   `stdio`. Flat settings fail registry validation. Conversion changes the
   [profile revision](../agent/README.md#profile-revisions). Review and
   save affected responsibilities before reactivating them.
3. Start the workspace owner, then a single automation client. An exclusive
   lock prevents a second scheduler. [Schedule admission](src/schedule.rs)
   retains plan revisions, occurrence receipts, capacity and coalescing.
   Active plans may dispatch immediately.
4. Reuse the original editor journal. Repeating a command with its original
   issuer and operation ID returns its receipt. Changed parameters conflict.
   Fingerprints include the ACP job method. Drain queued work before an upgrade.
   Interrupted work requires a new explicit request.
5. Review eligible drafts with **Review Child Changes** or
   `:TeammatesReviewIntegration`. Old direct grants confer no authority on
   new assignments. Use [archive](../teammates/README.md#historical-sessions)
   for historical conversations. Start new conversations at the actual ACP
   endpoint.

Omitting `--socket` uses stdio for one private editor client. Omitting
`--workspace-socket` starts an exclusive in-process workspace provider for
an existing database. This mode is useful for offline jobs and tests.
For shared editing, keep both sockets configured.

## Verification

```sh
cargo build --workspace --locked
python3 tests/protocol.py -k automation
python3 tests/shared.py -k separate_automation
```

The first suite exercises both stdio and native profiles, keyed prompts,
cancellation, selection context, Memory, assignment replay and plan transfer.
The second requires Unix sockets and checks duplicate ownership, endpoint
separation and approved draft integration.
