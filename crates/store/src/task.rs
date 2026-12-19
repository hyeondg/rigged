use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobMethod {
    Attach,
    Submit,
    Cancel,
    Events,
    Get,
    Agents,
    Actors,
    Assignments,
    Assignment,
    Handoff,
    Accept,
    Decide,
    Assign,
    ResponsibilityActivate,
    ResponsibilityApproveFeedback,
    ResponsibilityEvents,
    ResponsibilityGet,
    ResponsibilityList,
    ResponsibilityPause,
    ResponsibilityRun,
    ResponsibilitySet,
    ResponsibilityTemplates,
}

impl JobMethod {
    pub const ALL: &[Self] = &[
        Self::Attach,
        Self::Submit,
        Self::Cancel,
        Self::Events,
        Self::Get,
        Self::Agents,
        Self::Actors,
        Self::Assignments,
        Self::Assignment,
        Self::Handoff,
        Self::Accept,
        Self::Decide,
        Self::Assign,
        Self::ResponsibilityActivate,
        Self::ResponsibilityApproveFeedback,
        Self::ResponsibilityEvents,
        Self::ResponsibilityGet,
        Self::ResponsibilityList,
        Self::ResponsibilityPause,
        Self::ResponsibilityRun,
        Self::ResponsibilitySet,
        Self::ResponsibilityTemplates,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Attach => "jobs.attach",
            Self::Submit => "jobs.submit",
            Self::Cancel => "jobs.cancel",
            Self::Events => "jobs.events",
            Self::Get => "jobs.get",
            Self::Agents => "jobs.agents",
            Self::Actors => "jobs.actors",
            Self::Assignments => "jobs.assignments",
            Self::Assignment => "jobs.assignment",
            Self::Handoff => "jobs.handoff",
            Self::Accept => "jobs.accept",
            Self::Decide => "jobs.decide",
            Self::Assign => "jobs.assign",
            Self::ResponsibilityActivate => "jobs.responsibility.activate",
            Self::ResponsibilityApproveFeedback => "jobs.responsibility.approve_feedback",
            Self::ResponsibilityEvents => "jobs.responsibility.events",
            Self::ResponsibilityGet => "jobs.responsibility.get",
            Self::ResponsibilityList => "jobs.responsibility.list",
            Self::ResponsibilityPause => "jobs.responsibility.pause",
            Self::ResponsibilityRun => "jobs.responsibility.run",
            Self::ResponsibilitySet => "jobs.responsibility.set",
            Self::ResponsibilityTemplates => "jobs.responsibility.templates",
        }
    }
}

pub struct Command {
    pub thread: ThreadId,
    pub operation: protocol::OperationId,
    pub fingerprint: String,
}

