# acp

This crate serves the workspace extensions over ACP v2. The bounded SDK
[transport](src/acp.rs) is also used by the independent [agent](../agent/README.md).

## Workspace provider

[provider.rs](src/provider.rs) advertises a revisioned method list in
`capabilities._meta` and omits `capabilities.session`. For a single local
editor, run `teammates provider --root "$PWD" --db /private/state.db`. With
a running private owner use `teammates provider --socket /private/owner.sock`.
The editor attaches with its stable journal UUID. A delegated connection
requires `--delegated` and an expiring single-use grant. It can only read the
pinned file and stage one draft after attachment.

Editors can query [pinned evidence](../../docs/acp-provider.md#pinned-evidence)
using `teammates/memory`, `teammates/context`, `teammates/treesitter` and
`teammates/lsp`. [evidence.rs](src/provider/evidence.rs) checks issued
continuations and cumulative expansion limits per connection. Session
history, arbitrary parser queries and LSP commands remain private.

The [extension reference](../../docs/acp-provider.md) lists requests,
notifications, approval rules and a complete review sequence. The owner
serializes the writes. An interrupted client retries with the same operation
ID. Unrelated session traffic never crosses the provider connection.

## Conversation routing

Connect the ACP client directly to its chosen command or to `teammates-rig`.
A prompt, cancellation or permission decision sent to the provider fails
before any workspace operation. The [automation client](../automation/README.md) uses `serve_io` to attach over a bounded duplex stream. Its job controls are private to that client.

## Verification

Run `cargo test --locked -p acp` for the provider boundary. After building the
workspace, `python3 tests/acp.py ProviderTests` exercises real JSON-RPC frames,
including child integration, evidence continuation and denied methods.
