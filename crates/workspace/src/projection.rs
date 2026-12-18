use std::borrow::Cow;

use anyhow::ensure;
use loro::ContainerID;

use super::*;

/// A published file and annotation state on one thread. Clones share
/// immutable documents. Use [`Thread::previous_version`] to walk publications.
#[derive(Clone)]
pub struct ThreadSnapshot {
    version: Version,
    pub(super) annotation_indexes: BTreeMap<DocumentId, super::annotation::AnnotationIndex>,
    pub(super) attachments: super::annotation::AnnotationDirectory,
    pub(super) documents: BTreeMap<DocumentId, Arc<Document>>,
}

impl ThreadSnapshot {
    pub(super) fn project(
        doc: &LoroDoc,
        workspace_id: WorkspaceId,
        thread_id: ThreadId,
        previous: Option<&Self>,
        staged: Option<&Arc<Document>>,
        refresh: impl Fn(&str) -> bool,
    ) -> Result<Self> {
        let identity = require_record(doc, "identity", "workspace")?;
        if identity["workspace_id"] != workspace_id.to_string()
            || identity["format"].as_str() != Some(FORMAT)
        {
            bail!("workspace_mismatch: envelope identity does not match the replicated workspace");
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
                .context("invalid_params: invalid replicated annotation")?;
            if annotation.annotation_id != id {
                bail!("invalid_params: annotation identity mismatch");
            }
            let document = documents
                .get(&annotation.original.document_id)
                .context("invalid_params: annotation references a missing document")?;
            validate_text(&annotation.body, MAX_BODY, "replicated annotation body")?;
            validate_anchored_range(doc, workspace_id, &annotation.original)?;
            attachments.original(document.id, annotation.annotation_id);
        }
        for (key, reply) in read_map::<ReplyId>(doc, "replies")? {
            if ReplyId::parse(string(&reply, "reply_id")?, "reply_id")? != key {
                bail!("invalid_params: mismatched reply_id");
            }
            require_record(doc, "annotations", string(&reply, "annotation_id")?)?;
            validate_text(string(&reply, "body")?, MAX_BODY, "replicated reply")?;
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
                    bail!("invalid_params: invalid replicated annotation status");
                }
            }
            validate_claim_dag(&records, namespace)?;
            if namespace == "bindings" {
                attachments.bind(records)?;
            }
        }
        Ok(Self {
            version: Version::current(thread_id, doc),
            annotation_indexes: BTreeMap::new(),
            attachments,
            documents,
        })
    }

    /// The exact checkout for reading this node's files and annotations.
    pub fn version(&self) -> &Version {
        &self.version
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

    pub(super) fn publish(&mut self, mut next: Self, method: Method, document_id: Option<&str>) {
        next.annotation_indexes = std::mem::take(&mut self.annotation_indexes);
        match method {
            Method::AnnotationReply | Method::AnnotationSetStatus | Method::DocumentRename => {}
            // A rebind can supersede any number of claims in different documents.
            Method::WorkspaceImport | Method::AnnotationRebind => next.annotation_indexes.clear(),
            _ => {
                if let Some(id) =
                    document_id.and_then(|id| DocumentId::parse(id, "document_id").ok())
                {
                    next.annotation_indexes.remove(&id);
                } else {
                    next.annotation_indexes.clear();
                }
            }
        }
        *self = next;
    }
}