impl Command {
    pub(super) fn save(&self, transaction: &Transaction<'_>, receipt: &Value) -> Result<()> {
        transaction.execute(
            "INSERT INTO task_commands VALUES (?,?,?,?)",
            params![
                self.thread.to_string(),
                self.operation.to_string(),
                self.fingerprint,
                serde_json::to_string(receipt)?
            ],
        )?;
        Ok(())
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Invocation {
    pub turn: usize,
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
}

pub enum Outcome {
    Read(Value),
    Reply(Value),
    Denied(&'static str),
    Draft {
        read_receipt: protocol::InvocationReceiptId,
        text: String,
        reason: String,
    },
}

pub fn handle(run: &Run, context: &Value) -> Value {
    json!({"task_id":context["task_id"],"revision":context["revision"],"run_id":run.id,"session_id":run.session_id,"generation":run.generation,"status":run.status,
           "thread_id":context["thread_id"],"frontiers":context["frontiers"],"file_id":context["file_id"],
           "actor_id":run.agent_id,"actor":context["actor"],"profile_revision":context["profile_revision"]})
}

impl Store {
    pub fn is_task_run(&self, run: &str) -> Result<bool> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM task_runs WHERE run_id=?)",
            [run],
            |r| r.get(0),
        )?)
    }

    pub fn assigned_tasks(&self, id: Option<&str>, offset: usize) -> Result<Vec<Value>> {
        let mut statement=self.connection.prepare(
            "SELECT e.run_id FROM task_runs t JOIN events e ON e.run_id=t.run_id
             JOIN blobs b ON b.hash=e.payload_hash
             WHERE e.kind='run.context_pinned' AND json_extract(CAST(b.bytes AS TEXT),'$.annotation_id') IS NOT NULL
             AND (?1 IS NULL OR json_extract(CAST(b.bytes AS TEXT),'$.task_id')=?1)
             ORDER BY e.rowid DESC LIMIT 50 OFFSET ?2")?;
        let rows = statement.query_map(params![id, i64::try_from(offset)?], |row| {
            row.get::<_, String>(0)
        })?;
        let mut tasks = Vec::new();
        for row in rows {
            let run = self.get_run(&row?)?;
            let context = self.run_context(&run.id.to_string())?;
            let mut task = handle(&run, &context);
            task["id"] = context["task_id"].clone();
            task["annotation_id"] = context["annotation_id"].clone();
            task["mode"] = json!("review");
            tasks.push(task);
        }
        Ok(tasks)
    }

    pub fn task_replay(&self, command: &Command) -> Result<Option<Value>> {
        let saved: Option<(String, String)> = self
            .connection
            .query_row(
                "SELECT fingerprint,receipt FROM task_commands WHERE thread_id=? AND op_id=?",
                params![command.thread.to_string(), command.operation.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((fingerprint, receipt)) = saved else {
            return Ok(None);
        };
        ensure!(
            fingerprint == command.fingerprint,
            "idempotency_conflict: different task command"
        );
        Ok(Some(serde_json::from_str(&receipt)?))
    }

    pub(super) fn create_task_in(
        transaction: &Transaction<'_>,
        root: &Path,
        input: TaskInput,
    ) -> Result<Run> {
        let TaskInput {
            capture,
            actor_id,
            prompt,
            context,
        } = input;
        let session = Self::create_session_in(transaction, root, &actor_id)?;
        ensure!(
            context["file_id"] == json!(capture.document_id)
                && context["thread_id"] == capture.thread_id.to_string()
                && context["frontiers"] == protocol::encode_frontiers(&capture.frontiers),
            "source_mismatch: task capture differs from run context"
        );
        let snapshot = capture.into_snapshot(session.id)?;
        Self::capture_in(transaction, root, &snapshot)?;
        let input = TaskStart {
            agent_id: actor_id,
            session_id: session.id,
            snapshot_id: snapshot.id,
            prompt,
        };
        let run = Self::start_with_context_in(transaction, &input, context)?;
        transaction.execute(
            "INSERT INTO task_runs(run_id) VALUES (?)",
            [&run.id.to_string()],
        )?;
        Ok(run)
    }

    #[cfg(test)]
    pub(super) fn start_task(
        &mut self,
        command: &Command,
        input: TaskInput,
    ) -> Result<(Run, Value)> {
        self.start_scoped_task(command, input, None)
    }

    pub fn start_scoped_task(
        &mut self,
        command: &Command,
        input: TaskInput,
        fork: Option<StagedFork>,
    ) -> Result<(Run, Value)> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if input.context.get("annotation_id").is_some() {
            // The workspace can advance while the provider resolves LSP evidence.
            let head: String =
                transaction.query_row("SELECT frontiers FROM workspace_state", [], |row| {
                    row.get(0)
                })?;
            ensure!(
                input.context["selection"]["frontiers"] == head,
                "unresolved_target: annotation changed during context lookup"
            );
        }
        if let Some(fork) = fork {
            fork.persist(
                &transaction,
                &format!("review-fork:{}", command.operation),
                &command.fingerprint,
            )?;
        }
        let context = input.context;
        let run = Self::create_task_in(&transaction, &self.root, input)?;
        let receipt = handle(&run, context);
        command.save(&transaction, &receipt)?;
        transaction.commit()?;
        Ok((run, receipt))
    }

    pub fn start_dependent(
        &mut self,
        parent: &Run,
        call: &Invocation,
        input: TaskInput,
        fork: Option<StagedFork>,
        limit: usize,
    ) -> Result<Run> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let count: i64 = tx.query_row(
            "SELECT count(*) FROM task_links WHERE parent_id=?",
            [&parent.id.to_string()],
            |row| row.get(0),
        )?;
        ensure!(
            count < i64::try_from(limit)?,
            "budget_exceeded: dependent run limit"
        );
        Self::record_tool_event_in(
            &tx,
            &parent.id.to_string(),
            &parent.generation,
            "tool.called",
            &serde_json::to_value(call)?,
        )?;
        if let Some(fork) = fork {
            fork.persist(
                &tx,
                &format!("subagent-fork:{}", protocol::OperationId::random()),
                &call.fingerprint()?,
            )?;
        }
        let context = input.context;
        let run = Self::create_task_in(&tx, &self.root, input)?;
        tx.execute(
            "INSERT INTO task_links(child_id,parent_id,parent_generation,call_id,kind) VALUES(?,?,?,?,?)",
            params![run.id.to_string(), parent.id.to_string(), parent.generation, call.call_id, call.name],
        )?;
        Self::record_tool_event_in(
            &tx,
            &parent.id.to_string(),
            &parent.generation,
            "coordination.started",
            &json!({"call_id":call.call_id,"kind":call.name,"child":handle(&run,context)}),
        )?;
        tx.commit()?;
        Ok(run)
    }

    pub fn dependents(&self, id: &str) -> Result<Vec<Value>> {
        let mut statement = self.connection.prepare(
            "SELECT l.child_id,l.call_id,l.kind,d.id FROM task_links l
                LEFT JOIN reviewable_task_drafts d ON l.child_id=d.run_id WHERE l.parent_id=? ORDER BY l.rowid",
        )?;
        let mut rows = statement.query([id])?;
        let mut links = Vec::new();
        while let Some(row) = rows.next()? {
            let child: String = row.get(0)?;
            let run = self.get_run(&child)?;
            let context = self.run_context(&child)?;
            let mut link = handle(&run, &context);
            link["call_id"] = row.get::<_, String>(1)?.into();
            link["kind"] = row.get::<_, String>(2)?.into();
            link["profile_actor_id"] = context["profile_actor_id"].clone();
            if let Some(proposal) = row.get::<_, Option<String>>(3)? {
                link["proposal_id"] = proposal.into();
            }
            links.push(link);
        }
        Ok(links)
    }

    pub fn dependent_result(&self, child: &str) -> Result<Value> {
        let run = self.get_run(child)?;
        let context = self.run_context(child)?;
        let mut result = json!({"run_id":child, "thread_id":context["thread_id"],"actor_id":run.agent_id,"actor":context["actor"],
            "status":run.status, "profile_actor_id":context["profile_actor_id"]});
        if run.status == "completed" {
            result["answer"] = json!(run.answer);
            let draft: Option<String> = self
                .connection
                .query_row(
                    "SELECT id FROM proposals WHERE run_id=? AND run_generation=? AND status='proposed'",
                    params![child, run.generation],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(id) = draft {
                result["proposal_id"] = id.into();
            }
        } else {
            result["error"] = format!("dependent_{}", run.status).into();
        }
        Ok(result)
    }

    pub fn cancel_task(
        &mut self,
        command: &Command,
        id: &str,
        generation: &str,
        context: &Value,
    ) -> Result<Value> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run = load_run(&transaction, id)?;
        ensure_generation(&run, parse_generation(generation)?)?;
        ensure_running(&run)?;
        cancel_dependents(&transaction, id)?;
        let receipt = handle(&Self::cancel_run_in(&transaction, id)?, context);
        command.save(&transaction, &receipt)?;
        transaction.commit()?;
        Ok(receipt)
    }

    pub fn previous_invocation(&self, run: &Run, call: &Invocation) -> Result<Option<Value>> {
        replay_invocation(&self.connection, &run.id.to_string(), &run.generation, call)
    }

    pub fn invocation_result(
        &mut self,
        id: &str,
        generation: &str,
        call: &Invocation,
        outcome: Outcome,
    ) -> Result<Value> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run = load_run(&transaction, id)?;
        ensure_generation(&run, parse_generation(generation)?)?;
        ensure_running(&run)?;
        let turn = i64::try_from(call.turn)?;
        let fingerprint = call.fingerprint()?;
        if let Some(result) = replay_invocation(&transaction, id, generation, call)? {
            return Ok(result);
        }
        if !matches!(outcome, Outcome::Reply(_)) {
            Self::record_tool_event_in(
                &transaction,
                id,
                generation,
                "tool.called",
                &serde_json::to_value(call)?,
            )?;
        }
        let mut result = match outcome {
            Outcome::Read(value) | Outcome::Reply(value) => value,
            Outcome::Denied(code) => json!({"error":code}),
            Outcome::Draft {
                read_receipt,
                text,
                reason,
            } => {
                let authorized: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM task_invocations WHERE run_id=? AND generation=?
                     AND name='read_file' AND successful=1 AND receipt_id=? AND turn<?)",
                    params![id, generation, read_receipt.to_string(), turn],
                    |row| row.get(0),
                )?;
                let exists: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM proposals WHERE run_id=?)",
                    [id],
                    |row| row.get(0),
                )?;
                if !authorized {
                    json!({"error":"read_receipt_required"})
                } else if exists {
                    json!({"error":"draft_exists"})
                } else {
                    let lines = text.split('\n').map(str::to_owned).collect();
                    let proposal =
                        Self::create_proposal_in(&transaction, id, generation, lines, &reason)?;
                    json!({"proposal_id":proposal.id,"status":proposal.status})
                }
            }
        };
        let receipt = protocol::InvocationReceiptId::random();
        result["receipt_id"] = json!(receipt);
        let event = Self::record_tool_event_in(
            &transaction,
            id,
            generation,
            "tool.result",
            &json!({"turn":turn,"call_id":call.call_id,"name":call.name,"result":result}),
        )?;
        transaction.execute(
            "INSERT INTO task_invocations VALUES (?,?,?,?,?,?,?,?,?)",
            params![
                id,
                generation,
                call.call_id,
                turn,
                fingerprint,
                call.name,
                receipt.to_string(),
                event.id.to_string(),
                result.get("error").is_none()
            ],
        )?;
        transaction.commit()?;
        Ok(result)
    }
}

