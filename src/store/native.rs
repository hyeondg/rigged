use super::*;

pub(crate) struct Command<'a> {
    pub thread: &'a str,
    pub operation: &'a str,
    pub fingerprint: String,
}

impl Command<'_> {
    fn save(&self, transaction: &Transaction<'_>, receipt: &Value) -> Result<()> {
        transaction.execute("INSERT INTO native_commands VALUES (?,?,?,?)", params![
            self.thread,
            self.operation,
            self.fingerprint,
            serde_json::to_string(receipt)?
        ])?;
        Ok(())
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Invocation {
    pub turn: usize,
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
}

pub(crate) enum Outcome {
    Read(Value),
    Denied(&'static str),
    Draft { read_receipt: String, text: String, reason: String },
}

pub(crate) fn handle(run: &Run, context: &Value) -> Value {
    json!({"run_id":run.id,"session_id":run.session_id,"generation":run.generation,"status":run.status,
           "thread_id":context["thread_id"],"version":context["version"],"file_id":context["file_id"],
           "actor_id":run.agent_id,"profile_revision":context["profile_revision"]})
}

impl Store {
    pub(crate) fn native_replay(&self, command: &Command<'_>) -> Result<Option<Value>> {
        let saved: Option<(String, String)> = self
            .connection
            .query_row(
                "SELECT fingerprint,receipt FROM native_commands WHERE thread_id=? AND op_id=?",
                params![command.thread, command.operation],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((fingerprint, receipt)) = saved else { return Ok(None) };
        ensure!(fingerprint == command.fingerprint, "idempotency_conflict: different native command");
        Ok(Some(serde_json::from_str(&receipt)?))
    }

    pub(crate) fn start_native(
        &mut self,
        command: &Command<'_>,
        mut capture: CaptureParams,
        actor: &str,
        prompt: String,
        context: &Value,
    ) -> Result<(Run, Value)> {
        let transaction = self.connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let session = Self::create_session_in(&transaction, &self.root, actor)?;
        capture.session_id = session.id.clone();
        let file = context["file_id"].as_str().context("missing file id")?;
        let version = context["version"].as_str().context("missing version")?;
        let snapshot = Self::capture_bound_in(&transaction, &self.root, capture, Some((file, version)))?;
        let input = StartParams {
            agent_id: actor.to_owned(),
            session_id: session.id,
            snapshot_id: snapshot.id,
            prompt,
            selection: None,
        };
        let run = Self::start_with_context_in(&transaction, &input, context)?;
        let receipt = handle(&run, context);
        command.save(&transaction, &receipt)?;
        transaction.commit()?;
        Ok((run, receipt))
    }

    pub(crate) fn cancel_native(
        &mut self,
        command: &Command<'_>,
        id: &str,
        generation: &str,
        context: &Value,
    ) -> Result<Value> {
        let transaction = self.connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run = load_run(&transaction, id)?;
        ensure_generation(&run, parse_generation(generation)?)?;
        ensure_running(&run)?;
        let receipt = handle(&Self::cancel_run_in(&transaction, id)?, context);
        command.save(&transaction, &receipt)?;
        transaction.commit()?;
        Ok(receipt)
    }

    pub(crate) fn native_result(
        &mut self,
        id: &str,
        generation: &str,
        call: &Invocation,
        outcome: Outcome,
    ) -> Result<Value> {
        let transaction = self.connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run = load_run(&transaction, id)?;
        ensure_generation(&run, parse_generation(generation)?)?;
        ensure_running(&run)?;
        let turn = i64::try_from(call.turn)?;
        let fingerprint = hash_bytes(&serde_json::to_vec(&(&call.name, &call.arguments))?);
        let prior: Option<(String, Vec<u8>)> = transaction
            .query_row(
                "SELECT i.fingerprint,b.bytes FROM native_invocations i JOIN events e ON i.event_id=e.id
             JOIN blobs b ON b.hash=e.payload_hash WHERE i.run_id=? AND i.generation=? AND i.call_id=?",
                params![id, generation, call.call_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((previous, bytes)) = prior {
            ensure!(fingerprint == previous, "idempotency_conflict: tool call id changed arguments");
            return Ok(serde_json::from_slice::<Value>(&bytes)?["result"].take());
        }
        Self::record_tool_event_in(&transaction, id, generation, "tool.called", &serde_json::to_value(call)?)?;
        let mut result = match outcome {
            Outcome::Read(value) => value,
            Outcome::Denied(code) => json!({"error":code}),
            Outcome::Draft { read_receipt, text, reason } => {
                let authorized: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM native_invocations WHERE run_id=? AND generation=?
                     AND name='read_file' AND successful=1 AND receipt_id=? AND turn<?)",
                    params![id, generation, read_receipt, turn],
                    |row| row.get(0),
                )?;
                let exists: bool =
                    transaction
                        .query_row("SELECT EXISTS(SELECT 1 FROM proposals WHERE run_id=?)", [id], |row| row.get(0))?;
                if !authorized {
                    json!({"error":"read_receipt_required"})
                } else if exists {
                    json!({"error":"draft_exists"})
                } else {
                    let lines = text.split('\n').map(str::to_owned).collect();
                    let proposal = Self::create_proposal_in(&transaction, id, generation, lines, &reason)?;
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
        transaction.execute("INSERT INTO native_invocations VALUES (?,?,?,?,?,?,?,?,?)", params![
            id,
            generation,
            call.call_id,
            turn,
            fingerprint,
            call.name,
            receipt,
            event.id,
            result.get("error").is_none()
        ])?;
        transaction.commit()?;
        Ok(result)
    }
}

pub(crate) fn integrate_proposal(transaction: &Transaction<'_>, id: &str, receipt: &Value) -> Result<()> {
    let draft = load_proposal(transaction, id)?;
    let run = load_run(transaction, &draft.run_id)?;
    ensure!(
        run.status == "completed" && run.generation == draft.run_generation && draft.status == "proposed",
        "stale_approval: native draft is no longer available"
    );
    let event = new_id();
    append_event(
        transaction,
        &event,
        &run.session_id,
        Some(&run.id),
        "proposal.integrated",
        &json!({"proposal_id":id,"integration":receipt}),
        &[proposal_last_event(transaction, id)?, run_last_event(transaction, &run.id)?],
    )?;
    require_cas(transaction.execute(
        "UPDATE proposals SET status='applied',apply_token=?,receipt_json=?,last_event_id=? WHERE id=? AND status='proposed'",
        params![new_id(),serde_json::to_string(receipt)?,event,id])?)?;
    Ok(())
}
