use anyhow::{Result, ensure};
use serde_json::Value;

use super::{Actor, ActorId, Thread, Workspace};

pub(super) fn upgrade(metadata: &mut Value) -> Result<()> {
    if metadata["actor"].is_object() {
        let actor: Actor = serde_json::from_value(metadata["actor"].take())?;
        metadata["actor"] = serde_json::to_value(actor)?;
    }
    Ok(())
}

impl Workspace {
    /// Sets the local display name for the primary thread and loaded branches.
    /// The principal used by [`Thread::local_actor`] remains unchanged.
    ///
    /// # Errors
    ///
    /// Fails if the name violates [`Actor::valid_name`].
    pub fn with_local_name(mut self, name: String) -> Result<Self> {
        ensure!(Actor::valid_name(&name), "invalid local Actor name");
        std::sync::Arc::make_mut(&mut self.primary.context).local_name = name;
        for thread in self.branches.values_mut() {
            thread.context = self.primary.context.clone();
        }
        Ok(self)
    }
}

impl Thread {
    /// Borrows the display name used for local human actions.
    pub fn local_name(&self) -> &str {
        &self.context.local_name
    }

    /// Derives a human identity from the replica and principal with the supplied display name.
    pub fn human_actor(&self, principal: &str, name: &str) -> Actor {
        Actor::human(&self.context.replica_id.to_string(), principal, name)
    }

    /// Identifies the local human by the process's effective user ID and replica.
    pub fn local_actor(&self) -> Actor {
        self.human_actor(
            &format!("uid:{}", rustix::process::geteuid().as_raw()),
            &self.context.local_name,
        )
    }

    /// Derives an agent identity on this replica from the agent key and optional display name.
    pub fn agent_actor(&self, agent: &str, name: Option<&str>) -> Actor {
        Actor::agent(&self.context.replica_id.to_string(), agent, name)
    }

    pub(super) fn draft_actor(&self, draft: &Value) -> Result<Actor> {
        if let Some(actor) = draft.get("actor") {
            return Ok(serde_json::from_value(actor.clone())?);
        }
        let agent = super::string(draft, "actor_id")?;
        if draft["parent"]["kind"] == "spawn_agent" {
            let parent = super::string(&draft["parent"], "actor_id")?;
            let id = agent
                .strip_prefix("subagent:")
                .or_else(|| agent.strip_prefix("native:subagent:"))
                .ok_or_else(|| anyhow::anyhow!("invalid delegated agent route"))?;
            return Ok(Actor {
                kind: protocol::ActorKind::Agent {
                    parent_id: Some(self.agent_actor(parent, None).id),
                },
                id: ActorId::parse(id, "id")?,
                name: "Subagent".into(),
                grants: protocol::Grants::default(),
            });
        }
        Ok(self.agent_actor(agent, None))
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::TestWorkspace;
    use crate::*;

    #[test]
    fn actor_identity_survives_renames_and_restart() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let reviewer = instance
            .workspace
            .primary
            .agent_actor("native:review", Some("First name"));
        instance.restart();
        let renamed = instance
            .workspace
            .primary
            .agent_actor("native:review", Some("Second name"));
        assert_eq!(reviewer.id, renamed.id);
        assert_ne!(reviewer.name, renamed.name);
        let first = reviewer.delegated_agent("Reviewer")?;
        let second = reviewer.delegated_agent("Reviewer")?;
        assert_ne!(first.id, second.id);
        let mut forged = json!(first);
        forged["uuid"] = json!(second.id);
        assert!(serde_json::from_value::<Actor>(forged).is_err());
        let mut invalid = json!(reviewer);
        invalid["name"] = "bad\nname".into();
        assert!(serde_json::from_value::<Actor>(invalid).is_err());
        Ok(())
    }
}