pub fn integrate_proposal(transaction: &Transaction<'_>, id: &str, receipt: &Value) -> Result<()> {
    let draft = load_proposal(transaction, id)?;
    let run = load_run(transaction, &draft.run_id.to_string())?;
    ensure!(
        run.status == "completed"
            && run.generation == draft.run_generation
            && draft.status == "proposed",
        "stale_approval: task draft is no longer available"
    );
    let event = protocol::EventId::random().to_string();
    append_event(
        transaction,
        &event,
        &run.session_id,
        Some(&run.id.to_string()),
        "proposal.integrated",
        &json!({"proposal_id":id,"integration":receipt}),
        &[
            proposal_last_event(transaction, id)?,
            run_last_event(transaction, &run.id.to_string())?,
        ],
    )?;
    require_cas(transaction.execute(
        "UPDATE proposals SET status='applied',apply_token=?,receipt_json=?,last_event_id=? WHERE id=? AND status='proposed'",
        params![protocol::ApplyToken::random().to_string(),serde_json::to_string(receipt)?,event,id])?)?;
    Ok(())
}

pub struct TaskInput<'a> {
    pub capture: WorkspaceCapture,
    pub actor_id: String,
    pub prompt: String,
    pub context: &'a Value,
}

impl Invocation {
    fn fingerprint(&self) -> Result<String> {
        Ok(hash_bytes(&serde_json::to_vec(&(
            &self.name,
            &self.arguments,
        ))?))
    }
}