// An import can contain several authors' edits, only task records, or no
// new operations. Native containers also distinguish replacing text with
// identical bytes from a retry that leaves insertion identities untouched.
pub(super) fn advances(doc: &LoroDoc, before: &Version, after: &Version) -> Result<bool> {
    if before.thread_id() != after.thread_id() {
        // An empty replica can adopt a different workspace's root.
        return Ok(true);
    }
    let changes = doc.try_find_id_spans_between(before.frontiers(), after.frontiers())?;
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

impl Thread {
    /// Latest published file and annotation state. Clone it to keep a node across writes.
    pub fn head(&self) -> &ThreadSnapshot {
        &self.head
    }

    /// Resolves a published revision to its content node. Service-only revisions
    /// share the preceding node. Detached edits and foreign revisions are rejected.
    pub fn snapshot_at(&self, revision: &Version) -> Result<Cow<'_, ThreadSnapshot>> {
        self.require_published(revision)?;
        self.snapshot_for_checkout(&self.checkout(revision)?)
    }

    pub(super) fn snapshot_for_checkout(&self, doc: &LoroDoc) -> Result<Cow<'_, ThreadSnapshot>> {
        let revision = Version::current(self.id(), doc);
        if &revision == self.head.version() || revision == self.current_version() {
            return Ok(Cow::Borrowed(self.head()));
        }
        let mut node = self.validate_project_at(doc, self.context.workspace_id, None, |_| true)?;
        node.version = self.content_version(&revision)?;
        Ok(Cow::Owned(node))
    }

    pub(super) fn restore_head_version(&mut self) -> Result<()> {
        self.head.version = self.content_version(self.head.version())?;
        Ok(())
    }

    /// Returns the previous content publication on this Thread. At the
    /// origin, use [`Self::parent`] to continue in the parent history.
    ///
    /// # Errors
    ///
    /// Rejects a foreign or unpublished revision or inconsistent stored history.
    pub fn previous_version(&self, revision: &Version) -> Result<Option<Version>> {
        self.require_published(revision)?;
        let content = self.content_version(revision)?;
        self.prior_publication(&content)?
            .map(|prior| self.content_version(&prior))
            .transpose()
    }

    fn content_version(&self, revision: &Version) -> Result<Version> {
        let mut cursor = revision.clone();
        while let Some(prior) = self.prior_publication(&cursor)? {
            if advances(&self.doc, &prior, &cursor)? {
                break;
            }
            cursor = prior;
        }
        Ok(cursor)
    }

    // A merge may carry several Deltas and a repeated import may carry
    // none. Only the publication record identifies the preceding checkout.
    fn prior_publication(&self, revision: &Version) -> Result<Option<Version>> {
        let mut query = self.connection.prepare_cached(
            "SELECT before_version FROM workspace_changes
             WHERE branch_id IS ?1 AND after_version=?2 AND before_version<>after_version
             ORDER BY sequence DESC LIMIT 1",
        )?;
        let branch = self.child_id().map(|id| id.to_string());
        let prior: Option<String> = query
            .query_row(params![branch, revision.to_string()], |row| row.get(0))
            .optional()?;
        let Some(prior) = prior else { return Ok(None) };
        let prior = Version::parse(&prior)?;
        // Bootstrap may replace an empty primary with another workspace.
        Ok((prior.thread_id() == self.id()).then_some(prior))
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
        validate_text(&text, MAX_BUFFER_BYTES, "replicated document")?;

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
    fn only_file_and_annotation_publications_advance_the_edge() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let root = owner.workspace.primary().head().version().clone();
        let file = owner.create("file.rs", "abc");
        let id = string(&file, "document_id")?;
        let opened = owner.workspace.primary().head().clone();
        assert_eq!(
            owner
                .workspace
                .primary()
                .previous_version(opened.version())?,
            Some(root.clone())
        );
        owner.create("file.rs", "abc");
        let record = uuid();
        owner.workspace.primary_mut().put_record(
            "assignments",
            &record,
            json!({"assignment_id":record}),
        )?;
        let revision = owner.workspace.primary().current_version();
        assert_ne!(&revision, opened.version());
        assert_eq!(owner.workspace.primary().head().version(), opened.version());
        owner.restart();
        assert_eq!(owner.workspace.primary().head().version(), opened.version());
        let note = owner.request(
            Method::AnnotationCreate,
            json!({
                "document_id":id, "version":revision, "start":0, "end":1, "body":"question"
            }),
        );
        let annotated = owner.workspace.primary().head().version().clone();
        let agent = owner.workspace.primary().agent_actor("reviewer", None);
        let reply = owner.workspace.primary_mut().request_with_receipt(
            Method::AnnotationReply,
            json!({"op_id":uuid(), "annotation_id":note["annotation_id"], "body":"answer"}),
            Some("reviewer"),
            agent,
            |_| Ok(()),
        )?;
        let replied = Version::parse(string(&reply, "version")?)?;
        owner.edit(id, 0..1, "a");
        let replaced = owner.workspace.primary().head().version().clone();
        assert_ne!(replaced, replied);
        owner.restart();
        let thread = owner.workspace.primary();
        assert_eq!(thread.snapshot_at(&revision)?.version(), opened.version());
        let mut cursor = Some(thread.head().version().clone());
        for expected in [&replaced, &replied, &annotated, opened.version(), &root] {
            let node = thread.snapshot_at(&cursor.context("missing predecessor")?)?;
            assert_eq!(node.version(), expected);
            cursor = thread.previous_version(node.version())?;
        }
        assert!(cursor.is_none());
        let original = thread.annotation(
            string(&note, "annotation_id")?,
            Some(&annotated.to_string()),
        )?;
        assert_eq!(original["replies"], json!([]));
        assert_eq!(opened.documents().next().context("file")?.text(), "abc");
        Ok(())
    }

    #[test]
    fn child_chain_stops_at_its_initial_snapshot() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let file = owner.create("file.rs", "abc");
        let base = owner.workspace.primary().head().version().clone();
        let child = owner.request(Method::ThreadFork, json!({"version":base}));
        let child_id = string(&child, "thread_id")?;
        let initial = Version::parse(string(&child, "version")?)?;
        owner.edit(string(&file, "document_id")?, 0..1, "X");
        owner.request(
            Method::AnnotationCreate,
            json!({
                "thread_id":child_id, "document_id": file["document_id"],
                "version":initial, "start":0, "end":1, "body":"child"
            }),
        );
        owner.restart();
        let parent = owner.workspace.primary().id();
        let thread = owner.workspace.thread(child_id)?;
        let pin = thread.parent().context("missing parent")?;
        assert_eq!(pin.uuid, parent);
        assert_eq!(pin.version, base);
        assert_eq!(
            thread.previous_version(thread.head().version())?,
            Some(initial.clone())
        );
        let first = thread.snapshot_at(&initial)?;
        assert!(thread.previous_version(first.version())?.is_none());
        assert_eq!(first.documents().next().context("file")?.text(), "abc");
        assert!(thread.snapshot_at(&base).is_err());
        Ok(())
    }

    #[test]
    fn merged_operations_publish_once_and_replay_is_inert() -> Result<()> {
        let mut source = TestWorkspace::new();
        let file = source.create("file.rs", "abc");
        let id = string(&file, "document_id")?;
        let mut peer = TestWorkspace::new();
        peer.import(source.export());
        let thread = peer.workspace.primary();
        assert!(thread.previous_version(thread.head().version())?.is_none());
        peer.edit(id, 3..3, "!");
        let local = peer.workspace.primary().head().version().clone();
        source.edit(id, 0..0, "1");
        source.edit(id, 0..0, "2");
        let packet = source.export();
        peer.import(packet.clone());
        let merged = peer.workspace.primary().head().version().clone();
        peer.import(packet);
        let task = uuid();
        source.workspace.primary_mut().put_record(
            "assignments",
            &task,
            json!({"assignment_id":task}),
        )?;
        peer.import(source.export());
        peer.restart();
        let head = peer.workspace.primary().head();
        assert_eq!(head.version(), &merged);
        assert_eq!(
            peer.workspace.primary().previous_version(head.version())?,
            Some(local)
        );
        assert_eq!(
            head.documents().next().context("merged file")?.text(),
            "21abc!"
        );
        Ok(())
    }

    #[test]
    fn stale_primary_cannot_publish_a_second_successor() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let mut stale = Workspace::open(&owner.db, &owner.root)?;
        let before = stale.primary().current_version();
        owner.create("winner.rs", "first");
        let error = stale
            .request(
                Method::DocumentOpen,
                json!({
                    "op_id": uuid(), "path":"stale.rs", "text":"second"
                }),
            )
            .expect_err("stale primary advanced");
        assert!(error.to_string().contains("stale_version"));
        assert_eq!(stale.primary().head().version(), &before);
        owner.restart();
        let head = owner.workspace.primary().head();
        assert_eq!(
            owner.workspace.primary().previous_version(head.version())?,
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
        let version = instance.workspace.primary.current_version().to_string();
        let original = instance
            .workspace
            .primary
            .projected(&instance.workspace.primary.doc, id)?;
        let unrelated = instance
            .workspace
            .primary
            .projected(&instance.workspace.primary.doc, other)?;

        assert_eq!(original.text_in(1..8)?, "한🙂");
        assert!(original.text_in(2..8).is_err());
        assert!(original.text_in(0..10).is_err());
        assert_eq!(instance.read(id).line_count(), 2);
        let thread = instance.request(
            Method::AnnotationCreate,
            json!({
                "document_id":id,"version":version,"start":1,"end":8,"body":"unicode"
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
                .primary
                .projected(&instance.workspace.primary.doc, id)?
        ));
        instance.edit(id, 1..8, "c");
        assert!(Arc::ptr_eq(
            &unrelated,
            &instance
                .workspace
                .primary
                .projected(&instance.workspace.primary.doc, other)?
        ));
        assert_eq!(instance.read(id).text(), "ac\n");
        assert_eq!(original.text_in(1..8)?, "한🙂");
        let thread = instance.workspace.primary();
        let historical = thread.at_version(&version)?;
        assert_eq!(thread.original_range(&historical, id, 1..8)?.quote, "한🙂");
        instance.restart();
        assert_eq!(
            instance
                .workspace
                .primary
                .document(id, Some(&version))?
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
            .primary
            .projected(&instance.workspace.primary.doc, id)?;
        instance.workspace.primary.connection.execute_batch(
            "CREATE TEMP TRIGGER fail_receipt BEFORE INSERT ON workspace_receipts
             BEGIN SELECT RAISE(ABORT, 'injected receipt failure'); END;",
        )?;
        let error = instance
            .workspace
            .request(
                Method::DocumentEdit,
                json!({
                    "op_id":protocol::stable_uuid("test","failed-edit"), "document_id":id, "base_version":document["version"],
                    "edits":[{"start":0,"end":6,"text":"after"}]
                }),
            )
            .expect_err("receipt should fail");
        assert!(error.to_string().contains("injected receipt failure"));
        assert_eq!(
            instance.workspace.primary.current_version().to_string(),
            document["version"]
        );
        assert_eq!(
            &instance.workspace.primary.current_version(),
            instance.workspace.primary.head().version()
        );
        assert!(Arc::ptr_eq(
            &before,
            &instance
                .workspace
                .primary
                .projected(&instance.workspace.primary.doc, id)?
        ));
        assert_eq!(instance.read(id).text(), "before");
        instance.restart();
        assert_eq!(instance.read(id).text(), "before");
        Ok(())
    }
}
