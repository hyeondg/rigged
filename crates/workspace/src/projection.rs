use std::cell::RefCell;

use anyhow::ensure;
use loro::ContainerID;

use super::*;

/// A published file and annotation state on one thread. Clones share
/// immutable documents. Use [`Thread::previous_frontiers`] to walk publications.
#[derive(Clone)]
pub struct ThreadSnapshot {
    version: Version,
    pub(super) attachments: super::annotation::AnnotationDirectory,
    pub(super) documents: BTreeMap<DocumentId, Arc<Document>>,
}

impl ThreadSnapshot {
    pub(super) fn project(
        doc: &LoroDoc,
        workspace_id: WorkspaceId,
        thread_id: ThreadId,
        frontiers: Frontiers,
        previous: Option<&Self>,
        staged: Option<&Arc<Document>>,
        refresh: impl Fn(&str) -> bool,
    ) -> Result<Self> {
        let identity = require_record(doc, "identity", "workspace")?;
        if identity["workspace_id"] != workspace_id.to_string()
            || identity["format"].as_str() != Some(FORMAT)
        {
            bail!("workspace_mismatch: checkpoint identity does not match the workspace");
        }
        let mut documents = BTreeMap::new();
        let staged_id = staged.map(|candidate| candidate.id);
        for key in read_map::<DocumentId>(doc, "documents")?.into_keys() {
            let id = key.to_string();
            let previous = if staged_id == Some(key) {
                staged
            } else {
                previous.and_then(|node| node.documents.get(&key))
            };
            let document = match previous {
                Some(document) if !refresh(&id) => Arc::clone(document),
                _ => Document::project(doc, &id, previous)?,
            };
            documents.insert(key, document);
        }
        let mut attachments = annotation::AnnotationDirectory::default();
        for (id, record) in read_map::<AnnotationId>(doc, "annotations")? {
            let annotation: AnnotationRecord = serde_json::from_value(record)
                .context("invalid_params: invalid stored annotation")?;
            if annotation.annotation_id != id {
                bail!("invalid_params: annotation identity mismatch");
            }
            let document = documents
                .get(&annotation.original.document_id)
                .context("invalid_params: annotation references a missing document")?;
            validate_text(&annotation.body, MAX_BODY, "stored annotation body")?;
            validate_anchored_range(doc, workspace_id, &annotation.original)?;
            attachments.original(document.id, annotation.annotation_id);
        }
        for (key, reply) in read_map::<ReplyId>(doc, "replies")? {
            if ReplyId::parse(string(&reply, "reply_id")?, "reply_id")? != key {
                bail!("invalid_params: mismatched reply_id");
            }
            require_record(doc, "annotations", string(&reply, "annotation_id")?)?;
            validate_text(string(&reply, "body")?, MAX_BODY, "stored reply")?;
        }
        for namespace in ["bindings", "statuses"] {
            let records = read_map::<ClaimId>(doc, namespace)?;
            for (key, record) in &records {
                if ClaimId::parse(string(record, "claim_id")?, "claim_id")? != *key {
                    bail!("invalid_params: mismatched claim_id");
                }
                let id = string(record, "annotation_id")?;
                require_record(doc, "annotations", id)?;
                validate_supersedes(doc, namespace, id, &record_ids(record, "supersedes")?)?;
                if namespace == "bindings" {
                    let target: AnchoredRange = serde_json::from_value(record["target"].clone())?;
                    validate_anchored_range(doc, workspace_id, &target)?;
                } else if !matches!(record["status"].as_str(), Some("open" | "resolved")) {
                    bail!("invalid_params: invalid stored annotation status");
                }
            }
            validate_claim_dag(&records, namespace)?;
            if namespace == "bindings" {
                attachments.bind(records)?;
            }
        }
        Ok(Self {
            version: Version::new(thread_id, frontiers),
            attachments,
            documents,
        })
    }

    pub fn thread_id(&self) -> ThreadId {
        self.version.thread_id
    }

