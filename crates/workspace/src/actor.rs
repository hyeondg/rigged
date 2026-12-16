use anyhow::{Result, ensure};
use serde_json::{Value, json};

use super::{Actor, Workspace};

pub(super) fn upgrade(metadata: &mut Value) -> Result<()> {
    if metadata["actor"].is_object() {
        let actor: Actor = serde_json::from_value(metadata["actor"].take())?;
        metadata["actor"] = serde_json::to_value(actor)?;
    }
    Ok(())
}

impl Workspace {
    pub fn with_local_name(mut self, name: String) -> Result<Self> {
        ensure!(Actor::valid_name(&name), "invalid local Actor name");
        self.local_name = name;
        Ok(self)
    }

    pub fn local_name(&self) -> &str {
        &self.local_name
    }

    pub fn human_actor(&self, principal: &str, name: &str) -> Actor {
        Actor::human(&self.replica_id.to_string(), principal, name)
    }

    pub fn local_actor(&self) -> Actor {
        self.human_actor(
            &format!("uid:{}", rustix::process::geteuid().as_raw()),
            &self.local_name,
        )
    }

    pub fn agent_actor(&self, agent: &str, name: Option<&str>) -> Actor {
        Actor::agent(&self.replica_id.to_string(), agent, name)
    }

    pub(super) fn draft_actor(&self, draft: &Value) -> Result<Actor> {
        if let Some(actor) = draft.get("actor") {
            return Ok(serde_json::from_value(actor.clone())?);
        }
        let agent = super::string(draft, "actor_id")?;
        if draft["parent"]["kind"] == "spawn_agent" {
            let parent = super::string(&draft["parent"], "actor_id")?;
            return Ok(serde_json::from_value(
                json!({"kind":"agent","id":agent,"parent_id":parent}),
            )?);
        }
        Ok(self.agent_actor(agent, None))
    }
}

#[cfg(test)]
mod tests {
    use crate::tests::TestWorkspace;
    use crate::*;

    #[test]
    fn actor_identity_survives_renames_and_legacy_records() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let reviewer = instance
            .workspace
            .agent_actor("native:review", Some("First name"));
        let legacy: Actor = serde_json::from_value(json!({"kind":"ai_agent","id":reviewer.id}))?;
        assert_eq!(legacy.uuid, reviewer.uuid);
        assert_eq!(legacy.name, "review");
        instance.restart();
        let renamed = instance
            .workspace
            .agent_actor("native:review", Some("Second name"));
        assert_eq!(reviewer.uuid, renamed.uuid);
        assert_ne!(reviewer.name, renamed.name);
        let first = Actor::delegated_agent("Reviewer", "native:review");
        let second = Actor::delegated_agent("Reviewer", "native:review");
        assert_ne!(first.uuid, second.uuid);
        let mut forged = json!(first);
        forged["uuid"] = json!(second.uuid);
        assert!(serde_json::from_value::<Actor>(forged).is_err());
        let mut invalid = json!(reviewer);
        invalid["name"] = "bad\nname".into();
        assert!(serde_json::from_value::<Actor>(invalid).is_err());
        Ok(())
    }
}
