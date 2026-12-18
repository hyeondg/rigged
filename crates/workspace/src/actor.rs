use anyhow::{Result, ensure};
use serde_json::Value;

use super::{Actor, Thread, Workspace};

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
        let actor: Actor = serde_json::from_value(draft["actor"].clone())?;
        ensure!(
            matches!(actor.kind, protocol::ActorKind::Agent { .. }),
            "expected an agent draft"
        );
        Ok(actor)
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
            .agent_actor("review", Some("First name"));
        instance.restart();
        let renamed = instance
            .workspace
            .primary
            .agent_actor("review", Some("Second name"));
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
