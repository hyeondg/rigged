# Historical protocol fixture

The `teammates-legacy` package is excluded from production builds.
It exercises historical v1 request fingerprints, old editor behavior, the
retired chat adapter, database upgrades and recovery of ambiguous effects.
Build with `cargo build --workspace --locked` for the Python and Neovim
regression suites. Use disposable databases. Starting the historical fixture
can recover jobs and activate plans.

The fixture compiles the production [coordinator](../../crates/automation/src/coordinator.rs)
and [confirmation handler](../../crates/automation/src/confirmation.rs)
against the old dispatcher. Production setup uses the [workspace owner](../../crates/teammates/README.md)
and [automation client](../../crates/automation/README.md).
