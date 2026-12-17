use std::collections::BTreeMap;
use std::ops::Range;

use anyhow::Result;
use coordinates::search_end;
use loro::LoroDoc;
use protocol::{AnnotationId, ClaimId, DocumentId, Method, Version};
use serde::Serialize;
use serde_json::Value;
use sum_tree::{ContextLessSummary, Item, SumTree};
#[cfg(test)]
use uuid::Uuid;

use super::{AnchoredRange, Document, Thread, read_map, require_record, string, unsuperseded};

/// One native attachment at a requested frontier. A concurrent rebind can
/// yield several candidates for one discussion, even across documents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThreadSpan {
    #[serde(flatten)]
    /// Half-open UTF-8 byte range at the queried version. Empty ranges represent points.
    pub range: Range<usize>,
    #[serde(flatten)]
    /// Discussion and binding that produced this span.
    pub attachment: Attachment,
}

/// Identifies one candidate location for a discussion returned by [`Thread::threads_in`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Attachment {
    /// UUID shared by all candidates for the same discussion.
    pub annotation_id: AnnotationId,
    /// Explicit binding UUID, or `None` for the original anchor.
    pub claim_id: Option<ClaimId>,
    /// Whether multiple active bindings exist, including bindings in other documents.
    pub ambiguous: bool,
}

#[derive(Clone)]
pub struct Bounds {
    min_start: usize,
    max_end: usize,
}

impl ContextLessSummary for Bounds {
    fn zero() -> Self {
        Self {
            min_start: usize::MAX,
            max_end: 0,
        }
    }

    fn add_summary(&mut self, other: &Self) {
        self.min_start = self.min_start.min(other.min_start);
        self.max_end = self.max_end.max(other.max_end);
    }
}

impl ThreadSpan {
    fn sort_key(&self) -> (usize, usize, Attachment) {
        (self.range.start, self.range.end, self.attachment)
    }
}

impl Ord for ThreadSpan {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.sort_key().cmp(&other.sort_key())
    }
}

impl PartialOrd for ThreadSpan {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Item for ThreadSpan {
    type Summary = Bounds;

    fn summary(&self, (): ()) -> Bounds {
        Bounds {
            min_start: self.range.start,
            max_end: search_end(&self.range),
        }
    }
}

#[derive(Clone)]
pub(super) struct ThreadIndex(SumTree<ThreadSpan>);

impl ThreadIndex {
    fn new(mut spans: Vec<ThreadSpan>) -> Self {
        spans.sort_unstable();
        Self(SumTree::from_iter(spans, ()))
    }

    pub(super) fn intersecting(&self, range: Range<usize>) -> Vec<ThreadSpan> {
        let start = range.start;
        let end = search_end(&range);
        self.0
            .filter::<_, ()>((), |bounds| {
                bounds.min_start < end && bounds.max_end > start
            })
            .filter(|span| coordinates::overlaps(&span.range, &range))
            .cloned()
            .collect()
    }
}

// Keep only keys at the published frontier. Quotes, origins and cursors
// remain in Loro until a document actually needs an interval index.
#[derive(Default)]
pub(super) struct ThreadDirectory(BTreeMap<DocumentId, Vec<Attachment>>);

impl ThreadDirectory {
    pub(super) fn original(&mut self, document: DocumentId, annotation_id: AnnotationId) {
        self.0.entry(document).or_default().push(Attachment {
            annotation_id,
            claim_id: None,
            ambiguous: false,
        });
    }

    pub(super) fn bind(&mut self, records: BTreeMap<ClaimId, Value>) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let mut bindings = BTreeMap::<AnnotationId, Vec<_>>::new();
        for (key, claim) in records {
            bindings
                .entry(AnnotationId::parse(
                    string(&claim, "annotation_id")?,
                    "annotation_id",
                )?)
                .or_default()
                .push((key, claim));
        }
        for entries in self.0.values_mut() {
            entries.retain(|entry| !bindings.contains_key(&entry.annotation_id));
        }
        for (annotation_id, claims) in bindings {
            let active = unsuperseded(claims)?;
            // Count candidates before partitioning by document.
            let ambiguous = active.len() > 1;
            for (key, claim) in active {
                let document =
                    DocumentId::parse(string(&claim["target"], "document_id")?, "document_id")?;
                self.0.entry(document).or_default().push(Attachment {
                    annotation_id,
                    claim_id: Some(key),
                    ambiguous,
                });
            }
        }
        Ok(())
    }