fn replay_invocation(
    connection: &Connection,
    id: &str,
    generation: &str,
    call: &Invocation,
) -> Result<Option<Value>> {
    let fingerprint = call.fingerprint()?;
    let prior: Option<(String, Vec<u8>)> = connection
        .query_row(
            "SELECT i.fingerprint,b.bytes FROM task_invocations i JOIN events e ON i.event_id=e.id
             JOIN blobs b ON b.hash=e.payload_hash WHERE i.run_id=? AND i.generation=? AND i.call_id=?",
            params![id, generation, call.call_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((previous, bytes)) = prior {
        ensure!(
            fingerprint == previous,
            "idempotency_conflict: tool call id changed arguments"
        );
        return Ok(Some(
            serde_json::from_slice::<Value>(&bytes)?["result"].take(),
        ));
    }
    Ok(None)
}

pub(super) fn cancel_dependents(tx: &Transaction<'_>, id: &str) -> Result<()> {
    let mut statement = tx.prepare(
        "SELECT r.id FROM task_links l JOIN runs r ON l.child_id=r.id
        WHERE l.parent_id=? AND r.status='running'",
    )?;
    let ids = statement
        .query_map([id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for child in ids {
        Store::cancel_run_in(tx, &child)?;
    }
    Ok(())
}

fn latest_transfer(connection: &Connection, id: &str) -> Result<Option<Event>> {
    let transfer = connection
        .query_row(
            "SELECT e.sequence,e.id,e.session_id,e.run_id,e.kind,b.bytes,e.created_at
         FROM events e JOIN blobs b ON e.payload_hash=b.hash
         WHERE e.run_id=? AND e.kind IN ('task.offered','task.accepted')
         ORDER BY e.sequence DESC LIMIT 1",
            [id],
            event_row,
        )
        .optional()?
        .map(decode_event)
        .transpose()?;
    if let Some(event) = &transfer
        && event.kind == "task.offered"
    {
        ensure!(
            event.payload["offer_id"] == event.id.to_string(),
            "storage: offer does not identify its issuing event"
        );
    }
    Ok(transfer)
}

impl Store {
    pub fn latest_handoff(&self, id: &str) -> Result<Option<Value>> {
        Ok(latest_transfer(&self.connection, id)?.map(|event| event.payload))
    }

    pub fn offer_handoff(
        &mut self,
        command: &Command,
        run: &Run,
        mut offer: Value,
    ) -> Result<Value> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let event_id = protocol::EventId::random();
        offer["offer_id"] = json!(event_id);
        Self::record_event_with_id(
            &tx,
            &run.id.to_string(),
            &run.generation,
            event_id,
            "task.offered",
            &offer,
        )?;
        command.save(&tx, &offer)?;
        tx.commit()?;
        Ok(offer)
    }

    pub fn accept_handoff(
        &mut self,
        command: &Command,
        run: &Run,
        offer: &Value,
        input: TaskInput,
    ) -> Result<(Run, Value)> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure!(
            latest_transfer(&tx, &run.id.to_string())?
                .is_some_and(|event| event.kind == "task.offered" && event.payload == *offer),
            "stale_offer: select the latest handoff for this revision"
        );
        let context = input.context;
        let successor = Self::create_task_in(&tx, &self.root, input)?;
        let receipt = handle(&successor, context);
        Self::record_tool_event_in(
            &tx,
            &run.id.to_string(),
            &run.generation,
            "task.accepted",
            &json!({"offer_id":offer["offer_id"],"successor":receipt}),
        )?;
        cancel_dependents(&tx, &run.id.to_string())?;
        Self::cancel_run_in(&tx, &run.id.to_string())?;
        command.save(&tx, &receipt)?;
        tx.commit()?;
        Ok((successor, receipt))
    }
}

pub struct ReviewableDraft {
    pub base: Snapshot,
    pub frontiers: String,
    pub provenance: Value,
    pub replacement: String,
}

pub fn draft_is_reviewable(connection: &Connection, id: &str) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM reviewable_task_drafts WHERE id=?)",
        [id],
        |row| row.get(0),
    )?)
}

