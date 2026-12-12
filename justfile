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
    nvim --headless -u NONE -l tests/neovim.lua
    nvim --headless -u NONE -l tests/neovim_integration.lua
