# Running a shared Teammates workspace

## Build and start

Use Linux or macOS with a local filesystem that supports advisory locks, Git and a
C compiler. Rustup reads the pinned toolchain from `rust-toolchain.toml`. Build the VSIX with
Node 24 and npm 11. The extension runs in the workspace extension host
and uses Git there. The journal lock uses util-linux `/usr/bin/flock` on
Linux and `/usr/bin/python3` from the Xcode Command Line Tools on macOS.
Neovim uses LuaJIT, libuv and the system flock call. Start in the Teammates
source checkout.

```sh
cargo build --locked
(cd extensions/vscode && npm ci && npm run typecheck && npm test && npm run package)
code --install-extension extensions/vscode/teammates-0.1.0.vsix

export TEAMMATES_STATE="$HOME/.local/state/teammates/demo"
install -d -m 700 "$TEAMMATES_STATE"
target/debug/teammates serve --root /absolute/server/checkout \
  --db "$TEAMMATES_STATE/state.sqlite3" --socket "$TEAMMATES_STATE/owner.sock"
```

The last command stays in the foreground. Stop the owner with Ctrl-C or
SIGTERM. Each owner handles one workspace. Start it once, independently
of either editor. The database lock rejects a competing owner. Restart with
the same database, root and endpoint. Keep the socket path short enough for
Unix-domain sockets. Use a separate private directory for every owner.

