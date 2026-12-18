> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

# Teammates

Teammates keeps the reasoning behind code in **threads**. Each thread pairs a
discussion with the code it refers to in a conflict-free replicated data type
(CRDT). People and agents can read what was proposed, why it changed, and
which questions remain open.

VS Code and Neovim are equal clients. In either editor, you can select code,
start a thread, reply, and keep working offline. Teammates merges edits and
submitted comments when you reconnect. The original quote and source version
stay with the thread as the code changes.

One Rust server owns workspace synchronization, Thread history and Memory.
Connect an ACP v2 client directly to a command agent or `teammates-rig` for
conversations. Use the [workspace provider](docs/acp-provider.md) on a separate
connection for source access, language evidence and reviewed changes.

**Upgrading an existing owner.** The default `teammates serve` ignores agent
configuration and never resumes jobs. Pause recurring plans and reconcile
pending proposals before switching. Existing users of editor assignments,
mentions, peer delegation or scheduling can explicitly run
[teammates-legacy](crates/legacy/README.md) until those workflows migrate.
Use [archive](crates/teammates/README.md#historical-sessions) to inspect
historical conversations without launching a job.

[Quick start](#quick-start) · [Editor commands](#editor-commands) ·
[Thread context](#thread-context-for-agents) · [Agent review](#agent-review) · [Offline recovery](#offline-recovery) ·
[Remote access](#remote-access) · [Development](#development)

> [!IMPORTANT]
> The private Unix socket gives the owner full access. WebSocket members
> can read only the sessions and threads shared with them. The owner can
> also allow replies to the selected threads.
> VS Code automatically shares open tracked text files in configured worktrees,
> including unsaved changes. Use a private socket and configure only repositories
> you intend to share.

## Quick start

This example uses the Teammates checkout itself as a test project. To work on
another repository, use its Git root for the server and both editors. Give
each project its own state directory. Keep the Teammates checkout for the plugin
and build artifacts.

### 1. Check prerequisites

| Component | Requirements |
| --- | --- |
| Server build | Git, rustup, the Rust toolchain pinned in `rust-toolchain.toml`, and a C build toolchain. SQLite is bundled. |
| VS Code client | VS Code 1.96 or later, built-in Git extension, a trusted workspace, Git and either util-linux `/usr/bin/flock` on Linux or `/usr/bin/python3` from the Xcode Command Line Tools on macOS |
| VSIX build | Node.js 24 and npm 11. The extension includes an `.nvmrc` and a lockfile. |
| Neovim client | Neovim with LuaJIT and libuv. CI covers 0.10.4 and 0.13.0. |
| Optional features | Native Tree-sitter grammars for semantic indexing and optional language servers for cross-file lookups. Separate ACP v2 agent endpoints. |

You can use either editor individually. The walkthrough uses both.

#### Comment authors

Both editors use the local server owner's GitHub login for new comments and
replies. To sign in with GitHub OAuth, install [GitHub CLI](https://cli.github.com/)
on the machine running Teammates and run `gh auth login --hostname github.com --web`
before starting the server or pressing F5. GitHub CLI handles the credentials.

At startup Teammates asks `gh` for the active GitHub.com login. If the CLI is
missing, signed out, or cannot reach GitHub in time, Teammates reads
`git config user.name` in the project root. This honors repository settings
before global settings. With neither name available, it uses `uid:<number>`.
Anyone who can read a thread can see its authors, including a Git full name.

Check **Teammates: Sync Status** in VS Code or run
`:lua print(require('teammates').status().username)` in Neovim. Restart the
owner after switching accounts. Existing comments retain their authors.
Remote replies show the verified GitHub login or the configured token member name.

### 2. Build and start the owner

From an existing Teammates checkout, run `just serve` to build and start the
persistent owner. It prints the private socket path and listens on
`http://127.0.0.1:8787`. Use `just serve 9000` to choose another port.
The database and socket live in `$TEAMMATES_STATE`, which defaults to
`~/.local/state/teammates/demo`. You can use the socket immediately. To accept
remote users, [enable GitHub sign-in](docs/guest-onboarding.md#register-the-app)
on the owner.

For a fresh checkout and manual socket-only startup, run these commands
from a directory where you want to keep the source checkout.

```sh
git clone https://github.com/hyeondg/rigged.git teammates
cd teammates
cargo build --locked
(cd extensions/vscode && npm ci && npm run package)
code --install-extension extensions/vscode/teammates-0.1.0.vsix

export TEAMMATES_STATE="$HOME/.local/state/teammates/demo"
install -d -m 700 "$TEAMMATES_STATE"
printf 'Project and plugin directory: %s\nSocket: %s\n' "$PWD" "$TEAMMATES_STATE/owner.sock"
./target/debug/teammates serve --root "$PWD" \
  --db "$TEAMMATES_STATE/state.sqlite3" \
  --socket "$TEAMMATES_STATE/owner.sock"
```

Keep this terminal running. Copy the two absolute paths it prints into the
editor configurations below. For an installed executable, run
`cargo install --path crates/teammates --locked` and use `teammates` in place of
`./target/debug/teammates`.

The server holds an exclusive database lock. Closing an editor leaves the server running. Stop the owner with Ctrl-C or
SIGTERM. To resume, start it with the same root, database, and socket.

### 3. Connect VS Code

Open **Preferences: Open User Settings (JSON)** on the workspace host.
Replace the example path with the absolute socket path from step 2.
To join another user's server, use [teammates.server](#remote-access) instead.

```json
{
  "teammates.socket": "/home/me/.local/state/teammates/demo/owner.sock"
}
```

Open the cloned Git root as a trusted folder and run **Developer: Reload Window**.
Open `README.md` and check **Teammates: Sync Status**. The setting applies to a
single workspace folder whose path is the repository root. For nested repositories,
linked worktrees, or a multi-root window, see [Worktree mapping](#worktree-mapping).

### 4. Connect Neovim

Load the checkout with your plugin manager or add it to `runtimepath` in
`init.lua`. For the demo, the plugin and project directories are the same.

```lua
local teammates = '/absolute/path/to/teammates'
vim.opt.runtimepath:prepend(teammates)
require('teammates').setup({
  root = teammates,
  socket = vim.fn.expand('~/.local/state/teammates/demo/owner.sock'),
  outbox_dir = vim.fn.stdpath('state') .. '/teammates/demo-nvim',
})
```

Restart Neovim, open the same `README.md` and run `:TeammatesAttach`. Attach
each additional source buffer you want to share. Give concurrently running
Neovim instances distinct outbox directories. Reuse the original outbox
when recovering a previous instance.

### 5. Verify the round trip

1. In VS Code, select a word inside a line. Right-click and choose
   **Teammates: Add Comment**. Enter a question in the inline composer and
   choose **Post**. Opening the composer alone creates no server thread.
2. Look for the marker in Neovim. Run `:TeammatesThreads`, copy the annotation
   ID, then run `:TeammatesReply <id> I can reproduce this.` The reply appears
   in the original VS Code thread.
3. Resolve the thread in VS Code. Run `:TeammatesReopen <id>` in Neovim.
   Edit the surrounding text in either editor and check the other buffer.
4. To test recovery without a running agent, stop the server. Edit a line
   and submit another comment. Restart the same owner and wait for the
   queued work to appear in both editors.

**Saving remains an editor action.** Synchronization changes editor buffers.
Teammates does not save, stage, or commit source files. Editor autosave can
still write them. Use separate checkouts if both editors may save at once.

## Editor commands

Agent commands, including assignment, session search, prompt submission
and scheduled work, require a compatibility owner advertising `agent_tasks`.
With the default owner, mentions remain discussion text. Both editors can
still review shared child edits. New conversations use the
[separate ACP endpoints](#separate-acp-v2-endpoints).


### VS Code

| Action | How to use it |
| --- | --- |
| Show Selection Context | Inspect the selected code, intersecting discussions and linked symbol regions in a JSON editor beside the source. |
| Ask About Selection | Enter a prompt for the captured range. The response opens beside the source and includes the session and run IDs. |
| Add Comment | Select one nonempty contiguous range in a tracked working-tree file and use the editor context menu. |
| Post | Submit the frozen selection and body, or reply to an existing thread. Draft keystrokes stay in VS Code until submission. |
| Resolve / Reopen | Change the discussion state. A reply the resolver had not seen can reopen the thread. |
| Rebind to Selection | Select the current target and confirm it from the thread. The original quote remains available. |
| Assign to ACP Agent | Request a reviewed task for the thread. |
| Teammates: Undo / Redo | Undo or redo this client's collaborative text edits in the active document. |
| Teammates: Sync Status | Inspect connection state, queue length, and the journal location. |
| Teammates: Accept Shared File | After reviewing a registration conflict, explicitly replace the buffer with the shared copy when no dependent requests would be lost. |

Git eligibility comes from the owning worktree's index. Clean tracked files,
dirty tracked files and staged additions qualify, including tracked files
that now match an ignore rule. Untracked files, unmerged entries, submodule
links, symlinks and historical or virtual views cannot start a new thread.
Open a submodule as its own repository to work on files inside it.

The selection comes from the **active editor's text**, including unsaved
changes. Teammates converts UTF-16 positions to half-open UTF-8 byte offsets
against the captured text. Shared text uses LF line endings, preserves the
final newline, and leaves Unicode normalization unchanged. Git metadata
records provenance. Switching editors after opening a composer does not
retarget the comment.

### Neovim

| Command | Purpose |
| --- | --- |
| `:TeammatesAttach` | Connect the current named source buffer. |
| `:TeammatesContextSelection` / `:10,15TeammatesContext` | Inspect the last characterwise visual selection or a line range. |
| `:TeammatesAskSelection [prompt]` / `:10,15TeammatesAsk [prompt]` | Ask about the selected code and discussions. |
| `:TeammatesCommentSelection [text]` | Use the last characterwise visual selection. Omit the text to open the prompt. |
| `:10,15TeammatesComment [text]` | Comment on lines 10 through 15. Without a range, use the current line. |
| `:TeammatesThreads` | Read discussions, replies, IDs, and attachment status. |
| `:TeammatesReply <id> [text]` | Reply to a thread. |
| `:TeammatesResolve <id>` / `:TeammatesReopen <id>` | Record a workflow decision. |
| `:10,15TeammatesRebind <id>` | Confirm the selected lines as the current target. |
| `:TeammatesUndo` / `:TeammatesRedo` | Apply selective collaborative undo or redo. |
| `:TeammatesSemanticStatus` | Inspect parser configuration and diagnostics. |
| `:TeammatesRecover` / `:TeammatesReconcile` | Inspect preserved versions, then submit an explicitly reviewed buffer when safe. |
| `:Teammates` | Open the activity pane. |

For connection and queue diagnostics, run

```vim
:lua print(vim.inspect(require('teammates').status().workspace))
```

Use the dedicated Teammates undo commands to preserve other clients' and agents'
edits. Ordinary editor undo publishes a new local change and can include
projected remote text. Selective history is bounded to 100 steps per
client/document scope and 128 scopes. A server restart or rollback recovery
can clear those stacks. Committed text history remains durable.

## Worktree mapping

Each server owns one workspace. Clients can use different absolute roots
and send logical paths relative to their own checkout. The server assigns
document identities and serializes first registration. If two initial
copies differ, review the conflict before continuing. Branch names, commit
hashes and remote URLs do not establish workspace identity.

For VS Code, use `teammates.roots` in user settings to give each absolute Git
root an explicit socket. Entries take precedence over `teammates.socket`.

```json
{
  "teammates.roots": {
    "/work/app": "/home/me/.local/state/teammates/app/owner.sock",
    "/work/lib": "/home/me/.local/state/teammates/lib/owner.sock"
  }
}
```

For Neovim, set `root` to the client checkout. Run setup again to change
projects. The first successful connection records the workspace and stream
identities. You can also set `workspace_id` in Neovim to pin initial enrollment.

## Thread context for agents

The [teammates-context skill](.agents/skills/teammates-context/SKILL.md) lets an agent read
discussions from a running shared owner. For example, ask “Why does the
server keep the original selection? Check the Teammates threads for
`crates/workspace/src/workspace.rs` and cite the discussion.”

For agents that discover project skills in `.agents/skills`, the skill is
already in this checkout. For another project, copy the entire
`teammates-context` directory into that project's skills directory. Set
`TEAMMATES_SOCKET` in the trusted caller’s environment to the private socket for that
project. Install `teammates` on PATH or set `TEAMMATES_BIN`. Keep the socket
and archive private and pass only selected evidence to untrusted agents. With Python 3.9+ you can also inspect the same JSON directly.

```sh
export TEAMMATES_SOCKET="$HOME/.local/state/teammates/demo/owner.sock"
python3 .agents/skills/teammates-context/scripts/context.py --path crates/workspace/src/workspace.rs
python3 .agents/skills/teammates-context/scripts/context.py --focus '<id-from-list>'
python3 .agents/skills/teammates-context/scripts/context.py --selection '<document-id>' 12 24
python3 .agents/skills/teammates-context/scripts/context.py --run '<run-id>' --db "$HOME/.local/state/teammates/demo/state.sqlite3" --root "$PWD"
```

Selections use UTF-8 byte offsets with an exclusive end. Pass `--version` to
inspect the same version as an earlier result. Follow `selection.next` with
`--page` and read a thread with `--thread ID --handle` followed by its page's
JSON `context`. Use `--run` to retrieve the evidence saved when a run started.

The helper only reads shared state. It needs no agent configuration or assignment.
Threads may include unsaved code and private comments. Only supply them to
a model authorized to see that workspace. Offline changes appear after sync.

## Actor permissions

The following permission and task examples apply to the
[compatibility owner](crates/legacy/README.md). New ACP clients use
[single-use source grants and checked review](docs/acp-provider.md).


Teammates recognizes two roles. Humans have full access on the private owner
connection. WebSocket guests remain limited to the resources shared with
them. Configured and spawned agents share the Agent role. A spawned agent
records its parent and receives a distinct UUID.

Set `tool_permissions` on an individual agent profile and
restart the owner. The following example allows ordinary source reads, asks
before reading private source files, blocks secrets, and asks before drafting.

```json
{
  "tool_permissions": {
    "default": "deny",
    "tools": {
      "read_file": {
        "always_allow": [{ "pattern": "^src/" }],
        "always_confirm": [{ "pattern": "^src/private/" }],
        "always_deny": [{ "pattern": "(^|/)secrets/" }]
      },
      "propose_edit": { "default": "confirm" }
    }
  }
}
```

Rules follow [Zed's tool permission model](https://zed.dev/docs/ai/tool-permissions).
The owner checks resource limits first, then matching `always_deny`,
`always_confirm` and `always_allow` rules in that order, followed by the
tool default and the actor default. An empty `tool_permissions` object asks
for confirmation. Regular expressions ignore case unless a rule sets
`"case_sensitive": true`.

| Tool | Input matched by rules |
| --- | --- |
| `read_file` | Pinned project-relative file path |
| `read_context` (alias `memory_for_file`) | Assigned file path, including when sending ACP history and workspace context |
| `propose_edit` (alias `propose_patch`) | Pinned project-relative file path |
| `message`, `spawn_agent` | Destination profile ID such as `reviewer` |

Coordination also requires a configured peer or subagent and an
available delegation budget. A fork receives a new UUID and a copy of its
parent's policy. Delegation and handoff enforce both profiles. A denial wins
over a confirmation, and either profile can require confirmation.

Neovim, VS Code and ACP clients can approve a [single invocation](docs/protocol.md#tool-confirmation).
Approval expires after 90 seconds. Approving a draft request leaves normal
review and direct-edit authorization in force.

Without `tool_permissions`, the following flags retain their original meaning
and default to false. With a policy, omitted flags defer to that policy.
An explicit false always disables the corresponding capability.

| Grant | Access for any ACP agent |
| --- | --- |
| `allow_read_file` | Read the captured buffer or pinned Thread file, including unsaved text. |
| `allow_read_context` | Receive permitted session history and context, query evidence for an assigned file, and accept annotation assignments. |
| `allow_drafts` | Submit one full replacement for review after a successful read. |

Context can contain source excerpts. Drafting also requires file access
and a successful read. A draft does not authorize a direct edit. Scheduling,
delegation and direct edits retain their separate grants and limits.

Use `agent.list` to inspect each ACP agent's effective role and grants.
The [ACP adapter](docs/protocol.md#acp-transport) reports the selected agent's
access on review requests and terminal session updates. The owner checks each callback
against the permissions in effect when the run began.

## Agent tasks

Every request to an agent uses [ACP v2](https://agentclientprotocol.com/protocol/v2/overview).
The owner resolves one profile, initializes a session and sends a prompt.
The same [ACP client](crates/agent/README.md) handles editor reviews, Thread
tasks, peer questions, delegated work, handoffs and scheduled runs.

Configure `~/.config/teammates/agents.json` on the owner or point
`TEAMMATES_ACP_CONFIG` at another file. Each entry selects an ACP endpoint.
A `command` speaks ACP over stdio. A model profile starts the embedded
[Rig ACP server](crates/agent/src/rig_agent.rs) over an in-memory stream.
Only that server calls the Chat Completions provider. Set the named key
in the owner's environment and restart the owner. Choose a trusted
executable and a provider authorized to see the assigned material.

```json
{
  "default": "review",
  "agents": {
    "review": {
      "name": "Code Reviewer",
      "base_url": "https://provider.example/v1",
      "model": "your-model",
      "api_key_env": "TEAMMATES_REVIEW_KEY",
      "instructions": "Explain the last edit and suggest a minimal correction.",
      "allow_read_file": true,
      "allow_read_context": true,
      "allow_drafts": true,
      "peers": ["reader"]
    },
    "reader": {
      "command": "/opt/agents/reviewer",
      "args": ["--stdio"],
      "allow_read_file": true,
      "allow_read_context": true
    }
  }
}
```

Use `agent.list` for selection and `actor.list` for coordination policy.
Both expose the same IDs. Use `run.start` with an editor capture or
[`agent.start`](docs/protocol.md#agent-tasks) with a Thread, version and file ID.
For example, `review` can ask `reader` a question when the request permits
delegation. Each recipient gets its own ACP session.

The optional `name` appears in both editors and defaults to the profile key.
Changing the display name preserves the UUID in `actor.id` and earlier attributions.
A delegated agent’s `parent_id` is the UUID of the actor that spawned it.
The orchestrator can give each subagent a name in `spawn_agent`. Each spawn
receives its own UUID, even when two subagents share a name.
A draft remains in SQLite until a person reviews it. Only a completed
default Thread run can be approved with `proposal.commit`. Both editors
can review a child draft through the integration workflow below.

**Upgrading an existing installation.** The owner still imports
`TEAMMATES_NATIVE_CONFIG` into the registry. To consolidate files, move each
old `profiles` entry into `agents` under its existing route (for example,
`native:review`), keep references to that route and unset the old variable.
An ID change creates a different actor. Duplicate IDs fail startup. The
[storage migration](crates/store/README.md) preserves pending task reviews.

Test both endpoints with `cargo build --locked` followed by
`python3 tests/protocol.py AgentTaskTests`. The fixture supplies a local
provider and a test credential.

### Coordinate a review

To let a reviewer consult other profiles, add `peers` and `subagents` to
its configuration. Each entry names a different configured Actor. For
example, the following fields refer to profiles named `reader` and `writer`.

```json
{
  "peers": ["reader", "writer"],
  "subagents": ["writer"]
}
```

In **Ask Teammate** or `:TeammatesAgentReview`, select **Coordinate**
to permit up to three additional runs. Check the listed recipients first.
The selected agents may receive the file, its path, evidence and questions.
The ordinary single-reviewer choice leaves delegation disabled.

A peer answers the same question with read-only access. A spawned agent receives
a narrower task in a child Thread forked at the selected version. Both the
coordinator and the recipient profile must permit drafts. In coordinated
editor reviews only spawned agents can draft. Use **Review Child Changes** or
`:TeammatesReviewIntegration` to inspect the results after the coordinator
finishes. Each draft requires separate human approval.

The [coordination protocol](docs/protocol.md#agent-coordination) also
supports explicit transfers of active work between configured profiles.

### Recurring responsibilities

Before enabling automatic reviews, choose a provider authorized to receive
the synchronized file and its edit history. Set `"allow_schedules": true`
on that agent profile and restart the owner. The default is off.

1. In a synchronized file on the default Thread, open **Manage Responsibilities**
   in VS Code or `:TeammatesResponsibilities` in Neovim.
2. Choose **New responsibility**, a provider, read-only access or child
   drafts, and a template. Save a manual check, a check after 30 seconds
   without a file change, a 24-hour interval or a Friday check at 09:00
   in your chosen time zone. Saving leaves the responsibility inactive.
3. Reopen the command and select **Run once** to evaluate a sample.
   Inspect the result and approve revised instructions if necessary.
   Select **Activate** separately to start an automatic rule.
4. Keep the owner running for timely checks. The editors may disconnect.
   Reopen the command to see the last result, any blocker or the next
   scheduled time. **Pause** cancels a running check and stops recurrence.
   Review each proposed patch with the child review workflow below.

After downtime, the owner combines missed checks into one run. It records
interrupted work and avoids resending the same provider request. A denied
automatic check blocks further dispatch. Resolve the cause, pause and
reactivate. If the provider profile changed, review and save a new
definition first. The [owner protocol](docs/protocol.md#recurring-responsibilities)
also supports custom prompts, intervals, weekly times and debounce windows.

### Review a child Thread

Open a synchronized file in the default Thread. Ask a teammate to
review it in a new child or select changes from an existing child. A second
editor connected to the same owner can perform the review.

| Step | VS Code command | Neovim command |
| --- | --- | --- |
| Start a child review | Ask Teammate | `:TeammatesAgentReview <prompt>` |
| Select a child edit or draft | Review Child Changes | `:TeammatesReviewIntegration` |
| Submit edited conflict text | Resolve Integration | `:TeammatesResolveIntegration` |
| Approve the verified diff | Approve Integration | `:TeammatesApproveIntegration` |
| Decline a draft | Reject Agent Draft | `:TeammatesRejectIntegration` |

The left pane shows the parent and the right pane shows the proposed result.
Resolve overlaps in the right pane, then inspect the newly verified diff.
Use the approval command from the right pane and confirm the action.
Verification checks a Loro snapshot round trip. Run project tests separately.
If either Thread advances, reopen the comparison. A rename follows the same
File ID, and a retired file or conflicting rename blocks integration.

[Integration](docs/protocol.md#reviewed-thread-integration) accepts one
existing file of up to 256 KiB per direct child. Approval updates the
shared parent and closes that child to further integrations. Both histories
remain readable. Other child files and discussions stay private. The owner
never writes the working tree during approval.

## Agent review

The [compatibility registry](#agent-tasks) serves annotation assignments and editor
sessions. Editing, discussion and context lookup work with an empty registry.
To register executable agents over stdio, follow these steps.

1. Install and authenticate each agent on the machine running the owner.
   Check that its ACP executable is available to the server process.
2. Create `~/.config/teammates/agents.json` on that machine, or set
   `TEAMMATES_ACP_CONFIG` to another configuration file. For example, if
   `codex-acp` and `claude-agent-acp` are installed, you could use

   ```json
   {
     "default": "reviewer",
     "agents": {
       "reviewer": {
         "name": "Code Reviewer",
         "command": "codex-acp",
         "allow_read_file": true,
         "allow_read_context": true
       },
       "editor": {
         "command": "claude-agent-acp",
         "allow_read_file": true,
         "allow_read_context": true,
         "allow_drafts": true
       }
     }
   }
   ```

3. Restart `teammates-legacy serve`. The F5 host and `just serve` run the workspace owner.
   Teammates resolves bare command names on the owner's PATH and relative
   paths such as `./bin/agent` from the configuration directory. Each
   argument is a separate string. IDs accept 1–64 ASCII letters, digits,
   underscores and hyphens. A single agent becomes the default. With several,
   set `default` or choose an ID for each request. The optional display
   `name` defaults to the ID. Changing the name preserves the UUID and
   existing assignments. Keep using the ID for mentions and permissions.

Use **Assign to ACP Agent** on a VS Code thread or **Teammates: Ask About
Selection**. Both offer a picker when multiple agents are available. In
Neovim, use `:TeammatesAgent` to pick an agent, `:TeammatesAgent reviewer` to select
one by ID or `agent_id = 'reviewer'` in setup. Agent execution requires a
private connection to the owner. WebSocket guests can discuss code.

In either shared editor, post `@reviewer Check the error handling` or mention
several registered IDs in one comment or reply. Each distinct ID queues one
review task. Rendering or replaying a thread never dispatches new work.
Use Neovim or an ACP client to review proposals.

```vim
:TeammatesAssign <annotation-id>
:TeammatesReview
:TeammatesApply
```

Wait for the proposal before reviewing. Use `:TeammatesReject` to decline.
Review, apply and reject also accept a proposal ID. Shared application
checks the document identity, version and preimage. Intervening text edits
can invalidate the proposal even if undo restored the same bytes.

| Command | Scope |
| --- | --- |
| `:TeammatesAssignDirect <id>` | Grant direct editing for the target document and agent, then assign work. |
| `:TeammatesRevoke <grant-id>` | Revoke a grant. The server checks authorization again at application. |
| `:TeammatesCancel` | Cancel the active run and fence delayed results. |
| `:TeammatesSessions` / `:TeammatesResume <session-id>` | Browse sessions or restore a recorded session for another turn. |
| `:TeammatesSearch <query>` | Search stored project events. |
| `:TeammatesAsk [prompt]` | Capture the current buffer for a separate, lease-checked proposal workflow. |

Direct grants expire after one hour by default. Confirm an inferred attachment
with a rebind before granting direct edits. Proposals affect one document.
Teammates opens a fresh ACP session per run and supplies the prompt. With context
access, the agent also receives session history and pinned context. Authorized
`_teammates/read_text_file` requests return the captured document, including
unsaved text. After a read, `_teammates/propose_edit` stages one proposal. Teammates
declines arbitrary permission requests initiated by an agent.
Only the owner can issue a tool confirmation. **Only register trusted commands.** The
process runs with the owner's OS permissions and environment in the project
directory. ACP checks do not sandbox it. Check where each agent sends data
before sharing private code or comments.

### Separate ACP v2 endpoints

An ACP client can connect directly to a workspace provider and a selected agent.
Launch each command on its own stdio connection. The shared owner stays running
in a separate process. Use a private state directory outside the checkout.

```sh
state="$HOME/.local/state/teammates/demo"
install -d -m 700 "$state"
teammates serve --workspace-only --root "$PWD" --db "$state/workspace.db" --socket "$state/owner.sock"
```

| Client connection | Command | First call after initialization |
| --- | --- | --- |
| Trusted editor | `teammates provider --socket "$state/owner.sock"` | `_teammates/workspace.attach` with a stable `client_instance_id` |
| Restricted tool callbacks | `teammates provider --delegated --socket "$state/owner.sock"` | `_teammates/workspace.attach` with a single-use source grant |
| Rig conversation | `teammates rig --agent-id reviewer --state "$state/reviewer.db"` | `session/new` or `session/resume` on the configured Rig profile |

The provider can also own a database exclusively with `provider --root "$PWD" --db "$state/workspace.db"`.
It requires no agent profile. Keep the agent session database separate. The
[extension reference](docs/acp-provider.md) describes grants, cancellation,
source receipts and review. Existing clients that launch agents through v1
still require the compatibility owner.

The trusted provider exposes [Memory, selection context, Tree-sitter and
LSP](docs/acp-provider.md#pinned-evidence) without opening an agent session.
Use the version returned by `workspace.subscribe` to read a consistent
checkout. Pass `--treesitter-config FILE` and `--lsp-config FILE` at owner
startup to enable language analysis. Both are optional.

### ACP sessions through the compatibility adapter

Configure an [Agent Client Protocol](https://agentclientprotocol.com/) client
to launch the adapter with the `teammates-legacy serve` socket and its local project root.

```sh
./target/debug/teammates-legacy acp --root "$PWD" \
  --socket "$HOME/.local/state/teammates/demo/owner.sock" --agent-id reviewer
```

Teammates uses the [agent-client-protocol Rust SDK](https://crates.io/crates/agent-client-protocol)
for ACP v2 over stdio. The editor and any registered command must support
version 2. Teammates enables the SDK’s `unstable_protocol_v2` feature while
the [specification is in preview](https://agentclientprotocol.com/protocol/v2/overview).
The private owner protocol retains its own version, `"v":1`.

Use `session/list` to find sessions, then `session/resume` with
`"replayFrom":{"type":"start"}` to replay history. A successful
`session/prompt` returns the inserted user message’s `messageId`.
Continue processing `session/update` and permission requests until the
session returns to `idle`. The final `state_update` carries `stopReason`.

Attach a registered document with `"_meta":{"teammates":{"document_id":"<document-id>"}}`.
Approval applies the proposal through the shared version checks. An external
attachment retains a draft for explicit application. See the
[adapter guide](crates/legacy/README.md) for linked files, cancellation and retries.
Teammates does not offer terminal execution or accept nonempty MCP server lists.

## Offline recovery

Both shared clients journal ordered edits and submitted requests locally.
A comment records the exact text, selected bytes, quote and the edit prefix
that produced it. On reconnect, the server reconstructs that authored
version and merges concurrent edits. The merged view can differ from the
text the commenter saw. Retrying the same operation recovers its receipt
without repeating the effect.

| Symptom | What to do |
| --- | --- |
| Offline or connection refused | Check the owner, absolute socket path, private parent directory and any SSH tunnel. For WebSocket, check the URL, GitHub device flow, TLS proxy and executable on PATH. Reconnect with the same journal. |
| Journal locked | Close the other writer. Use a separate outbox for another active Neovim instance. |
| Registration conflict | Preserve the local copy. Compare versions with `:TeammatesRecover` before `:TeammatesReconcile`, or use **Teammates: Accept Shared File** to choose the server copy. |
| Wrong workspace, changed checkout or unavailable history | Stop editing, preserve dirty buffers and journals, and restore the original checkout or database. A blocked request can hold up later work. |
| Ambiguous or deleted target | Inspect the original quote and explicitly rebind the intended span. Workflow status and attachment status are independent. |
| Storage failure | Preserve visible edits, repair storage and reopen the client. Check the queue before resubmitting anything. |
| Interrupted run or unknown proposal outcome | Review the stored session and receipts. An owner restart does not automatically repeat an agent request or apply an uncertain proposal. |

Before switching branches, let queues drain and preserve any dirty text.
Git and reload notifications can arrive late. Renames and ambiguous external
reloads can pause a binding. File deletion does not automatically retire
a document. See `document.retire` in the [protocol](docs/protocol.md).

### Browse Thread history

Run **Teammates: Show Thread History** in VS Code or
`:TeammatesThreadHistory` in Neovim. Select a recent Thread to inspect its
fork points and changes without switching checkouts. A connection bound to a
child opens that child directly. The preview shows the nearest 64 ancestors
and latest 64 changes. The [owner protocol](docs/protocol.md#thread-trees-and-worktrees)
pages through the complete history and can include delegated subagents.

The first open upgrades workspace schema 5 to 6. Back up the database first
if you need to reopen it with an older binary.

### Fork a Thread

A Thread contains the Workspace's registered files and discussions. Each
editor comment thread remains a discussion with its original ID and source
anchors. A child starts with a read-only prefix of the parent's history.
Edits in either Thread then advance independently.

1. Connect to the private owner and let pending edits synchronize.
2. Run **Teammates: Fork Synchronized Thread** in VS Code or
   `:TeammatesForkThread` in Neovim. Copy the child ID. The current editor stays
   on the parent. To fork an earlier version, use the
   [Thread protocol](docs/protocol.md#thread-trees-and-worktrees).
3. Open an editor on the child. In VS Code, set `teammates.threadIds` for the
   absolute Git root and reload the window. In Neovim, supply `thread_id`
   alongside `socket` in `setup`. For example, replace the sample ID below
   with the one returned by the owner.

```json
{
  "teammates.socket": "/private/teammates/owner.sock",
  "teammates.threadIds": {
    "/projects/demo": "54bbf747-f522-4d6a-b7c0-b91cc2055d4b"
  }
}
```

```lua
require('teammates').setup({
  root = '/projects/demo',
  socket = '/private/teammates/owner.sock',
  thread_id = '54bbf747-f522-4d6a-b7c0-b91cc2055d4b',
})
```

Remove the binding and reconnect to return to the default Thread. Each
Thread has its own journal. Reopen the original binding to deliver queued
edits. Forking creates a logical Worktree in the owner. It leaves files on
disk unchanged. Saving a buffer still writes to the editor's open path.
Use separate directories if both branches need writable checkouts.

Child Threads support text edits, positional discussions, undo and history.
Agent execution, LSP context and guest access remain on the default Thread.
There is no automatic integration of child edits into the parent.

### Look up a file in Memory

Use the owner's [Thread Memory API](docs/protocol.md#thread-memory) to
trace an edit across a rename or fork. The lookup runs locally without a
model or embedding service.

- `memory.for_file` finds the Thread and evidence for a File ID or a
  current or earlier path. If another file reused the path, inspect the
  distinct File IDs before choosing one.
- `memory.for_thread` lists file associations at a published version.
- `memory.related` searches names, source text and Discussions. Configured
  Tree-sitter queries add definitions and possible references. Each
  citation carries the version and path needed to reopen its source.

Queries stay on the active Thread unless an unbound owner explicitly
selects additional versions. Use `teammates archive search` for older session text.

### Data and upgrades

[master.sql](migrations/master.sql) contains the current SQLite schema. Use it
only on an empty database with FTS5 enabled. The first owner startup creates
the workspace identity and initial Thread. Existing databases follow the
[upgrade path](crates/store/README.md#opening-a-database).

Regenerate the file with `just schema` and commit it with every migration.
Run `just schema-check` to verify the snapshot locally. CI runs the same
check in the Rust test suite.

- The owner stores full Loro history, annotations, captured source, prompts,
  task records, proposal receipts and search data in SQLite. Protect the
  database and editor journals as you would the source repository.
- VS Code stores journals by root, endpoint and Thread. Neovim preserves
  `shared-v2.journal` for the default Thread and adds a separate file per
  child. Preserve older pending JSON files for standalone recovery.
- **Only pre-rename databases require a fresh database and new editor journals.**
  The server stores documents under the `teammates` namespace. Databases
  and replication packets created before the rename are incompatible,
  including those that already use UUID keys. Reconfigure the editors with
  the `teammates` settings and set the corresponding `TEAMMATES_*` variables.
  Stop the owner and back up the database, SQLite WAL files and journals
  together. Keep the previous binary to read earlier history and export work.
  There is no in-place conversion. Update all clients and use the full ID returned
  by `thread.fork` when configuring a child Thread.

## Remote access

Follow the [GitHub guest onboarding tutorial](docs/guest-onboarding.md) to
register the app, connect either editor, share a first thread and
[troubleshoot sign-in](docs/guest-onboarding.md#troubleshooting).

In VS Code, click **Teammates** in the Activity Bar or run **Teammates: Configure
Connection**. Enter the server URL and choose **Sign in with GitHub**.
The sidebar shows the device code, connection status and signed-in account.
Hosts can expand **Host a server** to prepare a `just serve` command.

### Host with GitHub sign-in

Register a [GitHub OAuth App](https://github.com/settings/applications/new)
once for the server. For **Authorization callback URL**, enter
`http://127.0.0.1:8787/` locally or your HTTPS origin, such as
`https://teammates.example.org/`. Check **Enable Device Flow**. Teammates polls
GitHub and needs no callback handler or client secret. Start the owner
with the public **Client ID**.

```sh
export TEAMMATES_GITHUB_CLIENT_ID="YOUR_CLIENT_ID"
just serve
```

Share the HTTPS origin of your [TLS proxy](docs/shared-server.md#start-the-owner)
or use `http://127.0.0.1:8787` locally. New users start with an empty list.
After a guest signs in, run these commands on the owner in another terminal.
Substitute the numeric GitHub ID from the list and a thread ID from
`:TeammatesThreads`.

```sh
just access list
just access grant 12345 --thread THREAD_ID --reply
```

Changes take effect immediately. [Manage grants and revoke access](docs/shared-server.md#github-sign-in).

### Join with a server address

Install the current `teammates` executable on the editor host. Open **Teammates:
Shared Discussions** in VS Code and enter the server URL, or configure the
URL below. Run `:TeammatesShared` in Neovim. Choose **Open GitHub**, enter the
displayed code and check the app before authorizing. Open the discussions
again after the owner grants access. No member file or shared token is
needed. If `TEAMMATES_TOKEN` is set, choose **GitHub OAuth** in the VS Code
sidebar or unset the variable before starting the editor.

In VS Code user settings, replace `teammates.socket` with

```json
{
  "teammates.server": "https://teammates.example.org"
}
```

In Neovim, use the corresponding setup with your local checkout.

```lua
require('teammates').setup({
  root = '/work/app',
  server = 'https://teammates.example.org',
})
```

Run **Teammates: Shared Discussions** in VS Code or `:TeammatesShared` in Neovim.
Pick a session to read its prompts and answers, or a thread to see the
original code quote and discussion. If the owner permits replies, you can
respond from either editor. Run the command again to refresh.

Both editors use `teammates connect` to open `wss://teammates.example.org/rpc`.
For testing on the server machine, use `http://127.0.0.1:8787`. This view
requires a live connection. It never syncs your local files. Document
editing, offline queues and agent operations remain on the owner socket.

### Forward the owner socket with SSH

Use OpenSSH stream-local forwarding to reach the same private socket on a
remote Linux host. Verify the host key and keep both socket directories
private. Replace the host and server path with your own.

```sh
install -d -m 700 "$HOME/.local/state/teammates/forward"
ssh -N -o ExitOnForwardFailure=yes -o ServerAliveInterval=20 \
  -L "$HOME/.local/state/teammates/forward/demo.sock:/home/me/.local/state/teammates/demo/owner.sock" \
  me@server
```

Configure the client with the absolute path of the local `forward/demo.sock`.
Keep the tunnel running. SSH provides encryption and authenticates the
server account. Teammates checks Unix peer credentials on its socket. All
connections under that account have the same workspace permissions,
including grants and cancellation. Use separate accounts and databases
for separate trust domains. See the [operations guide](docs/shared-server.md).

## Tree-sitter semantic indexing

Positional comments work without any parser. To follow declarations and
fragments, install trusted native grammars on the **server host**. Pass
`--treesitter-config /absolute/path/treesitter.json` to `teammates serve`
when starting the owner. The server chooses the effective interpretation.
Client language hints cannot overwrite the shared binding.

```json
{
  "schema_version": 1,
  "languages": [
    {
      "name": "c",
      "parser": "/absolute/path/to/parser/c.so",
      "extensions": ["c", "h"],
      "query_path": "queries/c.scm"
    }
  ],
  "documents": { "src/generated.inc": "c" }
}
```

For example, `queries/c.scm` can identify a simple C function declaration.

```scheme
(function_definition
  declarator: (function_declarator
    declarator: (identifier) @name)
  body: (compound_statement) @body) @definition.function

(call_expression function: (identifier) @name) @reference.call
```

The optional call capture lets `context.selection` find same-file declaration
candidates, their source and their discussions. See the
[selection context API](docs/protocol.md#selection-context) for details.

Parser and query paths resolve relative to the manifest. An inline `query`
can replace `query_path`. The default exported symbol is `tree_sitter_<name>`.
Use `symbol` to override it. Restart after changing a parser or query.
Fingerprints preserve the interpretation used for earlier evidence.
Incompatible comparisons may remain pending. Use `:TeammatesSemanticStatus`
to inspect diagnostics and `:TeammatesRebind` to confirm a target.

## Cross-file selection context

When you select a call, Teammates can ask a language server for its definition
and return the code and discussions at that location. Register both documents
with the workspace first. Both editors, ACP, the skill and agent runs use
the private owner's `context.selection` API. A selection pins discussion
and symbol context. An agent with both read grants can read the complete
captured buffer and search registered documents at that version. The original
proposal review and direct grant rules still apply.

To opt in, save a local manifest such as `$TEAMMATES_STATE/lsp.json`. Replace
the example command with the absolute path to your language server.

```json
{
  "schema_version": 1,
  "servers": [
    {
      "language_id": "rust",
      "extensions": ["rs"],
      "command": "/usr/local/bin/rust-analyzer",
      "args": [],
      "timeout_ms": 5000,
      "references": false
    }
  ]
}
```

Add `--lsp-config "$TEAMMATES_STATE/lsp.json"` to the owner's `teammates serve`
command and restart it. Both `provider --db` and `acp --db` accept this
flag when they start their own owner. Use a trusted executable and project.
The server runs with the owner's permissions in the project directory,
receives matching registered source buffers and may load project code.
RPC clients cannot supply commands.

The first depth-one selection or enabled LSP lookup starts the server. Each extension belongs to
one server. Arguments default to an empty list, the timeout defaults to
1,500 ms and references are off by default. Tree-sitter captures can supply
multiple lookup positions. Without captures, Teammates uses the selection start.
See [selection context](docs/protocol.md#selection-context) for result fields,
limits and fallback behavior.

## How synchronization works

```mermaid
flowchart LR
    V[VS Code and journal] <--> S[Rust workspace owner]
    N[Neovim and journal] <--> S
    A[ACP client] <--> B[Workspace provider]
    B <--> S
    S <--> D[(SQLite)]
    S --> P[Tree-sitter]
    A <--> R[ACP agent]
```

Each [Document](crates/workspace/src/document.rs) has a UUID and an immutable
Zed buffer snapshot. Its Rope uses GPUI SumTree to index UTF-8 bytes, lines
and UTF-16 positions. Optional Tree-sitter and LSP providers read the same
snapshot. Editing works without either provider.

The [CRDT layer](crates/workspace/src/crdt.rs) applies validated edits to
one text container per document in the project’s [LoroDoc](https://loro.dev/).
Loro owns replication, selective undo and persistent annotation anchors.
The owner checks that Zed and Loro produce identical text before publishing
a change. Clients keep editor mirrors and submit edits against retained versions.

The [vendored Zed code](vendor/zed/README.md) includes the GPL-3.0-or-later
`text`, `rope` and `clock` crates. See the linked provenance and license files
for the pinned revision and local changes.

SQLite transactions record workspace changes and receipts before publishing
them. Triggers include task, permission, proposal and session changes from
other SQLite connections. A subscription gives the client a snapshot
version and event cursor. Each client tracks received events separately
from changes already projected into its editor. Slow clients can reconnect
and catch up without blocking other writers.

The initial limits are **1 MiB per document**, **64 KiB per quotation or
body**, **2 MiB of pinned run context** and **8 MiB per JSONL frame**.
Full-history checkpoints and synchronous journal writes can be expensive
for large projects or long offline queues. Neovim's filtered thread list
must fit a frame. VS Code can page through annotation IDs. See the
[protocol reference](docs/protocol.md) for request fields and retry rules.

## Standalone compatibility

For a private Neovim sidecar with the original agent commands, install the compatibility executable and omit both `socket` and `server`.

```sh
cargo install --path crates/legacy --locked
```

```lua
require('teammates').setup({
  binary = 'teammates-legacy',
  agent_id = 'reviewer',
})
```

With the plugin on `runtimepath`, try `:TeammatesAsk Prepare an example` in
a scratch project with an existing named file, then `:TeammatesReview`.
If the agent proposes a change, inspect it before applying. Save through
Neovim when ready.

Standalone Neovim starts its child on demand. The default database is
`stdpath('state')/teammates/<project-root-hash>.sqlite3`. Override `root`,
`db` or `binary` as needed. Local Tree-sitter discovery reads Neovim's
runtime parsers and `teammates.scm` or `tags.scm` queries. Set
`treesitter = false` to disable discovery or supply
`treesitter = { config = '/absolute/treesitter.json' }`.

Standalone replicas can exchange full-history packets with
`:TeammatesSyncExport` and `:TeammatesSyncImport`. Bootstrap a new replica by
importing before attaching buffers and give each replica a separate database.
These commands are disabled on the shared socket. For standalone ACP use
`teammates-legacy acp --db /absolute/state.sqlite3 --root /absolute/project`.
Never start a second owner on a running server's database.

## Development

The [Cargo workspace](Cargo.toml) builds `teammates` and `teammates-rig` by
default. Run `cargo run -p teammates --locked -- --help` for owner commands.
Use `--workspace` to include the compatibility executable in checks and tests.
For a focused test, run `cargo test --locked -p workspace` or
`cargo test --locked -p teammates-legacy --test rig_acp`. See the
[crate guide](#repository-guide) for dependency boundaries.

Run the following checks from the repository root with
[nightly rustfmt](FORMAT.md) installed. Tests launch local ACP fixtures.
Set `TEAMMATES_TEST_PARSER_ROOT` to a directory containing
`c.so` to require the additional C-parser regression.

```sh
cargo +nightly fmt --all -- --check
./script/clippy
cargo test --workspace --locked
cargo build --locked --workspace
export TEAMMATES_BIN="$PWD/target/debug/teammates"
python3 tests/protocol.py
python3 tests/workspace.py
python3 tests/acp.py
python3 tests/treesitter.py
python3 tests/shared.py
nvim --headless -u NONE -l tests/neovim.lua
nvim --headless -u NONE -l tests/neovim_integration.lua
nvim --headless -u NONE -l tests/neovim_workspace.lua
nvim --headless -u NONE -l tests/neovim_treesitter.lua
nvim --headless -u NONE -l tests/neovim_offline.lua
```

To check an upgrade, build the earlier revision separately and run
`python3 tests/upgrade.py /path/to/old/teammates`. The test creates a temporary
database, checks that v2 rejects v1 state and verifies the original owner can reopen it.

### Debug the VS Code extension

Open the Teammates repository root in VS Code. With Rust, Node.js 24, npm and
`just` on your PATH, press **F5** and choose **Debug Teammates Extension**.
The first build installs missing extension dependencies. Trust the development
workspace if prompted. In the new Extension Development Host window, the
Teammates sidebar opens automatically. Wait for **Local debug server** to show
**Connected**. GitHub sign-in is only for separate shared discussions.
Set breakpoints in `extensions/vscode/src` and open a tracked file in the
new window. To reopen the sidebar, run **Teammates: Configure Connection**.

The development host opens this checkout with a private Unix socket,
a temporary database and an offline journal. **Stopping the host discards
its threads and queued changes.** Files you save
in the editor still change the checkout. Your usual server and VS Code
settings stay separate.

| Command | Purpose |
| --- | --- |
| `just debug-build` | Build the Rust server and extension without opening VS Code. |
| `just debug` | Open the same development workspace using the `code` CLI, without attaching the debugger. |
| `just debug-nvim [file]` | Open Neovim 0.10+ on the running F5 or `just debug` server. Defaults to `README.md`. |
| `just debug-server` | Run a separate temporary owner and print its socket path. Stop it with Ctrl+C or by closing stdin. |

To test both editors, open `justfile` in the connected development host and run
`just debug-nvim justfile` in a terminal in the same checkout. Neovim loads
the local plugin with a clean configuration and attaches the file. Post a
comment in VS Code, then run `:TeammatesThreads` and `:TeammatesReply <id> hello` in
Neovim. Use `:TeammatesAttach` for additional files.

Quitting Neovim leaves the server running. After restarting F5, rerun
`just debug-nvim` to join the new session. For persistent work, follow the
[quick start](#quick-start).

### Extension and cross-editor tests

Run `just host` from the repository root with a graphical display, Node.js 24
and Neovim on your PATH. On macOS, install the Xcode Command Line Tools
with `xcode-select --install` if `/usr/bin/python3` is unavailable. The
extension uses Python's `fcntl.flock` to hold the journal lock on macOS.

To run the individual extension steps on headless Linux, use the following
commands.

```sh
cd extensions/vscode
npm ci
npm run typecheck
npm test
npm run package
VSCODE_VERSION=1.96.0 xvfb-run -a npm run host
VSCODE_VERSION=stable xvfb-run -a npm run host
```

With a graphical display, omit `xvfb-run -a`. Set `CODE_BIN` to use an
installed VS Code executable. The host suite launches a real extension host,
headless Neovim and one server. It exercises composition across editor views,
offline replay, concurrent edits, replies, status changes, relocation and an
ACP assignment. The [CI workflow](.github/workflows/ci.yml) pairs the
minimum VS Code version with Neovim 0.10.4 and stable VS Code with Neovim
0.13.0.

### Repository guide

Teammates follows the layout of [Zed’s Cargo workspace](https://github.com/zed-industries/zed/blob/1cab1cb9ebe027150c744a112051e60916659a4b/Cargo.toml).
The [root manifest](Cargo.toml) lists members, dependency versions and the
release profile. Each member inherits package metadata and declares its
direct dependencies. Library roots use `crates/<name>/src/<name>.rs`.
The [CLI](crates/teammates/src/main.rs) and [public library](crates/teammates/src/teammates.rs)
share the `teammates` package. Existing imports such as `teammates::workspace::Workspace`
continue to work through re-exports.

Each crate name links to its guide. The dependency column lists regular
dependencies among members of the root workspace.

| Crate | Responsibility | Direct workspace dependencies |
| --- | --- | --- |
| [`teammates`](crates/teammates/README.md) | CLI, access commands and public Rust API | `acp`, `protocol`, `semantic`, `service`, `store`, `workspace` |
| [`service`](crates/service/README.md) | Serialized owner, [connections](crates/service/src/shared.rs), LSP and versioned evidence | `coordinates`, `protocol`, `semantic`, `store`, `workspace` |
| [`workspace`](crates/workspace/README.md) | [Documents](crates/workspace/src/document.rs), [replication](crates/workspace/src/crdt.rs), [Thread trees, Deltas and history queries](crates/workspace/src/thread.rs), Memory and [reviewed integration](crates/workspace/src/integration.rs) | `coordinates`, `protocol`, `semantic`, `store` |
| [`store`](crates/store/README.md) | SQLite sessions, [task receipts](crates/store/src/task.rs), schedules and atomic fork persistence | `protocol` |
| [`agent`](crates/agent/README.md) | ACP client, [agent registry](crates/agent/src/registry.rs) and snapshot-scoped tools | `acp`, `protocol` |
| [`acp`](crates/acp/README.md) | ACP v2 workspace extension endpoint | `protocol` |
| [`teammates-legacy`](crates/legacy/README.md) | Opt-in v1 job owner and session adapter | `acp`, `agent`, `assignment`, `coordinates`, `protocol`, `semantic`, `service`, `store`, `teammates`, `workspace` |
| [`assignment`](crates/assignment/README.md) | Local execution grants, assignments and commit journal | `protocol` |
| [`semantic`](crates/semantic/README.md) | Tree-sitter [registry](crates/semantic/src/registry.rs), symbol indexing and parser cache | `coordinates` |
| [`coordinates`](crates/coordinates/README.md) | UTF-8 ranges, Loro anchors, rope edits, LSP positions and Tree-sitter coordinates | None |
| [`protocol`](crates/protocol/README.md) | Shared [actor identity](crates/protocol/src/actor.rs), wire types, limits, responses and notifications | None |

The workspace prepares a branch at a retained version. The store persists
its [staged fork](crates/store/src/fork.rs) in the same transaction as the
dependent Run. The compatibility executable starts an [ACP session](crates/agent/src/agent.rs)
after commit. This keeps the store independent of the CRDT and model clients.
All members share the root [lockfile](Cargo.lock), [migrations](migrations/)
and `target/` directory.

The [VS Code extension](extensions/vscode/) and [Neovim plugin](lua/teammates/)
use the same server. See the [Neovim help](doc/teammates.txt) for commands.
Rust integration tests cover
[coordinate conversions](crates/coordinates/tests/) and
[the application crate](crates/teammates/tests/).
The root [tests](tests/) exercise server processes, migrations and editor
interoperability. The [Teammates plan](docs/design/teammates.md#delivery-plan)
tracks the coordination and scheduling milestones.

For further reading, see the [workspace design](docs/design/replicated-workspace.md),
[selection context design and API](docs/design/selection-context.md),
[editor implementation plan](docs/design/vscode-client.md) and
[operational guide](docs/shared-server.md).
