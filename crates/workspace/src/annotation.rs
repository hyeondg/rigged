use super::*;
use coordinates::search_end;
use serde::{Deserialize, Serialize};
use sum_tree::{ContextLessSummary, Item, SumTree};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct AnnotationRecord {
    pub(super) annotation_id: AnnotationId,
    pub(super) body: String,
    pub(super) author: String,
    pub(super) original: AnchoredRange,
    pub(super) semantic: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) git_index: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) git_head: Option<String>,
    pub(super) created_at: String,
}

impl WorkspaceSession<'_> {
    pub(super) fn create_annotation(&mut self, annotation: AnnotationRecord) -> Result<Value> {
        let id = annotation.annotation_id;
        let value = checked(serde_json::to_value(annotation)?)?;
        insert_record(&self.doc, "annotations", &id.to_string(), &value)?;
        self.doc
            .commit_with(CommitOptions::new().origin("teammates/meta"));
        self.view().annotation_view(&self.doc, &id.to_string())
    }

    pub(super) fn reply(
        &mut self,
        annotation: AnnotationId,
        reply_id: ReplyId,
        author: String,
        body: &str,
    ) -> Result<Value> {
        let id = annotation.to_string();
        let id = id.as_str();
        require_record(&self.doc, "annotations", id)?;
        validate_text(body, MAX_BODY, "reply body")?;
        if body.trim().is_empty() {
            bail!("invalid_params: reply body must not be empty");
        }
        insert_record(
            &self.doc,
            "replies",
            &reply_id.to_string(),
            &json!({
                "reply_id":reply_id,"annotation_id":id,"body":body,
                "author":author,"created_at":now(),
            }),
        )?;
        self.doc
            .commit_with(CommitOptions::new().origin("teammates/meta"));
        self.view().annotation_view(&self.doc, id)
    }

    pub(super) fn rebind(
        &mut self,
        claim: Claim,
        capture: mutation::Capture<'_>,
        supersedes: Vec<ClaimId>,
        evidence: Option<&Value>,
    ) -> Result<Value> {
        let id = claim.annotation.to_string();
        let id = id.as_str();
        require_record(&self.doc, "annotations", id)?;
        let observed = self.checkout(&claim.observed)?;
        require_record(&observed, "annotations", id)?;
        validate_supersedes(&observed, "bindings", id, &supersedes)?;
        let target = capture.resolve(&self.view())?;
        let Claim {
            claim_id, author, ..
        } = claim;
        insert_record(
            &self.doc,
            "bindings",
            &claim_id.to_string(),
            &json!({
                "claim_id":claim_id,"annotation_id":id,"target":target,
                "supersedes":supersedes,"evidence":evidence.cloned().unwrap_or(json!({"kind":"explicit"})),
                "author":author,"created_at":now(),
            }),
        )?;
        self.doc
            .commit_with(CommitOptions::new().origin("teammates/meta"));
        self.view().annotation_view(&self.doc, id)
    }

    pub(super) fn set_status(
        &mut self,
        claim: Claim,
        status: &str,
        supersedes: Option<Vec<ClaimId>>,
    ) -> Result<Value> {
        let id = claim.annotation.to_string();
        let id = id.as_str();
        let Claim {
            claim_id, author, ..
        } = claim;
        require_record(&self.doc, "annotations", id)?;
        if !matches!(status, "open" | "resolved") {
            bail!("invalid_params: status must be open or resolved");
        }
        let observed = self.checkout(&claim.observed)?;
        require_record(&observed, "annotations", id)?;
        let supersedes = if let Some(ids) = supersedes {
            ids
        } else {
            active_claims(&observed, maps::STATUSES, id)?
                .into_iter()
                .map(|(id, _)| id)
                .collect()
        };
        validate_supersedes(&observed, "statuses", id, &supersedes)?;
        let observed_reply_ids: Vec<ReplyId> = maps::REPLIES
            .read(&observed)?
            .into_iter()
            .filter(|(_, reply)| reply["annotation_id"].as_str() == Some(id))
            .map(|(id, _)| id)
            .collect();
        insert_record(
            &self.doc,
            "statuses",
            &claim_id.to_string(),
            &json!({
                "claim_id":claim_id,"annotation_id":id,"status":status,
                "supersedes":supersedes,"observed_reply_ids":observed_reply_ids,
                "author":author,"created_at":now(),
            }),
        )?;
        self.doc
            .commit_with(CommitOptions::new().origin("teammates/meta"));
        self.view().annotation_view(&self.doc, id)
    }
}
impl ThreadView<'_> {
    pub(super) fn annotation_view(&self, doc: &LoroDoc, id: &str) -> Result<Value> {
        let annotation: AnnotationRecord =
            serde_json::from_value(require_record(doc, "annotations", id)?)?;
        let active = active_claims(doc, maps::BINDINGS, id)?;
        let mut targets = Vec::new();
        if active.is_empty() {
            targets.push(self.resolve_range(doc, &annotation.original)?);
        } else {
            for (_, claim) in &active {
                let target: AnchoredRange = serde_json::from_value(claim["target"].clone())?;
                targets.push(self.resolve_range(doc, &target)?);
            }
        }
        let status = if active.len() > 1 {
            "ambiguous".to_owned()
        } else {
            targets
                .first()
                .and_then(|t| t["status"].as_str())
                .unwrap_or("unavailable_history")
                .to_owned()
        };
        let statuses = active_claims(doc, maps::STATUSES, id)?;
        let status_values: BTreeSet<_> = statuses
            .iter()
            .filter_map(|(_, v)| v["status"].as_str())
            .collect();
        let mut workflow = if status_values.len() > 1 {
            "conflicted"
        } else {
            status_values.first().copied().unwrap_or("open")
        };
        let claims: Vec<_> = maps::BINDINGS
            .read(doc)?
            .into_values()
            .filter(|v| v["annotation_id"].as_str() == Some(id))
            .collect();
        let replies: Vec<_> = maps::REPLIES
            .read(doc)?
            .into_values()
            .filter(|v| v["annotation_id"].as_str() == Some(id))
            .collect();
        let mut reopened_by_reply_ids = BTreeSet::new();
        if workflow == "resolved" {
            for (_, decision) in &statuses {
                let observed: BTreeSet<ReplyId> = record_ids(decision, "observed_reply_ids")?
                    .into_iter()
                    .collect();
                for reply in &replies {
                    let reply_id = ReplyId::parse(string(reply, "reply_id")?, "reply_id")?;
                    if !observed.contains(&reply_id) {
                        reopened_by_reply_ids.insert(reply_id);
                    }
                }
            }
            if !reopened_by_reply_ids.is_empty() {
                workflow = "open";
            }
        }
        let mut value = serde_json::to_value(annotation)?;
        value["claims"] = claims.into();
        value["replies"] = replies.into();
        value["status"] = workflow.into();
        value["reopened_by_reply_ids"] = serde_json::to_value(reopened_by_reply_ids)?;
        value["status_claims"] =
            serde_json::to_value(statuses.iter().map(|(_, v)| v).collect::<Vec<_>>())?;
        value["frontiers"] = json!(protocol::encode_frontiers(&doc.state_frontiers()));
        value["resolution"] = json!({"status":status,"targets":targets,
        "claim_ids":active.iter().map(|(id,_)|id).collect::<Vec<_>>()});
        Ok(value)
    }
}