    pub(super) fn associations(&self) -> impl Iterator<Item = (DocumentId, AnnotationId)> {
        self.0.iter().flat_map(|(file, entries)| {
            entries
                .iter()
                .map(move |entry| (*file, entry.annotation_id))
        })
    }

    pub(super) fn historical(doc: &LoroDoc) -> Result<Self> {
        let mut directory = Self::default();
        for (id, annotation) in read_map::<AnnotationId>(doc, "annotations")? {
            directory.original(
                DocumentId::parse(
                    string(&annotation["original"], "document_id")?,
                    "document_id",
                )?,
                id,
            );
        }
        directory.bind(read_map::<ClaimId>(doc, "bindings")?)?;
        Ok(directory)
    }
}

impl Thread {
    fn build_thread_index(
        &self,
        doc: &LoroDoc,
        document: &Document,
        current: bool,
    ) -> Result<ThreadIndex> {
        let historical;
        let directory = if current {
            &self.snapshot.attachments
        } else {
            historical = ThreadDirectory::historical(doc)?;
            &historical
        };
        let mut spans = Vec::new();
        for entry in directory.0.get(&document.id).into_iter().flatten() {
            let value = match &entry.claim_id {
                Some(key) => require_record(doc, "bindings", &key.to_string())?["target"].take(),
                None => require_record(doc, "annotations", &entry.annotation_id.to_string())?["original"].take(),
            };
            let range: AnchoredRange = serde_json::from_value(value)?;
            let target = self.resolve_in(doc, &range, document)?;
            if matches!(
                target["status"].as_str(),
                Some("present_unchanged" | "present_modified" | "partially_deleted")
            ) {
                spans.push(ThreadSpan {
                    attachment: *entry,
                    range: coordinates::selection(&target)?,
                });
            }
        }
        Ok(ThreadIndex::new(spans))
    }

    /// Return all native and explicitly bound spans in deterministic range order.
    /// Resolve inferred semantic attachments separately from these native facts.
    ///
    /// Pass `&view.version` from the corresponding [document view](crate::DocumentView).
    /// The query uses UTF-8 byte offsets at `version`. Empty ranges select points,
    /// including the end of the file. Retired documents yield no spans.
    ///
    /// # Errors
    ///
    /// Fails for an unavailable document or version, invalid byte boundaries,
    /// or an attachment that cannot be projected.
    pub fn threads_in(
        &mut self,
        document_id: &str,
        version: &Version,
        range: Range<usize>,
    ) -> Result<Vec<ThreadSpan>> {
        let doc = self.checkout(version)?;
        let document = self.projected(&doc, document_id)?;
        document.validate_range(&range)?;
        if document.retired {
            return Ok(Vec::new());
        }
        Ok(self.thread_index(&doc, &document)?.intersecting(range))
    }

    pub(super) fn thread_index(
        &mut self,
        doc: &LoroDoc,
        document: &Document,
    ) -> Result<ThreadIndex> {
        let current = &Version::current(self.scope(), doc) == self.snapshot.version();
        if current && let Some(index) = self.snapshot.thread_indexes.get(&document.id) {
            return Ok(index.clone());
        }
        let index = self.build_thread_index(doc, document, current)?;
        if current {
            self.snapshot
                .thread_indexes
                .insert(document.id, index.clone());
        }
        Ok(index)
    }
}

