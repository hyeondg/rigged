use anyhow::{Result, ensure};
use serde_json::{Value, json};

use super::{Actor, Workspace};

pub(super) fn upgrade(metadata: &mut Value) -> Result<()> {
    if metadata["actor"].is_object() && metadata["actor"].get("uuid").is_none() {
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
        Actor::human(&self.replica_id, principal, name)
    }

    pub fn local_actor(&self) -> Actor {
        self.human_actor(&format!("uid:{}", rustix::process::geteuid().as_raw()), &self.local_name)
    }

    pub fn agent_actor(&self, agent: &str, name: Option<&str>) -> Actor {
        Actor::agent(&self.replica_id, agent, name)
    }

    pub(super) fn draft_actor(&self, draft: &Value) -> Result<Actor> {
        if let Some(actor) = draft.get("actor") {
            return Ok(serde_json::from_value(actor.clone())?);
        }
        let agent = super::string(draft, "actor_id")?;
        if draft["parent"]["kind"] == "spawn_agent" {
            let parent = super::string(&draft["parent"], "actor_id")?;
            return Ok(serde_json::from_value(json!({"kind":"subagent","id":agent,"parent_id":parent}))?);
        }
        Ok(self.agent_actor(agent, None))
    }
}
