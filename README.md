# Rigged

A Neovim plugin for agent-assisted programming with durable sessions and
version-checked edits. Lua owns the live editor buffers; a Rust sidecar uses
[Rig](https://rig.rs/) for model/tool execution and SQLite for local history.

The storage model is inspired by [DeltaDB](https://delta.dev/deltadb): retain
the relationship between a conversation, the code it examined, a proposed
change, and the outcome actually observed.

## Current implementation

This first version supports a complete **single-buffer** workflow:

- Capture a named UTF-8 buffer, including unsaved changes and its editor lease.
- Ask an OpenAI model through Rig's typed `read_buffer` and `propose_edit` tools.
- Inspect the tool activity and review a native Neovim before/after diff.
- Apply a proposal only when its buffer identity, attachment generation,
  changedtick, exact content, line endings, and final-newline setting still match.
- Keep the edit as one undo operation; saving the file remains a normal editor action.
- Reopen sessions and search their recorded events with SQLite FTS5.
- Cancel active runs and preserve interrupted or ambiguous outcomes on restart.
- Exercise the same protocol with an explicit offline mock provider.

The agent tools operate only on the captured buffer. They do not invoke a shell
or write files. Applied changes go through the Lua buffer broker.

## Requirements

- Neovim **0.10 or newer**.
- Rust **1.97.1**, selected by `rust-toolchain.toml` (rustup installs it as needed).
- A C compiler for the bundled SQLite dependency.
- `OPENAI_API_KEY` for the OpenAI provider. Mock mode needs no key.

SQLite is bundled. Python is used only for development tests.

## Install

Install with your Neovim plugin manager, then build the sidecar from the plugin
directory:

```sh
cargo install --path . --locked
```

For an installation using Neovim's built-in packages:

```sh
git clone https://github.com/hyeondg/rigged.git \
  ~/.local/share/nvim/site/pack/rigged/start/rigged
cd ~/.local/share/nvim/site/pack/rigged/start/rigged
cargo install --path . --locked
```

Add to `init.lua`:

```lua
require('rigged').setup({
  provider = 'openai',
  model = 'gpt-4.1-mini', -- choose a model available to your account
  -- binary = '/absolute/path/to/rigged', -- if it is not on Neovim's PATH
})
```

The project root is the nearest Git root at setup time, falling back to the
current working directory. Set `root = '/absolute/project/path'` explicitly when
needed. Run setup again to switch projects. Each sidecar owns one database;
another editor using the same database is refused rather than starting a
competing writer.

The plugin starts the sidecar when first needed. It inherits `OPENAI_API_KEY`
from Neovim's environment; credentials are not plugin configuration fields.

## Use

Open an existing regular source file, then run:

```vim
:RiggedAsk Add an early return for an empty input and explain the change
:RiggedReview
:RiggedApply
```

Review opens the captured base and proposed replacement in a separate diff tab.
Apply updates the original buffer and leaves it modified. Use normal Neovim
save and undo commands afterward.

| Command | Action |
| --- | --- |
| `:Rigged` | Open the session/activity pane |
| `:RiggedAsk [prompt]` | Run a task against the current source buffer |
| `:RiggedReview [proposal-id]` | Review the latest or specified proposal |
| `:RiggedApply [proposal-id]` | Validate and apply a prepared proposal |
| `:RiggedReject [proposal-id]` | Reject an unprepared proposal |
| `:RiggedCancel` | Cancel the active run and fence delayed work |
| `:RiggedSessions` | Select an existing session or create a new one |
| `:RiggedResume session-id` | Restore the recorded session view |
| `:RiggedSearch [query]` | Search recorded project events |

A stale proposal is retained with its failure outcome. Start a fresh request
from the changed buffer to produce another proposal. Proposals from a different
editor incarnation cannot be applied using their old leases.

### Offline demonstration

Mock mode is explicit and never selected as a fallback for a missing API key:

```lua
require('rigged').setup({
  provider = 'mock',
  mock_replacement_lines = {
    'fn main() {',
    '    println!("Hello from Rigged");',
    '}',
  },
})
```

Open an existing file and use `:RiggedAsk Prepare the offline example`, followed
by `:RiggedReview` and `:RiggedApply`. The mock produces exactly those lines
without calling a model. When `mock_replacement_lines` is absent, the prompt
itself is split into replacement lines. `mock_delay_ms` is available for testing
cancellation in mock mode.

## Persistence and recovery

The default database is
`stdpath('state')/rigged/<project-root-hash>.sqlite3`; it is outside the source
repository. Override it with the `db` setup option. Captured code, prompts,
tool results, and completed structured model messages are retained locally.
Online model requests use the configured provider.

The database contains immutable content blobs, captures, events, causal parent
edges, run input manifests, proposal intent, application receipts, and a
rebuildable lexical index. Request manifests record the selected snapshot,
prompt, provider/model, and prior successful message history. They do not claim
to reproduce raw provider HTTP requests.

After a crash:

- Unfinished model runs become `interrupted`; they are not rerun automatically.
- A proposal prepared without a receipt becomes `unknown`; it is not reapplied.
- An identical receipt can be acknowledged again without duplicating history.
- A conflicting receipt is rejected.

Session resume restores history for a new turn. This version does not restore a
provider call in the middle of execution. The recent UI view is bounded and
indicates truncation; full records remain in SQLite.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked
python3 tests/protocol.py
nvim --headless -u NONE -l tests/neovim.lua
nvim --headless -u NONE -l tests/neovim_integration.lua
```

`RIGGED_BIN` selects an alternative sidecar for the protocol and integration
tests. All integration tests use the explicit mock provider and require no
model credentials. The CI workflow runs the same checks and tests the supported
Neovim baseline and current stable release.

### Layout

| Path | Responsibility |
| --- | --- |
| `lua/rigged/` | Transport, buffer broker, review UI, session commands |
| `plugin/rigged.lua` | Neovim command registration |
| `src/agent.rs` | Rig adapter and typed immutable-buffer tools |
| `src/service.rs` | JSONL owner loop, run supervision, cancellation |
| `src/store.rs` | Transactions, provenance, history, proposal receipts |
| `src/protocol.rs` | Shared application records and protocol envelopes |
| `migrations/001_initial.sql` | Implemented storage schema |
| `docs/protocol.md` | Versioned local protocol |
| `docs/design/` | Broader architecture and reference schema |

## Scope of the first version

The following remain future work: multi-file proposals, snapshot-based command
workspaces, additional providers, streamed answer text, per-step durable
`AgentRun` checkpoints, continuous edit capture, semantic/vector retrieval,
multi-agent branches, CRDT replication, and an actual Delta CLI adapter.

The current adapter uses Rig's `AgentRunner`; the application records tool
activity and completed message suffixes around it. The broader design describes
the future durable driver. Buffers are captured on demand, up to 1 MiB, with
UTF-8 and Unix/DOS line endings. Unnamed, binary, special, non-UTF-8, and symlink
buffers are outside this initial implementation.