    /// The exact checkout for reading this node's files and annotations.
    pub fn frontiers(&self) -> &Frontiers {
        &self.version.frontiers
    }

    /// All files at this node, including disputed and retired documents.
    pub fn documents(&self) -> impl ExactSizeIterator<Item = DocumentView> + '_ {
        self.documents
            .values()
            .map(|document| document.view(self.version.clone()))
    }

    /// Borrows the shared snapshots of active documents with a unique path.
    ///
    /// Excludes documents with multiple candidates and paths claimed by another
    /// active document. Use [`Self::documents`] to inspect conflicts.
    pub fn unambiguous_documents(&self) -> impl Iterator<Item = &Arc<Document>> {
        let mut claimed = BTreeSet::new();
        let mut conflicts = BTreeSet::new();
        for document in self.documents.values().filter(|doc| !doc.retired) {
            for path in &document.path_candidates {
                if !claimed.insert(path) {
                    conflicts.insert(path);
                }
            }
        }
        self.documents.values().filter(move |doc| {
            !doc.retired && doc.path_candidates.len() == 1 && !conflicts.contains(&doc.path)
        })
    }
}

struct CachedProjection {
    snapshot: Arc<ThreadSnapshot>,
    indexes: BTreeMap<DocumentId, annotation::AnnotationIndex>,
}

/// The workspace owns these entries. A reader can keep its snapshot across
/// an eviction or publication without retaining mutable annotation indexes.
#[derive(Default)]
pub(super) struct ProjectionCache {
    entries: RefCell<BTreeMap<ThreadId, CachedProjection>>,
}

impl ProjectionCache {
    pub(super) fn clear(&mut self) {
        self.entries.get_mut().clear();
    }

    fn get(&self, id: ThreadId) -> Option<Arc<ThreadSnapshot>> {
        self.entries
            .borrow()
            .get(&id)
            .map(|entry| Arc::clone(&entry.snapshot))
    }

    pub(super) fn snapshot(&self, thread: &Thread) -> Result<Arc<ThreadSnapshot>> {
        if let Some(snapshot) = self.get(thread.id())
            && snapshot.frontiers() == thread.head_frontiers()
        {
            return Ok(snapshot);
        }
        // A resident parent may have advanced since the fork. Use it only as
        // a sharing hint. Document::project checks each file against the child.
        let parent = thread.parent().and_then(|pin| self.get(pin.thread_id()));
        let snapshot =
            Arc::new(thread.project_frontiers(thread.head_frontiers(), parent.as_deref())?);
        self.entries.borrow_mut().insert(
            thread.id(),
            CachedProjection {
                snapshot: Arc::clone(&snapshot),
                indexes: BTreeMap::new(),
            },
        );
        Ok(snapshot)
    }

    pub(super) fn publish(
        &mut self,
        next: ThreadSnapshot,
        method: Method,
        document_id: Option<DocumentId>,
    ) {
        let entries = self.entries.get_mut();
        let id = next.thread_id();
        let mut indexes = entries
            .remove(&id)
            .map(|entry| entry.indexes)
            .unwrap_or_default();
        match method {
            Method::AnnotationReply | Method::AnnotationSetStatus | Method::DocumentRename => {}
            // Rebinding can supersede claims in several documents.
            Method::AnnotationRebind => indexes.clear(),
            _ => match document_id {
                Some(id) => {
                    indexes.remove(&id);
                }
                None => indexes.clear(),
            },
        }
        entries.insert(
            id,
            CachedProjection {
                snapshot: Arc::new(next),
                indexes,
            },
        );
    }

    pub(super) fn index(
        &self,
        thread_id: ThreadId,
        frontiers: &Frontiers,
        document: DocumentId,
    ) -> Option<annotation::AnnotationIndex> {
        let entries = self.entries.borrow();
        let entry = entries.get(&thread_id)?;
        if entry.snapshot.frontiers() != frontiers {
            return None;
        }
        entry.indexes.get(&document).cloned()
    }

