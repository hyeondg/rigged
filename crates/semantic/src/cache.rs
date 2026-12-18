//! One syntax tree per recently used document. Trees stay inside the grammar
//! that owns their native language and never escape with the public evidence.

use std::collections::VecDeque;
use std::sync::Arc;

use tree_sitter::Tree;

use super::index::SymbolIndex;
use super::{ParsedDocument, SemanticIndex};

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
    pub fn hit(
        &mut self,
        id: &str,
        path: &str,
        content_hash: &str,
        frontiers: &str,
    ) -> Option<Arc<ParsedDocument>> {
        let position = self.entries.iter().position(|(doc, _)| {
            doc.document_id == id && doc.path == path && doc.content_hash == content_hash
        })?;
        let mut entry = self.entries.remove(position)?;
        SemanticIndex::retag(&mut entry.0, frontiers);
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
            let edited = coordinates::syntax::edited(&tree, &doc.text, text);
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
