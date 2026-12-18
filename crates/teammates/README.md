# teammates

This package builds the `teammates` executable and the Rust library of
the same name. Build only this package with `cargo build --locked -p teammates`.
The default build also produces the separate `teammates-rig` executable.
[teammates.rs](src/teammates.rs) re-exports the public crates for Rust
consumers. The [project guide](../../README.md) covers editor installation.

## Running a local owner

From the repository root, use the [pinned toolchain](../../rust-toolchain.toml)
and a C compiler. SQLite is bundled. This example serves the checkout itself
and keeps the persistent database outside it.

```sh
cargo build --locked
export TEAMMATES_STATE="$HOME/.local/state/teammates/demo"
install -d -m 700 "$TEAMMATES_STATE"
./target/debug/teammates serve --root "$PWD" \
  --db "$TEAMMATES_STATE/state.sqlite3" \
  --socket "$TEAMMATES_STATE/owner.sock"
```

Leave the process running. Point both editors at the same socket. From
a second terminal in the checkout, this command performs the local
handshake and lists GitHub accounts known to the owner.

```sh
./target/debug/teammates access \
  --socket "$HOME/.local/state/teammates/demo/owner.sock" list
```

An empty account list is valid. Stop the persistent owner with Ctrl-C.
Reuse its root and database on restart. Give each project its own state
directory. For temporary development, `teammates debug-server --root "$PWD"`
prints a private socket path and watches stdin. Closing stdin ends that
owner and its temporary directory is removed on normal shutdown.

## Choosing a command

| Command | Role | Important options |
| --- | --- | --- |
| `serve` | Own one project and database | Requires `--root` and `--db`. Omit `--socket` for standalone JSONL over stdio. |
| `debug-server` | Temporary local owner for editor development | Requires `--root`. Keep the host's input pipe open. |
| `serve --workspace-only` | Disable access administration and WebSockets | Requires `--root`, `--db` and a private `--socket`. |
| `provider` | [ACP v2 workspace extensions](../../docs/acp-provider.md) | Use `--socket` or `--root` with `--db`. Add `--delegated` for restricted callbacks. |
| `rig` | Run the adjacent `teammates-rig` executable | Select a Rig profile with `--agent-id` and a separate private database with `--state`. |
| `archive` | Read historical conversations | Supply `--db` and `--root` and a query below. |
| `connect` | Bridge editor JSONL to a remote WebSocket | Pass an origin to `--server`, without an RPC path or credentials. |
| `access` | Manage remote GitHub access through a private socket | Use `list`, `grant` or `revoke` after `--socket PATH`. |

[access.rs](src/access.rs) sends `hello` before each management request.
`grant` takes a numeric GitHub account ID, repeated `--thread` and
`--session` options and optional `--reply`. It replaces the account's
grant set. Include every item the account should retain. The sharing
interface uses annotation IDs for discussion threads.

## How startup works

[main.rs](src/main.rs) parses Clap arguments and enters a Tokio runtime.
For `serve` it constructs language services, resolves the root and database
paths, creates missing database directories and acquires the exclusive
`sqlite3.lock` file lock. It opens [workspace storage](../store/README.md) and the
[Workspace](../workspace/README.md) without reconciling legacy runs. The
lock spans the [service](../service/README.md) lifetime. The owner cannot
start an agent. Install a Rig endpoint with `cargo install --locked --path
crates/agent` or configure a command agent directly in your ACP client.

If another owner holds the lock, connect to its socket. If binding fails,
check directory ownership, mode 0700 and the socket path length. The
private socket grants owner access. Keep it separate from guest access.

## Optional configuration

- Pass `--treesitter-config` for [grammar manifests](../semantic/README.md)
  and `--lsp-config` for trusted language servers. Both `serve --workspace-only`
  and `provider --db` accept these options. For `provider --socket` configure them on the existing owner.
- Only the Rig endpoint and compatibility executable read `TEAMMATES_ACP_CONFIG` for the [agent registry](../agent/README.md).
  Configure commands and Rig endpoints together under `agents`. Editing and
  commenting work without any registered agents.
- `serve --listen` requires a socket and binds a loopback endpoint.
  `--members` requires `--listen`. For GitHub sign-in configure
  `TEAMMATES_GITHUB_CLIENT_ID` on the owner. The client uses GitHub
  sign-in unless `TEAMMATES_TOKEN` supplies a legacy bearer token.
  Follow the [deployment guide](../../docs/shared-server.md) for TLS and
  [guest onboarding](../../docs/guest-onboarding.md) for access setup.

## Historical sessions

The local `archive` command checks the canonical root and schema, then
reads one SQLite snapshot. It cannot create a database, recover an unfinished
job, dispatch a plan or submit a prompt. Keep archive access private.

```sh
db="$HOME/.local/state/teammates/demo/state.sqlite3"
teammates archive --db "$db" --root "$PWD" sessions
teammates archive --db "$db" --root "$PWD" events "$SESSION_ID" --after 0 --limit 50
teammates archive --db "$db" --root "$PWD" context "$RUN_ID"
teammates archive --db "$db" --root "$PWD" search "parser" --limit 10
```

Each query prints JSON. Use the last sequence for the next page. A historical
run has no resumable ACP identity. Keep its receipts and start a new conversation
explicitly. Existing assignments and plans require the [compatibility executable](../legacy/README.md).

## Verification

Run from the repository root.

```sh
cargo run --locked -p teammates -- --help
cargo test --locked -p teammates --test dependencies
cargo test --locked --workspace
```

[rig_acp.rs](../legacy/tests/rig_acp.rs) uses a loopback model fixture and
the actual binary to verify that the ACP callback reads the editor snapshot
even when the disk contains different text. The workspace flag includes sibling crates that a default
Cargo invocation would omit. See the [justfile](../../justfile) for
editor and process suites.
