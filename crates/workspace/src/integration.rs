#[path = "integration_merge.rs"]
mod merge;

use anyhow::ensure;
use protocol::Method;
use rusqlite::Transaction;
use store::{Store, native};

use super::*;

const MAX_FILE: usize = 256 * 1024;

pub(super) struct Approval<'a> {
    pub candidate: &'a Value,
    verification: &'a str,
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
        let id = string(candidate, "candidate_id")?;
        let delta = string(result, "delta_id")?;
        let receipt = json!({"candidate_id":id,"verification_id":self.verification,"approver":self.approver,
            "source_thread_id":source,"source_version":candidate["source_version"],"thread_id":candidate["thread_id"],
            "document_id":candidate["file_id"],"version":result["version"],"delta_id":delta,
            "path":candidate["path"],"content_hash":candidate["result_hash"],"status":"integrated"});
        transaction.execute(
            "INSERT INTO integrations(source,candidate_id,verification_id,op_id,delta_id,receipt) VALUES (?,?,?,?,?,?)",
            params![source, id, self.verification, operation, delta, serde_json::to_string(&receipt)?],
        )?;
        if let Some(proposal) = candidate["draft"]["proposal_id"].as_str() {
            native::integrate_proposal(transaction, proposal, &receipt)?;
        }
        Ok(())
    }
}

