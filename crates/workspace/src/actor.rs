use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::{Builder, Uuid};

use super::{Workspace, check_identifier};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Human,
    AiAgent,
    Subagent,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "Record")]
pub struct Actor {
    kind: Kind,
    pub id: String,
    pub name: String,
    pub uuid: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    kind: Kind,
    id: String,
    name: Option<String>,
    uuid: Option<Uuid>,
    parent_id: Option<String>,
}

impl Actor {
    pub fn valid_name(name: &str) -> bool {
        !name.trim().is_empty() && name.len() <= 256 && !name.chars().any(char::is_control)
    }

    fn new(kind: Kind, id: String, name: &str, parent_id: Option<String>) -> Self {
        // Profiles and principals predate UUIDs. Deriving the UUID from their scoped
        // ID keeps old records, restarts and renamed profiles on the same identity.
        let uuid = match kind {
            Kind::Subagent => id.strip_prefix("native:subagent:").and_then(|value| value.parse().ok()),
            _ => None,
        }
        .unwrap_or_else(|| {
            let namespace = match kind {
                Kind::Human => "human",
                Kind::AiAgent => "ai_agent",
                Kind::Subagent => "subagent",
            };
            let digest = Sha256::digest(format!("rigged:actor:{namespace}\0{id}"));
            let mut bytes = [0; 16];
            bytes.copy_from_slice(&digest[..16]);
            Builder::from_custom_bytes(bytes).into_uuid()
        });
        Self { kind, id, name: name.trim().to_owned(), uuid, parent_id }
    }

    pub fn subagent(name: &str, parent: &str) -> Self {
        Self::new(Kind::Subagent, format!("native:subagent:{}", Uuid::new_v4()), name, Some(parent.into()))
    }

    pub(super) fn upgrade(metadata: &mut Value) -> Result<()> {
        if metadata["actor"].is_object() && metadata["actor"].get("uuid").is_none() {
            let actor: Self = serde_json::from_value(metadata["actor"].take())?;
            metadata["actor"] = serde_json::to_value(actor)?;
        }
        Ok(())
    }
}

impl TryFrom<Record> for Actor {
    type Error = anyhow::Error;

    fn try_from(record: Record) -> Result<Self> {
        let Record { kind, id, name, uuid, parent_id } = record;
        ensure!(!id.is_empty() && id.len() <= 512 && !id.chars().any(char::is_control), "invalid Actor identity");
        ensure!(parent_id.is_some() == (kind == Kind::Subagent), "invalid Actor parent");
        if let Some(parent) = &parent_id {
            check_identifier(parent, "parent_id")?;
        }
        ensure!(name.is_some() == uuid.is_some(), "incomplete Actor identity");
        let name = name.unwrap_or_else(|| {
            match kind {
                Kind::Subagent => "Subagent",
                Kind::Human if id.starts_with("github:") => &id,
                Kind::Human if id.contains(":uid:") => "Local user",
                _ => id.rsplit(':').next().unwrap_or("Unknown"),
            }
            .to_owned()
        });
        ensure!(Self::valid_name(&name), "invalid Actor name");
        let actor = Self::new(kind, id, &name, parent_id);
        ensure!(uuid.is_none_or(|value| value == actor.uuid), "inconsistent Actor UUID");
        Ok(actor)
    }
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
        // GitHub IDs are global. UIDs and token names belong to one owner.
        let id = if principal.starts_with("github:") {
            principal.to_owned()
        } else {
            format!("{}:{principal}", self.replica_id)
        };
        Actor::new(Kind::Human, id, name, None)
    }

    pub fn local_actor(&self) -> Actor {
        self.human_actor(&format!("uid:{}", rustix::process::geteuid().as_raw()), &self.local_name)
    }

    pub fn agent_actor(&self, agent: &str, name: Option<&str>) -> Actor {
        let name = name.unwrap_or_else(|| agent.strip_prefix("native:").unwrap_or(agent));
        Actor::new(Kind::AiAgent, format!("{}:agent:{agent}", self.replica_id), name, None)
    }

    pub(super) fn draft_actor(&self, draft: &Value) -> Result<Actor> {
        if let Some(actor) = draft.get("actor") {
            return Ok(serde_json::from_value(actor.clone())?);
        }
        let agent = super::string(draft, "actor_id")?;
        if draft["parent"]["kind"] == "spawn_agent" {
            let parent = super::string(&draft["parent"], "actor_id")?;
            return Ok(Actor::new(Kind::Subagent, agent.into(), "Subagent", Some(parent.into())));
        }
        Ok(self.agent_actor(agent, None))
    }
}
