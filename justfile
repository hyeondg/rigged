default:
    @just --list

build:
    cargo build --locked

test-rig: build
    cargo build --locked --manifest-path agents/rig/Cargo.toml
    python3 tests/rig_agent.py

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
    state="${RIGGED_STATE:-$HOME/.local/state/rigged/demo}"
    mkdir -p "$state"
    set -- --root "$PWD" --db "$state/state.sqlite3" --socket "$state/owner.sock" --listen "127.0.0.1:$port"
    printf 'Owner socket: %s\nWebSocket origin: http://127.0.0.1:%s\n' "$state/owner.sock" "$port"
    if [ -f "$state/members.json" ]; then
        set -- "$@" --members "$state/members.json"
    fi
    if [ -n "${RIGGED_GITHUB_CLIENT_ID:-}" ]; then
        echo "GitHub sign-in enabled. Run 'just access list' to review accounts."
    elif [ ! -f "$state/members.json" ]; then
        echo "WebSocket access disabled. Set RIGGED_GITHUB_CLIENT_ID and restart to enable GitHub sign-in."
    fi
    exec cargo run --locked -- serve "$@"

# Review GitHub users, grant access to specific items, or revoke access.
[positional-arguments]
access +args:
    #!/bin/sh
    set -eu
    state="${RIGGED_STATE:-$HOME/.local/state/rigged/demo}"
    exec cargo run --quiet --locked -- access --socket "$state/owner.sock" "$@"

release:
    cargo build --release --locked

check:
    cargo fmt --all -- --check
    cargo clippy --locked --all-targets -- -D warnings

test: build
    cargo test --locked
    python3 tests/protocol.py
    python3 tests/workspace.py
    python3 tests/acp.py
    python3 tests/treesitter.py
    nvim --headless -u NONE -l tests/neovim.lua
    nvim --headless -u NONE -l tests/neovim_integration.lua
    RIGGED_BIN="$PWD/target/debug/rigged" nvim --headless -u NONE -l tests/neovim_treesitter.lua
    RIGGED_BIN="$PWD/target/debug/rigged" nvim --headless -u NONE -l tests/neovim_workspace.lua

extension:
    cd extensions/vscode && npm ci && npm run typecheck && npm test && npm run package

shared: build
    python3 tests/shared.py
    RIGGED_BIN="$PWD/target/debug/rigged" nvim --headless -u NONE -l tests/neovim_offline.lua

host: build extension
    cd extensions/vscode && npm run host

# Build both sides of the F5 session, including JS dependencies on first use.
debug-build:
    cargo build --locked --target-dir target
    cd extensions/vscode && if [ ! -x node_modules/.bin/tsc ]; then npm ci; fi
    cd extensions/vscode && npm run build

# Open the same private development workspace without attaching the debugger.
debug: debug-build
    "${CODE_BIN:-code}" --new-window --extensionDevelopmentPath="$PWD/extensions/vscode" "$PWD/.vscode/rigged.code-workspace"

# Join this checkout's running F5 or just debug session with Neovim.
debug-nvim file='README.md':
    nvim --clean -n -c 'luafile .vscode/debug-nvim.lua' -- {{quote(file)}}

# Print a private development socket and serve until Ctrl+C or stdin EOF.
debug-server:
    cargo run --locked -- debug-server --root "$PWD"
