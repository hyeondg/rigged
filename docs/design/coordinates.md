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
timestamp. Resolve to bytes and read the matching snapshot directly.

[Zed Rope](../../vendor/zed/rope/src/rope.rs) uses tree summaries to map
byte offsets to points and UTF-16 points. These positions describe visible
text. Identical ropes can have different Loro insertion histories, so
sharing a rope by content does not authorize sharing resolved annotations.

## Conversions

| Consumer | Native representation | Adapter |
|---|---|---|
| Persisted annotations | One fallback cursor and compressed `IdSpan` runs | [anchor.rs](../../crates/coordinates/src/anchor.rs) |
| Rope, snapshot, interval indexes | `Range<usize>` in UTF-8 bytes | [coordinates.rs](../../crates/coordinates/src/coordinates.rs) |
| Language servers | Zero-based row and negotiated UTF-8, UTF-16 or UTF-32 column | [lsp.rs](../../crates/coordinates/src/lsp.rs) |
| Syntax trees | Node byte ranges and `InputEdit` with LF rows and byte columns | [syntax.rs](../../crates/coordinates/src/syntax.rs) |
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
5. [LSP transport](../../crates/service/src/lsp_transport.rs) retains the
   shared immutable document and server version for each URI. Incremental
   replacements use the previous snapshot. Incoming links use the destination
   snapshot for target ranges and the source snapshot for origin ranges.

The VS Code and Neovim clients still translate native editor selections
at the protocol boundary. The Rust owner checks received byte ranges.
Subscription cursors and pagination tokens address events, not text.

## Regression tests

[round_trip.rs](../../crates/coordinates/tests/round_trip.rs) exercises one
selection through a real Rust syntax tree, a pinned rope, LSP,
a multi-edit batch, current and historical Loro reads, and reparsing.
Run `cargo test --workspace --locked` for this
test and the existing concurrent history and wire compatibility suites.

## API and invariant audit

The crate has three direct production consumers, workspace, semantic and
service. The tables follow calls through private functions and Serde adapters.
P0 protects correctness or stored data, P1 reduces the public surface, and P2
identifies optional cleanup or measurement. Risk describes what could break
if the entity is removed or its contract changes. “Consider” marks work left
for a separate decision.

### Public surface

Import the following names from `coordinates`. The `anchor` and `edit` modules
are private. Their public types and functions are re-exported at the root.

| Task | Public entry points | Caller obligation |
|---|---|---|
| Decode and read | `ByteRange`, `selection`, `validate`, `text_in`, `slice` | Supply the snapshot named by the request. Check raw ranges before indexing. |
| Compare intervals | `encloses`, `overlaps`, `search_end` | Use ordered ranges in the same snapshot. Never slice at an artificial search end. |
| Inspect a rope | `line_count`, `matches_text` | Compare text separately from document identity and history. |
| Track a selection | `Anchors::{capture, validate, verify_at_origin, resolve}`, `Resolution`, `Projection::{is_deleted, is_partially_deleted}` | Supply the correct Loro root and checkout. Validate imported records before resolution. |
| Change text | `Edit`, `EditBatch::{new, snapshot, apply}`, `initialize`, `replace` | Pin the preimage, enforce permissions and commit or roll back the transaction. |
| Exchange LSP positions | `lsp::Encoding::{parse, name, point_to_lsp, full_range, range_from_lsp}` | Use the encoding negotiated by this server and the mirror for the relevant URI and version. |
| Parse source | `syntax::{input, range, edited}` | Pair the old tree with its source. Reparse after editing the copy. |

### Surface changes and migration

| Priority | Change | Risk |
|---|---|---|
| P1 | Removed `local_anchors` and `local_bytes`. Their only caller was the round-trip test. Read the rope directly for one revision. Use `Anchors` for cross-revision selection identity. | Low within the repository. The old test also checked a foreign Zed buffer, a contract the crate no longer offers. |
| P1 | Removed `syntax::points`. Only the integration test requested an arbitrary rope range as two Tree-sitter points. Nodes already expose their positions. | Low. Keep the private point calculation for incremental edits. |
| P1 | Use `Encoding::full_range` for a replacement. To send another interval, validate it and encode its endpoints with `point_to_lsp`. | Low. The transport sends complete replacements. |
| P1 | Keep `Encoding::offset` private. Incoming links, symbols and lenses decode ordered pairs through `range_from_lsp`. | Low. External users of an isolated position would need a zero-width range. |
| P1 | Folded `Projection::is_original_caret` into `is_deleted`. The direct predicate is `original_count == 0`. | Low. Checking only `bytes.is_empty()` would misclassify deletions. |

These are Rust source changes. Stored anchors and editor protocol fields are
unchanged. A downstream Rust crate outside this workspace may need migration.

### Byte ranges, readers and indexes

