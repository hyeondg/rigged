# coordinates

Use this crate whenever a selection crosses between Loro history, a Zed
rope, a Tree-sitter tree or a language server. Its common representation
is `ByteRange`, a zero-based, half-open UTF-8 byte range in **one specific
revision**. The caller supplies the document and revision. A byte range
alone cannot identify either.

## Translating a selection

Consider the emoji in `a🙂b` on the first line. The following coordinates
all select the same text.

| Consumer | Start | Exclusive end |
| --- | --- | --- |
| Rope, UTF-8 LSP and Tree-sitter byte column | 1 | 5 |
| UTF-16 LSP character | 1 | 3 |
| UTF-32 LSP character and Loro scalar index | 1 | 2 |

[coordinates.rs](src/coordinates.rs) separates decoding from validation.
`selection` checks that `start` and `end` are ordered nonnegative offsets.
`validate` checks the rope bounds and both UTF-8 boundaries. `text_in`
performs that check before collecting the selected chunks.

```rust
use coordinates::lsp::Encoding;
use serde_json::json;
use text::{Buffer, BufferId, ReplicaId};

fn example() -> anyhow::Result<()> {
    let snapshot = Buffer::new(ReplicaId::LOCAL, BufferId::new(1)?, "a🙂b")
        .into_snapshot();
    let wire = json!({
        "start": {"line": 0, "character": 1},
        "end": {"line": 0, "character": 3}
    });
    assert_eq!(Encoding::Utf16.range_from_lsp(&snapshot, &wire), Some(1..5));
    assert_eq!(coordinates::text_in(snapshot.as_rope(), 1..5)?, "🙂");
    Ok(())
}
```

[lsp.rs](src/lsp.rs) uses the negotiated encoding. Reject positions inside
a surrogate pair or a CRLF terminator. [syntax.rs](src/syntax.rs) counts
LF rows and byte columns. `syntax::input` may return bytes starting inside
a code point because the parser consumes a byte stream. `syntax::edited`
applies a single splice to a copy of the old tree. Pass that copy into the
next parse and retain the original until the parse succeeds.

## Tracking the same selection after an edit

[anchor.rs](src/anchor.rs) stores a fallback cursor and compressed spans
of original Loro insertion identities. Local Zed timestamps can change
when the projection is rebuilt. To track a selection across revisions,
call `Anchors::capture` on the source text and `resolve` on the requested
Loro checkout with the same text container key.

| Observation | Interpretation |
| --- | --- |
| `Resolution::Unavailable` | Required history is missing. Keep the evidence unresolved. |
| `Located` with zero original scalars | The original selection was a caret. |
| `is_partially_deleted()` | Some original identities survived. Inspect the projected span. |
| `is_deleted()` | All selected identities disappeared. The fallback locates the collapsed selection. |

Inserting text just outside the original selection leaves it outside the
projected span. Inserting between surviving characters can enlarge the
span without increasing `surviving_count`. Deleting and retyping the same
quote creates new identities. Counts refer to Unicode scalars.

A caret at `5..5` is enclosed by `1..5` but does not overlap it. Use
`encloses` for containment and `overlaps` for interval lookup.
`search_end` gives carets a searchable extent, even at EOF. Never slice
text with that synthetic upper bound.

## Applying a batch

1. Build `Edit` values relative to one immutable preimage.
   [EditBatch::new](src/edit.rs) sorts 1–1024 edits in place and checks
   boundaries, overlap, equal starts, NULs and the caller's byte limit.
2. Use `snapshot()` to preview the new rope. The carriage-return path
   preserves bytes that would otherwise be normalized by the buffer.
3. Verify the target document and checkout before `apply()`. It checks
   byte length only and applies edits from right to left. Equal lengths
   cannot prove equal content. The caller owns commit and rollback.

Use `initialize` to seed an empty Loro text and `replace` for a full-text
update that should retain unchanged insertion identities.

## Verification

From the repository root, run the unit tests and the focused integration
test in [round_trip.rs](tests/round_trip.rs).

```sh
cargo test --locked -p coordinates
cargo test --locked -p coordinates --test round_trip
```

The integration test follows `café` through a prefix insertion, a suffix
at the selection boundary, two Loro checkouts, three LSP encodings and
an incremental parse. See [workspace](../workspace/README.md) for evidence
ownership and [semantic](../semantic/README.md) for syntax caching.
