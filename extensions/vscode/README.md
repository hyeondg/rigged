# Rigged for VS Code

Use a trusted Linux workspace with Git, util-linux flock and VS Code 1.96 or
later. Configure `rigged.socket` in user settings for a single repository,
or use `rigged.roots` to map absolute worktree paths to server sockets.
Reload the window after changing settings. The extension automatically shares
open tracked text files with that server, including dirty contents.

Select text and use **Rigged: Add Comment** in the editor context menu.
Use Post in the native thread. Submitted comments and subsequent changes
are journaled locally. Unsubmitted drafts belong to VS Code. The status bar
shows connection state. Rigged Undo and Redo are scoped to your journal and
reset when the server restarts. Native undo publishes a new local change.

Review the [server and recovery guide](https://github.com/hyeondg/rigged/blob/main/docs/shared-server.md)
before enabling the extension. Start a separate owner for each workspace.