impl super::ThreadSnapshot {
    pub(super) fn publish(&mut self, mut next: Self, method: Method, document_id: Option<&str>) {
        next.thread_indexes = std::mem::take(&mut self.thread_indexes);
        match method {
            Method::AnnotationReply
            | Method::AnnotationSetStatus
            | Method::WorkspaceRecord
            | Method::DocumentRename => {}
            // A rebind can supersede any number of claims in different documents.
            Method::WorkspaceImport | Method::AnnotationRebind => next.thread_indexes.clear(),
            _ => {
                if let Some(id) =
                    document_id.and_then(|id| DocumentId::parse(id, "document_id").ok())
                {
                    next.thread_indexes.remove(&id);
                } else {
                    next.thread_indexes.clear();
                }
            }
        }
        *self = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolved_spans_keep_flat_wire_fields() -> Result<()> {
        let annotation_id = AnnotationId::from(Uuid::new_v4());
        for claim_id in [None, Some(ClaimId::from(Uuid::new_v4()))] {
            let ambiguous = claim_id.is_some();
            let span = ThreadSpan {
                range: 3..8,
                attachment: Attachment {
                    annotation_id,
                    claim_id,
                    ambiguous,
                },
            };
            assert_eq!(
                serde_json::to_value(span)?,
                serde_json::json!({
                    "start":3, "end":8, "annotation_id":annotation_id,
                    "claim_id":claim_id, "ambiguous":ambiguous
                })
            );
        }
        Ok(())
    }

    #[test]
    fn filtered_tree_matches_exhaustive_selection_and_caret_search() {
        let mut spans = (0..600)
            .map(|i| {
                let start = (i * 43) % 101;
                ThreadSpan {
                    range: start..start + (i * 17) % 49,
                    attachment: Attachment {
                        annotation_id: AnnotationId::from(Uuid::from_u128(i as u128 + 1)),
                        claim_id: None,
                        ambiguous: false,
                    },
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
                        let in_selection = |p| {
                            if start == end {
                                p == start
                            } else {
                                start <= p && p < end
                            }
                        };
                        if span.range.start == span.range.end {
                            in_selection(span.range.start)
                        } else {
                            (span.range.start..span.range.end).any(in_selection)
                        }
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                assert_eq!(index.intersecting(start..end), expected, "{start}..{end}");
            }
        }
        assert!(ThreadIndex::new(vec![]).intersecting(0..0).is_empty());
    }
}

#[cfg(test)]
mod history_tests {
    use crate::test_support::TestWorkspace;
    use crate::*;

    struct History(u64);

    impl History {
        fn pick(&mut self, length: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 as usize % length
        }

        fn range(&mut self, text: &str) -> Range<usize> {
            let offsets = text
                .char_indices()
                .map(|(offset, _)| offset)
                .chain([text.len()])
                .collect::<Vec<_>>();
            let first = self.pick(offsets.len());
            let last = first + self.pick((offsets.len() - first).min(6));
            offsets[first]..offsets[last]
        }

        fn edit(&mut self, instance: &mut TestWorkspace, id: &str, step: usize) {
            let mut expected = instance.read(id).text();
            let Range { start, end } = self.range(&expected);
            let fragments = ["한", "🙂", "e\u{301}", "\n", "ab", "", "{}", "\t", "é"];
            let inserted = match step % 7 {
                0 if end > start => &expected[start..end],
                _ if end == start => "β",
                _ => fragments[self.pick(fragments.len())],
            }
            .to_owned();
            expected.replace_range(start..end, &inserted);
            instance.edit(id, start..end, &inserted);
            assert_eq!(instance.read(id).text(), expected, "step {step}");
        }
    }

    // Derive the oracle from complete discussion views without consulting the
    // interval tree, its summary bounds or the selection pagination code.
    fn exhaustive(
        workspace: &mut crate::Workspace,
        version: &Version,
        id: &str,
    ) -> Result<Vec<ThreadSpan>> {
        let result = workspace.request(Method::AnnotationList, json!({"version":version}))?;
        let mut spans = Vec::new();
        for note in result["annotations"]
            .as_array()
            .context("missing threads")?
        {
            let resolution = &note["resolution"];
            let claims = resolution["claim_ids"]
                .as_array()
                .context("missing claim IDs")?;
            for (position, target) in resolution["targets"]
                .as_array()
                .context("missing targets")?
                .iter()
                .enumerate()
            {
                if target["document_id"] != id
                    || !matches!(
                        target["status"].as_str(),
                        Some("present_unchanged" | "present_modified" | "partially_deleted")
                    )
                {
                    continue;
                }
                spans.push(ThreadSpan {
                    attachment: Attachment {
                        annotation_id: AnnotationId::parse(
                            string(note, "annotation_id")?,
                            "annotation_id",
                        )?,
                        claim_id: claims
                            .get(position)
                            .and_then(Value::as_str)
                            .map(|id| ClaimId::parse(id, "claim_id"))
                            .transpose()?,
                        ambiguous: resolution["status"] == "ambiguous",
                    },
                    range: integer(target, "start")?..integer(target, "end")?,
                });
            }
        }
        spans.sort();
        Ok(spans)
    }

    fn check(
        workspace: &mut crate::Workspace,
        version: &Version,
        id: &str,
        ranges: &[Range<usize>],
    ) -> Result<()> {
        let all = exhaustive(workspace, version, id)?;
        let text = workspace
            .primary
            .document(id, Some(&version.to_string()))?
            .text();
        for &Range { start, end } in ranges {
            let expected = all
                .iter()
                .filter(|span| {
                    let selected = |offset| {
                        if start == end {
                            offset == start
                        } else {
                            (start..end).contains(&offset)
                        }
                    };
                    if span.range.start == span.range.end {
                        selected(span.range.start)
                    } else {
                        (span.range.start..span.range.end).any(selected)
                    }
                })
                .cloned()
                .collect::<Vec<_>>();
            let actual = workspace.primary.threads_in(id, version, start..end)?;
            assert_eq!(actual, expected, "{id} {version} {start}..{end} {text:?}");
            let mut page = workspace.request(
                Method::ContextSelection,
                json!({"version":version,"document_id":id,"start":start,"end":end}),
            )?;
            assert_eq!(page["root"]["text"], text[start..end]);
            let mut ids = BTreeSet::new();
            let mut matches = Vec::new();
            loop {
                for thread in page["threads"].as_array().context("missing threads")? {
                    assert!(ids.insert(string(thread, "annotation_id")?.to_owned()));
                    matches.extend(
                        thread["matches"]
                            .as_array()
                            .context("missing matches")?
                            .iter()
                            .cloned(),
                    );
                }
                if page["next"].is_null() {
                    break;
                }
                assert_eq!(page["next"]["offset"], ids.len());
                page = workspace.request(Method::ContextPage, page["next"].take())?;
            }
            assert_eq!(ids.len(), integer(&page, "total")?);
            let mut expected = expected
                .iter()
                .map(serde_json::to_value)
                .collect::<std::result::Result<Vec<_>, _>>()?;
            matches.sort_by_cached_key(Value::to_string);
            expected.sort_by_cached_key(Value::to_string);
            assert_eq!(matches, expected, "{version} {start}..{end}");
        }
        Ok(())
    }

    fn annotate(instance: &mut TestWorkspace, id: &str, range: Range<usize>) -> Result<String> {
        let note = instance.request(
            Method::AnnotationCreate,
            json!({"document_id":id,
            "version":instance.workspace.primary.current_version(),"start":range.start,"end":range.end,"body":"reason"}),
        );
        Ok(string(&note, "annotation_id")?.into())
    }

    #[test]
    fn attachments_follow_document_identity_after_path_reuse() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let original = Path::new("src/한글.rs");
        let renamed = Path::new("lib/한글.rs");
        let first = instance.create(original, "code");
        let id = string(&first, "document_id")?;
        let note = annotate(&mut instance, id, 0..4)?;
        let before = instance.workspace.primary.current_version();
        instance.request(
            Method::DocumentRename,
            json!({"document_id":id, "path":renamed}),
        );
        let second = instance.create(original, "code");
        instance.restart();
        let after = instance.workspace.primary.current_version();
        assert_eq!(
            instance
                .workspace
                .primary
                .document(id, Some(&before.to_string()))?
                .path,
            original
        );
        assert_eq!(instance.read(id).path, renamed);
        for version in [&before, &after] {
            let spans = instance.workspace.primary.threads_in(id, version, 0..4)?;
            assert_eq!(spans.len(), 1);
            assert_eq!(
                spans
                    .first()
                    .context("missing attachment")?
                    .attachment
                    .annotation_id
                    .to_string(),
                note
            );
        }
        let other = string(&second, "document_id")?;
        assert!(
            instance
                .workspace
                .primary
                .threads_in(other, &after, 0..4)?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn randomized_origins_and_bindings_match_exhaustive_resolution() -> Result<()> {
        for seed in [0xd5ed_76bc, 0xe721_f43a] {
            let mut history = History(seed);
            let mut instance = TestWorkspace::new();
            let first = instance.create("a.rs", "a🙂b\r\ncde\u{301}f한\r\n");
            let second = instance.create("b.rs", "hello\n");
            let ids = [
                string(&first, "document_id")?,
                string(&second, "document_id")?,
            ];
            let mut threads = Vec::new();
            for id in ids {
                let length = instance.read(id).byte_length();
                for range in [0..length, 0..0, 1..1, length..length, 0..1] {
                    threads.push(annotate(&mut instance, id, range)?);
                }
            }
            let mut retained = Vec::new();
            for step in 0..36 {
                let id = ids[history.pick(ids.len())];
                let thread = &threads[history.pick(threads.len())];
                match step % 9 {
                    1 => {
                        let range = history.range(&instance.read(id).text());
                        threads.push(annotate(&mut instance, id, range)?);
                    }
                    3 => {
                        let note = instance.workspace.primary.annotation(thread, None)?;
                        let Range { start, end } = history.range(&instance.read(id).text());
                        instance.request(
                            Method::AnnotationRebind,
                            json!({"document_id":id,"annotation_id":thread,"version":note["version"],
                            "start":start,"end":end,"supersedes":note["resolution"]["claim_ids"]}),
                        );
                    }
                    4 => {
                        instance.request(
                            Method::AnnotationReply,
                            json!({"annotation_id":thread,"body":"response"}),
                        );
                    }
                    6 => {
                        instance.edit(id, 0..0, "🦀");
                        instance.request(Method::DocumentUndo, json!({"document_id":id}));
                        let undone = instance.workspace.primary.current_version();
                        check(
                            &mut instance.workspace,
                            &undone,
                            id,
                            std::slice::from_ref(&(0..0)),
                        )?;
                        instance.request(Method::DocumentRedo, json!({"document_id":id}));
                    }
                    8 => instance.restart(),
                    _ => history.edit(&mut instance, id, step),
                }
                let version = instance.workspace.primary.current_version();
                for document in ids {
                    let text = instance.read(document).text();
                    let end = text.len();
                    let caret = history.range(&text).start;
                    let ranges = [0..end, end..end, caret..caret, history.range(&text)];
                    check(&mut instance.workspace, &version, document, &ranges)?;
                    if step % 12 == 0 {
                        retained.push((document, version.clone(), ranges));
                    }
                }
            }
            instance.restart();
            for (id, version, ranges) in retained {
                check(&mut instance.workspace, &version, id, &ranges)?;
            }
        }
        Ok(())
    }

    #[test]
    fn concurrent_selection_histories_converge_after_duplicate_import_and_restart() -> Result<()> {
        let mut history = History(0x77a1_90ed);
        let mut first = TestWorkspace::new();
        let mut second = TestWorkspace::new();
        let left = first.create("left.rs", "fn one() { 한(); }\n");
        let right = first.create("right.rs", "fn two() { one(); }\n");
        let ids = [
            string(&left, "document_id")?,
            string(&right, "document_id")?,
        ];
        let focal = annotate(&mut first, ids[0], 3..6)?;
        second.import(first.export());
        for round in 0..5 {
            let base = first.workspace.primary.annotation(&focal, None)?;
            for (side, instance) in [&mut first, &mut second].into_iter().enumerate() {
                let id = ids[side];
                let length = instance.read(id).byte_length();
                check(
                    &mut instance.workspace,
                    &Version::parse(string(&base, "version")?)?,
                    id,
                    std::slice::from_ref(&(0..length)),
                )?;
                for step in 0..3 {
                    history.edit(instance, id, step + round);
                }
                instance.edit(ids[0], 0..0, if side == 0 { "α" } else { "β" });
                let length = instance.read(id).byte_length();
                instance.request(Method::AnnotationRebind,json!({"document_id":id,"annotation_id":focal,
                    "version":instance.workspace.primary.current_version(),"start":0,"end":length,"supersedes":base["resolution"]["claim_ids"]}));
                instance.request(
                    Method::AnnotationReply,
                    json!({"annotation_id":focal,"body":format!("{side}-{round}")}),
                );
            }
            let pending = second.workspace.primary.current_version();
            assert!(
                first
                    .workspace
                    .primary
                    .threads_in(ids[0], &pending, 0..0)
                    .is_err()
            );
            let from_first = first.export();
            let from_second = second.export();
            first.import(from_second.clone());
            second.import(from_first.clone());
            first.import(from_second);
            second.import(from_first);
            first.restart();
            let version = first.workspace.primary.current_version();
            assert_eq!(version, second.workspace.primary.current_version());
            assert_eq!(
                first.workspace.primary.annotation(&focal, None)?,
                second.workspace.primary.annotation(&focal, None)?
            );
            assert_eq!(
                first.workspace.primary.annotation(&focal, None)?["resolution"]["status"],
                "ambiguous"
            );
            for id in ids {
                let text = first.read(id).text();
                assert_eq!(text, second.read(id).text());
                let ranges = [0..text.len(), 0..0, history.range(&text)];
                for instance in [&mut first, &mut second] {
                    check(&mut instance.workspace, &version, id, &ranges)?;
                    check(
                        &mut instance.workspace,
                        &pending,
                        id,
                        std::slice::from_ref(&(0..0)),
                    )?;
                }
                let seed = json!({"version":version,"document_id":id,"start":0,"end":text.len()});
                assert_eq!(
                    first
                        .workspace
                        .request(Method::ContextSelection, seed.clone())?,
                    second.workspace.request(Method::ContextSelection, seed)?
                );
            }
        }
        Ok(())
    }
}