Trace [mutation input](../../crates/workspace/src/mutation.rs) through
[Document](../../crates/workspace/src/document.rs), then compare the
[thread index](../../crates/workspace/src/thread.rs),
[semantic index](../../crates/semantic/src/index.rs) and
[LSP query filters](../../crates/service/src/lsp_query.rs).

| Priority | Entity and change | Invariant and risk |
|---|---|---|
| P0 | Keep `ByteRange = Range<usize>` as the common unit. `Edit::range` now uses the alias. | High. Half-open byte offsets carry no snapshot identity. A same-length revision can select unrelated text. |
| P0 | Keep `selection` followed by `validate`. | High. JSON decoding checks unsigned, representable, ordered endpoints. Only the rope can check EOF and UTF-8 boundaries. For example, `2..5` in `a🙂` passes decoding but splits the emoji. |
| P0 | Keep `text_in` for owned strings from rope chunks. | High. Workspace capture and resolution both need validated quotes, including empty ones. |
| P2 | Keep `slice` for now. Consider direct `str::get` if consolidating semantic readers. | Low. It adds no validation beyond `get`, but semantic selectors, registry, index and memory all use its borrowed, fallible result. |
| P0 | Keep `encloses` distinct from `overlaps`. | High. A symbol spanning `2..5` encloses `5..5` yet does not intersect it. Link validation and interval queries answer different questions. |
| P0 | Keep `search_end` shared by summary construction, pruning and overlap tests. | High. A caret at byte 5 occupies `5..6` for search only. Two equal carets must meet, including at EOF. Applying this expansion to text would select an extra byte. |
| P1 | Keep `line_count`. | Medium. Document metadata uses the last LF row plus one. Service snapshot capture needs actual strings, preserving a trailing empty line. Replacing this with `str::lines` loses that line. |
| P1 | Keep `matches_text` as a chunk comparison. | Medium. Projection reuse, integration checks and service selection compare full content without another flat copy. Equal text alone never proves equal CRDT history. |

### Persistent selection evidence

[Workspace capture and resolution](../../crates/workspace/src/anchor.rs)
own the document ID, path, version, original byte range and quote. The
[import loop](../../crates/workspace/src/workspace.rs) checks newly seen
annotations and bindings on a separate historical checkout.

| Priority | Entity and change | Invariant and risk |
|---|---|---|
| P0 | Keep `Anchors { fallback, origins }` and `capture`. | High. A single right-biased position covers both an original caret and total deletion. `None` means no original identities. Opposing biases in empty text can reverse endpoints after insertion. |
| P0 | Keep `scalar_range` and `capture_scalars` private. | High. Byte → scalar → byte must be exact at both ends. Capture and historical verification use identical bias and ID extraction. |
| P0 | Keep `Origins { spans, count }` and `Origins::capture`. | High. Compress adjacent counters only for the same peer in document order. `count` counts scalars, independently of byte length and run count. |
| P0 | Keep `Origins::from_stored`. | High. An empty vector denotes a caret. Reject negative, empty, reversed or overlapping runs and checked-sum overflow. Sort references for validation while retaining authored order for verification. |
| P0 | Keep `Origins::ids` and private `Anchors::original_count`. | High. Expand half-open counters in stored order. An absent collection yields zero. Comparing counts alone permits a different occurrence of identical text. |
| P0 | Keep `validate_container`, `Anchors::validate` and `verify_at_origin` separate. | High. A matching container and scalar count are structural checks. At the original checkout compare quote, encoded fallback and ordered IDs. Workspace checks scope. Unavailable history can defer verification. |
| P0 | Keep `cursor_position` and `resolve`. | High. Missing IDs, frontiers or history before a shallow root yield `Unavailable`. Other errors propagate. A replacement cursor marks a deleted origin under pinned Loro. Bounds span the minimum through one past the maximum survivor. Only zero survivors need the fallback position. |
| P0 | Keep `Resolution::{Located, Unavailable}` and the outer `Result`. | High. Missing evidence differs from invalid evidence. A located selection can be completely deleted. Concurrent binding claims remain a workspace decision. |
| P0 | Keep `Projection { bytes, original_count, surviving_count }`, `is_deleted` and `is_partially_deleted`. | High. Resolution produces `surviving_count <= original_count`. Zero of a positive count means deleted. A strict positive subset means partial deletion. With all IDs present, the workspace still compares quotes to detect internal insertions. |
| P2 | Consider read-only projection fields if additional producers appear. Benchmark `resolve` before adding an index. | Medium. Public fields permit inconsistent hand-built results. Compression saves storage, but resolution still performs one lookup per original scalar. |

### Persistence adapters

