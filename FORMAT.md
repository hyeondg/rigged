# Formatting Teammates changes

Before finishing a change, run the formatter for **each subproject you touched**.
Start at the repository root. For Lua, Python and VS Code, replace the example
paths with the files you edited. Include new files and tests. Skip generated
output, dependencies and unrelated files.

## Rust workspace (`crates/`)

Run the nightly formatter from the repository root to apply `rustfmt.toml`
to every member, including integration tests. Install it with
`rustup toolchain install nightly --profile minimal --component rustfmt`.
Use the pinned toolchain in `rust-toolchain.toml` for builds and Clippy.

```sh
just fmt
just fmt-check
```

Without Just, run `cargo +nightly fmt --all` to apply changes and
`cargo +nightly fmt --all -- --check` to verify them. Use `just check`
to check formatting and run Clippy together.

## Neovim client (`lua/`, `plugin/` and Lua tests)

Use StyLua in LuaJIT mode with two spaces and a preference for single quotes.
The npm package supplies the executable without adding a project dependency.

```sh
format_lua() {
  npx --yes @johnnymorganz/stylua-bin@2.7.0 --syntax LuaJIT \
    --indent-type Spaces --indent-width 2 --quote-style AutoPreferSingle "$@"
}
format_lua --verify lua/teammates/init.lua plugin/teammates.lua tests/neovim.lua
format_lua --check lua/teammates/init.lua plugin/teammates.lua tests/neovim.lua
```

If the check shows another formatting change, repeat the write and check
commands. Investigate any verification error before continuing.

## VS Code extension (`extensions/vscode/`)

Use Node.js 24 and the extension's pinned Prettier. Run `npm ci` inside
`extensions/vscode/` on first setup or when the lockfile changes. Paths in
this block are relative to the extension directory.

```sh
(
  cd extensions/vscode || exit 1
  npx --no-install prettier --write src/core.ts test/core.test.js
  npx --no-install prettier --check src/core.ts test/core.test.js
)
```

## Python integration tests (`tests/*.py`)

Use Ruff for Python files. Lua tests in the same directory use StyLua above.

```sh
ruff format tests/shared.py
ruff format --check tests/shared.py
```

## Final review

Run `git diff --check` and inspect the diff for unrelated edits. For staged
changes, also run `git diff --cached --check`. Report any formatter that
could not run or any check that still fails.