    pub(super) fn insert_index(
        &self,
        thread_id: ThreadId,
        frontiers: &Frontiers,
        document: DocumentId,
        index: annotation::AnnotationIndex,
    ) {
        if let Some(entry) = self.entries.borrow_mut().get_mut(&thread_id)
            && entry.snapshot.frontiers() == frontiers
        {
            entry.indexes.insert(document, index);
        }
    }
}

pub(super) fn advances(
    doc: &LoroDoc,
    transition: &Transition<Identifier<Publication>>,
) -> Result<bool> {
    let changes =
        doc.try_find_id_spans_between(transition.before.frontiers(), transition.after.frontiers())?;
    ensure!(
        changes.retreat.is_empty(),
        "storage: thread publication moved backwards"
    );
    for span in changes.get_id_spans_right() {
        let containers = doc.try_get_changed_containers_in(
            span.norm_id_start(),
            usize::try_from(span.counter.end - span.counter.start)?,
        )?;
        for container in containers {
            if let ContainerID::Root { name, .. } = container
                && (name.starts_with("text:")
                    || matches!(
                        name.as_str(),
                        "teammates.documents"
                            | "teammates.renames"
                            | "teammates.retired"
                            | "teammates.annotations"
                            | "teammates.replies"
                            | "teammates.bindings"
                            | "teammates.statuses"
                    ))
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

impl ThreadView<'_> {
    /// Reuse the workspace's latest published projection, rebuilding it on a miss.
    pub fn cached_snapshot(&self) -> Result<Arc<ThreadSnapshot>> {
        self.projections.snapshot(self.thread)
    }

    pub(super) fn snapshot_for_checkout(&self, doc: &LoroDoc) -> Result<Arc<ThreadSnapshot>> {
        let revision = doc.state_frontiers();
        if self.is_head_checkout(&revision) {
            return self.cached_snapshot();
        }
        Ok(Arc::new(ThreadSnapshot::project(
            doc,
            self.workspace_id,
            self.id(),
            self.content_frontiers(&revision)?.clone(),
            None,
            None,
            |_| true,
        )?))
    }
}

impl Thread {
    /// Metadata-only publications leave the last content checkout unchanged.
    pub fn head_frontiers(&self) -> &Frontiers {
        self.last_content(self.content_positions())
    }

    fn last_content(&self, positions: &[usize]) -> &Frontiers {
        positions
            .last()
            .and_then(|&position| self.deltas().get(position))
            .map_or(self.origin(), |delta| &delta.transition().after)
            .frontiers()
    }

    fn content_through(&self, revision: &Frontiers) -> Result<&[usize]> {
        let count = self.published_len(revision)?;
        let positions = self.content_positions();
        let end = positions.partition_point(|&position| position < count);
        Ok(&positions[..end])
    }

    /// A detached or staged Loro checkout must never read the committed cache.
    pub(super) fn is_head_checkout(&self, revision: &Frontiers) -> bool {
        revision == self.last_publication().frontiers() || revision == self.head_frontiers()
    }

    fn project_frontiers(
        &self,
        frontiers: &Frontiers,
        previous: Option<&ThreadSnapshot>,
    ) -> Result<ThreadSnapshot> {
        let doc = self.checkout(frontiers)?;
        ThreadSnapshot::project(
            &doc,
            self.workspace_id,
            self.id(),
            frontiers.clone(),
            previous,
            None,
            |_| true,
        )
    }

    /// Reconstruct the last published content using only this Thread's history.
    pub fn snapshot(&self) -> Result<ThreadSnapshot> {
        self.project_frontiers(self.head_frontiers(), None)
    }

    /// Only published versions can select content. A service-only revision
    /// resolves to the preceding content publication or the Thread origin.
    pub fn snapshot_at(&self, revision: &Frontiers) -> Result<ThreadSnapshot> {
        self.project_frontiers(self.content_frontiers(revision)?, None)
    }

    /// Returns the previous content publication on this Thread. At the
    /// origin, use [`Self::parent`] to continue in the parent history.
    ///
    /// # Errors
    ///
    /// Rejects a foreign or unpublished revision or inconsistent stored history.
    pub fn previous_frontiers(&self, revision: &Frontiers) -> Result<Option<Frontiers>> {
        let Some((_, previous)) = self.content_through(revision)?.split_last() else {
            return Ok(None);
        };
        Ok(Some(self.last_content(previous).clone()))
    }

    fn content_frontiers(&self, revision: &Frontiers) -> Result<&Frontiers> {
        Ok(self.last_content(self.content_through(revision)?))
    }
}

impl Document {
    pub(super) fn project(
        doc: &LoroDoc,
        id: &str,
        previous: Option<&Arc<Self>>,
    ) -> Result<Arc<Self>> {
        let record: DocumentRecord = serde_json::from_value(require_record(doc, "documents", id)?)?;
        if record.document_id.to_string() != id {
            bail!("invalid_params: document identity mismatch");
        }
        let renames: Vec<_> = read_map::<ClaimId>(doc, "renames")?
            .into_iter()
            .filter(|(_, r)| r["document_id"].as_str() == Some(id))
            .collect();
        let mut paths: Vec<PathBuf> = unsuperseded(renames)?
            .iter()
            .map(|(_, v)| string(v, "path").map(PathBuf::from))
            .collect::<Result<_>>()?;
        if paths.is_empty() {
            paths.push(record.path);
        }
        for candidate in &paths {
            validate_path(candidate)?;
        }
        // Keep the wire protocol's lexical ordering across concurrent renames.
        paths.sort_by(|left, right| left.as_os_str().cmp(right.as_os_str()));
        paths.dedup();

        let path = paths
            .first()
            .context("invalid_params: missing document path")?
            .clone();
        let retired = read_record(doc, "retired", id)?.is_some();
        let text = doc.get_text(text_root(id)).to_string();
        validate_text(&text, MAX_BUFFER_BYTES, "stored document")?;

        // Sharing text is safe across identical replacements. Attachment survival
        // must still be checked against the origin IDs at the requested frontier.
        if let Some(old) = previous.filter(|old| coordinates::matches_text(old.rope(), &text)) {
            if old.path_candidates == paths && old.retired == retired {
                return Ok(Arc::clone(old));
            }
            let mut document = (**old).clone();
            document.path = path;
            document.path_candidates = paths;
            document.retired = retired;
            return Ok(Arc::new(document));
        }
        Ok(Arc::new(Self::new(
            record.document_id,
            path,
            paths,
            retired,
            &text,
        )?))
    }
}

#[cfg(test)]
mod tests {
    use protocol::Method;

    use crate::test_support::TestWorkspace;
    use crate::*;

    #[test]
    #[ignore = "measure Thread restoration and navigation with a service-only suffix"]
    fn content_history_cost() -> Result<()> {
        use std::hint::black_box;
        use std::time::Instant;

        let mut owner = TestWorkspace::new();
        let file = owner.create("file.rs", "a");
        let id = string(&file, "document_id")?;
        for _ in 1..64 {
            owner.edit(id, 0..1, "a");
        }
        let content = owner.workspace.primary().current_frontiers();
        for _ in 0..192 {
            owner.workspace.edit_primary().put_record(
                "task_events",
                &protocol::EventId::random().to_string(),
                json!({}),
            )?;
        }

        let mut reopen = Vec::new();
        let mut head = Vec::new();
        let mut previous = Vec::new();
        for _ in 0..9 {
            let start = Instant::now();
            let workspace = Workspace::open(&owner.db, &owner.root)?;
            reopen.push(start.elapsed());
            let thread = workspace.primary();
            assert_eq!(thread.deltas().len(), 256);
            assert_eq!(thread.head_frontiers(), &content);
            let publication = thread.current_frontiers();
            let start = Instant::now();
            for _ in 0..10_000 {
                black_box(black_box(&thread).head_frontiers());
            }
            head.push(start.elapsed() / 10_000);
            let start = Instant::now();
            for _ in 0..10_000 {
                black_box(thread.previous_frontiers(black_box(&publication))?);
            }
            previous.push(start.elapsed() / 10_000);
        }
        reopen.sort_unstable();
        head.sort_unstable();
        previous.sort_unstable();
        eprintln!(
            "256 publications, 64 content, median reopen {:?}, head {:?}, previous from latest {:?}",
            reopen[4], head[4], previous[4]
        );
        Ok(())
    }

    #[test]
    fn eviction_rebuilds_content_and_indexes_at_the_last_content_delta() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let file = owner.create("file.rs", "abc");
        let id = string(&file, "document_id")?;
        let note = owner.request(
            Method::AnnotationCreate,
            json!({
                "document_id":id, "frontiers":file["frontiers"], "start":1, "end":2, "body":"question"
            }),
        );
        let annotation = string(&note, "annotation_id")?;
        let record = TaskId::random().to_string();
        owner.workspace.edit_primary().put_record(
            "assignments",
            &record,
            json!({"assignment_id":record}),
        )?;
        let thread = owner.workspace.primary();
        let revision = thread.current_frontiers();
        let pinned = thread.cached_snapshot()?;
        let spans = thread.annotations_in(id, &revision, 0..3)?;
        let discussion = thread.annotation(annotation, None)?;
        assert_eq!(spans.len(), 1);
        assert_ne!(pinned.frontiers(), &revision);
        let document = owner.read(id);
        assert!(
            thread
                .projections
                .index(thread.id(), pinned.frontiers(), document.id)
                .is_some()
        );

        owner.workspace.evict_projections();
        let thread = owner.workspace.primary();
        assert_eq!(thread.snapshot()?.frontiers(), pinned.frontiers());
        assert_eq!(
            thread.snapshot_at(&revision)?.frontiers(),
            pinned.frontiers()
        );
        assert!(thread.projections.entries.borrow().is_empty());
        let rebuilt = thread.cached_snapshot()?;
        assert!(!Arc::ptr_eq(&pinned, &rebuilt));
        assert_eq!(rebuilt.frontiers(), pinned.frontiers());
        assert_eq!(owner.read(id).version.frontiers, revision);
        assert_eq!(thread.annotation(annotation, None)?, discussion);
        assert_eq!(thread.annotations_in(id, &revision, 0..3)?, spans);
        assert!(
            thread
                .projections
                .index(thread.id(), pinned.frontiers(), document.id)
                .is_some()
        );

        owner.workspace.evict_projections();
        owner.request(
            Method::DocumentEdit,
            json!({
                "document_id":id, "base_frontiers":protocol::encode_frontiers(&revision),
                "edits":[{"start":0,"end":1,"text":"X"}]
            }),
        );
        assert_eq!(owner.read(id).text(), "Xbc");
        assert_eq!(pinned.documents().next().context("file")?.text(), "abc");
        Ok(())
    }

    #[test]
    fn fork_shares_unchanged_documents_but_recovers_from_its_own_history() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let file = owner.create("file.rs", "base");
        let other = owner.create("other.rs", "unchanged");
        let id = string(&file, "document_id")?;
        let other_id = string(&other, "document_id")?;
        let base = owner.read(id);
        let shared = owner.read(other_id);
        let fork = owner.request(Method::ThreadFork, json!({}));
        let child_id = string(&fork, "thread_id")?;
        let child = owner.workspace.child(child_id)?;
        assert!(child.deltas().is_empty());
        assert_eq!(
            child.cached_snapshot()?.frontiers(),
            child.origin().frontiers()
        );
        let inherited = child.document(id, None)?;
        assert_ne!(inherited.version.frontiers, base.version.frontiers);
        assert!(Arc::ptr_eq(&inherited.document, &base.document));

        owner.request(
            Method::DocumentEdit,
            json!({
                "thread_id":child_id, "document_id":id, "base_frontiers":fork["frontiers"],
                "edits":[{"start":0,"end":4,"text":"child"}]
            }),
        );
        let child = owner.workspace.child(child_id)?;
        assert!(!Arc::ptr_eq(
            &child.document(id, None)?.document,
            &base.document
        ));
        assert!(Arc::ptr_eq(
            &child.document(other_id, None)?.document,
            &shared.document
        ));
        assert_eq!(owner.read(id).text(), "base");
        owner.edit(other_id, 0..9, "parent");
        owner.workspace.evict_projections();
        assert_eq!(owner.read(other_id).text(), "parent");
        let child = owner.workspace.child(child_id)?;
        assert_eq!(child.document(id, None)?.text(), "child");
        assert_eq!(child.document(other_id, None)?.text(), "unchanged");
        assert_eq!(
            child
                .document(
                    id,
                    Some(&protocol::encode_frontiers(&inherited.version.frontiers))
                )?
                .text(),
            "base"
        );
        assert_eq!(inherited.text(), "base");
        Ok(())
    }

    #[test]
    fn content_positions_skip_service_records_and_reopened_files() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let service_record = |owner: &mut TestWorkspace| {
            owner.workspace.edit_primary().put_record(
                "task_events",
                &protocol::EventId::random().to_string(),
                json!({}),
            )
        };
        service_record(&mut owner)?;
        let origin = owner.workspace.primary().origin().frontiers().clone();
        let first = owner.workspace.primary().current_frontiers();
        assert_eq!(owner.workspace.primary().head_frontiers(), &origin);
        assert_eq!(owner.workspace.primary().previous_frontiers(&first)?, None);

        let file = owner.create("a.rs", "abc");
        let opened = owner.workspace.primary().current_frontiers();
        let reopened = owner.create("a.rs", "abc");
        assert_eq!(reopened["created"], false);
        service_record(&mut owner)?;
        owner.request(
            Method::DocumentRename,
            json!({
                "document_id": file["document_id"], "path": "b.rs"
            }),
        );
        let renamed = owner.workspace.primary().current_frontiers();
        service_record(&mut owner)?;
        let check = |thread: &Thread| -> Result<()> {
            assert_eq!(thread.content_positions(), &[1, 4]);
            assert_eq!(thread.head_frontiers(), &renamed);
            let expected = [
                (&origin, None),
                (&opened, Some(&origin)),
                (&opened, Some(&origin)),
                (&opened, Some(&origin)),
                (&renamed, Some(&opened)),
                (&renamed, Some(&opened)),
            ];
            assert_eq!(thread.deltas().len(), expected.len());
            for (delta, (content, previous)) in thread.deltas().iter().zip(expected) {
                assert_eq!(
                    thread
                        .snapshot_at(delta.transition().after.frontiers())?
                        .frontiers(),
                    content
                );
                assert_eq!(
                    thread
                        .previous_frontiers(delta.transition().after.frontiers())?
                        .as_ref(),
                    previous
                );
            }
            Ok(())
        };
        check(&owner.workspace.primary())?;
        owner.restart();
        check(&owner.workspace.primary())?;
        check(&Workspace::observe(&owner.db, &owner.root)?.primary())
    }

    #[test]
    fn only_file_and_annotation_publications_advance_the_edge() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let root = owner.workspace.primary().head_frontiers().clone();
        let file = owner.create("file.rs", "abc");
        let id = string(&file, "document_id")?;
        let opened = owner.workspace.primary().cached_snapshot()?;
        assert_eq!(
            owner
                .workspace
                .primary()
                .previous_frontiers(opened.frontiers())?,
            Some(root.clone())
        );
        owner.create("file.rs", "abc");
        let record = TaskId::random().to_string();
        owner.workspace.edit_primary().put_record(
            "assignments",
            &record,
            json!({"assignment_id":record}),
        )?;
        let revision = owner.workspace.primary().current_frontiers();
        assert_ne!(&revision, opened.frontiers());
        assert_eq!(
            owner.workspace.primary().head_frontiers(),
            opened.frontiers()
        );
        owner.restart();
        assert_eq!(
            owner.workspace.primary().head_frontiers(),
            opened.frontiers()
        );
        let note = owner.request(
            Method::AnnotationCreate,
            json!({
                "document_id":id, "frontiers":protocol::encode_frontiers(&revision), "start":0, "end":1, "body":"question"
            }),
        );
        let annotated = owner.workspace.primary().head_frontiers().clone();
        let agent = owner.workspace.store().agent_actor("reviewer", None);
        let reply = owner.workspace.edit_primary().request_with_receipt(
            Method::AnnotationReply,
            json!({"op_id":protocol::OperationId::random(), "annotation_id":note["annotation_id"], "body":"answer"}),
            Some("reviewer"),
            agent,
            |_| Ok(()),
        )?;
        let replied = protocol::decode_frontiers(string(&reply, "frontiers")?)?;
        owner.edit(id, 0..1, "a");
        let replaced = owner.workspace.primary().head_frontiers().clone();
        assert_ne!(replaced, replied);
        owner.restart();
        let thread = owner.workspace.primary();
        assert_eq!(thread.content_positions(), &[0, 3, 4, 5]);
        assert_eq!(
            thread.snapshot_at(&revision)?.frontiers(),
            opened.frontiers()
        );
        let mut cursor = Some(thread.head_frontiers().clone());
        for expected in [&replaced, &replied, &annotated, opened.frontiers(), &root] {
            let node = thread.snapshot_at(&cursor.context("missing predecessor")?)?;
            assert_eq!(node.frontiers(), expected);
            cursor = thread.previous_frontiers(node.frontiers())?;
        }
        assert!(cursor.is_none());
        let original = thread.annotation(
            string(&note, "annotation_id")?,
            Some(&protocol::encode_frontiers(&annotated)),
        )?;
        assert_eq!(original["replies"], json!([]));
        assert_eq!(opened.documents().next().context("file")?.text(), "abc");
        Ok(())
    }

    #[test]
    fn child_chain_stops_at_its_initial_snapshot() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let file = owner.create("file.rs", "abc");
        let base = owner.workspace.primary().head_frontiers().clone();
        let child = owner.request(
            Method::ThreadFork,
            json!({"frontiers":protocol::encode_frontiers(&base)}),
        );
        let child_id = string(&child, "thread_id")?;
        let initial = protocol::decode_frontiers(string(&child, "frontiers")?)?;
        owner.edit(string(&file, "document_id")?, 0..1, "X");
        owner.request(
            Method::AnnotationCreate,
            json!({
                "thread_id":child_id, "document_id": file["document_id"],
                "frontiers":protocol::encode_frontiers(&initial), "start":0, "end":1, "body":"child"
            }),
        );
        owner.restart();
        let parent = owner.workspace.primary().id();
        let thread = owner.workspace.thread(child_id)?;
        assert_eq!(thread.content_positions(), &[0]);
        let pin = thread.parent().context("missing parent")?;
        assert_eq!(pin.thread_id(), parent);
        assert_eq!(pin.frontiers(), &base);
        assert_eq!(
            thread.previous_frontiers(thread.head_frontiers())?,
            Some(initial.clone())
        );
        let first = thread.snapshot_at(&initial)?;
        assert!(thread.previous_frontiers(first.frontiers())?.is_none());
        assert_eq!(first.documents().next().context("file")?.text(), "abc");
        assert!(thread.snapshot_at(&base).is_err());
        Ok(())
    }

    #[test]
    fn stale_primary_cannot_publish_a_second_successor() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let mut stale = Workspace::open(&owner.db, &owner.root)?;
        let before = stale.primary().current_frontiers();
        owner.create("winner.rs", "first");
        let error = stale
            .request(
                Method::DocumentOpen,
                json!({
                    "op_id": protocol::OperationId::random(), "path":"stale.rs", "text":"second"
                }),
            )
            .expect_err("stale primary advanced");
        assert!(error.to_string().contains("stale_version"));
        assert_eq!(stale.primary().head_frontiers(), &before);
        owner.restart();
        let head = owner.workspace.primary().cached_snapshot()?;
        assert_eq!(
            owner
                .workspace
                .primary()
                .previous_frontiers(head.frontiers())?,
            Some(before)
        );
        assert_eq!(head.documents().len(), 1);
        assert_eq!(head.documents().next().context("file")?.text(), "first");
        Ok(())
    }

    #[test]
    fn projections_share_unchanged_documents_and_keep_historical_unicode_ranges() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let first = instance.create("first.rs", "a한🙂\r\n");
        let second = instance.create("second.rs", "b");
        let id = string(&first, "document_id")?;
        let other = string(&second, "document_id")?;
        let frontiers = protocol::encode_frontiers(&instance.workspace.primary.current_frontiers());
        let original = instance
            .workspace
            .primary()
            .projected(&instance.workspace.primary.doc, id)?;
        let unrelated = instance
            .workspace
            .primary()
            .projected(&instance.workspace.primary.doc, other)?;

        assert_eq!(original.text_in(1..8)?, "한🙂");
        assert!(original.text_in(2..8).is_err());
        assert!(original.text_in(0..10).is_err());
        assert_eq!(instance.read(id).line_count(), 2);
        let thread = instance.request(
            Method::AnnotationCreate,
            json!({
                "document_id":id,"frontiers":frontiers,"start":1,"end":8,"body":"unicode"
            }),
        );
        instance.request(
            Method::AnnotationReply,
            json!({"annotation_id":thread["annotation_id"],"body":"reply"}),
        );
        assert!(Arc::ptr_eq(
            &original,
            &instance
                .workspace
                .primary()
                .projected(&instance.workspace.primary.doc, id)?
        ));
        instance.edit(id, 1..8, "c");
        assert!(Arc::ptr_eq(
            &unrelated,
            &instance
                .workspace
                .primary()
                .projected(&instance.workspace.primary.doc, other)?
        ));
        assert_eq!(instance.read(id).text(), "ac\n");
        assert_eq!(original.text_in(1..8)?, "한🙂");
        let thread = instance.workspace.primary();
        let historical = thread.at_frontiers(&frontiers)?;
        assert_eq!(thread.original_range(&historical, id, 1..8)?.quote, "한🙂");
        instance.restart();
        assert_eq!(
            instance
                .workspace
                .primary()
                .document(id, Some(&frontiers))?
                .text(),
            "a한🙂\n"
        );
        assert_eq!(instance.read(id).text(), "ac\n");
        Ok(())
    }

    #[test]
    fn failed_checkpoint_keeps_the_published_projection() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let document = instance.create("rollback.rs", "before");
        let id = string(&document, "document_id")?;
        let before = instance
            .workspace
            .primary()
            .projected(&instance.workspace.primary.doc, id)?;
        instance.workspace.store.connection.execute_batch(
            "CREATE TEMP TRIGGER fail_receipt BEFORE INSERT ON workspace_receipts
             BEGIN SELECT RAISE(ABORT, 'injected receipt failure'); END;",
        )?;
        let error = instance
            .workspace
            .request(
                Method::DocumentEdit,
                json!({
                    "op_id":protocol::OperationId::derive("test","failed-edit"), "document_id":id, "base_frontiers":document["frontiers"],
                    "edits":[{"start":0,"end":6,"text":"after"}]
                }),
            )
            .expect_err("receipt should fail");
        assert!(error.to_string().contains("injected receipt failure"));
        assert_eq!(
            protocol::encode_frontiers(&instance.workspace.primary.current_frontiers()),
            document["frontiers"]
        );
        assert_eq!(
            &instance.workspace.primary.current_frontiers(),
            instance.workspace.primary.head_frontiers()
        );
        assert!(Arc::ptr_eq(
            &before,
            &instance
                .workspace
                .primary()
                .projected(&instance.workspace.primary.doc, id)?
        ));
        assert_eq!(instance.read(id).text(), "before");
        instance.workspace.evict_projections();
        assert_eq!(instance.read(id).text(), "before");
        instance.restart();
        assert_eq!(instance.read(id).text(), "before");
        Ok(())
    }
}
