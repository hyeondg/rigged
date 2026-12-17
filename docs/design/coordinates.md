# Text coordinates and selection identity

A selection has a document, a thread version and a half-open UTF-8 byte range.
Only the first two identify the snapshot. The Rust alias `ByteRange` is
`Range<usize>` and carries neither identity. Callers must pin the version
before interpreting offsets. An empty range is a caret, including at EOF.

## What the two histories represent

[Loro 1.20](https://docs.rs/loro/1.20.0/loro/struct.LoroText.html) exposes
`get_cursor` in Unicode scalar positions and `convert_pos` for translating
byte offsets. A cursor identifies a container, an optional insertion ID and
a side. A document resolves that ID at its checked-out frontier. On deletion,
Loro can return a replacement cursor. A replacement marks the original
insertion as lost even if the same glyph was inserted again.

[Zed Anchor](../../vendor/zed/text/src/anchor.rs) carries the local buffer
ID, insertion timestamp, insertion-relative byte offset and bias.
[BufferSnapshot](../../vendor/zed/text/src/text.rs) builds an inward-facing
selection with `anchor_range_inside` and checks the timestamp with
`can_resolve`. This works within a buffer lineage. Teammates rebuilds
buffers from visible text. Reusing a buffer ID cannot reconstruct that
lineage. Never persist Zed timestamps or convert a Loro ID into a Zed
timestamp. Resolve to bytes and construct any local anchors on the matching
snapshot. A local caret uses the same biased anchor twice.

[Zed Rope](../../vendor/zed/rope/src/rope.rs) uses tree summaries to map
byte offsets to points and UTF-16 points. These positions describe visible
text. Identical ropes can have different Loro insertion histories, so
sharing a rope by content does not authorize sharing resolved annotations.

## Conversions

| Consumer | Native representation | Adapter |
|---|---|---|
| Persisted annotations | One fallback cursor and compressed `IdSpan` runs | [anchor.rs](../../crates/coordinates/src/anchor.rs) |
| Rope, snapshot, interval indexes | `Range<usize>` in UTF-8 bytes, local `Range<Anchor>` | [coordinates.rs](../../crates/coordinates/src/coordinates.rs) |
| Language servers | Zero-based row and negotiated UTF-8, UTF-16 or UTF-32 column | [lsp.rs](../../crates/coordinates/src/lsp.rs) |
| Syntax trees | Node byte range and `Range<Point>` with LF rows and byte columns | [syntax.rs](../../crates/coordinates/src/syntax.rs) |
| Edits | Original byte range plus replacement text | [edit.rs](../../crates/coordinates/src/edit.rs) |

For `/*🙂*/ fn café() {}`, the name starts at byte 12, UTF-16 column 10
and scalar column 9. Its byte range is `12..17`. Tree-sitter reports column
12. A server using the default UTF-16 encoding reports column 10. Passing
one number directly to the other provider selects different text.

The LSP adapter rejects a split surrogate pair, a split CRLF, an invalid
row or a column that would silently clip. The Tree-sitter input callback
can return raw bytes from inside a code point. A user selection cannot
start there. Interval indexes give empty ranges one search coordinate
without extending the corresponding text slice.

## Read and write paths

1. [Workspace capture](../../crates/workspace/src/anchor.rs) reads the
   versioned quote. The coordinate layer records one right-biased fallback cursor
   and groups contiguous counters by peer. The wire fields remain
   `start`, `end`, `start_cursor`, `end_cursor`, `range_policy` and
   `origins`. Both cursor fields encode the fallback. Older records use
   the start cursor, including carets with opposing biases. Peer IDs remain
   decimal strings. Import checks new targets against their authored checkout
   when available, including the original quote and ordered insertion IDs.
2. On read, surviving original IDs bound a nonempty selection. Insertions
   inside it are included, outer insertions are excluded. Total deletion
   collapses the span to the fallback. A caret uses the same fallback.
   Missing history yields `Unavailable`. Invalid bounds are errors.
   The workspace reports ambiguity for competing binding claims.
3. [Mutation dispatch](../../crates/workspace/src/crdt.rs) validates the
   authored version. One batch validates and sorts ranges against that
   preimage. Zed projects the postimage, Loro applies edits right to left,
   and the owner checks equality before publishing. Whole-document
   replacement uses Loro's refined diff to preserve unchanged identities.
   Transactions, undo policy and authorization remain with the owner.
4. [Syntax cache](../../crates/semantic/src/cache.rs) edits a copy of the
   old tree using the common UTF-8 prefix and suffix of the two snapshots.
   This covers disjoint edits, imports and backward history reads. Grammar
   selection, query execution and symbol classification stay in semantic.
5. [LSP transport](../../crates/service/src/lsp_transport.rs) maintains a
   rope per mirrored document. Incoming links use the destination mirror
   for target ranges and the source mirror for origin ranges.

The VS Code and Neovim clients still translate native editor selections
at the protocol boundary. The Rust owner checks received byte ranges.
Subscription cursors and pagination tokens address events, not text.

## Regression tests

[round_trip.rs](../../crates/coordinates/tests/round_trip.rs) exercises one
selection through a real Rust syntax tree, Zed anchor resolution, LSP,
a multi-edit batch, current and historical Loro reads, and reparsing.
Run `cargo test --locked -p coordinates -p semantic -p workspace` for this
test and the existing concurrent history and wire compatibility suites.
