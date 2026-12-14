# Rigged for VS Code

Use a trusted Linux or macOS workspace with Git and VS Code 1.96 or later.
For journal locking, the workspace host needs util-linux `/usr/bin/flock`
on Linux or `/usr/bin/python3` from the Xcode Command Line Tools on macOS.

Configure `rigged.socket` in user settings for a single repository,
or use `rigged.roots` to map absolute worktree paths to server sockets.
For [WebSocket access](https://github.com/hyeondg/rigged/blob/main/docs/shared-server.md#websocket-access),
replace `rigged.socket` with `"rigged.server": "https://rigged.example.org"`.
Install `rigged` on the workspace host. Run **Rigged: Shared Discussions**
to sign in with GitHub and browse the sessions or threads the owner shares.
You can also enter the server URL at the prompt. Verify the app and enter
your code at github.com/login/device. Use **Rigged: Disconnect Shared
Discussions** to end the connection. An existing legacy `RIGGED_TOKEN`
takes precedence over GitHub sign-in. Only socket mode synchronizes files.
Reload the window after changing settings. In socket mode the extension shares
open tracked text files with that server, including dirty contents.

Select text and use **Rigged: Add Comment** in the editor context menu.
Use Post in the native thread. Submitted comments and subsequent changes
are journaled locally. Unsubmitted drafts belong to VS Code. The status bar
shows connection state. Rigged Undo and Redo are scoped to your journal and
reset when the server restarts. Native undo publishes a new local change.

With a private socket, select code and choose **Rigged: Show Selection
Context** to inspect the source, paired discussions and related symbols.
**Rigged: Ask About Selection** freezes the selection before opening the
prompt and starts a session with `rigged.provider`. The default is OpenAI.
Use `mock` for local testing. The result includes the session and run IDs.
Review proposed edits in Neovim or an ACP client.

Review the [server and recovery guide](https://github.com/hyeondg/rigged/blob/main/docs/shared-server.md)
before enabling the extension. Start a separate owner for each workspace.
