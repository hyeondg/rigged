//! Tree-sitter uses LF rows and UTF-8 byte columns regardless of LSP encoding.
use crate::ByteRange;
use tree_sitter::{InputEdit, Node, Point, Tree};

/// Half-open byte span within the exact revision parsed by this node.
pub fn range(node: Node<'_>) -> ByteRange {
    node.byte_range()
}

/// Parser input is a byte stream. A parser may resume within a code point.
pub fn input(text: &str, offset: usize) -> &[u8] {
    text.as_bytes().get(offset..).unwrap_or_default()
}

/// Map a selection to Tree-sitter rows and byte columns on a Zed projection.
pub fn points(rope: &text::Rope, bytes: ByteRange) -> anyhow::Result<std::ops::Range<Point>> {
    crate::validate(rope, &bytes)?;
    let point = |offset| {
        let position = rope.offset_to_point(offset);
        Point::new(position.row as usize, position.column as usize)
    };
    Ok(point(bytes.start)..point(bytes.end))
}

/// Edit a copy so a failed reparse leaves the cached source tree usable.
pub fn edited(tree: &Tree, before: &str, after: &str) -> Tree {
    let mut copy = tree.clone();
    copy.edit(&replacement(before, after));
    copy
}

// A single replacement between exact common boundaries covers disjoint edits,
// merged CRDT changes, undo and reads moving backwards through history.
fn replacement(before: &str, after: &str) -> InputEdit {
    let start = before
        .chars()
        .zip(after.chars())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum::<usize>();
    let suffix = before[start..]
        .chars()
        .rev()
        .zip(after[start..].chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum::<usize>();
    let old_end = before.len() - suffix;
    let new_end = after.len() - suffix;
    InputEdit {
        start_byte: start,
        old_end_byte: old_end,
        new_end_byte: new_end,
        start_position: point(&before[..start]),
        old_end_position: point(&before[..old_end]),
        new_end_position: point(&after[..new_end]),
    }
}

fn point(prefix: &str) -> Point {
    // Tree-sitter counts LF rows and byte columns, including multibyte text.
    Point::new(
        prefix.bytes().filter(|b| *b == b'\n').count(),
        prefix
            .rsplit_once('\n')
            .map_or(prefix.len(), |(_, tail)| tail.len()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splice_uses_byte_columns_and_complete_code_points() {
        let edit = replacement("한\n🙂éx", "한\n🙂ê\n한x");
        assert_eq!(edit.start_position, Point::new(1, 4));
        assert_eq!(edit.old_end_position, Point::new(1, 6));
        assert_eq!(edit.new_end_position, Point::new(2, 3));
        assert_eq!(
            (edit.start_byte, edit.old_end_byte, edit.new_end_byte),
            (8, 10, 14)
        );
    }
}