/// One native attachment at a requested frontier. A concurrent rebind can
/// yield several candidates for one discussion, even across documents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AnnotationSpan {
    #[serde(flatten)]
    /// Half-open UTF-8 byte range at the queried frontiers. Empty ranges represent points.
    pub range: Range<usize>,
    #[serde(flatten)]
    /// Discussion and binding that produced this span.
    pub attachment: Attachment,
}

/// Identifies one candidate location for a discussion returned by [`ThreadView::annotations_in`].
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

impl AnnotationSpan {
    fn sort_key(&self) -> (usize, usize, Attachment) {
        (self.range.start, self.range.end, self.attachment)
    }
}

impl Ord for AnnotationSpan {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.sort_key().cmp(&other.sort_key())
    }
}

impl PartialOrd for AnnotationSpan {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Item for AnnotationSpan {
    type Summary = Bounds;

    fn summary(&self, (): ()) -> Bounds {
        Bounds {
            min_start: self.range.start,
            max_end: search_end(&self.range),
        }
    }
}

#[derive(Clone)]
pub(super) struct AnnotationIndex(SumTree<AnnotationSpan>);

impl AnnotationIndex {
    fn new(mut spans: Vec<AnnotationSpan>) -> Self {
        spans.sort_unstable();
        Self(SumTree::from_iter(spans, ()))
    }