impl Store {
    pub fn reviewable_draft(&self, id: &str, source: &str, file: &str) -> Result<ReviewableDraft> {
        let proposal = self.get_proposal(id)?;
        let run = self.get_run(&proposal.run_id.to_string())?;
        ensure!(
            self.is_task_run(&run.id.to_string())?
                && run.status == "completed"
                && run.generation == proposal.run_generation
                && proposal.status == "proposed",
            "invalid_state: expected a completed task run with a pending draft"
        );
        let context = self.run_context(&run.id.to_string())?;
        ensure!(
            context["thread_id"] == source && context["file_id"] == file,
            "thread_mismatch: draft scope differs"
        );
        let frontiers = context["frontiers"]
            .as_str()
            .context("missing source frontiers")?;
        ensure!(
            proposal.base.document_id.to_string() == file
                && proposal.base.thread_id.to_string() == source
                && protocol::encode_frontiers(&proposal.base.frontiers) == frontiers,
            "source_mismatch: draft does not match the captured child document"
        );
        let mut draft = json!({"proposal_id":id,"run_id":run.id,"actor_id":run.agent_id,
                "frontiers":context["frontiers"],"reason":proposal.reason,"generation":run.generation});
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
        Ok(ReviewableDraft {
            replacement: proposal.replacement_text(),
            base: proposal.base,
            frontiers: frontiers.to_owned(),
            provenance: draft,
        })
    }

    pub fn review_sources(&self, target: &str, file: &str, after: usize) -> Result<Value> {
        let mut statement = self.connection.prepare(
            "WITH drafts AS (
                SELECT p.id AS proposal,p.run_id AS run,p.agent_id AS actor_id,
                    json_extract(CAST(b.bytes AS TEXT),'$.actor') AS actor,
                    json_extract(CAST(b.bytes AS TEXT),'$.thread_id') AS child
                FROM reviewable_task_drafts p JOIN events e ON e.run_id=p.run_id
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
        let mut rows = statement.query(params![file, target, i64::try_from(after)?])?;
        let mut items = Vec::new();
        while let Some(row) = rows.next()? {
            let actor = row
                .get_ref(4)?
                .as_str_or_null()?
                .map(serde_json::from_str::<protocol::Actor>)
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
