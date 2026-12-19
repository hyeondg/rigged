#[path = "integration_merge.rs"]
mod merge;

use anyhow::ensure;
use protocol::{IntegrationCandidateId, Method, VerificationId};
use rusqlite::Transaction;
use store::{Store, task};

use super::*;

const MAX_FILE: usize = 256 * 1024;

pub(super) struct Approval<'a> {
    pub candidate: &'a Value,
    verification: VerificationId,
    pub(super) approver: Actor,
}

impl Approval<'_> {
    pub(super) fn validate_result(&self, result: &Value) -> Result<()> {
        ensure!(
            result["document_id"] == self.candidate["file_id"]
                && result["path"] == self.candidate["path"]
                && result["content_hash"] == self.candidate["result_hash"]
                && result["text"] == self.candidate["text"],
            "verification_failed: candidate differs from staged document"
        );
        Ok(())
    }

    pub(super) fn record(
        &self,
        transaction: &Transaction<'_>,
        operation: &str,
        result: &Value,
    ) -> Result<()> {
        let candidate = self.candidate;
        let source = string(candidate, "source_thread_id")?;
        let id = IntegrationCandidateId::parse(string(candidate, "candidate_id")?, "candidate_id")?;
        let delta = string(result, "delta_id")?;
        let receipt = json!({"candidate_id":id,"verification_id":self.verification,"approver":self.approver,
            "source_thread_id":source,"source_frontiers":candidate["source_frontiers"],"thread_id":candidate["thread_id"],
            "document_id":candidate["file_id"],"frontiers":result["frontiers"],"delta_id":delta,
            "path":candidate["path"],"content_hash":candidate["result_hash"],"status":"integrated"});
        transaction.execute(
            "INSERT INTO integrations(source,candidate_id,verification_id,op_id,delta_id,receipt) VALUES (?,?,?,?,?,?)",
            params![source, id.to_string(), self.verification.to_string(), operation, delta, serde_json::to_string(&receipt)?],
        )?;
        if let Some(proposal) = candidate["draft"]["proposal_id"].as_str() {
            task::integrate_proposal(transaction, proposal, &receipt)?;
        }
        Ok(())
    }
}

impl WorkspaceStore {
    pub(super) fn integration_id(&self, delta: &str) -> Result<Option<String>> {
        Ok(self
            .connection
            .query_row(
                "SELECT candidate_id FROM integrations WHERE delta_id=?",
                [delta],
                |row| row.get(0),
            )
            .optional()?)
    }
}

impl Workspace {
    /// Manages integration candidates for the target `thread_id`.
    ///
    /// Prepare a comparison with [`Method::IntegrationPrepare`] and inspect it with
    /// [`Method::IntegrationGet`] using the returned `candidate_id`. Supply the
    /// store belonging to this workspace for proposal and review operations.
    ///
    /// # Errors
    ///
    /// Fails for invalid identifiers, unavailable candidates, unmet review
    /// conditions, unsupported methods, or storage errors.
    pub fn integration(
        &mut self,
        method: Method,
        input: &Value,
        store: &mut Store,
    ) -> Result<Value> {
        self.integration_request(method, input, Some(store))
    }

    /// Compare shared Thread heads.
    pub fn integrate_threads(&mut self, method: Method, input: &Value) -> Result<Value> {
        self.integration_request(method, input, None)
    }

