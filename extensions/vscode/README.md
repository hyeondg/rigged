# Teammates for VS Code

Use a trusted Linux or macOS workspace with Git and VS Code 1.96 or later.
For journal locking, the workspace host needs util-linux `/usr/bin/flock`
on Linux or `/usr/bin/python3` from the Xcode Command Line Tools on macOS.

Configure `teammates.socket` in user settings for a single repository,
or use `teammates.roots` to map absolute worktree paths to server sockets.
Only socket mode synchronizes files. Reload the window after changing
socket settings. In socket mode the extension shares
open tracked text files with that server, including dirty contents.

The default owner provides document synchronization, discussions, history
and child review. Use a separate [ACP v2 agent connection](../../docs/acp-provider.md)
for conversations. Assignment, agent review and scheduling commands require
the [automation client](../../crates/automation/README.md). The extension negotiates ACP v2 and checks the [jobs capability](../../docs/protocol.md#private-acp-v2-jobs) on a separate connection. Only that connection can deliver tool permission prompts. Keep the workspace
socket configured and set `teammates.automationSockets` in user settings.

```json
{
  "teammates.socket": "/private/demo/owner.sock",
  "teammates.automationSockets": { "/work/demo": "/private/demo/automation.sock" }
}
```

Reload the window after changing endpoints. Only the default Thread can
initiate work. Without a matching automation endpoint mentions remain text.

## Connect to shared discussions

1. Install `teammates` on the workspace host. Click **Teammates** in the Activity
   Bar or run **Teammates: Configure Connection**.
2. Enter the trusted server URL or choose **Use local**. Select **Save**
   to store the settings without connecting. **Sign in with GitHub** saves
   the settings and requests a device code.
3. Select **Copy**, then **Open GitHub**. Enter the code at
   github.com/login/device and verify the app before authorizing.
4. Select **Open shared discussions** to browse items the owner has shared.
   The sidebar and **Teammates: Shared Discussions** use the same connection.
   Choose **Disconnect** to change servers or accounts.

If the extension inherits a legacy `TEAMMATES_TOKEN`, the sidebar offers
**Environment token** and **GitHub OAuth**. Choosing GitHub sets
`teammates.authentication` to `github` and omits the token from the connection.

Hosts can expand **Host a server**, enter a public GitHub Client ID and port,
and copy a startup command to run in the Teammates checkout. See the
[onboarding tutorial](https://github.com/hyeondg/rigged/blob/main/docs/guest-onboarding.md)
for callback URLs and access grants.

## Work on a private socket

Select text and use **Teammates: Add Comment** in the editor context menu.
Use Post in the native thread. Submitted comments and subsequent changes
are journaled locally. Unsubmitted drafts belong to VS Code. The status bar
shows connection state. Teammates Undo and Redo are scoped to your journal and
reset when the server restarts. Native undo publishes a new local change.

With a private socket, select code and choose **Teammates: Show Selection
Context** to inspect the source, paired discussions and related symbols.
**Teammates: Ask About Selection** freezes the selection before opening the
prompt. [Configure ACP agents](https://github.com/hyeondg/teammates#agent-review)
in the automation process and restart it. Choose an agent for the prompt or use **Assign
to ACP Agent** on a thread. Mention registered IDs such as `@reviewer` and
`@editor` in one submitted comment or reply to request separate reviews.
Open **Review Child Changes** to verify and approve a proposed edit.

## Recurring reviews

Enable `allow_schedules` on a trusted agent profile. Open a synchronized
default Thread file and choose **Teammates: Manage Responsibilities**. Save
a template, run it once and inspect the result before activating automatic
checks. Automation can send file contents and history while editors are
closed. Use the same command to pause or approve revised instructions.
[Scheduling and recovery](https://github.com/hyeondg/rigged#recurring-responsibilities)
explains missed checks, blocked profiles and notification history.

## Review child changes

[Configure agents](https://github.com/hyeondg/teammates#agent-tasks)
on the owner. Use **Teammates: Ask Teammate** from a synchronized file
to start a single review in a new child Thread. Profiles with eligible
recipients also offer **Coordinate**. This lets the reviewer ask peers
and delegate up to three additional runs in total. Check the listed
providers before sending the request. Use **Teammates: Review Child Changes**
to inspect pending Subagent drafts or existing child edits for that file.

Inspect the parent on the left and the proposed result on the right.
For conflicts, edit the right pane and run **Teammates: Resolve Integration**.
Inspect the new diff. With the right pane focused, use **Teammates: Approve
Integration** or **Teammates: Reject Agent Draft**. Verification checks
snapshot integrity. Approval updates the shared document without saving it
to disk and closes that child to further integrations.

Review the [server and recovery guide](https://github.com/hyeondg/rigged/blob/main/docs/shared-server.md)
before enabling the extension. Start a separate owner for each workspace.
