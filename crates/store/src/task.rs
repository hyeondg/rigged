use super::*;

pub struct Command<'a> {
    pub thread: &'a str,
    pub operation: &'a str,
    pub fingerprint: String,
}

impl Command<'_> {
    pub(super) fn save(&self, transaction: &Transaction<'_>, receipt: &Value) -> Result<()> {
        transaction.execute(
            "INSERT INTO task_commands VALUES (?,?,?,?)",
            params![
                self.thread,
                self.operation,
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
        read_receipt: String,
        text: String,
        reason: String,
    },
}

pub fn handle(run: &Run, context: &Value) -> Value {
    json!({"task_id":context["task_id"],"revision":context["revision"],"run_id":run.id,"session_id":run.session_id,"generation":run.generation,"status":run.status,
           "thread_id":context["thread_id"],"version":context["version"],"file_id":context["file_id"],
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

    pub fn task_replay(&self, command: &Command<'_>) -> Result<Option<Value>> {
        let saved: Option<(String, String)> = self
            .connection
            .query_row(
                "SELECT fingerprint,receipt FROM task_commands WHERE thread_id=? AND op_id=?",
                params![command.thread, command.operation],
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
                && context["version"] == json!(capture.version),
            "source_mismatch: task capture differs from run context"
        );
        let snapshot = capture.into_snapshot(session.id)?;
        Self::capture_in(transaction, root, &snapshot)?;
        let input = StartParams {
            acp_prompt_key: None,
            agent_id: actor_id,
            session_id: session.id,
            snapshot_id: snapshot.id,
            prompt,
            selection: None,
        };
        let run = Self::start_with_context_in(transaction, &input, context)?;
        transaction.execute("INSERT INTO task_runs(run_id) VALUES (?)", [&run.id])?;
        Ok(run)
    }

    pub fn start_task(&mut self, command: &Command<'_>, input: TaskInput) -> Result<(Run, Value)> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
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
            [&parent.id],
            |row| row.get(0),
        )?;
        ensure!(
            count < i64::try_from(limit)?,
            "budget_exceeded: dependent run limit"
        );
        Self::record_tool_event_in(
            &tx,
            &parent.id,
            &parent.generation,
            "tool.called",
            &serde_json::to_value(call)?,
        )?;
        if let Some(fork) = fork {
            fork.persist(
                &tx,
                &format!("subagent-fork:{}", new_id()),
                &call.fingerprint()?,
            )?;
        }
        let context = input.context;
        let run = Self::create_task_in(&tx, &self.root, input)?;
        tx.execute(
            "INSERT INTO task_links(child_id,parent_id,parent_generation,call_id,kind) VALUES(?,?,?,?,?)",
            params![run.id, parent.id, parent.generation, call.call_id, call.name],
        )?;
        Self::record_tool_event_in(
            &tx,
            &parent.id,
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
        command: &Command<'_>,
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
        replay_invocation(&self.connection, &run.id, &run.generation, call)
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
                    params![id, generation, read_receipt, turn],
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
        let receipt = new_id();
        result["receipt_id"] = receipt.clone().into();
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
                receipt,
                event.id,
                result.get("error").is_none()
            ],
        )?;
        transaction.commit()?;
        Ok(result)
    }
}

pub fn integrate_proposal(transaction: &Transaction<'_>, id: &str, receipt: &Value) -> Result<()> {
    let draft = load_proposal(transaction, id)?;
    let run = load_run(transaction, &draft.run_id)?;
    ensure!(
        run.status == "completed"
            && run.generation == draft.run_generation
            && draft.status == "proposed",
        "stale_approval: task draft is no longer available"
    );
    let event = new_id();
    append_event(
        transaction,
        &event,
        &run.session_id,
        Some(&run.id),
        "proposal.integrated",
        &json!({"proposal_id":id,"integration":receipt}),
        &[
            proposal_last_event(transaction, id)?,
            run_last_event(transaction, &run.id)?,
        ],
    )?;
    require_cas(transaction.execute(
        "UPDATE proposals SET status='applied',apply_token=?,receipt_json=?,last_event_id=? WHERE id=? AND status='proposed'",
        params![new_id(),serde_json::to_string(receipt)?,event,id])?)?;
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

fn latest_transfer(connection: &Connection, id: &str) -> Result<Option<Value>> {
    let bytes: Option<Vec<u8>> = connection
        .query_row(
            "SELECT b.bytes FROM events e JOIN blobs b ON e.payload_hash=b.hash
        WHERE e.run_id=? AND e.kind IN ('task.offered','task.accepted') ORDER BY e.sequence DESC LIMIT 1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    bytes
        .map(|bytes| serde_json::from_slice(&bytes).map_err(Into::into))
        .transpose()
}

impl Store {
    pub fn latest_handoff(&self, id: &str) -> Result<Option<Value>> {
        latest_transfer(&self.connection, id)
    }

    pub fn offer_handoff(
        &mut self,
        command: &Command<'_>,
        run: &Run,
        mut offer: Value,
    ) -> Result<Value> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        offer["offer_id"] = new_id().into();
        Self::record_tool_event_in(&tx, &run.id, &run.generation, "task.offered", &offer)?;
        command.save(&tx, &offer)?;
        tx.commit()?;
        Ok(offer)
    }

    pub fn accept_handoff(
        &mut self,
        command: &Command<'_>,
        run: &Run,
        offer: &Value,
        input: TaskInput,
    ) -> Result<(Run, Value)> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure!(
            latest_transfer(&tx, &run.id)?.as_ref() == Some(offer),
            "stale_offer: select the latest handoff for this revision"
        );
        let context = input.context;
        let successor = Self::create_task_in(&tx, &self.root, input)?;
        let receipt = handle(&successor, context);
        Self::record_tool_event_in(
            &tx,
            &run.id,
            &run.generation,
            "task.accepted",
            &json!({"offer_id":offer["offer_id"],"successor":receipt}),
        )?;
        cancel_dependents(&tx, &run.id)?;
        Self::cancel_run_in(&tx, &run.id)?;
        command.save(&tx, &receipt)?;
        tx.commit()?;
        Ok((successor, receipt))
    }
}