All processes authenticated as the owner's effective UID have full access to
that workspace, including private sessions, agent actions, grants and review.
The server checks the kernel peer credential. Treat the endpoint like access
to that account. For separate trust domains use different accounts and
databases. The editor client ID only selects the retry and undo scope.
The socket API denies native packet import/export and service record writes.
Only an operator on the host can select parser libraries and queries at startup.
Use `--treesitter-config /absolute/server/manifest.json` on **serve**. See
[the manifest examples](../README.md#tree-sitter-semantic-indexing).
Without a manifest, comments remain positional.

## WebSocket access

Members can read only the sessions and threads listed under their name.
Shared sessions include their title, prompts and answers. Shared threads
include their original file path, source version, quote, comments and replies.
Sharing includes future messages on those items until you revoke access.
Check the content for sensitive information before sharing. Remote users
cannot open documents, change source code, run agents or manage grants.

### GitHub sign-in

For a complete walkthrough, see [GitHub guest onboarding](guest-onboarding.md).

1. The host registers a dedicated [GitHub OAuth App](https://github.com/settings/applications/new).
   For **Homepage URL** and **Authorization callback URL**, use
   `http://127.0.0.1:8787/` locally or your public HTTPS origin, such as
   `https://teammates.example.org/`. Check **Enable Device Flow**.
   The device flow uses neither a callback handler nor a client secret.
2. Set `TEAMMATES_GITHUB_CLIENT_ID` to the app's public client ID in the owner
   environment and run `just serve`. For a different checkout use the
   `teammates serve` command below with `--listen` and omit `--members`.
   The owner needs outbound HTTPS access to github.com and api.github.com.
3. Share the trusted server origin. Guests run **Teammates: Shared Discussions**
   or `:TeammatesShared` and enter their code at
   [github.com/login/device](https://github.com/login/device). Only enter a
   code from a connection you started. Check the app name and permissions.
   The app requests no extra scopes. The owner uses the GitHub access token
   to fetch the account and discards it. Sign-in is bound to the connection
   for up to eight hours. Reconnect to sign in again.
4. Review the login and numeric ID with `just access list`. Verify that ID
   belongs to the intended person before sharing. A null access entry means
   no items are shared. Use the same `TEAMMATES_STATE` as the running owner.

```sh
just access list
just access grant 12345 --thread THREAD_ID --session SESSION_ID --reply
just access revoke 12345
```

Use the actual IDs from `:TeammatesThreads` and `:TeammatesSessions`. Each grant
replaces the account's entire selection. Repeat `--thread` or `--session`
for additional items. Omit `--reply` for read-only access. Revocation
clears all grants immediately. Rerun the editor command to refresh the list.
The owner stores the last verified login and grants by numeric GitHub ID in
local SQLite. Restarting the server preserves grants. No `members.json` is
needed. The equivalent installed command is
`teammates access --socket "$TEAMMATES_STATE/owner.sock" list`.

### Issue credentials

Legacy bearer tokens can coexist with GitHub sign-in. Skip this section
when using only GitHub accounts.

Choose existing IDs from the owner's `:TeammatesSessions` and `:TeammatesThreads`
lists. The [context helper](../README.md#thread-context-for-agents) can
also list thread IDs. Keep the member file in the private state directory.
Replace the two IDs below with the items to share. Use an empty array for
a category you want to leave out. Each member needs at least one item.

```sh
umask 077
python3 - "$TEAMMATES_STATE/members.json" <<'PYTHON'
import hashlib, json, secrets, sys
members = {
    "alice": {"sessions": ["SESSION_ID"], "threads": ["THREAD_ID"], "reply": True},
    "bob": {"threads": ["THREAD_ID"]},
}
with open(sys.argv[1], "x") as out:
    for name, access in members.items():
        token = secrets.token_hex(32)
        access["token_sha256"] = hashlib.sha256(token.encode()).hexdigest()
        print(name, token)
    json.dump(members, out)
PYTHON
```

Deliver each printed token privately to its recipient. Only digests are
saved. By default access is read-only. Setting `reply` to true lets that
member reply to their listed threads. Replies do not trigger agents.

Member names use 1–48 ASCII letters, digits, dots, underscores or hyphens.
Use a stable name per person. To revoke access, remove the name and
restart the owner. To rotate a token, replace its digest and restart.

### Start the owner

Stop any previous process owning this database. From the Teammates repository,
run `just serve` for port 8787 or `just serve 9000` for a custom port.
Both commands use the current checkout as the root and the state directory
from the build instructions above. Set `TEAMMATES_STATE` to use another private
directory. The owner reads an optional `members.json` there on startup.
Without a GitHub client ID or legacy members, WebSocket connections
receive HTTP 401. The local socket remains available.

For a different project root, use the command below. Include the final
`--members` option only when using legacy tokens. The Unix
socket remains available and the WebSocket listener only accepts loopback
connections.

```sh
target/debug/teammates serve --root /absolute/server/checkout \
  --db "$TEAMMATES_STATE/state.sqlite3" --socket "$TEAMMATES_STATE/owner.sock" \
  --listen 127.0.0.1:8787 --members "$TEAMMATES_STATE/members.json"
```

For other machines, terminate TLS on the same host and proxy the WebSocket
upgrade and Authorization header. A Caddyfile for a public DNS name with
a trusted certificate can be as short as

```caddyfile
teammates.example.org {
    reverse_proxy /rpc 127.0.0.1:8787
}
```

Keep Authorization headers out of logs. Use `https://teammates.example.org`
in the editors. For a local test, `http://127.0.0.1:8787` works directly.
Plain HTTP to remote hosts is rejected.

### Connect each editor

Install `teammates` with `cargo install --path crates/teammates --locked` on each editor host.
For GitHub sign-in, leave `TEAMMATES_TOKEN` unset and enter the server URL.
To use a legacy token instead, read it into the environment in Bash before
launching a fresh editor process. An existing token takes precedence.

```sh
read -rs -p 'Teammates token: ' TEAMMATES_TOKEN
export TEAMMATES_TOKEN
```

Use the [editor examples](../README.md#remote-access). Configure only
a trusted server origin. Run **Teammates: Shared Discussions** or
`:TeammatesShared` to choose an item and again to refresh. A reply requires
an active connection. Check the thread before retrying a lost response.

## Forward the owner socket

Forward a private socket with OpenSSH using the server
owner account. On the client host choose a private directory and run

```sh
install -d -m 700 "$HOME/.local/state/teammates/forward"
ssh -N -o ExitOnForwardFailure=yes -o ServerAliveInterval=20 \
  -L "$HOME/.local/state/teammates/forward/demo.sock:/home/me/.local/state/teammates/demo/owner.sock" me@server
```

Verify the SSH host key and restrict access to both sockets. The SSH server
must allow stream-local forwarding. Point the editor at the local forwarded
socket. SSH supplies authentication and encryption. This mode needs no WebSocket listener. Keep SSH running or restart the tunnel at
the same path. A stale forwarding socket may require cleanup after checking
that the old SSH process has stopped.

## Connect editors

Configure VS Code **user settings**, then reload the window. Open a trusted
Git root. For a single repository opened as the workspace folder, set

```json
{"teammates.socket": "/home/me/.local/state/teammates/demo/owner.sock"}
```

For multiple repositories or linked worktrees use the owning root as the
key. Map each root deliberately. Open tracked text documents, including
unsaved contents, are automatically shared with the mapped server.

```json
{
  "teammates.roots": {
    "/work/app": "/home/me/.local/state/teammates/demo/owner.sock",
    "/work/lib": "/home/me/.local/state/teammates/lib/owner.sock"
  }
}
```

For Neovim 0.10.4 or newer, put this checkout on the runtime path with
your plugin manager or add it before setup. Use a separate outbox directory
per concurrently open Neovim instance. Reuse that directory for recovery.

```lua
vim.opt.runtimepath:prepend('/absolute/path/to/teammates')
require('teammates').setup({
  socket = '/home/me/.local/state/teammates/demo/owner.sock',
  root = '/work/app',
  outbox_dir = vim.fn.stdpath('state') .. '/teammates/demo-nvim',
})
```

Open the file in Neovim and run `:TeammatesAttach`. Each attached buffer
subscribes automatically. A matching first seed avoids a registration
conflict. The root on each client may differ from the server root. The
first successful connection pins the workspace and stream in the journal.
Neovim also accepts `workspace_id` for first enrollment. Branch names, paths
and Git remotes do not identify the collaboration workspace.

1. Select a nonempty substring of a tracked working file in VS Code. Use
   **Teammates: Add Comment** and Post in the inline thread. You may continue
   editing while composing. The selected evidence stays frozen. Submission
   starts durable delivery. Native draft keystrokes are outside the journal.
2. Check the Neovim marker and `:TeammatesThreads`. Use
   `:TeammatesReply <annotation-id> message`, `:TeammatesResolve <annotation-id>`
   and `:TeammatesReopen <annotation-id>`. Use `:TeammatesCommentSelection` after
   a characterwise visual selection or `:TeammatesComment` for lines. Explicit
   rebinding is available in both clients.
3. Disconnect one endpoint, edit and submit comments, then restore it.
   **Teammates: Sync Status** and `:lua print(vim.inspect(require('teammates').status()))`
   show delivery state. Use Teammates Undo and Redo for selective history.
   Native editor undo can publish a new local edit.
4. To assign work, [configure ACP agents](../README.md#agent-review) on
   the owner and restart it. Mention a registered ID such as `@reviewer`
   in a comment or reply, or assign the thread explicitly. Use Neovim or
   ACP to review proposals. Ordinary commenting requires no agents.

For an ACP client use the same endpoint and local project root

```sh
target/debug/teammates acp --root /work/app --socket /home/me/.local/state/teammates/demo/owner.sock --agent-id reviewer
```

Closing an adapter leaves the owner and admitted tasks running. Interrupting
the owner itself can leave uncertain tasks. Review the stored session and
task outcome before explicitly assigning new work. Restart never dispatches
agent tasks by scanning comments.

## Storage and recovery

Back up a stopped database before upgrading, including any SQLite WAL files.
Startup runs additive migrations 003 and 004 after creating their source
tables. They preserve native history, legacy operation IDs and receipts.
The publication log backfills existing workspace changes. Session, permission,
task and proposal triggers publish subsequent changes in the writer's own
transaction. Legacy Neovim pending JSON files remain available to the old
recovery flow in their original outbox. Shared mode uses a separate
`shared-v2.journal`. VS Code uses an endpoint/root-specific JSON journal in
the extension's global storage. Journals contain source and discussion text.
Protect them like the checkout. A held lock excludes another writer and
releases on process exit.

* If disconnected, keep the journal and reconnect with the same endpoint
  and identity. Requests with unknown outcomes replay unchanged. A different
  workspace or stream blocks delivery. Do not copy an active journal to a
  second client.
* A conflicting registration pauses delivery. In Neovim inspect with
  `:TeammatesRecover` and use `:TeammatesReconcile` to submit the reviewed buffer.
  In VS Code **Teammates: Accept Shared File** explicitly chooses the server
  copy when no dependent requests would be lost. Back up local content first.
* A missing ancestor, ambiguous path, changed checkout or conflict with
  dependent submissions can require manual recovery. Stop both writers,
  preserve the journal and dirty files, restore the original checkout or
  database and reopen. The adapters do not automatically translate queued
  ranges onto different text. A blocked head request can hold up that
  journal's later work. Hard storage failures require repairing storage and
  reopening the client. Check the visible buffer for edits after a failure.
* Use `document.retire` explicitly before recreating a path. File deletion,
  branch changes and external reloads do not automatically retire identities.
  Checkout detection uses Git notifications and editor reload signals, which
  can arrive late. Pause editing and drain pending work before switching.
* Only editor buffers are projected. The service does not save, stage or
  commit files. Autosave follows editor policy. Prefer separate checkouts
  when more than one user can save. Agent filesystem access is rooted at the
  configured server materialization. It may differ from an editor buffer.

## Validation and limits

Run `just shared`, `just extension` and `just host` after installing the
development dependencies. The host test needs a display, or use
`xvfb-run -a npm run host` in `extensions/vscode` after building. Set
`VSCODE_VERSION=1.96.0` for the minimum host or leave it unset for stable.
`CODE_BIN` selects an already installed executable. The test invokes native
extension commands in VS Code and starts real headless Neovim against the
same owner with a test ACP agent. It verifies a frozen selection, switching editor
views, reply, Resolve/Reopen, disconnect, overlapping changes, offline
evidence, convergence, unchanged disk bytes, cross-file rebinding and
one explicit ACP assignment. To verify database compatibility, build the
audited revision in another checkout and run
`python3 tests/upgrade.py /path/to/audited/target/debug/teammates` from this
checkout. The test uses a fresh temporary database.

Initial limits are 1 MiB per document, 64 KiB per body or quotation, and
8 MiB per protocol frame. The owner retains full history and checkpoints
the project on mutations. Large projects and long offline queues can be
expensive. Journal rewrites are synchronous. Individual annotation responses
must fit a frame. VS Code falls back to pinned ID pages for large lists.
Neovim still needs its filtered thread list to fit a frame. Undo keeps up to
100 steps per scope for up to 128 scopes and resets on restart or rollback
recovery. There is no background service installer or coordination of physical file writes.
