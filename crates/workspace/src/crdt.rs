use protocol::Method;

use super::*;

impl Workspace {
    pub(super) fn open_document(
        &mut self,
        input: &Value,
        staged: &mut Option<Arc<Document>>,
    ) -> Result<Value> {
        let path = Path::new(string(input, "path")?);
        validate_path(path)?;
        let found: Vec<_> = self
            .documents()?
            .into_iter()
            .filter(|d| !d.retired && d.path_candidates.iter().any(|p| p == path))
            .collect();
        if found.len() > 1 {
            bail!("ambiguous_path: multiple document identities use this path");
        }
        if let Some(document) = found.into_iter().next() {
            let mut value = serde_json::to_value(document)?;
            value["created"] = false.into();
            value["seed_conflict"] = input["text"]
                .as_str()
                .is_some_and(|t| t.replace("\r\n", "\n") != value["text"])
                .into();
            value["path_incarnation"] = value["document_id"].clone();
            return Ok(value);
        }
        let text = match optional_string(input, "text")? {
            Some(text) => text.to_owned(),
            None => {
                let source = fs::canonicalize(self.root.join(path))
                    .context("invalid_params: missing file; provide initial text")?;
                if !source.starts_with(&self.root) {
                    bail!("invalid_params: file resolves outside the project root");
                }
                fs::read_to_string(source)
                    .context("invalid_params: initial document must be UTF-8")?
            }
        };
        let text = text.replace("\r\n", "\n");
        let document = Arc::new(Document::new(
            Uuid::new_v4(),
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
        self.doc.get_text(text_root(&id)).insert_utf8(0, &text)?;
        self.doc
            .commit_with(CommitOptions::new().origin("teammates/meta"));
        let mut value = serde_json::to_value(document.view(self.version()))?;
        *staged = Some(document);
        value["created"] = true.into();
        value["path_incarnation"] = id.into();
        value["seed_conflict"] = false.into();
        Ok(value)
    }

    pub(super) fn local_edit(
        &mut self,
        input: &Value,
        authored_base: &mut String,
        staged: &mut Option<Arc<Document>>,
    ) -> Result<Value> {
        let client = string(input, "_client")?;
        let id = string(input, "document_id")?;
        let seq = integer(input, "sequence")?;
        let previous:i64=self.connection.query_row("SELECT coalesce(max(chain_sequence),0) FROM shared_operations WHERE thread_id=? AND client=? AND document_id=? AND authored_version IS NOT NULL",params![self.thread_id(),client,id],|r|r.get(0))?;
        if seq != previous as usize + 1 {
            bail!("dependency: expected sequence {}", previous + 1)
        }
        let base = if let Some(dep) = optional_string(input, "previous_op")? {
            self.connection.query_row("SELECT authored_version FROM shared_operations WHERE thread_id=? AND client=? AND document_id=? AND external_id=? AND chain_sequence=?",params![self.thread_id(),client,id,dep,previous],|r|r.get::<_,String>(0)).context("dependency: missing preceding authored edit")?
        } else {
            string(input, "base_version")?.to_owned()
        };
        version_frontiers(self.scope(), &base)?;
        let retained: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_views WHERE version=?)",
            [&base],
            |r| r.get(0),
        )?;
        if !retained {
            bail!("unavailable_history: unknown retained view")
        }
        if input.get("previous_op").is_some() && input.get("base_version").is_some() {
            bail!("dependency: supply exactly one source")
        }
        let owned: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_changes WHERE after_version=? AND branch_id IS ?)
              OR EXISTS(SELECT 1 FROM shared_operations WHERE authored_version=? AND client=? AND document_id=? AND thread_id=?)
              OR EXISTS(SELECT 1 FROM thread_forks WHERE thread_id=? AND initial_version=?)",
            params![base, self.branch.as_ref().map(|b| b.id.to_string()), base, client, id, self.thread_id(), self.thread_id(), base],
            |r| r.get(0),
        )?;
        if !owned {
            bail!("dependency: private authored source belongs to another chain")
        }
        authored_base.clone_from(&base);
        let before = self.doc.state_frontiers();
        // Checkout changes the native peer when detached editing is enabled.
        // Only the text delta is authored there. Metadata is committed at head.
        if base != self.version() {
            let encoded = base
                .strip_prefix(&format!("{}:", self.scope()))
                .context("workspace_mismatch: wrong base")?;
            self.doc.set_detached_editing(true);
            self.doc
                .checkout(&Frontiers::decode(&BASE64.decode(encoded)?)?)?;
        }
        let current = self.projected(&self.doc, id)?;
        if current.content_hash != string(input, "before_hash")? {
            bail!("preimage: wrong source hash")
        }
        self.apply_edits(input, current, true, staged)?;
        let authored = self.version();
        self.doc.try_checkout_to_latest()?;
        let after = self.doc.state_frontiers();
        let key = (
            parse_uuid(client, "client")?,
            parse_uuid(id, "document_id")?,
        );
        if self.ledgers.len() >= 128 && !self.ledgers.contains_key(&key) {
            self.ledgers.pop_first();
        }
        let ledger = self.ledgers.entry(key).or_default();
        ledger.redo.clear();
        if ledger.undo.len() >= 100 {
            ledger.undo.remove(0);
        }
        ledger.undo.push((before, after));
        // Detached edits may merge with newer work when returning to head.
        let merged = Document::project(&self.doc, id, staged.as_ref())?;
        let mut view = serde_json::to_value(merged.view(self.version()))?;
        *staged = Some(merged);
        view["authored_version"] = authored.into();
        Ok(view)
    }

    pub(super) fn edit_document(
        &mut self,
        input: &Value,
        staged: &mut Option<Arc<Document>>,
    ) -> Result<Value> {
        let id = string(input, "document_id")?;
        let current = self.projected(&self.doc, id)?;
        self.validate_base(id, &current, string(input, "base_version")?)?;
        self.apply_edits(input, current, false, staged)
    }

    fn apply_edits(
        &mut self,
        input: &Value,
        current: Arc<Document>,
        local: bool,
        staged: &mut Option<Arc<Document>>,
    ) -> Result<Value> {
        let mut edits = input
            .get("edits")
            .context("invalid_params: missing edits")?
            .as_array()
            .context("invalid_params: invalid edit list")?
            .iter()
            .map(|edit| {
                Ok(Edit {
                    range: integer(edit, "start")?..integer(edit, "end")?,
                    replacement: string(edit, "text")?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let document = current.edited(&mut edits)?;
        if local && document.content_hash != string(input, "after_hash")? {
            bail!("postimage: invalid normalized result");
        }
        self.commit_document(input, document, local, staged, |text| {
            // The request uses coordinates in a single immutable preimage.
            for Edit { range, replacement } in edits.iter().rev() {
                text.delete_utf8(range.start, range.len())?;
                text.insert_utf8(range.start, replacement)?;
            }
            Ok(())
        })
    }

    pub(super) fn replace_document(
        &mut self,
        input: &Value,
        staged: &mut Option<Arc<Document>>,
    ) -> Result<Value> {
        let id = string(input, "document_id")?;
        let current = self.projected(&self.doc, id)?;
        self.validate_base(id, &current, string(input, "base_version")?)?;
        let normalized = string(input, "text")?.replace("\r\n", "\n");
        validate_text(&normalized, MAX_BUFFER_BYTES, "replacement text")?;
        let document = current.edited(&mut [Edit {
            range: 0..current.byte_length(),
            replacement: &normalized,
        }])?;
        self.commit_document(input, document, false, staged, |text| {
            // A refined diff keeps unchanged insertion IDs and their annotations.
            text.update(
                &normalized,
                loro::UpdateOptions {
                    timeout_ms: Some(2000.0),
                    use_refined_diff: true,
                },
            )
            .map_err(|error| anyhow!("invalid_params: replacement diff failed: {error:?}"))
        })
    }

    fn commit_document(
        &mut self,
        input: &Value,
        document: Arc<Document>,
        local: bool,
        staged: &mut Option<Arc<Document>>,
        apply: impl FnOnce(&loro::LoroText) -> Result<()>,
    ) -> Result<Value> {
        let id = document.id.to_string();
        let mut result = checked(serde_json::to_value(document.view(self.version()))?)?;
        let is_agent =
            optional_string(input, "origin")?.is_some_and(|origin| origin.starts_with("agent"));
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
                "teammates/import",
            )?;
        }
        self.pause_undo();
        result["version"] = self.version().into();
        *staged = Some(document);
        Ok(result)
    }

    pub(super) fn validate_base(&self, id: &str, current: &Document, version: &str) -> Result<()> {
        let historical = self.at_version(version)?;
        let base = self.projected(&historical, id)?;
        let before = read_map(&historical, "operations")?;
        let text_operation_since_base =
            read_map(&self.doc, "operations")?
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

    pub(super) fn rename_document(&mut self, input: &Value) -> Result<Value> {
        let id = string(input, "document_id")?;
        self.document_view(&self.doc, id)?;
        let path = Path::new(string(input, "path")?);
        validate_path(path)?;
        if self.documents()?.iter().any(|d| {
            !d.retired && d.id.to_string() != id && d.path_candidates.iter().any(|p| p == path)
        }) {
            bail!("path_conflict: another document uses the destination path");
        }
        let observed = self.observed(input)?;
        self.document_view(&observed, id)?;
        self.write_rename(
            &self.doc,
            &observed,
            id,
            path,
            string(input, "op_id")?,
            &author(input)?,
        )?;
        self.doc
            .commit_with(CommitOptions::new().origin("teammates/meta"));
        Ok(serde_json::to_value(self.document_view(&self.doc, id)?)?)
    }

    pub(super) fn write_rename(
        &self,
        target: &LoroDoc,
        observed: &LoroDoc,
        id: &str,
        path: &Path,
        operation: &str,
        author: &str,
    ) -> Result<()> {
        let existing = read_map(observed, "renames")?;
        let supersedes: Vec<_> = existing
            .iter()
            .filter(|(_, v)| v["document_id"].as_str() == Some(id))
            .map(|(id, _)| *id)
            .collect();
        insert_record(
            target,
            "renames",
            operation,
            &json!({
                "document_id":id,"path":path,"supersedes":supersedes,"author":author,
            }),
        )
    }

    fn enable_text_undo(&mut self, id: Uuid) {
        self.pause_undo();
        let manager = self.undo.entry(id).or_insert_with(|| {
            let mut manager = UndoManager::new(&self.doc);
            manager.set_merge_interval(0);
            manager.set_max_undo_steps(100);
            manager.add_exclude_origin_prefix("teammates/meta");
            manager
        });
        manager.resume();
    }

    fn pause_undo(&self) {
        for manager in self.undo.values() {
            manager.pause();
        }
    }

    pub(super) fn undo_document(&mut self, input: &Value, redo: bool) -> Result<Value> {
        let id = string(input, "document_id")?.to_owned();
        let key = self.document_view(&self.doc, &id)?.id;
        self.pause_undo();
        if let Some(client) = input["_client"].as_str() {
            let ledger = self
                .ledgers
                .get_mut(&(parse_uuid(client, "client")?, key))
                .context("undo_unavailable: history resets on server restart")?;
            let (from, to) = if redo {
                (&mut ledger.redo, &mut ledger.undo)
            } else {
                (&mut ledger.undo, &mut ledger.redo)
            };
            let (a, b) = from.last().context("undo_unavailable: empty stack")?;
            let head = self.doc.state_frontiers();
            // The recorded interval contains only the merged text effect, never metadata.
            let mut inverse = self.doc.inner().diff(b, a)?;
            inverse.transform(&self.doc.inner().diff(b, &head)?, true);
            self.doc.inner().apply_diff(inverse)?;
            self.doc
                .commit_with(CommitOptions::new().origin("teammates/text"));
            from.pop();
            to.push((head, self.doc.state_frontiers()));
            return Ok(serde_json::to_value(self.document_view(&self.doc, &id)?)?);
        }
        let manager = self
            .undo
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
        let mut value = serde_json::to_value(self.document_view(&self.doc, &id)?)?;
        value["changed"] = changed.into();
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use crate::tests::TestWorkspace;
    use crate::*;

    #[test]
    fn offline_edits_converge_and_survive_duplicate_import_and_restart() {
        let mut a = TestWorkspace::new();
        let doc = a.create("main.rs", "abc");
        let id = doc["document_id"].as_str().unwrap();
        let mut b = TestWorkspace::new();
        b.import(a.export());
        a.edit(id, 1..1, "α");
        b.edit(id, 1..1, "한");
        let from_a = a.export();
        let from_b = b.export();
        a.import(from_b.clone());
        b.import(from_a);
        assert_eq!(a.read(id).text(), b.read(id).text());
        assert!(a.read(id).text().contains('α'));
        assert!(a.read(id).text().contains('한'));
        let before = a.read(id).text();
        a.import(from_b);
        assert_eq!(a.read(id).text(), before);
        let replica = a.workspace.replica_id();
        a.restart();
        assert_eq!(a.read(id).text(), before);
        assert_eq!(a.workspace.replica_id(), replica);
        assert_ne!(a.workspace.replica_id(), b.workspace.replica_id());
    }

    #[test]
    fn invalid_or_stale_edits_are_atomic() {
        let mut a = TestWorkspace::new();
        let doc = a.create("a.txt", "a🙂b");
        let id = doc["document_id"].as_str().unwrap();
        let before = a.export();
        let bad = a.workspace.request(
            Method::DocumentEdit,
            json!({"op_id":protocol::stable_uuid("test","invalid-boundary"),"document_id":id,
            "base_version":doc["version"],"edits":[{"start":0,"end":1,"text":"x"},{"start":2,"end":3,"text":"y"}]}),
        );
        assert!(bad.unwrap_err().to_string().contains("UTF-8"));
        assert_eq!(before, a.export());
        a.edit(id, 0..1, "x");
        let before = a.export();
        let stale = a.workspace.request(
            Method::DocumentEdit,
            json!({"op_id":protocol::stable_uuid("test","stale"),"document_id":id,
            "base_version":doc["version"],"edits":[{"start":0,"end":1,"text":"z"}]}),
        );
        assert!(stale.unwrap_err().to_string().starts_with("stale_version:"));
        assert_eq!(before, a.export());
        assert_eq!(a.read(id).text(), "x🙂b");
        a.edit(id, 0..1, "a");
        assert_eq!(a.read(id).text(), "a🙂b");
        assert!(
            a.workspace
                .validate_text_base(id, doc["version"].as_str().unwrap())
                .unwrap_err()
                .to_string()
                .starts_with("stale_version:"),
            "equal bytes must not hide intervening edit history"
        );
    }

    #[test]
    fn selective_undo_excludes_other_documents_metadata_and_imported_edits() {
        let mut a = TestWorkspace::new();
        let first = a.create("first.txt", "A");
        let second = a.create("second.txt", "B");
        let first_id = first["document_id"].as_str().unwrap();
        let second_id = second["document_id"].as_str().unwrap();
        let mut b = TestWorkspace::new();
        b.import(a.export());
        a.edit(first_id, 1..1, "local");
        a.edit(second_id, 1..1, "other");
        let annotation = a.request(
            Method::AnnotationCreate,
            json!({"document_id":first_id,
            "version":a.read(first_id).version,"start":0,"end":1,"body":"Keep this"}),
        );
        b.edit(first_id, 0..0, "remote");
        a.import(b.export());
        a.request(Method::DocumentUndo, json!({"document_id":first_id}));
        assert_eq!(a.read(first_id).text(), "remoteA");
        assert_eq!(a.read(second_id).text(), "Bother");
        assert!(
            a.workspace
                .annotation(annotation["annotation_id"].as_str().unwrap(), None)
                .is_ok()
        );
        a.request(Method::DocumentRedo, json!({"document_id":first_id}));
        assert_eq!(a.read(first_id).text(), "remoteAlocal");
        a.restart();
        assert!(
            a.workspace
                .request(
                    Method::DocumentUndo,
                    json!({"op_id":uuid(),"document_id":first_id})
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
            json!({"document_id":id,"version":doc["version"],
            "start":6,"end":10,"body":"Preserve identity"}),
        );
        a.edit(id, 0..0, "local ");
        let current = a.read(id);
        a.request(
            Method::DocumentReplace,
            json!({"document_id":id,"base_version":current.version,
            "text":"local changed KEEP ending","origin":"agent:run-1"}),
        );
        let resolved = a
            .workspace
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