    fn integration_request(
        &mut self,
        method: Method,
        input: &Value,
        store: Option<&mut Store>,
    ) -> Result<Value> {
        validate_ids(input)?;
        let target = string(input, "thread_id")?;
        if method == Method::IntegrationPrepare {
            return self.prepare_integration(input, store.as_deref());
        }
        let mut parent = self.select(target)?;
        if method == Method::IntegrationList {
            let file = string(input, "file_id")?;
            let after = input
                .get("after")
                .map_or(Ok(0), |_| integer(input, "after"))?;
            if let Some(store) = store {
                return store.review_sources(target, file, after);
            }
            return parent.changed_children(target, file, after);
        }
        let id = IntegrationCandidateId::parse(string(input, "candidate_id")?, "candidate_id")?;
        let mut candidate = parent.load_candidate(id)?;
        ensure!(
            store.is_some() || candidate["draft"].is_null(),
            "permission_denied: execution drafts unavailable"
        );
        match method {
            Method::IntegrationGet => {
                candidate["receipt"] = parent.receipt(id)?.unwrap_or(Value::Null);
                if parent.rejected(&candidate)? {
                    candidate["status"] = "rejected".into();
                }
                if let Some((verification, evidence)) = parent.verification(id)? {
                    candidate["verification"] =
                        json!({"verification_id":verification,"evidence":evidence});
                }
                checked(candidate)
            }
            Method::IntegrationReject => {
                if candidate["draft"].is_null() {
                    ensure!(
                        parent.receipt(id)?.is_none(),
                        "invalid_state: comparison already committed"
                    );
                    parent.store.connection.execute(
                        "INSERT OR IGNORE INTO rejected_integrations(candidate_id) VALUES (?)",
                        [id.to_string()],
                    )?;
                    return Ok(json!({"candidate_id":id,"status":"rejected"}));
                }
                let proposal = candidate["draft"]["proposal_id"]
                    .as_str()
                    .context("invalid_state: this comparison has no task draft")?;
                let rejected = store
                    .context("permission_denied: execution drafts unavailable")?
                    .reject_proposal(proposal)?;
                Ok(json!({"candidate_id":id,"proposal_id":rejected.id,"status":rejected.status}))
            }
            Method::IntegrationResolve => {
                parent.check_candidate(&candidate)?;
                ensure!(
                    candidate["status"] == "conflict",
                    "invalid_state: only conflicts can be resolved"
                );
                let text = string(input, "text")?;
                validate_text(text, MAX_FILE, "resolution")?;
                ensure!(
                    !text.contains('\r')
                        && !text.lines().any(|line| matches!(
                            line,
                            "<<<<<<< Teammates parent" | "=======" | ">>>>>>> Teammates child"
                        )),
                    "invalid_params: use LF text and remove conflict markers"
                );
                candidate["resolved_from"] = json!(id);
                candidate["resolver"] = json!(parent.store.local_actor());
                candidate["text"] = text.into();
                candidate["status"] = "resolved".into();
                candidate["conflicts"] = json!([]);
                parent.save_candidate(candidate)
            }
            Method::IntegrationVerify => parent.verify_candidate(&candidate),
            Method::IntegrationCommit => parent.commit_candidate(&candidate, input),
            _ => bail!("method_not_found: unknown integration request"),
        }
    }
}

impl Workspace {
    fn prepare_integration(&mut self, input: &Value, store: Option<&Store>) -> Result<Value> {
        let target = string(input, "thread_id")?;
        let source = string(input, "source_thread_id")?;
        let file = string(input, "file_id")?;
        let child = self.child(source)?;
        let origin = child.parent().context("missing child")?;
        ensure!(
            origin.thread_id().to_string() == target,
            "thread_mismatch: select a direct child of this target"
        );
        let incoming = child.live_file(file)?;
        let mut draft = Value::Null;
        let incoming_text = if let Some(id) = optional_string(input, "proposal_id")? {
            let preview = store
                .context("permission_denied: execution drafts unavailable")?
                .reviewable_draft(id, source, file)?;
            let frontiers = preview.frontiers.as_str();
            child.validate_text_base(file, frontiers)?;
            ensure!(
                preview.base.path.as_str() == incoming.path_str()?
                    && coordinates::matches_text(incoming.rope(), preview.base.text()),
                "stale_version: draft no longer matches the child"
            );
            draft = preview.provenance;
            preview.replacement
        } else {
            incoming.text()
        };
        let source_deltas: Vec<_> = child
            .deltas()
            .iter()
            .filter(|delta| delta.file_id() == Some(incoming.id) && delta.method().is_document())
            .take(1025)
            .map(Delta::id)
            .collect();
        let fork = origin.clone();
        ensure!(
            source_deltas.len() <= 1024,
            "budget_exceeded: too many source edits"
        );
        let parent = self.select(target)?;
        parent.validate_publication(&fork)?;
        let base = parent.view().document_at(&Identifier {
            uuid: incoming.id,
            version: fork.version.checkout,
        })?;
        let current = parent.view().live_file(file)?;
        ensure!(
            !base.retired && base.path_candidates.len() == 1 && base.byte_length() <= MAX_FILE,
            "path_conflict: unavailable or ambiguous fork base"
        );
        let path = if current.path == base.path {
            &incoming.path
        } else {
            ensure!(
                incoming.path == base.path || incoming.path == current.path,
                "path_conflict: both Threads renamed the file"
            );
            &current.path
        };
        parent.view().check_destination(file, path)?;
        let base_text = base.text();
        let current_text = current.text();
        let (text, conflicts) = merge::merge(&base_text, &current_text, &incoming_text)?;
        let candidate = json!({"thread_id":target,"source_thread_id":source,"file_id":file,
            "base_frontiers":protocol::encode_frontiers(&base.version.frontiers),"source_frontiers":protocol::encode_frontiers(&incoming.version.frontiers),"target_frontiers":protocol::encode_frontiers(&current.version.frontiers),
            "base_path":base.path,"target_path":current.path,"source_path":incoming.path,"path":path,
            "base_text":base_text,"target_text":current_text,"source_text":incoming_text,"text":text,
            "source_delta_ids":source_deltas,"draft":draft,"conflicts":conflicts,
            "status":if conflicts.is_empty() {"clean"} else {"conflict"}});
        parent.check_candidate(&candidate)?;
        parent.save_candidate(candidate)
    }
}

