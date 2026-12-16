use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use uuid::{Builder, Uuid};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Human,
    Agent,
}

#[derive(Clone, Copy, Debug)]
pub enum Permission {
    Control,
    ReadFile,
    ReadContext,
    ProposeEdit,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Grants {
    pub allow_read_file: bool,
    pub allow_read_context: bool,
    pub allow_drafts: bool,
}

impl Role {
    pub fn allows(self, permission: Permission, grants: Grants) -> bool {
        match (self, permission) {
            (Self::Human, _) => true,
            (Self::Agent, Permission::Control) => false,
            (Self::Agent, Permission::ReadFile) => grants.allow_read_file,
            (Self::Agent, Permission::ReadContext) => grants.allow_read_context,
            (Self::Agent, Permission::ProposeEdit) => grants.allow_read_file && grants.allow_drafts,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "Map<String, Value>")]
pub struct Actor {
    #[serde(rename = "kind")]
    pub role: Role,
    pub id: String,
    pub name: String,
    pub uuid: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

impl Actor {
    pub fn valid_name(name: &str) -> bool {
        !name.trim().is_empty() && name.len() <= 256 && !name.chars().any(char::is_control)
    }

    fn new(role: Role, id: String, name: &str, parent_id: Option<String>) -> Self {
        // The original namespaces are part of persisted UUIDs, even after merging agent roles.
        let namespace = match role {
            Role::Human => "human",
            Role::Agent if parent_id.is_some() => "subagent",
            Role::Agent => "ai_agent",
        };
        let uuid = parent_id
            .as_ref()
            .and_then(|_| id.strip_prefix("native:subagent:")?.parse().ok())
            .unwrap_or_else(|| {
                let digest = Sha256::digest(format!("teammates:actor:{namespace}\0{id}"));
                let mut bytes = [0; 16];
                bytes.copy_from_slice(&digest[..16]);
                Builder::from_custom_bytes(bytes).into_uuid()
            });
        Self {
            role,
            id,
            name: name.trim().to_owned(),
            uuid,
            parent_id,
        }
    }

    pub fn human(replica: &str, principal: &str, name: &str) -> Self {
        // GitHub IDs are global. UIDs and token names belong to one owner.
        let id = if principal.starts_with("github:") {
            principal.to_owned()
        } else {
            format!("{replica}:{principal}")
        };
        Self::new(Role::Human, id, name, None)
    }

    pub fn agent(replica: &str, agent: &str, name: Option<&str>) -> Self {
        let name = name.unwrap_or_else(|| agent.strip_prefix("native:").unwrap_or(agent));
        Self::new(Role::Agent, format!("{replica}:agent:{agent}"), name, None)
    }

    pub fn delegated_agent(name: &str, parent: &str) -> Self {
        Self::new(
            Role::Agent,
            format!("native:subagent:{}", Uuid::new_v4()),
            name,
            Some(parent.into()),
        )
    }
}

impl TryFrom<Map<String, Value>> for Actor {
    type Error = anyhow::Error;

    fn try_from(mut fields: Map<String, Value>) -> Result<Self> {
        let id: String = serde_json::from_value(fields.remove("id").context("missing Actor ID")?)?;
        ensure!(
            !id.is_empty() && id.len() <= 512 && !id.chars().any(char::is_control),
            "invalid Actor identity"
        );
        let parent_id: Option<String> =
            serde_json::from_value(fields.remove("parent_id").unwrap_or_default())?;
        if let Some(parent) = &parent_id {
            ensure!(Self::valid_name(parent), "invalid Actor parent");
        }
        let role = match fields.remove("kind").as_ref().and_then(Value::as_str) {
            Some("human") if parent_id.is_none() => Role::Human,
            Some("agent") => Role::Agent,
            Some("ai_agent") if parent_id.is_none() => Role::Agent,
            Some("subagent") if parent_id.is_some() => Role::Agent,
            _ => anyhow::bail!("invalid Actor role or parent"),
        };
        let name = fields.remove("name");
        let uuid = fields.remove("uuid");
        ensure!(fields.is_empty(), "unknown Actor field");
        let name = match (&name, &uuid) {
            (Some(Value::String(name)), Some(_)) => name.as_str(),
            (None, None) if parent_id.is_some() => "Subagent",
            (None, None) if role == Role::Human && id.starts_with("github:") => &id,
            (None, None) if role == Role::Human && id.contains(":uid:") => "Local user",
            (None, None) => id.rsplit(':').next().unwrap_or("Unknown"),
            _ => anyhow::bail!("incomplete Actor identity"),
        };
        ensure!(Self::valid_name(name), "invalid Actor name");
        let name = name.to_owned();
        let actor = Self::new(role, id, &name, parent_id);
        if let Some(uuid) = uuid {
            ensure!(
                serde_json::from_value::<Uuid>(uuid)? == actor.uuid,
                "inconsistent Actor UUID"
            );
        }
        Ok(actor)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn role_defaults_and_grants() {
        use Permission::*;
        for permission in [Control, ReadFile, ReadContext, ProposeEdit] {
            assert!(Role::Human.allows(permission, Grants::default()));
            assert!(!Role::Agent.allows(permission, Grants::default()));
        }
        let grants = Grants {
            allow_read_file: true,
            ..Grants::default()
        };
        assert!(Role::Agent.allows(ReadFile, grants));
        assert!(!Role::Agent.allows(ReadContext, grants));
        assert!(!Role::Agent.allows(ProposeEdit, grants));
        let grants = Grants {
            allow_read_file: true,
            allow_read_context: true,
            allow_drafts: true,
        };
        assert!(Role::Agent.allows(ProposeEdit, grants));
        assert!(!Role::Agent.allows(Control, grants));
    }

    #[test]
    fn only_global_principals_share_identity_across_replicas() {
        assert_eq!(
            Actor::human("a", "github:42", "first").uuid,
            Actor::human("b", "github:42", "renamed").uuid
        );
        assert_ne!(
            Actor::human("a", "uid:1", "Sam").uuid,
            Actor::human("b", "uid:1", "Sam").uuid
        );
        assert_ne!(
            Actor::agent("a", "review", None).uuid,
            Actor::agent("b", "review", None).uuid
        );
    }

    #[test]
    fn agent_lineage_survives_role_migration() -> Result<()> {
        for (actor, kind) in [
            (Actor::agent("owner", "review", None), "ai_agent"),
            (
                Actor::delegated_agent("Reviewer", "native:lead"),
                "subagent",
            ),
        ] {
            let mut legacy = json!(actor);
            legacy["kind"] = json!(kind);
            let restored: Actor = serde_json::from_value(legacy)?;
            assert_eq!(json!(restored), json!(actor));
            assert_eq!(json!(restored)["kind"], "agent");
            let legacy = json!({"kind":kind,"id":actor.id,"parent_id":actor.parent_id});
            let restored: Actor = serde_json::from_value(legacy)?;
            assert_eq!(restored.uuid, actor.uuid);
            assert_eq!(restored.parent_id, actor.parent_id);
            assert_eq!(restored.role, Role::Agent);
        }
        Ok(())
    }

    #[test]
    fn malformed_identity_and_embedded_grants_are_rejected() {
        for value in [
            json!({"kind":"human","id":"u","parent_id":"a"}),
            json!({"kind":"subagent","id":"a"}),
            json!({"kind":"agent","id":"a","name":"Agent"}),
            json!({"kind":"agent","id":"a","allow_drafts":true}),
            json!({"kind":"admin","id":"a"}),
        ] {
            assert!(serde_json::from_value::<Actor>(value).is_err());
        }
    }
}
