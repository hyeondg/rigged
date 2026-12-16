use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::{Builder, Uuid};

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

    pub fn human(replica: &str, principal: &str, name: &str) -> Self {
        // GitHub IDs are global. UIDs and token names belong to one owner.
        let id = if principal.starts_with("github:") { principal.to_owned() } else { format!("{replica}:{principal}") };
        Self::new(Kind::Human, id, name, None)
    }

    pub fn agent(replica: &str, agent: &str, name: Option<&str>) -> Self {
        let name = name.unwrap_or_else(|| agent.strip_prefix("native:").unwrap_or(agent));
        Self::new(Kind::AiAgent, format!("{replica}:agent:{agent}"), name, None)
    }

    pub fn subagent(name: &str, parent: &str) -> Self {
        Self::new(Kind::Subagent, format!("native:subagent:{}", Uuid::new_v4()), name, Some(parent.into()))
    }
}

impl TryFrom<Record> for Actor {
    type Error = anyhow::Error;

    fn try_from(record: Record) -> Result<Self> {
        let Record { kind, id, name, uuid, parent_id } = record;
        ensure!(!id.is_empty() && id.len() <= 512 && !id.chars().any(char::is_control), "invalid Actor identity");
        ensure!(parent_id.is_some() == (kind == Kind::Subagent), "invalid Actor parent");
        if let Some(parent) = &parent_id {
            ensure!(
                !parent.is_empty() && parent.len() <= 256 && !parent.chars().any(char::is_control),
                "invalid Actor parent"
            );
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_global_principals_share_identity_across_replicas() {
        assert_eq!(Actor::human("a", "github:42", "first").uuid, Actor::human("b", "github:42", "renamed").uuid);
        assert_ne!(Actor::human("a", "uid:1", "Sam").uuid, Actor::human("b", "uid:1", "Sam").uuid);
        assert_ne!(Actor::agent("a", "review", None).uuid, Actor::agent("b", "review", None).uuid);
    }

    #[test]
    fn legacy_subagents_recover_their_original_uuid() -> Result<()> {
        let actor = Actor::subagent("Reviewer", "native:lead");
        let legacy = serde_json::json!({"kind":"subagent","id":actor.id,"parent_id":"native:lead"});
        let restored: Actor = serde_json::from_value(legacy)?;
        assert_eq!(restored.uuid, actor.uuid);
        assert_eq!(restored.parent_id, actor.parent_id);
        Ok(())
    }
}