impl WorkspaceSession<'_> {
    fn changed_children(&self, target: &str, file: &str, after: usize) -> Result<Value> {
        let mut statement = self.store.connection.prepare(
            "SELECT f.thread_id FROM thread_forks f
             WHERE f.parent_id=?1
               AND NOT EXISTS (SELECT 1 FROM integrations WHERE source=f.thread_id)
               AND EXISTS (
                   SELECT 1 FROM thread_deltas d WHERE d.thread_id=f.thread_id
                     AND json_extract(d.metadata,'$.file_id')=?2
                     AND json_extract(d.metadata,'$.method') GLOB 'document.*'
               )
             ORDER BY f.ordinal DESC LIMIT 51 OFFSET ?3",
        )?;
        let mut items = statement
            .query_map(params![target, file, i64::try_from(after)?], |row| {
                Ok(json!({"source_thread_id": row.get::<_,String>(0)?}))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let done = items.len() <= 50;
        items.truncate(50);
        Ok(json!({"items":items,"done":done,"next":after+items.len()}))
    }
}
impl ThreadView<'_> {
    fn live_file(&self, file: &str) -> Result<DocumentView> {
        let document = self.document(file, None)?;
        ensure!(
            !document.retired && document.path_candidates.len() == 1,
            "path_conflict: retired or ambiguous file"
        );
        self.check_destination(file, &document.path)?;
        ensure!(
            document.byte_length() <= MAX_FILE,
            "budget_exceeded: integration file exceeds 256 KiB"
        );
        Ok(document)
    }

    pub(super) fn check_destination(&self, file: &str, path: &Path) -> Result<()> {
        validate_path(path)?;
        ensure!(
            !self
                .cached_snapshot()?
                .documents
                .iter()
                .any(|(id, other)| id.to_string() != file
                    && !other.retired
                    && other.path_candidates.iter().any(|claim| claim == path)),
            "path_conflict: destination already occupied"
        );
        Ok(())
    }
}
impl WorkspaceSession<'_> {
    fn save_candidate(&self, mut body: Value) -> Result<Value> {
        let text = string(&body, "text")?;
        if body["status"] != "conflict" {
            validate_text(text, MAX_FILE, "candidate")?;
            ensure!(
                body["text"] != body["target_text"] || body["path"] != body["target_path"],
                "no_change: already present"
            );
        }
        body["result_hash"] = hash(text.as_bytes()).into();
        body.as_object_mut()
            .context("malformed candidate")?
            .remove("candidate_id");
        let encoded = serde_json::to_string(&body)?;
        let id = IntegrationCandidateId::derive("candidate", &encoded);
        body["candidate_id"] = json!(id);
        let candidate = checked(body)?;
        self.store.connection.execute(
            "INSERT INTO integration_candidates(id,target,source,file_id,body) VALUES (?,?,?,?,?)
            ON CONFLICT(id) DO NOTHING",
            params![
                id.to_string(),
                self.id().to_string(),
                string(&candidate, "source_thread_id")?,
                string(&candidate, "file_id")?,
                encoded
            ],
        )?;
        Ok(candidate)
    }

    fn load_candidate(&self, id: IntegrationCandidateId) -> Result<Value> {
        let bytes: String = self
            .store
            .connection
            .query_row(
                "SELECT body FROM integration_candidates WHERE id=? AND target=?",
                params![id.to_string(), self.id().to_string()],
                |row| row.get(0),
            )
            .optional()?
            .context("not_found: no candidate in this target")?;
        ensure!(
            IntegrationCandidateId::derive("candidate", &bytes) == id,
            "storage: invalid integration digest"
        );
        let mut body: Value = serde_json::from_str(&bytes)?;
        ensure!(
            body["thread_id"] == self.id().to_string(),
            "storage: wrong target"
        );
        body["candidate_id"] = json!(id);
        Ok(body)
    }

    fn rejected(&self, candidate: &Value) -> Result<bool> {
        Ok(self.store.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM rejected_integrations WHERE candidate_id IN (?,?))",
            params![
                candidate["candidate_id"].as_str(),
                candidate["resolved_from"].as_str()
            ],
            |row| row.get(0),
        )?)
    }

    fn check_candidate(&self, candidate: &Value) -> Result<()> {
        ensure!(
            !self.rejected(candidate)?,
            "stale_approval: comparison rejected"
        );
        let source = string(candidate, "source_thread_id")?;
        let (head, closed): (String, bool) = self.store.connection.query_row(
            "SELECT h.frontiers,EXISTS(SELECT 1 FROM integrations WHERE source=h.thread_id)
            FROM thread_heads h JOIN thread_forks f USING(thread_id) WHERE h.thread_id=? AND f.parent_id=?",
            params![source, self.id().to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        ensure!(
            !closed,
            "already_integrated: fork again for further changes"
        );
        ensure!(
            candidate["source_frontiers"] == head
                && candidate["target_frontiers"]
                    == protocol::encode_frontiers(&self.current_frontiers()),
            "stale_approval: Thread advanced, prepare another comparison"
        );
        if let Some(proposal) = candidate["draft"]["proposal_id"].as_str() {
            let pending = task::draft_is_reviewable(&self.store.connection, proposal)?;
            ensure!(pending, "stale_approval: draft no longer available");
        }
        Ok(())
    }

    fn verification(&self, id: IntegrationCandidateId) -> Result<Option<(VerificationId, Value)>> {
        let saved: Option<(String, String)> = self
            .store
            .connection
            .query_row(
                "SELECT id,evidence FROM integration_checks WHERE candidate_id=?",
                [id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((verification, evidence)) = saved else {
            return Ok(None);
        };
        let verification = VerificationId::parse(&verification, "verification_id")?;
        ensure!(
            VerificationId::derive("verification", &evidence) == verification,
            "storage: invalid verification digest"
        );
        let evidence: Value = serde_json::from_str(&evidence)?;
        ensure!(
            evidence["candidate_id"] == id.to_string(),
            "storage: wrong verification record"
        );
        Ok(Some((verification, evidence)))
    }

    fn verify_candidate(&self, candidate: &Value) -> Result<Value> {
        self.check_candidate(candidate)?;
        ensure!(
            candidate["status"] != "conflict",
            "unresolved_conflict: submit a resolution before verification"
        );
        let file = string(candidate, "file_id")?;
        let id = IntegrationCandidateId::parse(string(candidate, "candidate_id")?, "candidate_id")?;
        let path = Path::new(string(candidate, "path")?);
        self.view().check_destination(file, path)?;
        let staged = self.doc.fork();
        coordinates::replace(
            &staged.get_text(text_root(file)),
            string(candidate, "text")?,
        )
        .map_err(|_| anyhow!("verification_failed: candidate cannot be applied"))?;
        if candidate["target_path"] != candidate["path"] {
            self.write_rename(
                &staged,
                &self.doc,
                file,
                path,
                ClaimId::derive("preview", id.to_string()),
                "review",
            )?;
        }
        staged.commit();
        let reopened = LoroDoc::new();
        reopened.import(&staged.export(ExportMode::Snapshot)?)?;
        let result = Document::project(&reopened, file, None)?;
        ensure!(
            !result.retired
                && result.path_candidates.len() == 1
                && result.path == path
                && candidate["result_hash"] == result.content_hash
                && candidate["text"] == result.snapshot().text(),
            "verification_failed: snapshot round trip changed candidate"
        );
        let evidence = json!({"candidate_id":id,"check":"loro_snapshot_roundtrip_v1","path":path,
            "content_hash":result.content_hash,"byte_length":result.rope().len()});
        let encoded = serde_json::to_string(&evidence)?;
        let verification = VerificationId::derive("verification", &encoded);
        self.store.connection.execute(
            "INSERT INTO integration_checks(id,candidate_id,evidence) VALUES(?,?,?)
            ON CONFLICT(id) DO NOTHING",
            params![verification.to_string(), id.to_string(), encoded],
        )?;
        Ok(json!({"verification_id":verification,"evidence":evidence}))
    }

    fn receipt(&self, id: IntegrationCandidateId) -> Result<Option<Value>> {
        let saved: Option<String> = self
            .store
            .connection
            .query_row(
                "SELECT receipt FROM integrations WHERE candidate_id=?",
                [id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        saved
            .map(|body| serde_json::from_str(&body).map_err(Into::into))
            .transpose()
    }

    fn commit_candidate(&mut self, candidate: &Value, input: &Value) -> Result<Value> {
        let id = IntegrationCandidateId::parse(string(candidate, "candidate_id")?, "candidate_id")?;
        ensure!(
            input
                .as_object()
                .is_some_and(|fields| fields.keys().all(|key| matches!(
                    key.as_str(),
                    "thread_id" | "candidate_id" | "verification_id" | "op_id" | "workspace_id"
                ))),
            "invalid_params: approval accepts identifiers only"
        );
        let verification =
            VerificationId::parse(string(input, "verification_id")?, "verification_id")?;
        let operation = self.qualified_operation_id(input)?.to_string();
        if let Some(saved) = self
            .store
            .connection
            .query_row(
                "SELECT receipt FROM integrations WHERE op_id=?",
                [operation],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        {
            let receipt: Value = serde_json::from_str(&saved)?;
            ensure!(
                receipt["candidate_id"] == id.to_string()
                    && receipt["verification_id"] == verification.to_string(),
                "idempotency_conflict: operation already used for another review"
            );
            return Ok(receipt);
        }
        self.check_candidate(candidate)?;
        ensure!(
            candidate["status"] != "conflict"
                && self
                    .verification(id)?
                    .is_some_and(|(saved, _)| saved == verification),
            "verification_required: verify the exact candidate before approving"
        );
        let approval = Approval {
            candidate,
            verification,
            approver: self.store.local_actor(),
        };
        let run = candidate["draft"]["run_id"].as_str();
        let actor = if candidate["status"] == "clean" && candidate["draft"]["actor_id"].is_string()
        {
            self.store.draft_actor(&candidate["draft"])?
        } else {
            self.store.local_actor()
        };
        let edit = json!({"thread_id":self.id(),"op_id":input["op_id"],"document_id":candidate["file_id"],
            "base_frontiers":candidate["target_frontiers"],"text":candidate["text"],"origin":"agent/integration",
            "candidate_id":id,"verification_id":verification});
        self.admit(
            Method::DocumentReplace,
            edit,
            MutationOrigin::Integration {
                actor,
                run_id: run.map(|id| RunId::parse(id, "run_id")).transpose()?,
                approval: &approval,
            },
            |_| Ok(()),
        )?;
        self.receipt(id)?
            .context("storage: missing committed integration receipt")
    }
}
