//! One syntax tree per recently used document. Trees stay inside the grammar
//! that owns their native language and never escape with the public evidence.

use std::collections::VecDeque;
use std::sync::Arc;

use tree_sitter::{InputEdit, Point, Tree};

use super::ParsedDocument;
use super::index::SymbolIndex;

const MAX_DOCUMENTS: usize = 16;
const MAX_TEXT_BYTES: usize = 4 * 1024 * 1024;
const MAX_OCCURRENCES: usize = 50_000;

#[derive(Default)]
pub(super) struct SyntaxCache {
    entries: VecDeque<(Arc<ParsedDocument>, Tree)>,
}

pub(super) enum Lookup {
    Hit(Arc<ParsedDocument>),
    Edited(Tree, Arc<SymbolIndex>),
    Miss,
}

impl SyntaxCache {
    pub fn hit(&mut self, id: &str, path: &str, content_hash: &str) -> Option<Arc<ParsedDocument>> {
        let position = self.entries.iter().position(|(doc, _)| {
            doc.document_id == id && doc.path == path && doc.content_hash == content_hash
        })?;
        let entry = self.entries.remove(position)?;
        let parsed = Arc::clone(&entry.0);
        self.entries.push_front(entry);
        Some(parsed)
    }

    pub fn lookup(&mut self, id: &str, path: &str, text: &str) -> Lookup {
        let Some(position) = self
            .entries
            .iter()
            .position(|(doc, _)| doc.document_id == id && doc.path == path)
        else {
            return Lookup::Miss;
        };
        let Some((doc, tree)) = self.entries.remove(position) else {
            return Lookup::Miss;
        };
        let result = if doc.text == text {
            Lookup::Hit(Arc::clone(&doc))
        } else {
            // Edit a copy. A cancelled parse must leave the cached tree usable.
            let mut edited = tree.clone();
            edited.edit(&replacement(&doc.text, text));
            Lookup::Edited(edited, Arc::clone(&doc.symbols))
        };
        self.entries.push_front((doc, tree));
        result
    }

    pub fn insert(&mut self, parsed: Arc<ParsedDocument>, tree: Tree) {
        self.entries
            .retain(|(doc, _)| doc.document_id != parsed.document_id);
        self.entries.push_front((parsed, tree));
        let mut bytes = 0;
        let mut occurrences = 0;
        self.entries.truncate(MAX_DOCUMENTS);
        let keep = self
            .entries
            .iter()
            .take_while(|(doc, _)| {
                bytes += doc.text.len();
                occurrences += doc.occurrences.len() + doc.references.len();
                bytes <= MAX_TEXT_BYTES && occurrences <= MAX_OCCURRENCES
            })
            .count();
        self.entries.truncate(keep);
    }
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
