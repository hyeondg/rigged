# Zed source provenance

Copied from [zed-industries/zed at 7de85334f17d1260bd7b1ab88657028a2973f9d9](https://github.com/zed-industries/zed/tree/7de85334f17d1260bd7b1ab88657028a2973f9d9/crates)
on 2026-12-17. Copyright Zed Industries, Inc. and contributors.

| Upstream directory | Local directory | License |
| --- | --- | --- |
| `crates/text/src` | [text/src](text/src) | [GPL-3.0-or-later](LICENSE-GPL) |
| `crates/rope/src` | [rope/src](rope/src) | [GPL-3.0-or-later](LICENSE-GPL) |
| `crates/clock/src` | [clock/src](clock/src) | [GPL-3.0-or-later](LICENSE-GPL) |
| `crates/collections/src` | [collections/src](collections/src) | [Apache-2.0](LICENSE-APACHE) |
| `crates/ztracing_macro/src` | [ztracing_macro/src](ztracing_macro/src) | [Apache-2.0](LICENSE-APACHE) |

## Local changes

The production Rust source is copied directly. The contents of upstream
`text/src/tests.rs` and `collections/src/vecmap_tests.rs` are inlined in
their parent modules. The nested Cargo workspace supplies standalone
manifests, pins the published GPUI SumTree and utility crates to 0.3.0
and uses Zed’s own instrumentation macro with tracing disabled. The
formatter preserves the upstream Rust sources.

These crates serve as path dependencies of Teammates. Zed’s editor-specific
test harness, dev dependencies, test-support features and benchmarks are
outside this build. Run `cargo test --workspace --locked` from the Teammates
repository root to exercise these dependencies through the inline Teammates
document, replication, selection and language-service tests.
