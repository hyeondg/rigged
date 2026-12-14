default:
    @just --list

build:
    cargo build --locked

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
