default:
    @just --list

# Format all Rust workspace members.
fmt:
    cargo +nightly fmt --all

# Verify Rust formatting without changing files.
fmt-check:
    cargo +nightly fmt --all -- --check

clippy:
    ./script/clippy

build:
    cargo build --locked

# Host this checkout on a private socket and a loopback WebSocket port.
serve port='8787':
    #!/bin/sh
    set -eu
    port={{quote(port)}}
    if ! [ "$port" -ge 1 ] 2>/dev/null || [ "$port" -gt 65535 ]; then
        echo "Expected a port number from 1 to 65535" >&2
        exit 1
    fi
    umask 077
    state="${TEAMMATES_STATE:-$HOME/.local/state/teammates/demo}"
    mkdir -p "$state"
    set -- --root "$PWD" --db "$state/state.sqlite3" --socket "$state/owner.sock" --listen "127.0.0.1:$port"
    printf 'Owner socket: %s\nWebSocket origin: http://127.0.0.1:%s\n' "$state/owner.sock" "$port"
    if [ -f "$state/members.json" ]; then
        set -- "$@" --members "$state/members.json"
    fi
    if [ -n "${TEAMMATES_GITHUB_CLIENT_ID:-}" ]; then
        echo "GitHub sign-in enabled. Run 'just access list' to review accounts."
    elif [ ! -f "$state/members.json" ]; then
        echo "WebSocket access disabled. Set TEAMMATES_GITHUB_CLIENT_ID and restart to enable GitHub sign-in."
    fi
    exec cargo run -p teammates --locked -- serve "$@"

# Review GitHub users, grant access to specific items, or revoke access.
[positional-arguments]
access +args:
    #!/bin/sh
    set -eu
    state="${TEAMMATES_STATE:-$HOME/.local/state/teammates/demo}"
    exec cargo run -p teammates --quiet --locked -- access --socket "$state/owner.sock" "$@"

release:
    cargo build --release --locked

# Regenerate the SQLite reference after changing a migration or runtime schema.
schema:
    TEAMMATES_WRITE_SCHEMA=1 cargo test --locked -p teammates --test schema

# Fail if the checked-in DDL differs from a clean migration.
schema-check:
    cargo test --locked -p teammates --test schema

check: fmt-check clippy schema-check

legacy:
    cargo build --locked -p teammates-legacy

test: build legacy
    cargo test --workspace --locked
    python3 tests/protocol.py
    python3 tests/workspace.py
    python3 tests/acp.py
    python3 tests/treesitter.py
    nvim --headless -u NONE -l tests/neovim.lua
    nvim --headless -u NONE -l tests/neovim_integration.lua
    TEAMMATES_BIN="$PWD/target/debug/teammates" nvim --headless -u NONE -l tests/neovim_treesitter.lua
    TEAMMATES_BIN="$PWD/target/debug/teammates" nvim --headless -u NONE -l tests/neovim_workspace.lua

extension:
    cd extensions/vscode && npm ci && npm run typecheck && npm test && npm run package

shared: build legacy
    python3 tests/shared.py
    TEAMMATES_BIN="$PWD/target/debug/teammates" nvim --headless -u NONE -l tests/neovim_offline.lua

host: build legacy extension
    cd extensions/vscode && npm run host

# Build both sides of the F5 session, including JS dependencies on first use.
debug-build:
    cargo build --locked --target-dir target
    cd extensions/vscode && if [ ! -x node_modules/.bin/tsc ]; then npm ci; fi
    cd extensions/vscode && npm run build

# Open the same private development workspace without attaching the debugger.
debug: debug-build
    "${CODE_BIN:-code}" --new-window --extensionDevelopmentPath="$PWD/extensions/vscode" "$PWD/.vscode/teammates.code-workspace"

# Join this checkout's running F5 or just debug session with Neovim.
debug-nvim file='README.md':
    nvim --clean -n -c 'luafile .vscode/debug-nvim.lua' -- {{quote(file)}}

# Print a private development socket and serve until Ctrl+C or stdin EOF.
debug-server:
    cargo run -p teammates --locked -- debug-server --root "$PWD"
