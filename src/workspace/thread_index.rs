use std::collections::BTreeMap;

use anyhow::Result;
use loro::LoroDoc;
use serde::Serialize;
use sum_tree::{ContextLessSummary, Item, SumTree};

use super::{DocumentSnapshot, OriginalRange, Workspace, integer, read_map, string, unsuperseded};

/// One native attachment at a requested frontier. A concurrent rebind can
/// yield several candidates for one discussion, even across documents.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ThreadSpan {
    pub start: usize,
    pub end: usize,
    pub annotation_id: String,
    pub claim_id: Option<String>,
    pub ambiguous: bool,
}

#[derive(Clone)]
pub struct Bounds {
    min_start: usize,
    max_end: usize,
}

impl ContextLessSummary for Bounds {
    fn zero() -> Self {
        Self { min_start: usize::MAX, max_end: 0 }
    }

    fn add_summary(&mut self, other: &Self) {
        self.min_start = self.min_start.min(other.min_start);
        self.max_end = self.max_end.max(other.max_end);
    }
}

// A genuine point occupies one search coordinate, including at EOF.
// No Rope slice is taken with this synthetic end.
fn search_end(start: usize, end: usize) -> usize {
    if start == end { start.saturating_add(1) } else { end }
}

impl Item for ThreadSpan {
    type Summary = Bounds;

    fn summary(&self, (): ()) -> Bounds {
        Bounds { min_start: self.start, max_end: search_end(self.start, self.end) }
    }
}

pub(super) struct ThreadIndex(SumTree<ThreadSpan>);

impl ThreadIndex {
    fn new(mut spans: Vec<ThreadSpan>) -> Self {
        spans.sort_unstable();
        Self(SumTree::from_iter(spans, ()))
    }

    fn intersecting(&self, start: usize, end: usize) -> Vec<ThreadSpan> {
        let end = search_end(start, end);
        self.0
            .filter::<_, ()>((), |bounds| bounds.min_start < end && bounds.max_end > start)
            .filter(|span| span.start < end && search_end(span.start, span.end) > start)
            .cloned()
            .collect()
    }
}

impl Workspace {
    fn build_thread_index(&self, doc: &LoroDoc, id: &str, document: &DocumentSnapshot) -> Result<ThreadIndex> {
        let mut bindings = BTreeMap::<String, Vec<_>>::new();
        for (key, claim) in read_map(doc, "bindings")? {
            bindings.entry(string(&claim, "annotation_id")?.to_owned()).or_default().push((key, claim));
        }
        let mut spans = Vec::new();
        for (annotation_id, annotation) in read_map(doc, "annotations")? {
            let active = unsuperseded(bindings.remove(&annotation_id).unwrap_or_default())?;
            let ambiguous = active.len() > 1;
            let mut add = |claim_id, value: &serde_json::Value| -> Result<()> {
                if value["document_id"].as_str() != Some(id) {
                    return Ok(());
                }
                let range: OriginalRange = serde_json::from_value(value.clone())?;
                let target = self.resolve_in(doc, &range, document)?;
                if matches!(
                    target["status"].as_str(),
                    Some("present_unchanged" | "present_modified" | "partially_deleted")
                ) {
                    spans.push(ThreadSpan {
                        annotation_id: annotation_id.clone(),
                        claim_id,
                        ambiguous,
                        start: integer(&target, "start")?,
                        end: integer(&target, "end")?,
                    });
                }
                Ok(())
            };
            if active.is_empty() {
                add(None, &annotation["original"])?;
            } else {
                for (claim_id, binding) in active {
                    add(Some(claim_id), &binding["target"])?;
                }
            }
        }
        Ok(ThreadIndex::new(spans))
    }

    /// Return all native and explicitly bound spans in deterministic range order.
    /// Resolve inferred semantic attachments separately from these native facts.
    pub fn threads_in(
        &mut self,
        document_id: &str,
        version: &str,
        start: usize,
        end: usize,
    ) -> Result<Vec<ThreadSpan>> {
        let doc = self.at_version(version)?;
        let document = self.projected(&doc, document_id)?;
        document.text_in(start, end)?;
        self.thread_matches(&doc, document_id, &document, start, end)
    }

    pub(super) fn thread_matches(
        &mut self,
        doc: &LoroDoc,
        document_id: &str,
        document: &DocumentSnapshot,
        start: usize,
        end: usize,
    ) -> Result<Vec<ThreadSpan>> {
        if document.retired {
            return Ok(Vec::new());
        }
        let current = super::version_of(&self.workspace_id, doc) == self.snapshot.version;
        if current && let Some(index) = self.thread_indexes.get(document_id) {
            return Ok(index.intersecting(start, end));
        }
        let index = self.build_thread_index(doc, document_id, document)?;
        let matches = index.intersecting(start, end);
        if current {
            self.thread_indexes.insert(document_id.to_owned(), index);
        }
        Ok(matches)
    }

    pub(super) fn invalidate_threads(&mut self, method: &str, document_id: Option<&str>) {
        match method {
            "annotation.reply" | "annotation.set_status" | "workspace.record" | "document.rename" => {}
            // A rebind can supersede any number of claims in different documents.
            "workspace.import" | "annotation.rebind" => self.thread_indexes.clear(),
            _ => {
                if let Some(id) = document_id {
                    self.thread_indexes.remove(id);
                } else {
                    self.thread_indexes.clear();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtered_tree_matches_exhaustive_selection_and_caret_search() {
        let mut spans = (0..600)
            .map(|i| {
                let start = (i * 43) % 101;
                ThreadSpan {
                    start,
                    end: start + (i * 17) % 49,
                    annotation_id: i.to_string(),
                    claim_id: None,
                    ambiguous: false,
                }
            })
            .collect::<Vec<_>>();
        spans.sort();
        let index = ThreadIndex::new(spans.clone());
        for start in 0..=150 {
            for end in [start, start + 1, start + 17, start + 80] {
                let expected = spans
                    .iter()
                    .filter(|span| {
                        let in_selection = |p| if start == end { p == start } else { start <= p && p < end };
                        if span.start == span.end {
                            in_selection(span.start)
                        } else {
                            (span.start..span.end).any(in_selection)
                        }
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                assert_eq!(index.intersecting(start, end), expected, "{start}..{end}");
            }
        }
        assert!(ThreadIndex::new(vec![]).intersecting(0, 0).is_empty());
    }
}
