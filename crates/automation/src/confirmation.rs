use std::time::Duration;

use tokio::sync::oneshot;

use super::*;

pub(super) enum Invocation {
    Context(oneshot::Sender<bool>),
    Task(Box<coordinator::RequestMessage>),
}

pub(super) struct Pending {
    run_id: RunId,
    generation: String,
    invocation: Invocation,
    deadline: tokio::time::Instant,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Decision {
    AllowOnce,
    Deny,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Response {
    request_id: EventId,
    decision: Decision,
}

impl Service {
    pub(super) async fn confirm(
        &mut self,
        run_id: RunId,
        generation: String,
        permission: Permission,
        target: String,
        detail: String,
        invocation: Invocation,
    ) -> Result<()> {
        let run = self.store.get_run(&run_id.to_string())?;
        if run.status != "running" || run.generation != generation {
            return Ok(());
        }
        let actor = run.agent()?;
        let mut data = json!({
            "run_id":run_id, "session_id":run.session_id, "generation":generation,
            "actor_id":actor.id, "agent_id":run.agent_id, "name":actor.name,
            "tool":permission, "target":target, "detail":detail,
        });
        let record = self.store.record_tool_event(
            &run_id.to_string(),
            &generation,
            "permission.requested",
            &data,
        )?;
        let id = record.id;
        data["request_id"] = json!(id);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
        self.confirmations.insert(
            id,
            Pending {
                run_id,
                generation,
                invocation,
                deadline,
            },
        );
        let sender = self.runtime_tx.downgrade();
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            if let Some(sender) = sender.upgrade() {
                drop(sender.send(RuntimeMessage::Expire(id)).await);
            }
        });
        self.emit("jobs.permission", data).await
    }

    pub(super) fn forget_confirmations(&mut self, run: &RunId) {
        self.confirmations
            .retain(|_, pending| pending.run_id != *run);
    }

    pub(super) async fn respond(&mut self, params: &Value) -> Result<Value> {
        let Response {
            request_id,
            decision,
        } = super::params(params)?;
        self.resolve_confirmation(&request_id, matches!(decision, Decision::AllowOnce))
            .await?;
        Ok(json!({"resolved":true}))
    }

    pub(super) async fn resolve_confirmation(&mut self, id: &EventId, allow: bool) -> Result<()> {
        let pending = self
            .confirmations
            .get(id)
            .context("permission_denied: no pending request")?;
        let run = self.store.get_run(&pending.run_id.to_string())?;
        if run.generation != pending.generation || run.status != "running" {
            self.confirmations.remove(id);
            bail!("permission_denied: inactive run");
        }
        let expired = tokio::time::Instant::now() >= pending.deadline;
        let allowed = allow && !expired;
        self.store.record_tool_event(
            &run.id.to_string(),
            &run.generation,
            "permission.resolved",
            &json!({"request_id":id,"allowed":allowed,"expired":expired}),
        )?;
        let pending = self
            .confirmations
            .remove(id)
            .context("missing pending request")?;
        match pending.invocation {
            Invocation::Context(reply) => drop(reply.send(allowed)),
            Invocation::Task(message) => self.execute_tool(*message, allowed).await?,
        }
        ensure!(!allow || !expired, "permission_denied: expired request");
        Ok(())
    }
}
