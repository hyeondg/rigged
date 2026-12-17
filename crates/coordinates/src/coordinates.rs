//! Coordinate conversions for a single immutable Teammates revision.
//!
//! All selections cross module boundaries as half-open UTF-8 byte ranges.
//! A caret is an empty range. Resolve [Anchors] against the requested Loro
//! frontier before querying its matching rope, syntax tree or LSP mirror.
//! Zed anchor timestamps belong to a local buffer history. Rebuilding that
//! buffer from a projection does not preserve those timestamps.
//!
//! # Public API
//!
//! - Decode [selection], then [validate] against the owning rope. Read with
//!   [text_in] or [slice()]. Use [line_count], [lines] and [matches_text] for snapshots.
//! - [encloses] admits a caret at the end. [overlaps] and [search_end] use
//!   half-open index bounds, so the same caret falls outside a nonempty span.
//! - [Anchors] tracks a selection across revisions. [Resolution] distinguishes
//!   missing history from a [Projection], which can include a deleted selection.
//! - [EditBatch] validates [Edit] values before projection and application.
//!   [initialize] seeds empty text. [replace] diffs a full replacement.
//! - [lsp] converts negotiated wire positions. [syntax] adapts Tree-sitter
//!   byte input, node ranges and edits to a cached tree.
//!
//! # Example
//!
//!     use coordinates::lsp::{Encoding, Lines};
//!     use serde_json::json;
//!     let mirror = Lines::new("a🙂b".into());
//!     let selection = json!({"start":{"line":0,"character":1},"end":{"line":0,"character":3}});
//!     assert_eq!(mirror.range(&selection, Encoding::Utf16), Some(1..5));

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::ops::Range;
use text::Rope;

mod anchor;
mod edit;
pub mod lsp;
pub mod syntax;
pub use anchor::{Anchors, Projection, Resolution};
pub use edit::{Edit, EditBatch, initialize, replace};

/// A zero-based, end-exclusive UTF-8 selection within one revision.
pub type ByteRange = Range<usize>;

/// Decode protocol fields. The caller must validate against the referenced text.
pub fn selection(input: &Value) -> Result<ByteRange> {
    let offset = |key: &str| {
        input[key]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .with_context(|| format!("invalid_params: {key} must be a nonnegative byte offset"))
    };
    let range = offset("start")?..offset("end")?;
    ensure!(
        range.start <= range.end,
        "invalid_params: reversed selection"
    );
    Ok(range)
}

/// Reject offsets outside the snapshot and positions inside a code point.
pub fn validate(rope: &Rope, range: &ByteRange) -> Result<()> {
    ensure!(
        range.start <= range.end
            && range.end <= rope.len()
            && rope.is_char_boundary(range.start)
            && rope.is_char_boundary(range.end),
        "invalid_params: range must be ordered UTF-8 byte boundaries within the document"
    );
    Ok(())
}

/// Read only the selected rope chunks.
pub fn text_in(rope: &Rope, range: ByteRange) -> Result<String> {
    validate(rope, &range)?;
    Ok(rope.chunks_in_range(range).collect())
}

/// Read a UTF-8 selection, rejecting invalid bounds.
pub fn slice<'a>(text: &'a str, range: &ByteRange) -> Option<&'a str> {
    text.get(range.clone())
}

/// Check containment, allowing a caret at either endpoint.
pub fn encloses(outer: &ByteRange, inner: &ByteRange) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

/// Upper bound for interval indexes only. A caret occupies one search
/// coordinate, even at EOF. Never use this endpoint to slice text.
pub fn search_end(range: &ByteRange) -> usize {
    if range.is_empty() {
        range.start.saturating_add(1)
    } else {
        range.end
    }
}

/// Test intersection of validated ranges. Two carets intersect at equal offsets.
/// A caret intersects a nonempty span at its start but not at its end.
pub fn overlaps(a: &ByteRange, b: &ByteRange) -> bool {
    a.start < search_end(b) && b.start < search_end(a)
}

/// Count lines, including the empty line after a trailing LF.
pub fn line_count(rope: &Rope) -> usize {
    rope.max_point().row as usize + 1
}

/// Compare an immutable projection with a captured or replicated preimage
/// without allocating a second contiguous copy.
pub fn matches_text(rope: &Rope, expected: &str) -> bool {
    rope.chunks().equals_str(expected)
}

/// Copy logical lines without flattening the full snapshot first.
pub fn lines(rope: &Rope) -> Vec<String> {
    let mut lines = Vec::with_capacity(line_count(rope));
    let mut source = rope.chunks().lines();
    while let Some(line) = source.next() {
        lines.push(line.to_owned());
    }
    lines
}