    pub(super) fn intersecting(&self, range: Range<usize>) -> Vec<AnnotationSpan> {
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
#[derive(Clone, Default)]
pub(super) struct AnnotationDirectory(BTreeMap<DocumentId, Vec<Attachment>>);

impl AnnotationDirectory {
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

    pub(super) fn historical(doc: &LoroDoc) -> Result<Self> {
        let mut directory = Self::default();
        for (id, annotation) in maps::ANNOTATIONS.read(doc)? {
            directory.original(
                DocumentId::parse(
                    string(&annotation["original"], "document_id")?,
                    "document_id",
                )?,
                id,
            );
        }
        directory.bind(maps::BINDINGS.read(doc)?)?;
        Ok(directory)
    }
}

impl ThreadSnapshot {
    /// Active document and annotation pairs, including competing bindings.
    /// A single annotation may have several candidate targets.
    pub fn annotation_bindings(&self) -> impl Iterator<Item = (DocumentId, AnnotationId)> {
        self.attachments.0.iter().flat_map(|(file, entries)| {
            entries
                .iter()
                .map(move |entry| (*file, entry.annotation_id))
        })
    }
}

impl ThreadView<'_> {
    fn build_annotation_index(
        &self,
        doc: &LoroDoc,
        document: &Document,
        directory: &AnnotationDirectory,
    ) -> Result<AnnotationIndex> {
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
                spans.push(AnnotationSpan {
                    attachment: *entry,
                    range: coordinates::selection(&target)?,
                });
            }
        }
        Ok(AnnotationIndex::new(spans))
    }

    /// Return all native and explicitly bound spans in deterministic range order.
    /// Resolve inferred semantic attachments separately from these native facts.
    ///
    /// Pass `&view.version.frontiers` from the corresponding [document view](crate::DocumentView).
    /// The query uses UTF-8 byte offsets at `frontiers`. Empty ranges select points,
    /// including the end of the file. Retired documents yield no spans.
    ///
    /// # Errors
    ///
    /// Fails for an unavailable document or frontiers, invalid byte boundaries,
    /// or an attachment that cannot be projected.
    pub fn annotations_in(
        &self,
        document_id: &str,
        frontiers: &Frontiers,
        range: Range<usize>,
    ) -> Result<Vec<AnnotationSpan>> {
        let doc = self.checkout(frontiers)?;
        let document = self.projected(&doc, document_id)?;
        document.validate_range(&range)?;
        if document.retired {
            return Ok(Vec::new());
        }
        Ok(self.annotation_index(&doc, &document)?.intersecting(range))
    }

    pub(super) fn annotation_index(
        &self,
        doc: &LoroDoc,
        document: &Document,
    ) -> Result<AnnotationIndex> {
        if !self.is_head_checkout(&doc.state_frontiers()) {
            return self.build_annotation_index(
                doc,
                document,
                &AnnotationDirectory::historical(doc)?,
            );
        }
        let snapshot = self.cached_snapshot()?;
        if let Some(index) = self
            .projections
            .index(self.id(), snapshot.frontiers(), document.id)
        {
            return Ok(index);
        }
        let index = self.build_annotation_index(doc, document, &snapshot.attachments)?;
        self.projections
            .insert_index(self.id(), snapshot.frontiers(), document.id, index.clone());
        Ok(index)
    }
}

#[cfg(test)]
mod index_tests {
    use super::*;

    #[test]
    fn resolved_spans_keep_flat_wire_fields() -> Result<()> {
        let annotation_id = AnnotationId::random();
        for claim_id in [None, Some(ClaimId::from_operation(OperationId::random()))] {
            let ambiguous = claim_id.is_some();
            let span = AnnotationSpan {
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
                AnnotationSpan {
                    range: start..start + (i * 17) % 49,
                    attachment: Attachment {
                        annotation_id: AnnotationId::derive("test-annotation", i.to_string()),
                        claim_id: None,
                        ambiguous: false,
                    },
                }
            })
            .collect::<Vec<_>>();
        spans.sort();
        let index = AnnotationIndex::new(spans.clone());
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
        assert!(AnnotationIndex::new(vec![]).intersecting(0..0).is_empty());
    }
}
