# Rigged

A Neovim workspace for collaborative agent programming: replicated text,
positional discussions, semantic attachment, and reviewed agent edits. A Rust
sidecar combines [Loro](https://loro.dev/) CRDTs, a summarized rope index,
Tree-sitter, [Rig](https://rig.rs/), and SQLite. Neovim is a client of the shared
document model. A separate command exposes an
[Agent Client Protocol](https://agentclientprotocol.com/) v1 session/review adapter.

The storage model is inspired by [DeltaDB](https://delta.dev/deltadb): retain
the relationship between a conversation, the code it examined, a proposed
change, and the outcome actually observed.

## Current implementation

The implementation supports both shared documents and the original captured-buffer workflow:

- Attach UTF-8 buffers and continuously synchronize acknowledged text edits.
- Edit independent replicas while disconnected, then merge full-history sync packets.
- Retain comments, replies, original quotations, native CRDT anchors, and concurrent binding claims.
- Follow declarations and fragments using runtime-loaded Tree-sitter parsers and configurable queries.
- Display positional threads with extmarks and distinguish inferred, ambiguous, deleted, and pending targets.
- Start work through explicit assignments or a locally submitted `@rigged` mention.
- Review proposals by default; explicitly grant document-scoped direct editing when desired.
- Preserve other replicas' and canonical agent edits during selective local undo.
- Query pinned discussions and symbol occurrences through Rig tools, with durable tool receipts and prepared-request records.
- Reopen sessions, search local event history, and fence cancelled or interrupted runs.
- Use ACP sessions, attachment reads, tool updates, review permissions, and replay.

Each agent run still proposes changes to one captured document. Shared proposals
are admitted by the canonical CRDT broker; legacy proposals use the editor lease
broker. Source files are saved through the editor. There is no shell tool.

## Requirements

- Neovim **0.10 or newer**.
- Rust **1.97.1**, selected by `rust-toolchain.toml` (rustup installs it as needed).
- A C compiler for bundled SQLite and the Tree-sitter runtime.
- Installed native Tree-sitter parsers for the languages you want to index.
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
needed. Run setup again to switch projects. Each replica must use its own `db`
path. One process owns a database; several replicas communicate through sync
packets rather than opening the same SQLite file concurrently.

The plugin starts the sidecar when first needed. It inherits `OPENAI_API_KEY`
from Neovim's environment; credentials are not plugin configuration fields.

### Tree-sitter semantic indexing

Rigged discovers native parsers from Neovim's `runtimepath`, including parsers
installed by [nvim-treesitter](https://github.com/nvim-treesitter/nvim-treesitter).
It follows Neovim's filetype-to-language mapping, including
`vim.treesitter.language.register()`. The sidecar loads those grammars locally
and parses the exact replicated document version used by the annotation or
agent run. Adding a language does not require changing Rust code or rebuilding
Rigged.

Declaration extraction uses `queries/<language>/rigged.scm`, falling back to
`queries/<language>/tags.scm` when available. Queries use Tree-sitter's tagging
conventions: `@definition.<kind>` captures a declaration and `@name` captures
its name; optional `@body` identifies its body. Without a query, a generic
grammar-field adapter supplies limited coverage. It does not establish that
every declaration in the language was indexed. Unavailable parsers, incompatible
ABIs, query errors, and incomplete syntax are reported in index diagnostics;
positional comments remain usable.

The default setup enables discovery. Override an installed parser or supply a
query through configuration:

```lua
require('rigged').setup({
  treesitter = {
    languages = {
      {
        name = 'c',
        parser = '/absolute/path/to/parser/c.so',
        extensions = { 'c', 'h' },
        query = [[
          (function_definition
            declarator: (function_declarator
              declarator: (identifier) @name)
            body: (compound_statement) @body) @definition.function
        ]],
      },
    },
    -- Exact paths can select a language for extensionless or unusual files.
    documents = { ['src/generated.inc'] = 'c' },
  },
})
```

Native parser paths are platform-specific (`.so`, `.dylib`, or `.dll`). They must
name installed local grammar libraries. Query strings can instead be provided
through `query_path`. In-memory `vim.treesitter.query.set()` overrides are not
exported; use Rigged's `query` or `query_path` option for those overrides.
Lua override paths resolve relative to the project root.
Use `treesitter = false` to disable automatic configuration, or
`treesitter = { config = '/absolute/treesitter.json' }` to supply a manifest.
An explicit `cmd` remains entirely caller-controlled; include
`--treesitter-config` there when needed. Restart the sidecar after installing or
changing a parser or query.

Standalone and ACP clients use the same local manifest:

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

```sh
rigged serve --db /absolute/state.sqlite3 --root /absolute/project \
  --treesitter-config /absolute/treesitter.json
# The same --treesitter-config option is accepted by `rigged acp`.
```

Manifest-relative parser and query paths resolve against the manifest directory.
The default exported symbol is `tree_sitter_<name>`; `symbol` overrides it.
No grammars are embedded in the production executable. A standalone invocation
without a manifest provides positional annotations without a semantic index.
`:RiggedSemanticStatus` displays loaded grammars and diagnostics. At the protocol
level, `semantic.status` exposes the same information, and
`semantic.symbols` reports each document's extraction mode and coverage.
Parser artifacts and query contents contribute to fingerprints: changing either
keeps earlier annotations' evidence intact and makes incompatible semantic
comparisons pending. This also applies to annotations created with the former
embedded grammars. Their original quotes and CRDT anchors remain available;
`:RiggedRebind` explicitly confirms a current source range.

## Use

### Shared documents and positional discussions

Open a source file and attach it. A line range becomes the annotation's original
UTF-8 span; its original quote and version remain available after later edits.

```vim
:RiggedAttach
:10,15RiggedComment Explain the ownership invariant in this block.
:RiggedThreads
:10,15RiggedComment @rigged Simplify this block while preserving its behavior.
:RiggedReview
:RiggedApply
```

A normal comment stores context. The local comment command interprets a submitted
mention as an explicit assignment. Importing, rendering, replying to, or replaying
a comment does not execute its mentions. The configured agent identity is
currently `rigged`.

| Command | Shared-workspace action |
| --- | --- |
| `:RiggedAttach` | Attach the current named buffer and synchronize edits |
| `:[range]RiggedComment [text]` | Create a positional discussion; `@rigged` assigns it |
| `:RiggedThreads` | Inspect discussions, original evidence, and current attachment |
| `:RiggedReply [annotation-id] [text]` | Append a reply |
| `:RiggedResolve [annotation-id]` | Record a resolution decision |
| `:[range]RiggedRebind annotation-id` | Confirm a current target and acknowledge observed binding claims |
| `:RiggedAssign [annotation-id]` | Start a new reviewed assignment |
| `:RiggedAssignDirect [annotation-id]` | Explicitly grant direct edits for this document and assign work |
| `:RiggedRevoke [grant-id]` | Revoke an explicit direct-edit grant |
| `:RiggedUndo` / `:RiggedRedo` | Selective local text undo/redo in this service session |
| `:RiggedSyncExport [path]` | Save a native full-history replication packet |
| `:RiggedSyncImport [path]` | Merge a packet and refresh attached buffers |
| `:RiggedRecover` / `:RiggedReconcile` | Inspect preserved local changes and submit an explicitly reconciled buffer |

Direct grants last one hour by default, are scoped to one document and agent,
and are checked again when a proposal is applied. A revoked grant or changed
preimage leaves the proposal for review. An inferred semantic move must first
be confirmed with a rebind before direct editing is authorized.

Use `RiggedUndo` for collaborative text. Native Neovim undo remains an ordinary
new buffer edit and can include projected remote content. Selective undo stacks
last for the current sidecar session; the resulting text operations are durable.
Shared agent work should use assignments, whose canonical edits are excluded
from user undo. The legacy `RiggedAsk` buffer workflow retains ordinary editor
undo semantics.

### Offline synchronization

Initialize the first replica with `RiggedAttach`, then export a packet. On a
second checkout, configure a different database and import that packet **before
attaching files**. This establishes the same workspace and document identities.
Both replicas can then edit independently and exchange packets in either order.
Duplicate updates are idempotent.

```vim
:RiggedSyncExport /tmp/rigged-a.json
:RiggedSyncImport /tmp/rigged-b.json
```

Packet exchange is explicit; this release has no network relay or automatic peer
discovery. Text edits are durable after sidecar acknowledgement. If an editor
loses an acknowledgement, its outbox retains the exact pending mutation and
local text. Disjoint local changes can be reconciled automatically; overlapping
changes are preserved for explicit review. Neither side is silently overwritten.

### Captured-buffer workflow

Open an existing regular source file, then run:

```vim
:RiggedAsk Add an early return for an empty input and explain the change
:RiggedReview
:RiggedApply
```

Review opens the captured base and proposed replacement in a separate diff tab.
Apply updates the original buffer and leaves it modified. Use normal Neovim
save and undo commands afterward when using the captured-buffer workflow.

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
tool results, shared text history, annotations, and completed structured model messages are retained locally.
Online model requests use the configured provider.

The database contains immutable content blobs, captures, events, causal parent
edges, run input manifests, proposal intent, application receipts, and a
rebuildable lexical index. Request manifests record the selected snapshot,
prompt, provider/model, and prior successful message history. Each live Rig
completion dispatch additionally records its prepared completion request before
the provider handler runs. Tool results await their SQLite receipt before being
returned to Rig. These records distinguish observed context, included request
content, and handler outcomes; they do not assert model attention or reproduce
HTTP credentials and headers.

Loro snapshots retain complete operation history and serialized cursors.
Document paths are catalog data rather than identity. Rope indexes and syntax
trees are derived projections. Concurrent rebindings and resolution decisions
remain separate records. A reply not observed by a resolution decision reopens
the discussion without deleting that earlier decision.

After a crash:

- Unfinished model runs become `interrupted`; they are not rerun automatically.
- A proposal prepared without a receipt becomes `unknown`; it is not reapplied.
- An identical receipt can be acknowledged again without duplicating history.
- A conflicting receipt is rejected.
- Shared proposals have a durable commit journal and native operation receipt.
  An explicit identical retry can finish recording an already committed effect;
  startup does not automatically replay it.
- Imported assignments remain data. Only the recorded local executor can start
  a locally admitted assignment, and interrupted tasks require a new assignment.

Session resume restores history for a new turn. This version does not restore a
provider call in the middle of execution. The recent UI view is bounded and
indicates truncation; full records remain in SQLite.

## ACP adapter

Configure an ACP-capable client to launch:

```sh
rigged acp --db /absolute/state/rigged.sqlite3 --root /absolute/project \
  --provider openai --model gpt-4.1-mini
```

The adapter implements stable v1 JSON-RPC initialization, new/load session,
prompts, cancellation, tool and text updates, paginated history replay, and
review permission requests. It reads attached files through the client when
that capability is available, so unsaved content can be supplied. A coding
prompt needs one text resource, resource link, or registered document target.

Rigged extension methods such as `_rigged/document.open`,
`_rigged/annotation.read`, and `_rigged/proposal.commit` forward to the workspace
owner. A prompt can select a registered document with
`"_meta":{"rigged.document_id":"<document-id>"}`. An approved document-bound
proposal uses the version-checked canonical broker. For ordinary external
buffer attachments, approval retains the proposal for explicit checked
application; the adapter does not issue an unversioned client filesystem write.

This is a documented **ACP session/review subset**, not complete ACP conformance.
Nonempty `mcpServers` lists are rejected; terminal execution, MCP server support,
ACP v2, and all optional session methods are outside this adapter. The Neovim
plugin continues using the local workspace protocol for continuous replication
and comments. ACP itself does not define peer replication or annotation storage.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked
python3 tests/protocol.py
python3 tests/workspace.py
python3 tests/acp.py
python3 tests/treesitter.py
nvim --headless -u NONE -l tests/neovim.lua
nvim --headless -u NONE -l tests/neovim_integration.lua
RIGGED_BIN="$PWD/target/debug/rigged" nvim --headless -u NONE -l tests/neovim_workspace.lua
RIGGED_BIN="$PWD/target/debug/rigged" nvim --headless -u NONE -l tests/neovim_treesitter.lua
```

`RIGGED_BIN` selects an alternative sidecar for the protocol and integration
tests. All integration tests use the explicit mock provider and require no
model credentials. The CI workflow runs the same checks and tests the supported
Neovim baseline and current stable release.

Tree-sitter integration fixtures compile the pinned Rust grammar's generated
C sources from the development dependency cache. The production dependency
graph contains no language-specific grammar. Set `RIGGED_TEST_PARSER_ROOT` to
an installed Neovim parser directory to require the additional-language process
regression using its C parser; CI supplies the verified Neovim 0.13 parser path.
The editor discovery and binding suite runs on both tested Neovim releases.

### Layout

| Path | Responsibility |
| --- | --- |
| `lua/rigged/` | Transport, buffer broker, review UI, session commands |
| `plugin/rigged.lua` | Neovim command registration |
| `src/workspace.rs` | Loro state, native anchors, replication, rope indexes, selective undo |
| `src/semantic.rs` | Versioned selectors and conservative semantic resolution |
| `src/semantic/registry.rs` | Native grammar registry, query extraction, and parser diagnostics |
| `src/assignment.rs` | Local grants, executor receipts, and canonical commit journal |
| `src/acp.rs` | Stable ACP v1 session/review adapter |
| `src/agent.rs` | Rig tools, pinned context reads, durable result/request hooks |
| `src/service.rs` | Workspace owner, assignment dispatch, proposal admission, cancellation |
| `src/store.rs` | Transactions, provenance, history, proposal receipts |
| `src/protocol.rs` | Shared application records and protocol envelopes |
| `migrations/` | Session and replicated-workspace storage schemas |
| `docs/protocol.md` | Versioned local protocol |
| `docs/design/` | Broader architecture and reference schema |

## Current boundaries

- Each document is limited to 1 MiB; JSON frames and full-history sync packets
  must fit 8 MiB. Large-history incremental/chunked transfer is not implemented.
- Semantic indexing covers registered documents for configured Tree-sitter
  grammars. It uses full parses of immutable text, reports parser/query/coverage
  diagnostics, and does not claim a complete disk-wide index. Grammar-field
  fallback is partial; language-specific declaration coverage comes from queries.
  LSP enrichment and injected-language indexing are not implemented.
- Structural matches are inferred candidates. Copy, split, merge, and ambiguous
  fragment relocation need explicit binding decisions. Following a comment
  does not relocate concurrent code edits into a moved function.
- Proposals change one document. Multi-file refactor transactions, agent shells,
  automatic peer networking, additional model providers, vector search, streamed
  answer deltas, and durable mid-loop `AgentRun` resumption remain future work.
- No DeltaDB SDK or CLI is required. DeltaDB and Zed inform the design; the
  implementation uses Loro and Ropey without copying Zed's text implementation.

See [the implemented data model](docs/design/replicated-workspace.md) and
[the protocol reference](docs/protocol.md) for structures, admission rules, and
the distinction between historical evidence and a current semantic projection.

The [VS Code client implementation plan](docs/design/vscode-client.md) specifies
one centralized Rust server with VS Code and Neovim clients, exact-selection
comments, automatic synchronization, and durable offline client journals. It
includes the required backend changes and release gates.
