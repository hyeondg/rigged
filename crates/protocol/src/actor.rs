use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{ActorId, stable_uuid};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Access {
    role: Role,
    grants: Grants,
}

impl Access {
    pub fn allows(self, permission: Permission) -> bool {
        self.role.allows(permission, self.grants)
    }
}

impl Role {
    pub fn access(self, grants: Grants) -> Access {
        Access {
            role: self,
            grants: Grants {
                allow_read_file: self.allows(Permission::ReadFile, grants),
                allow_read_context: self.allows(Permission::ReadContext, grants),
                allow_drafts: self.allows(Permission::ProposeEdit, grants),
            },
        }
    }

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
    pub id: ActorId,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<ActorId>,
}

impl Actor {
    pub fn valid_name(name: &str) -> bool {
        !name.trim().is_empty() && name.len() <= 256 && !name.chars().any(char::is_control)
    }

    pub fn human(replica: &str, principal: &str, name: &str) -> Self {
        // GitHub IDs are global. UIDs and token names belong to one owner.
        let key = if principal.starts_with("github:") {
            principal.to_owned()
        } else {
            format!("{replica}:{principal}")
        };
        Self {
            role: Role::Human,
            id: stable_uuid("teammates:actor:human", key).into(),
            name: name.trim().to_owned(),
            parent_id: None,
        }
    }

    pub fn agent(replica: &str, agent: &str, name: Option<&str>) -> Self {
        let name = name.unwrap_or_else(|| agent.strip_prefix("native:").unwrap_or(agent));
        Self {
            role: Role::Agent,
            // Preserve the original namespace so a profile keeps its previously assigned UUID.
            id: stable_uuid(
                "teammates:actor:ai_agent",
                format!("{replica}:agent:{agent}"),
            )
            .into(),
            name: name.trim().to_owned(),
            parent_id: None,
        }
    }

    pub fn delegated_agent(name: &str, parent_id: ActorId) -> Self {
        Self {
            role: Role::Agent,
            id: ActorId::random(),
            name: name.trim().to_owned(),
            parent_id: Some(parent_id),
        }
    }
}

impl TryFrom<Map<String, Value>> for Actor {
    type Error = anyhow::Error;

    fn try_from(mut fields: Map<String, Value>) -> Result<Self> {
        let Some(Value::String(id)) = fields.remove("id") else {
            anyhow::bail!("missing Actor ID");
        };
        let id = ActorId::parse(&id, "id")?;
        let parent_id = match fields.remove("parent_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(parent)) => Some(ActorId::parse(&parent, "parent_id")?),
            _ => anyhow::bail!("invalid Actor parent"),
        };
        ensure!(parent_id != Some(id), "an Actor cannot be its own parent");
        let role: Role = serde_json::from_value(
            fields
                .remove("kind")
                .filter(Value::is_string)
                .context("missing Actor role")?,
        )?;
        ensure!(
            role == Role::Agent || parent_id.is_none(),
            "a human Actor cannot have a parent"
        );
        let Some(Value::String(name)) = fields.remove("name") else {
            anyhow::bail!("missing Actor name");
        };
        ensure!(Self::valid_name(&name), "invalid Actor name");
        ensure!(fields.is_empty(), "unknown Actor field");
        Ok(Self {
            role,
            id,
            name,
            parent_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use uuid::Uuid;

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
            Actor::human("a", "github:42", "first").id,
            Actor::human("b", "github:42", "renamed").id
        );
        assert_ne!(
            Actor::human("a", "uid:1", "Sam").id,
            Actor::human("b", "uid:1", "Sam").id
        );
        assert_ne!(
            Actor::agent("a", "review", None).id,
            Actor::agent("b", "review", None).id
        );
    }

    #[test]
    fn ids_preserve_previously_issued_uuids() {
        assert_eq!(
            Actor::human("owner", "github:42", "Sam").id.into_uuid(),
            uuid::uuid!("63bb77a3-9a5c-8a7e-9e0b-ead434733c0c")
        );
        assert_eq!(
            Actor::agent("owner", "native:lead", None).id.into_uuid(),
            uuid::uuid!("bf7a348d-415e-8052-bd80-238cb660f370")
        );
    }

    #[test]
    fn actor_round_trips_with_one_uuid_and_a_typed_parent() -> Result<()> {
        let parent = Actor::agent("owner", "native:lead", Some("Lead"));
        assert_eq!(
            json!(parent),
            json!({"kind":"agent","id":parent.id,"name":"Lead"})
        );
        let parent_id: ActorId = parent.id;
        let child = Actor::delegated_agent("Reviewer", parent_id);
        let value = json!(child);
        assert_eq!(
            value,
            json!({"kind":"agent","id":child.id.to_string(),"name":"Reviewer","parent_id":parent_id.to_string()})
        );
        let restored: Actor = serde_json::from_value(value)?;
        assert_eq!(restored.id, child.id);
        assert_eq!(restored.parent_id, Some(parent.id));
        assert_eq!(restored.role, Role::Agent);
        Ok(())
    }

    #[test]
    fn malformed_identity_and_embedded_grants_are_rejected() {
        let id = Uuid::new_v4();
        for value in [
            json!({"kind":"human","id":id,"name":"Sam","parent_id":Uuid::new_v4()}),
            json!({"kind":"agent","id":id,"name":"Sam","parent_id":id}),
            json!({"kind":"agent","id":id,"name":"Sam","parent_id":"native:lead"}),
            json!({"kind":"agent","id":id,"name":"Sam","parent_id":Uuid::nil()}),
            json!({"kind":"agent","id":id.simple().to_string(),"name":"Sam"}),
            json!({"kind":"agent","id":"native:lead","name":"Sam"}),
            json!({"kind":"agent","id":Uuid::nil(),"name":"Sam"}),
            json!({"kind":"agent","id":id,"name":"Sam","uuid":id}),
            json!({"kind":"agent","id":id,"name":"Sam","allow_drafts":true}),
            json!({"kind":"agent","id":id}),
            json!({"kind":"admin","id":id,"name":"Sam"}),
            json!({"kind":{"human":null},"id":id,"name":"Sam"}),
        ] {
            assert!(serde_json::from_value::<Actor>(value).is_err());
        }
    }
}