| Priority | Entity and change | Invariant and risk |
|---|---|---|
| P0 | Keep `StoredAnchors { cursors, policy, origins }`, `From<Anchors>` and `TryFrom<StoredAnchors>`. | High. Write the fallback twice for legacy readers. Decode both containers, require agreement, use the start and validate spans. Removing either field breaks existing readers. |
| P0 | Keep `RangePolicy::SurvivingOrigins` as a wire discriminator. | High. Missing policy defaults to the known behavior. Unknown policy names must fail. There is no runtime choice to dispatch. |
| P2 | Consider replacing `CursorRange { start, end }` with two renamed fields on `StoredAnchors`. | Medium. The remote Serde adapter keeps `start_cursor` and `end_cursor` separate from flattened byte fields. Test legacy reads and exact field names before changing this. |
| P0 | Keep `cursor_encoding::{serialize, deserialize}`. | High. Native Loro bytes pass through standard Base64. Reject malformed Base64 and native cursor encodings. |
| P0 | Keep `origin_encoding::{serialize, deserialize}` and `OriginSpan { peer, start, end }`. | High. Decimal peer strings preserve all 64 bits through JavaScript. Parse native counters here and enforce cross-span validity in `from_stored`. |

### Edits

Follow [workspace edit dispatch](../../crates/workspace/src/crdt.rs) from
`local_edit` or `replace_document` through `commit_document`.
[Integration verification](../../crates/workspace/src/integration.rs)
also uses the full-text replacement path.

| Priority | Entity and change | Invariant and risk |
|---|---|---|
| P0 | Keep `Edit { range, replacement }` and `EditBatch { buffer, edits, length }`. | High. Every edit borrows replacement text and addresses the same original snapshot. The batch holds sorted edits and predicted byte length. |
| P0 | Keep `EditBatch::new`. | High. Sort 1–1024 edits in place, validate byte boundaries, reject shared starts, overlap and NUL, and check replacement and final byte budgets. Adjacent spans are allowed. Validation can reorder the input on error. |
| P0 | Keep `snapshot` and the carriage-return branch. | High. Project from a cloned rope. Raw reverse splices preserve CR that ordinary Zed insertion would normalize. Check the predicted length before staging. |
| P0 | Keep `apply` separate from commit. | High. Right-to-left mutation preserves offsets. The length check cannot detect a different equal-length preimage. Workspace pins the authored version, checks hashes where supplied, compares the full postimage and owns rollback. |
| P0 | Keep `initialize` and `replace` separate. | High. Seeding requires empty text. Refined replacement preserves unchanged identities with a two-second diff timeout. Delete-all and reinsert would invalidate old discussions. |

### Provider boundaries

See [LSP transport](../../crates/service/src/lsp_transport.rs),
[LSP queries](../../crates/service/src/lsp_query.rs),
[syntax registry](../../crates/semantic/src/registry.rs) and
[syntax cache](../../crates/semantic/src/cache.rs).

| Priority | Entity and change | Invariant and risk |
|---|---|---|
| P0 | Keep `Encoding::{Utf8, Utf16, Utf32}`, `parse` and `name`. | High. Missing negotiation defaults to UTF-16. Reject unsupported encodings. Report the negotiated name in provider metadata. |
| P0 | Borrow `Document::snapshot()` from the shared document. | High. Each mirror belongs to one version and URI. Origin and destination ranges may require different ropes. |
| P0 | Keep `point_to_lsp` and private `splits_crlf`. | High. Reject invalid UTF-8 boundaries and the interior of CRLF. Use byte columns, UTF-16 units or scalar counts since LF. |
| P0 | Keep `full_range`. | High. Incremental replacement covers the old mirror from byte zero to its EOF, even when the new text is shorter. |
| P0 | Keep private `offset` and public `range_from_lsp`. | High. Reject invalid rows, clipped columns, split surrogates, split characters, CRLF interiors and reversed pairs. UTF-16 must round-trip exactly. UTF-32 scanning must stop at LF. |
| P2 | Consider using `Node::byte_range` directly in the registry instead of `syntax::range`. | Low. It is a pass-through with many production calls via the alias `node_range`. Preserve half-open offsets from the parsed snapshot. |
| P0 | Keep `syntax::input`. | High. Parser callbacks may resume inside a multibyte scalar. Return the byte suffix or empty input at EOF. A string slice would reject valid parser requests. |
| P0 | Keep `syntax::edited`, private `replacement` and `point`. | High. Edit a clone so a failed parse leaves the cache intact. Strip a common scalar prefix and a nonoverlapping suffix. Compute LF rows and UTF-8 byte columns for all three splice points. Reparse the copy before reading nodes. |

### Dependency boundary

The production dependencies in [Cargo.toml](../../crates/coordinates/Cargo.toml)
each have a direct role. `text` owns ropes and snapshots, `loro` owns replicated
identity and mutation, and `tree-sitter` owns parser types. `serde` and `base64`
encode persistent evidence. `serde_json` handles protocol values and `anyhow`
propagates validation and backend failures. Keep these dependencies (P1,
medium risk). The Rust grammar is a development dependency for the real
parser fixture. It adds no grammar selection policy to production.
