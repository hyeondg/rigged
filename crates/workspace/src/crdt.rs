use std::collections::VecDeque;

use loro::UndoManager;
use protocol::Method;

use super::mutation::{EditBase, LocalEdit};
use super::*;

#[derive(Default)]
struct ClientUndoHistory {
    undo: VecDeque<Transition<Version>>,
    redo: VecDeque<Transition<Version>>,
}

#[derive(Default)]
pub(super) struct UndoState {
    clients: BTreeMap<(ClientId, DocumentId), ClientUndoHistory>,
    documents: BTreeMap<DocumentId, UndoManager>,
}

impl UndoState {
    fn record(&mut self, key: (ClientId, DocumentId), transition: Transition<Version>) {
        if self.clients.len() >= 128 && !self.clients.contains_key(&key) {
            self.clients.pop_first();
        }
        let ledger = self.clients.entry(key).or_default();
        ledger.redo.clear();
        if ledger.undo.len() >= 100 {
            ledger.undo.pop_front();
        }
        ledger.undo.push_back(transition);
    }
}

impl WorkspaceSession<'_> {
    pub(super) fn open_document(
        &mut self,
        path: &Path,
        seed: Option<&str>,
        staged: &mut Option<Arc<Document>>,
    ) -> Result<Value> {
        validate_path(path)?;
        let found: Vec<_> = self
            .view()
            .cached_snapshot()?
            .documents()
            .filter(|d| !d.retired && d.path_candidates.iter().any(|p| p == path))
            .collect();
        if found.len() > 1 {
            bail!("ambiguous_path: multiple document identities use this path");
        }
        if let Some(document) = found.into_iter().next() {
            let mut value = serde_json::to_value(document)?;
            value["created"] = false.into();
            value["seed_conflict"] = seed
                .is_some_and(|t| t.replace("\r\n", "\n") != value["text"])
                .into();
            value["path_incarnation"] = value["document_id"].clone();
            return Ok(value);
        }
        let text = match seed {
            Some(text) => text.to_owned(),
            None => {
                let source = fs::canonicalize(self.store.root.join(path))
                    .context("invalid_params: missing file; provide initial text")?;
                if !source.starts_with(&self.store.root) {
                    bail!("invalid_params: file resolves outside the project root");
                }
                fs::read_to_string(source)
                    .context("invalid_params: initial document must be UTF-8")?
            }
        };
        let text = text.replace("\r\n", "\n");
        let document = Arc::new(Document::new(
            DocumentId::random(),
            path.into(),
            vec![path.into()],
            false,
            &text,
        )?);
        let id = document.id.to_string();
        let record = DocumentRecord {
            document_id: document.id,
            path: path.into(),
            created_at: now(),
        };
        insert_record(&self.doc, "documents", &id, &serde_json::to_value(record)?)?;
        coordinates::initialize(&self.doc.get_text(text_root(&id)), &text)?;
        self.doc
            .commit_with(CommitOptions::new().origin("teammates/meta"));
        let mut value =
            serde_json::to_value(document.view(Version::new(self.id(), self.current_frontiers())))?;
        *staged = Some(document);
        value["created"] = true.into();
        value["path_incarnation"] = id.into();
        value["seed_conflict"] = false.into();
        Ok(value)
    }

    pub(super) fn local_edit(
        &mut self,
        id: &str,
        edit: LocalEdit<'_>,
        staged: &mut Option<Arc<Document>>,
    ) -> Result<AppliedMutation> {
        let client = edit.client.to_string();
        let seq = edit.sequence;
        let thread_id = self.id().to_string();
        let previous: i64 = self.store.connection.query_row(
            "SELECT coalesce(max(chain_sequence),0) FROM shared_operations
             WHERE thread_id=? AND client=? AND document_id=? AND authored_frontiers IS NOT NULL",
            params![thread_id, client, id],
            |row| row.get(0),
        )?;
        if seq != previous as usize + 1 {
            bail!("dependency: expected sequence {}", previous + 1)
        }
        let base = match edit.base {
            EditBase::Previous(dependency) => self.store.connection.query_row(
                "SELECT authored_frontiers FROM shared_operations
                 WHERE thread_id=? AND client=? AND document_id=? AND external_id=? AND chain_sequence=?",
                params![thread_id,client,id,dependency.to_string(),previous],
                |row| row.get::<_, String>(0),
            ).context("dependency: missing preceding authored edit")?,
            EditBase::Frontiers(frontiers) => frontiers.to_owned(),
        };
        let authored_base = protocol::decode_frontiers(&base)?;
        let retained: bool = self.store.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_views WHERE thread_id=? AND frontiers=?)",
            params![thread_id, base],
            |r| r.get(0),
        )?;
        if !retained {
            bail!("unavailable_history: unknown retained view")
        }
        let owned: bool = self.store.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_changes WHERE after_frontiers=? AND branch_id IS ?)
              OR EXISTS(SELECT 1 FROM shared_operations WHERE authored_frontiers=? AND client=? AND document_id=? AND thread_id=?)
              OR EXISTS(SELECT 1 FROM thread_forks WHERE thread_id=? AND origin=?)",
            params![base, self.child_id().map(|id| id.to_string()), base, client, id, thread_id, thread_id, base],
            |r| r.get(0),
        )?;
        if !owned {
            bail!("dependency: private authored source belongs to another chain")
        }
        let before = self.doc.state_frontiers();
        // Checkout changes the native peer when detached editing is enabled.
        // Only the text delta is authored there. Metadata is committed at head.
        if authored_base != before {
            self.doc.set_detached_editing(true);
            self.doc.checkout(&authored_base)?;
        }
        let current = self.view().projected(&self.doc, id)?;
        if current.content_hash != edit.before {
            bail!("preimage: wrong source hash")
        }
        self.apply_edits(edit.edits, current, edit.agent, Some(edit.after), staged)?;
        let authored = Transition {
            before: Version::new(self.id(), authored_base),
            after: Version::new(self.id(), self.current_frontiers()),
        };
        self.doc.try_checkout_to_latest()?;
        let after = self.doc.state_frontiers();
        let key = (edit.client, DocumentId::parse(id, "document_id")?);
        let thread = self.id();
        self.undo.record(
            key,
            Transition {
                before: Version::new(thread, before),
                after: Version::new(thread, after),
            },
        );
        // Detached edits may merge with newer work when returning to head.
        let merged = Document::project(&self.doc, id, staged.as_ref())?;
        let view =
            serde_json::to_value(merged.view(Version::new(self.id(), self.current_frontiers())))?;
        *staged = Some(merged);
        Ok(AppliedMutation {
            result: view,
            authored,
        })
    }
}
impl WorkspaceSession<'_> {
    pub(super) fn apply_edits(
        &mut self,
        mut edits: Vec<Edit<'_>>,
        current: Arc<Document>,
        agent: bool,
        after: Option<&str>,
        staged: &mut Option<Arc<Document>>,
    ) -> Result<Value> {
        let batch = coordinates::EditBatch::new(current.snapshot(), &mut edits, MAX_BUFFER_BYTES)?;
        let document = current.edited(&batch)?;
        if after.is_some_and(|hash| document.content_hash != hash) {
            bail!("postimage: invalid normalized result");
        }
        self.commit_document(agent, document, after.is_some(), staged, |text| {
            batch.apply(text)
        })
    }

    pub(super) fn replace_document(
        &mut self,
        id: &str,
        base: &Frontiers,
        text: &str,
        agent: bool,
        staged: &mut Option<Arc<Document>>,
    ) -> Result<Value> {
        let current = self.view().projected(&self.doc, id)?;
        self.view().validate_base(id, &current, base)?;
        let normalized = text.replace("\r\n", "\n");
        validate_text(&normalized, MAX_BUFFER_BYTES, "replacement text")?;
        let mut edits = [Edit {
            range: 0..current.byte_length(),
            replacement: &normalized,
        }];
        let batch = coordinates::EditBatch::new(current.snapshot(), &mut edits, MAX_BUFFER_BYTES)?;
        let document = current.edited(&batch)?;
        self.commit_document(agent, document, false, staged, |text| {
            coordinates::replace(text, &normalized)
        })
    }

    fn commit_document(
        &mut self,
        is_agent: bool,
        document: Arc<Document>,
        local: bool,
        staged: &mut Option<Arc<Document>>,
        apply: impl FnOnce(&loro::LoroText) -> Result<()>,
    ) -> Result<Value> {
        let id = document.id.to_string();
        let mut result = checked(serde_json::to_value(
            document.view(Version::new(self.id(), self.current_frontiers())),
        )?)?;
        if is_agent || local {
            self.pause_undo();
        } else {
            self.enable_text_undo(document.id);
        }
        // A separate peer lets user undo transform over agent edits.
        let agent_branch = is_agent.then(|| self.doc.fork());
        let target = agent_branch.as_ref().unwrap_or(&self.doc);
        let text = target.get_text(text_root(&id));
        apply(&text)?;
        target.commit_with(CommitOptions::new().origin("teammates/text"));
        anyhow::ensure!(
            text.to_string() == result["text"],
            "postimage: Loro and Zed disagree"
        );
        if let Some(branch) = agent_branch {
            self.doc.import_with(
                &branch.export(ExportMode::updates(&self.doc.oplog_vv()))?,
                "teammates/agent",
            )?;
        }
        self.pause_undo();
        result["frontiers"] = json!(protocol::encode_frontiers(&self.current_frontiers()));
        *staged = Some(document);
        Ok(result)
    }
}
impl ThreadView<'_> {
    pub(super) fn validate_base(
        &self,
        id: &str,
        current: &Document,
        frontiers: &Frontiers,
    ) -> Result<()> {
        let historical = self.checkout(frontiers)?;
        let base = self.projected(&historical, id)?;
        let before = maps::OPERATIONS.read(&historical)?;
        let text_operation_since_base =
            maps::OPERATIONS
                .read(&self.doc)?
                .iter()
                .any(|(op, record)| {
                    record["document_id"].as_str() == Some(id)
                        && !before.contains_key(op)
                        && matches!(
                            record["method"].as_str().map(Method::from_wire),
                            Some(
                                Method::DocumentEditLocal
                                    | Method::DocumentEdit
                                    | Method::DocumentReplace
                                    | Method::DocumentUndo
                                    | Method::DocumentRedo
                            )
                        )
                });
        if base.content_hash != current.content_hash || text_operation_since_base {
            bail!(
                "stale_version: document changed; preserve local edits and reconcile against a fresh read"
            );
        }
        Ok(())
    }
}
impl WorkspaceSession<'_> {
    pub(super) fn rename_document(&mut self, rename: Rename<'_>) -> Result<Value> {
        let id = rename.document.to_string();
        let id = id.as_str();
        self.require_live(id)?;
        self.view().document_view(&self.doc, id)?;
        let path = rename.path;
        validate_path(path)?;
        if self.view().cached_snapshot()?.documents().any(|d| {
            !d.retired && d.id.to_string() != id && d.path_candidates.iter().any(|p| p == path)
        }) {
            bail!("path_conflict: another document uses the destination path");
        }
        let observed = self.checkout(&rename.observed)?;
        self.view().document_view(&observed, id)?;
        self.write_rename(
            &self.doc,
            &observed,
            id,
            path,
            rename.claim_id,
            &rename.author,
        )?;
        self.doc
            .commit_with(CommitOptions::new().origin("teammates/meta"));
        Ok(serde_json::to_value(
            self.view().document_view(&self.doc, id)?,
        )?)
    }

    pub(super) fn write_rename(
        &self,
        target: &LoroDoc,
        observed: &LoroDoc,
        id: &str,
        path: &Path,
        claim_id: ClaimId,
        author: &str,
    ) -> Result<()> {
        let existing = maps::RENAMES.read(observed)?;
        let supersedes: Vec<_> = existing
            .iter()
            .filter(|(_, v)| v["document_id"].as_str() == Some(id))
            .map(|(id, _)| *id)
            .collect();
        insert_record(
            target,
            "renames",
            &claim_id.to_string(),
            &json!({
                "document_id":id,"path":path,"supersedes":supersedes,"author":author,
            }),
        )
    }

    fn enable_text_undo(&mut self, id: DocumentId) {
        self.pause_undo();
        let thread = &mut *self.thread;
        let manager = thread.undo.documents.entry(id).or_insert_with(|| {
            let mut manager = UndoManager::new(&thread.doc);
            manager.set_merge_interval(0);
            manager.set_max_undo_steps(100);
            manager.add_exclude_origin_prefix("teammates/meta");
            manager
        });
        manager.resume();
    }

    fn pause_undo(&self) {
        for manager in self.undo.documents.values() {
            manager.pause();
        }
    }

    pub(super) fn undo_document(
        &mut self,
        id: &str,
        client: Option<ClientId>,
        redo: bool,
    ) -> Result<Value> {
        let key = self.view().document_view(&self.doc, id)?.id;
        self.pause_undo();
        if let Some(client) = client {
            let thread = self.id();
            let ledger = self
                .thread
                .undo
                .clients
                .get_mut(&(client, key))
                .context("undo_unavailable: history resets on server restart")?;
            let (from, to) = if redo {
                (&mut ledger.redo, &mut ledger.undo)
            } else {
                (&mut ledger.undo, &mut ledger.redo)
            };
            let Transition { before, after } =
                from.back().context("undo_unavailable: empty stack")?;
            ensure!(
                before.thread_id == thread && after.thread_id == thread,
                "thread_mismatch: foreign undo interval"
            );
            let head = self.thread.doc.state_frontiers();
            // The recorded interval contains only the merged text effect, never metadata.
            let mut inverse = self
                .thread
                .doc
                .inner()
                .diff(&after.frontiers, &before.frontiers)?;
            inverse.transform(
                &self.thread.doc.inner().diff(&after.frontiers, &head)?,
                true,
            );
            self.thread.doc.inner().apply_diff(inverse)?;
            self.thread
                .doc
                .commit_with(CommitOptions::new().origin("teammates/text"));
            from.pop_back();
            to.push_back(Transition {
                before: Version::new(thread, head),
                after: Version::new(thread, self.thread.doc.state_frontiers()),
            });
            return Ok(serde_json::to_value(
                self.view().document_view(&self.doc, id)?,
            )?);
        }
        let manager = self
            .undo
            .documents
            .get_mut(&key)
            .context("undo_unavailable: no local text history in this service session")?;
        if (redo && !manager.can_redo()) || (!redo && !manager.can_undo()) {
            bail!("undo_unavailable: no local text step is available");
        }
        manager.resume();
        let changed = if redo {
            manager.redo()?
        } else {
            manager.undo()?
        };
        manager.pause();
        self.doc
            .commit_with(CommitOptions::new().origin("teammates/meta"));
        let mut value = serde_json::to_value(self.view().document_view(&self.doc, id)?)?;
        value["changed"] = changed.into();
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::TestWorkspace;
    use crate::*;

    #[test]
    fn invalid_or_stale_edits_are_atomic() {
        let mut a = TestWorkspace::new();
        let doc = a.create("a.txt", "a🙂b");
        let id = doc["document_id"].as_str().unwrap();
        let before = a.workspace.primary().current_frontiers();
        let bad = a.workspace.request(
            Method::DocumentEdit,
            json!({"op_id":protocol::OperationId::derive("test","invalid-boundary"),"document_id":id,
            "base_frontiers":doc["frontiers"],"edits":[{"start":0,"end":1,"text":"x"},{"start":2,"end":3,"text":"y"}]}),
        );
        assert!(bad.unwrap_err().to_string().contains("UTF-8"));
        assert_eq!(before, a.workspace.primary().current_frontiers());
        a.edit(id, 0..1, "x");
        let before = a.workspace.primary().current_frontiers();
        let stale = a.workspace.request(
            Method::DocumentEdit,
            json!({"op_id":protocol::OperationId::derive("test","stale"),"document_id":id,
            "base_frontiers":doc["frontiers"],"edits":[{"start":0,"end":1,"text":"z"}]}),
        );
        assert!(stale.unwrap_err().to_string().starts_with("stale_version:"));
        assert_eq!(before, a.workspace.primary().current_frontiers());
        assert_eq!(a.read(id).text(), "x🙂b");
        a.edit(id, 0..1, "a");
        assert_eq!(a.read(id).text(), "a🙂b");
        assert!(
            a.workspace
                .primary()
                .validate_text_base(id, doc["frontiers"].as_str().unwrap())
                .unwrap_err()
                .to_string()
                .starts_with("stale_version:"),
            "equal bytes must not hide intervening edit history"
        );
    }

    #[test]
    fn offline_undo_and_redo_reverse_only_the_merged_text() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let file = owner.create("demo", "ab");
        let id = string(&file, "document_id")?;
        let client = ClientId::random();
        let operation = OperationId::random();
        let concurrent = owner.edit(id, 0..0, "N");
        let receipt = owner.request(
            Method::DocumentEditLocal,
            json!({
                "_client": client, "_external": OperationId::random(), "op_id": operation,
                "document_id": id, "base_frontiers": file["frontiers"], "sequence": 1,
                "before_hash": hash(b"ab"), "after_hash": hash(b"abV"),
                "edits": [{"start": 2, "end": 2, "text": "V"}],
            }),
        );
        assert_eq!(owner.read(id).text(), "NabV");
        let thread = owner.workspace.primary();
        let key = (client, DocumentId::parse(id, "document_id")?);
        let text = thread
            .undo
            .clients
            .get(&key)
            .and_then(|ledger| ledger.undo.back())
            .context("missing undo transition")?;
        let publication = thread
            .deltas()
            .last()
            .context("missing publication")?
            .transition();
        assert_eq!(text.before, publication.before.version.checkout);
        assert_eq!(
            protocol::encode_frontiers(&text.before.frontiers),
            concurrent["frontiers"]
        );
        assert_ne!(text.after, publication.after.version.checkout);
        assert_ne!(
            protocol::encode_frontiers(&text.after.frontiers),
            receipt["authored_frontiers"]
        );
        let merged = thread.doc.fork_at(&text.after.frontiers)?;
        assert_eq!(merged.get_text(text_root(id)).to_string(), "NabV");
        assert!(read_record(&merged, "operations", &operation.to_string())?.is_none());

        owner.edit(id, 0..0, "!");
        for (method, expected) in [
            (Method::DocumentUndo, "!Nab"),
            (Method::DocumentRedo, "!NabV"),
        ] {
            owner.request(
                method,
                json!({
                    "document_id": id, "_client": client, "_external": OperationId::random(),
                }),
            );
            assert_eq!(owner.read(id).text(), expected);
            let thread = owner.workspace.primary();
            let record = require_record(&thread.doc, "operations", &operation.to_string())?;
            assert_eq!(record["delta"]["delta_id"], receipt["delta_id"]);
        }
        owner.restart();
        assert_eq!(owner.read(id).text(), "!NabV");
        Ok(())
    }

    #[test]
    fn selective_undo_excludes_other_documents_and_metadata() {
        let mut a = TestWorkspace::new();
        let first = a.create("first.txt", "A");
        let second = a.create("second.txt", "B");
        let first_id = first["document_id"].as_str().unwrap();
        let second_id = second["document_id"].as_str().unwrap();
        a.edit(first_id, 1..1, "local");
        a.edit(second_id, 1..1, "other");
        let annotation = a.request(
            Method::AnnotationCreate,
            json!({"document_id":first_id,
            "frontiers":protocol::encode_frontiers(&a.read(first_id).version.frontiers),"start":0,"end":1,"body":"Keep this"}),
        );
        a.request(Method::DocumentUndo, json!({"document_id":first_id}));
        assert_eq!(a.read(first_id).text(), "A");
        assert_eq!(a.read(second_id).text(), "Bother");
        assert!(
            a.workspace
                .primary()
                .annotation(annotation["annotation_id"].as_str().unwrap(), None)
                .is_ok()
        );
        a.request(Method::DocumentRedo, json!({"document_id":first_id}));
        assert_eq!(a.read(first_id).text(), "Alocal");
        a.restart();
        assert!(
            a.workspace
                .request(
                    Method::DocumentUndo,
                    json!({"op_id":protocol::OperationId::random(),"document_id":first_id})
                )
                .unwrap_err()
                .to_string()
                .starts_with("undo_unavailable:")
        );
    }

    #[test]
    fn agent_replacement_preserves_unchanged_anchors_and_is_excluded_from_user_undo() {
        let mut a = TestWorkspace::new();
        let doc = a.create("a.txt", "first KEEP last");
        let id = doc["document_id"].as_str().unwrap();
        let annotation = a.request(
            Method::AnnotationCreate,
            json!({"document_id":id,"frontiers":doc["frontiers"],
            "start":6,"end":10,"body":"Preserve identity"}),
        );
        a.edit(id, 0..0, "local ");
        let current = a.read(id);
        a.request(
            Method::DocumentReplace,
            json!({"document_id":id,"base_frontiers":protocol::encode_frontiers(&current.version.frontiers),
            "text":"local changed KEEP ending","origin":"agent:run-1"}),
        );
        let resolved = a
            .workspace
            .primary()
            .annotation(annotation["annotation_id"].as_str().unwrap(), None)
            .unwrap();
        assert_eq!(resolved["resolution"]["status"], "present_unchanged");
        assert_eq!(
            resolved["resolution"]["targets"][0]["surviving_original_characters"],
            4
        );
        a.request(Method::DocumentUndo, json!({"document_id":id}));
        assert_eq!(a.read(id).text(), "changed KEEP ending");
        a.request(Method::DocumentRedo, json!({"document_id":id}));
        assert_eq!(a.read(id).text(), "local changed KEEP ending");
    }
}