impl Thread {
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
        validate_ids(input)?;
        let target = string(input, "thread_id")?;
        if method == Method::IntegrationPrepare {
            return self.prepare_integration(input, store);
        }
        let parent = self.thread(target)?;
        if method == Method::IntegrationList {
            return parent.review_sources(input);
        }
        let id = string(input, "candidate_id")?;
        let mut candidate = parent.load_candidate(id)?;
        match method {
            Method::IntegrationGet => {
                candidate["receipt"] = parent.receipt(id)?.unwrap_or(Value::Null);
                if let Some((verification, evidence)) = parent.verification(id)? {
                    candidate["verification"] =
                        json!({"verification_id":verification,"evidence":evidence});
                }
                checked(candidate)
            }
            Method::IntegrationReject => {
                let proposal = candidate["draft"]["proposal_id"]
                    .as_str()
                    .context("invalid_state: this comparison has no native draft")?;
                let rejected = store.reject_proposal(proposal)?;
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
                candidate["resolved_from"] = id.into();
                candidate["resolver"] = json!(parent.local_actor());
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

impl Thread {
    fn review_sources(&self, input: &Value) -> Result<Value> {
        let file = string(input, "file_id")?;
        let after = input
            .get("after")
            .map_or(Ok(0), |_| integer(input, "after"))?;
        let mut statement = self.connection.prepare(
            "WITH drafts AS (
                SELECT p.id AS proposal,p.run_id AS run,p.agent_id AS actor_id,
                    json_extract(CAST(b.bytes AS TEXT),'$.actor') AS actor,
                    json_extract(CAST(b.bytes AS TEXT),'$.thread_id') AS child
                FROM reviewable_native_drafts p JOIN events e ON e.run_id=p.run_id
                JOIN blobs b ON b.hash=e.payload_hash JOIN snapshot_sources s ON s.snapshot_id=p.base_snapshot_id
                WHERE e.kind='run.context_pinned' AND s.document_id=?1
            )
            SELECT f.thread_id,d.proposal,d.run,d.actor_id,d.actor FROM thread_forks f
            LEFT JOIN drafts d ON d.child=f.thread_id
            WHERE f.parent_id=?2 AND NOT EXISTS(SELECT 1 FROM integrations WHERE source=f.thread_id)
            AND (d.proposal IS NOT NULL OR EXISTS(
                SELECT 1 FROM thread_deltas t WHERE t.thread_id=f.thread_id
                AND json_extract(t.metadata,'$.file_id')=?1 AND json_extract(t.metadata,'$.method') GLOB 'document.*'))
            ORDER BY f.ordinal DESC,d.proposal LIMIT 51 OFFSET ?3",
        )?;
        let mut rows =
            statement.query(params![file, self.id().to_string(), i64::try_from(after)?])?;
        let mut items = Vec::new();
        while let Some(row) = rows.next()? {
            let actor = row
                .get_ref(4)?
                .as_str_or_null()?
                .map(serde_json::from_str::<Actor>)
                .transpose()?;
            items
                .push(json!({"source_thread_id":row.get::<_,String>(0)?,"proposal_id":row.get::<_,Option<String>>(1)?,
                "run_id":row.get::<_,Option<String>>(2)?,"actor_id":row.get::<_,Option<String>>(3)?,"actor":actor}));
        }
        let done = items.len() <= 50;
        items.truncate(50);
        Ok(json!({"items":items,"done":done,"next":after+items.len()}))
    }
}

impl Workspace {
    fn prepare_integration(&mut self, input: &Value, store: &Store) -> Result<Value> {
        let target = string(input, "thread_id")?;
        let source = string(input, "source_thread_id")?;
        let file = string(input, "file_id")?;
        let child = self.child(source)?;
        let origin = child.parent().context("missing child")?;
        ensure!(
            origin.uuid.to_string() == target,
            "thread_mismatch: select a direct child of this target"
        );
        let fork = origin.version.clone();
        let incoming = child.live_file(file)?;
        let mut draft = Value::Null;
        let incoming_text = if let Some(id) = optional_string(input, "proposal_id")? {
            let proposal = store.get_proposal(id)?;
            let run = store.get_run(&proposal.run_id)?;
            ensure!(
                run.agent_id.starts_with("native:")
                    && run.status == "completed"
                    && run.generation == proposal.run_generation
                    && proposal.status == "proposed",
                "invalid_state: expected a completed native run with a pending draft"
            );
            let context = store.run_context(&run.id)?;
            ensure!(
                context["thread_id"] == source && context["file_id"] == file,
                "thread_mismatch: draft scope differs"
            );
            let version = string(&context, "version")?;
            ensure!(
                proposal
                    .base
                    .binding()
                    .is_some_and(|(document, base)| document.to_string() == file
                        && base.to_string() == version),
                "source_mismatch: draft does not match the captured child document"
            );
            child.validate_text_base(file, version)?;
            ensure!(
                proposal.base.path.as_str() == incoming.path_str()?
                    && coordinates::matches_text(incoming.rope(), proposal.base.text()),
                "stale_version: draft no longer matches the child"
            );
            draft = json!({"proposal_id":id,"run_id":run.id,"actor_id":run.agent_id,
                "version":context["version"],"reason":proposal.reason,"generation":run.generation});
            if let Some(actor) = context.get("actor") {
                draft["actor"] = actor.clone();
            }
            if let Some(task) = context.get("task_id") {
                draft["task_id"] = task.clone();
                draft["revision"] = context["revision"].clone();
            }
            if context["parent"]["kind"] == "spawn_agent" {
                draft["parent"] = context["parent"].clone();
                draft["profile_actor_id"] = context["profile_actor_id"].clone();
            }
            proposal.replacement_text()
        } else {
            incoming.text()
        };
        let source_deltas = child
            .connection
            .prepare(
                "SELECT delta_id FROM thread_deltas WHERE thread_id=? AND json_extract(metadata,'$.file_id')=?
             AND json_extract(metadata,'$.method') GLOB 'document.*' ORDER BY sequence LIMIT 1025",
            )?
            .query_map(params![source, file], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(
            source_deltas.len() <= 1024,
            "budget_exceeded: too many source edits"
        );
        let parent = self.thread(target)?;
        let base = parent.document_at(&Identifier {
            uuid: incoming.id,
            version: fork,
        })?;
        let current = parent.live_file(file)?;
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
        parent.check_destination(file, path)?;
        let base_text = base.text();
        let current_text = current.text();
        let (text, conflicts) = merge::merge(&base_text, &current_text, &incoming_text)?;
        let candidate = json!({"thread_id":target,"source_thread_id":source,"file_id":file,
            "base_version":base.version,"source_version":incoming.version,"target_version":current.version,
            "base_path":base.path,"target_path":current.path,"source_path":incoming.path,"path":path,
            "base_text":base_text,"target_text":current_text,"source_text":incoming_text,"text":text,
            "source_delta_ids":source_deltas,"draft":draft,"conflicts":conflicts,
            "status":if conflicts.is_empty() {"clean"} else {"conflict"}});
        parent.check_candidate(&candidate)?;
        parent.save_candidate(candidate)
    }
}

impl Thread {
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

    fn check_destination(&self, file: &str, path: &Path) -> Result<()> {
        validate_path(path)?;
        ensure!(
            !self
                .head
                .documents
                .iter()
                .any(|(id, other)| id.to_string() != file
                    && !other.retired
                    && other.path_candidates.iter().any(|claim| claim == path)),
            "path_conflict: destination already occupied"
        );
        Ok(())
    }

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
        let id = stable_uuid("candidate", &encoded).to_string();
        body["candidate_id"] = id.clone().into();
        let candidate = checked(body)?;
        self.connection.execute(
            "INSERT INTO integration_candidates(id,target,source,file_id,body) VALUES (?,?,?,?,?)
            ON CONFLICT(id) DO NOTHING",
            params![
                id,
                self.id().to_string(),
                string(&candidate, "source_thread_id")?,
                string(&candidate, "file_id")?,
                encoded
            ],
        )?;
        Ok(candidate)
    }

    fn load_candidate(&self, id: &str) -> Result<Value> {
        let bytes: String = self
            .connection
            .query_row(
                "SELECT body FROM integration_candidates WHERE id=? AND target=?",
                params![id, self.id().to_string()],
                |row| row.get(0),
            )
            .optional()?
            .context("not_found: no candidate in this target")?;
        ensure!(
            stable_uuid("candidate", &bytes).to_string() == id,
            "storage: invalid integration digest"
        );
        let mut body: Value = serde_json::from_str(&bytes)?;
        ensure!(
            body["thread_id"] == self.id().to_string(),
            "storage: wrong target"
        );
        body["candidate_id"] = id.into();
        Ok(body)
    }

    fn check_candidate(&self, candidate: &Value) -> Result<()> {
        let source = string(candidate, "source_thread_id")?;
        let (head, closed): (String, bool) = self.connection.query_row(
            "SELECT h.version,EXISTS(SELECT 1 FROM integrations WHERE source=h.thread_id)
            FROM thread_heads h JOIN thread_forks f USING(thread_id) WHERE h.thread_id=? AND f.parent_id=?",
            params![source, self.id().to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        ensure!(
            !closed,
            "already_integrated: fork again for further changes"
        );
        ensure!(
            candidate["source_version"] == head
                && candidate["target_version"] == self.current_version().to_string(),
            "stale_approval: Thread advanced, prepare another comparison"
        );
        if let Some(proposal) = candidate["draft"]["proposal_id"].as_str() {
            let pending: bool = self.connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM reviewable_native_drafts WHERE id=?)",
                [proposal],
                |row| row.get(0),
            )?;
            ensure!(pending, "stale_approval: draft no longer available");
        }
        Ok(())
    }

    fn verification(&self, id: &str) -> Result<Option<(String, Value)>> {
        let saved: Option<(String, String)> = self
            .connection
            .query_row(
                "SELECT id,evidence FROM integration_checks WHERE candidate_id=?",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((verification, evidence)) = saved else {
            return Ok(None);
        };
        ensure!(
            stable_uuid("verification", &evidence).to_string() == verification,
            "storage: invalid verification digest"
        );
        let evidence: Value = serde_json::from_str(&evidence)?;
        ensure!(
            evidence["candidate_id"] == id,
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
        let id = string(candidate, "candidate_id")?;
        let path = Path::new(string(candidate, "path")?);
        self.check_destination(file, path)?;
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
                &stable_uuid("preview", id).to_string(),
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
        let verification = stable_uuid("verification", &encoded).to_string();
        self.connection.execute(
            "INSERT INTO integration_checks(id,candidate_id,evidence) VALUES(?,?,?)
            ON CONFLICT(id) DO NOTHING",
            params![verification, id, encoded],
        )?;
        Ok(json!({"verification_id":verification,"evidence":evidence}))
    }

    fn receipt(&self, id: &str) -> Result<Option<Value>> {
        let saved: Option<String> = self
            .connection
            .query_row(
                "SELECT receipt FROM integrations WHERE candidate_id=?",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        saved
            .map(|body| serde_json::from_str(&body).map_err(Into::into))
            .transpose()
    }

    fn commit_candidate(&mut self, candidate: &Value, input: &Value) -> Result<Value> {
        let id = string(candidate, "candidate_id")?;
        ensure!(
            input
                .as_object()
                .is_some_and(|fields| fields.keys().all(|key| matches!(
                    key.as_str(),
                    "thread_id" | "candidate_id" | "verification_id" | "op_id" | "workspace_id"
                ))),
            "invalid_params: approval accepts identifiers only"
        );
        let verification = string(input, "verification_id")?;
        let operation = self.qualified_operation_id(input)?.to_string();
        if let Some(saved) = self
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
                receipt["candidate_id"] == id && receipt["verification_id"] == verification,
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
            approver: self.local_actor(),
        };
        let run = candidate["draft"]["run_id"].as_str();
        let actor = if candidate["status"] == "clean" && candidate["draft"]["actor_id"].is_string()
        {
            self.draft_actor(&candidate["draft"])?
        } else {
            self.local_actor()
        };
        let edit = json!({"thread_id":self.id(),"op_id":input["op_id"],"document_id":candidate["file_id"],
            "base_version":candidate["target_version"],"text":candidate["text"],"origin":"agent/integration",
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
