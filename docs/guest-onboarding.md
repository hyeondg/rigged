# GitHub guest onboarding

A host runs Teammates and chooses which threads or sessions each guest can see.
A guest needs the host's URL, a GitHub account and the Teammates client on the
machine running their editor. Guests can read shared discussions and reply
to permitted threads. Source editing and agent commands use the private
owner socket.

- **Hosting?** [Register the app](#register-the-app), [start the owner](#start-the-owner)
  and [grant access](#share-a-thread-or-session) after the guest signs in.
- **Invited?** [Install the client](#install-the-guest-client), then follow
  the [VS Code](#join-from-vs-code) or [Neovim](#join-from-neovim) steps.
- **No device code?** [Test the connection in a terminal](#test-the-connection-in-a-terminal)
  to see the underlying error.

## Register the app

The host does this once. Local `gh auth login` supplies the owner's display
name. Guest authentication needs a registered app with device flow enabled.
Neither party needs a `members.json` file for this setup.

1. On GitHub, open **Settings → Developer settings → OAuth Apps** and
   [register a new OAuth App](https://github.com/settings/applications/new).
2. Fill in the form using the appropriate column below. Replace the example
   domain with one you control. For a different local port, change both URLs.
3. Check **Enable Device Flow**, register the application and verify the
   setting on its configuration page.
4. Copy the public **Client ID** for the server. Leave the client secret
   unset. Guests never need the Client ID.

| GitHub field | Local test | Hosted example |
| --- | --- | --- |
| Application name | `Teammates Development` | `Teammates Discussions` |
| Homepage URL | `http://127.0.0.1:8787/` | `https://teammates.example.org/` |
| Authorization callback URL | `http://127.0.0.1:8787/` | `https://teammates.example.org/` |
| Enable Device Flow | Checked | Checked |

**Why is there a callback URL?** GitHub's OAuth App registration form asks
for one. During device flow the guest enters a code on GitHub and the
Teammates server polls GitHub for approval. Teammates has no browser callback
route. Leave `/rpc` for the WebSocket client and `https://github.com/login/device`
for the guest's browser. Opening the server origin in a browser is not a
sign-in test.

### If you registered a GitHub App

GitHub Apps have a separate **Callback URL** field under **Identifying and
authorizing users**. GitHub ignores it during device flow. You can leave it
blank or use the corresponding callback URL above. For a dedicated Teammates
app, leave **Request user authorization (OAuth) during installation**
unchecked, select **Enable Device Flow** and clear **Active** under
**Webhook**. Teammates needs no webhook URL, private key or extra permissions.
Copy **Client ID** from the app settings. The numeric **App ID** is a
different value.

See GitHub's [OAuth App registration guide](https://docs.github.com/en/apps/oauth-apps/building-oauth-apps/creating-an-oauth-app)
and [GitHub App registration guide](https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/registering-a-github-app).

## Start the owner

Run the commands below from the Teammates checkout on Linux or macOS with
[the build prerequisites](../README.md#1-check-prerequisites) and
[just](https://just.systems/) installed. This example hosts the Teammates
checkout itself. For another project, see [Start the owner](shared-server.md#start-the-owner).

```sh
export TEAMMATES_STATE="$HOME/.local/state/teammates/demo"
export TEAMMATES_GITHUB_CLIENT_ID="YOUR_ACTUAL_CLIENT_ID"
just serve
```

Replace the placeholder before running the command. Keep this terminal
open. Look for these lines and check that startup finishes without errors.

```text
WebSocket origin: http://127.0.0.1:8787
GitHub sign-in enabled. Run 'just access list' to review accounts.
```

Alternatively, in VS Code run **Teammates: Configure Connection** and expand
**Host a server**. Enter the public **Client ID** and local port. The
sidebar shows the matching local callback URL. Choose **Save & copy start
command** and run the copied command in a terminal in the Teammates checkout.
This saves the public ID and port in VS Code's extension storage. It leaves
any running server unchanged. Never enter a client secret or access token.

The message confirms that the variable is set. GitHub checks the Client ID
when someone connects. The owner needs outbound HTTPS access to `github.com`
and `api.github.com`. Restart the owner after changing the environment.

Use `just serve 9000` for a different port. **F5** and `just debug` start a
separate temporary owner with only a private socket. Threads created there
will not appear in this server's database.

## Choose the server URL

Give the guest the **origin** only. The client adds `/rpc` and negotiates
the WebSocket connection. Omit paths, query strings and credentials.

| Guest location | URL to enter in the editor |
| --- | --- |
| Same machine as the server | `http://127.0.0.1:8787` |
| Another machine using the SSH tunnel below | `http://127.0.0.1:8787` |
| Another machine using an HTTPS proxy | `https://teammates.example.org` with your own domain |

### HTTPS for guests with only a URL

`just serve` listens on loopback. For external access, point a DNS name at
the host and run a TLS reverse proxy with a trusted certificate on that
machine. For example, use this Caddyfile with your domain.

```caddyfile
teammates.example.org {
    reverse_proxy /rpc 127.0.0.1:8787
}
```

Preserve the WebSocket upgrade and `Authorization` header. Avoid logging
credentials or injecting an `Origin` header. Teammates rejects browser-origin
handshakes. The guest enters the HTTPS origin and the client connects to
`wss://teammates.example.org/rpc`.

### SSH for guests who already have shell access

For a development test, run this on the guest machine with the appropriate
SSH account and host. Keep the tunnel open while using the editor.

```sh
ssh -N -o ExitOnForwardFailure=yes \
  -L 127.0.0.1:8787:127.0.0.1:8787 username@host-address
```

This forwards the WebSocket port. Keep the private owner socket private.
Guest sign-in and discussion grants still apply.

## Install the guest client

Both editors launch `teammates connect` on the editor host. For VS Code
Remote SSH, install the executable where the workspace extension runs.
If you already have a current Teammates checkout, start there and skip the
first two commands.

```sh
git clone https://github.com/hyeondg/rigged.git teammates
cd teammates
cargo install --path crates/teammates --locked
export PATH="$HOME/.cargo/bin:$PATH"
unset TEAMMATES_TOKEN
command -v teammates
teammates connect --help
```

Check for `teammates connect --server <SERVER>` in the usage text. If an
older executable is still active, check `command -v teammates` and reinstall
from the current checkout with `cargo install --path crates/teammates --locked --force`.
On macOS, add the PATH export to `~/.zshrc` if needed.

A nonempty legacy `TEAMMATES_TOKEN` takes precedence by default.
Start a fresh editor process from the shell where you unset it, or select
**GitHub OAuth** in the VS Code sidebar to override that default.

## Join from VS Code

1. Install the current extension on the workspace host. To build it from the
   checkout with Node.js 24 and npm 11, run the following commands.

   ```sh
   (cd extensions/vscode && npm ci && npm run package)
   code --install-extension extensions/vscode/teammates-0.1.0.vsix --force
   ```

2. Quit VS Code completely (Cmd+Q on macOS). Run `code .` in the prepared
   shell. Open a trusted folder with the built-in Git extension enabled.
3. Click the **Teammates** Activity Bar icon or run **Teammates: Configure
   Connection** from the Command Palette (Cmd+Shift+P on macOS or
   Ctrl+Shift+P on Linux). Enter the trusted server URL or choose **Use
   local** for a server on this machine or an SSH tunnel.
4. If authentication options appear, select **GitHub OAuth**. Click
   **Sign in with GitHub** to save the settings and connect. **Save** on
   its own stores the settings without starting sign-in.
5. When the device code appears, click **Copy**, then **Open GitHub**.
   [Complete authorization](#complete-authorization) in your browser.
   Check the username in the sidebar and click **Open shared discussions**.
   Choose **Cancel** while waiting or **Disconnect** after sign-in to start over.

You can also run **Teammates: Shared Discussions** from the Command Palette.
For manual configuration, use **Preferences: Open User Settings (JSON)**
on the workspace host. In a guest-only setup, remove `teammates.socket` and
`teammates.roots` to disable owner file synchronization. Guest sign-in leaves
those settings untouched.

```json
{
  "teammates.server": "http://127.0.0.1:8787",
  "teammates.authentication": "github"
}
```

## Join from Neovim

Configure the URL in `init.lua` before running the command. Replace the
checkout path and server URL below. If your plugin manager already loads
Teammates, skip the first line. Choose only one of `server`, `socket` and `cmd`
in a setup call.

```lua
vim.opt.runtimepath:prepend(vim.fn.expand('~/Projects/teammates'))
require('teammates').setup({
  root = vim.fn.getcwd(),
  server = 'http://127.0.0.1:8787',
})
```

1. Restart Neovim from the prepared shell.
2. Run `:echo exepath('teammates')`. If empty, fix your PATH or add
   `binary = vim.fn.expand('~/.cargo/bin/teammates'),` inside the setup table.
3. Run `:TeammatesShared`. Note the code in the prompt and select **Open GitHub**.
4. [Complete authorization](#complete-authorization). Run `:messages` to
   review notifications if needed.

## Complete authorization

1. Keep the editor connected. If the browser did not open, visit
   [github.com/login/device](https://github.com/login/device) yourself.
2. Sign in to the intended GitHub account. Enter only the code from the
   connection you just started. Never send the code to another person.
3. Verify the app name and requested permissions before authorizing.
   Teammates requests no additional scopes. Return to the editor and allow a
   few seconds for the server to check GitHub.

**“Signed in as … Ask the owner to grant access” means sign-in succeeded.**
Tell the owner your GitHub username. If the owner already shared items,
choose one from the list. The connection lasts up to eight hours.
Reconnecting requires a new code. Grants survive server restarts.

## Share a thread or session

On the host, open another terminal in the Teammates checkout. Use the same
state directory as the running server.

```sh
export TEAMMATES_STATE="$HOME/.local/state/teammates/demo"
just access list
```

A newly verified account can look like this.

```json
{
  "accounts": [
    { "id": 12345678, "login": "guest-user", "access": null }
  ]
}
```

Verify the login and numeric ID with the intended guest. A null access
entry means nothing has been shared yet.

1. Connect the [owner's Neovim instance](../README.md#4-connect-neovim) to
   the `owner.sock` printed by `just serve`. Open a tracked file such as
   `README.md` and run `:TeammatesAttach`. For a new test thread, run
   `:TeammatesComment Hello from the host!` on a line you can share.
2. Run `:TeammatesThreads` on that file and copy the annotation UUID. For
   a session, use [the local archive session list](../crates/teammates/README.md#historical-sessions) and copy its ID.
3. Review the content before granting access. A thread includes the file
   path, original quote, source version and replies. A session includes
   prompts and answers. Sharing includes future messages on those items.
4. Replace the example numeric ID and `THREAD_ID` with the actual values.

```sh
just access grant 12345678 --thread THREAD_ID --reply
just access list
```

The guest can now reopen **Teammates: Shared Discussions** or run
`:TeammatesShared` again. Select the thread, read the quote and post a reply.
The owner can run `:TeammatesThreads` again to verify the reply.

**Each grant replaces the entire selection for that account.** Repeat
`--thread` or `--session` to keep multiple items. Omit `--reply` for
read-only access. This example shares two threads and a session read-only.

```sh
just access grant 12345678 --thread THREAD_ID_1 --thread THREAD_ID_2 --session SESSION_ID
```

To remove all access, run `just access revoke 12345678`. Changes take
effect on the next request. The guest can reopen the list to refresh it.

## Test the connection in a terminal

This optional check isolates the server and client from editor setup.
On the guest machine, substitute the same URL you use in the editor.

```sh
unset TEAMMATES_TOKEN
teammates connect --server http://127.0.0.1:8787
```

Look for an `auth.github` event with a `user_code`. Keep the process running
and [authorize this connection](#complete-authorization) using that code.
The bridge waits for input after authorization. Paste this single line and
press Enter.

```json
{"v":1,"id":"1","method":"hello","params":{"client_instance_id":"ec1ed783-ece5-5865-805e-2a3354977578"}}
```

Check the result for your `username`, a `github:<numeric-id>` principal and
the `shared_discussions` capability. Then send a second line.

```json
{"v":1,"id":"2","method":"shared.list","params":{}}
```

An empty `items` array means the owner has yet to grant access. Press
Ctrl+C to stop the check. The editor opens its own connection with a new code.

## Troubleshooting

| Symptom | What to check |
| --- | --- |
| GitHub asks for a callback URI | Use the [registration table](#register-the-app). For local development enter `http://127.0.0.1:8787/`. Check **Enable Device Flow**. |
| No **Open GitHub** prompt | Run the [terminal check](#test-the-connection-in-a-terminal). Check the editor's PATH, unset `TEAMMATES_TOKEN` and restart the editor. An existing signed-in connection skips the prompt. |
| `Configure server in Teammates setup` | Add `server` to the Neovim setup and restart. |
| `Connection refused` | Check the host, port and tunnel. On macOS, run `lsof -nP -iTCP:8787 -sTCP:LISTEN` on the host. Use `just serve` for guests. |
| `401 Unauthorized` | Check that the owner started with `TEAMMATES_GITHUB_CLIENT_ID`. For HTTPS, check the proxy forwards `/rpc`, the WebSocket upgrade and the authorization header. |
| `use https or loopback http` | Use `http://127.0.0.1:8787` locally. The client rejects `http://localhost:8787`, plain HTTP to a LAN address and explicit `ws://` or `wss://` URLs. |
| `use a server origin without credentials, path or query` | Remove `/rpc`, credentials, query parameters and fragments from the editor URL. |
| Sign-in ends before a code appears | Check the Client ID and device flow setting on the same app. Check outbound HTTPS to GitHub from the owner. |
| Code expired or authorization declined | Reconnect for a new code. Codes expire within 15 minutes. Verify the app name before approving. |
| Signed in but the list is empty | Have the owner check `just access list` against the correct state directory and [grant access](#share-a-thread-or-session). Reopen the list. |
| Thread opens without a reply option | The owner must include `--reply` when granting the full selection. Sessions are read-only. |

For deployment details and legacy token access, see the
[shared server guide](shared-server.md#websocket-access).
