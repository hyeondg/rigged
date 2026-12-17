use crate::{ActorId, Grants, Permission, ToolPermissionMode, stable_uuid};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActorKind {
    Human,
    Agent {
        #[serde(skip_serializing_if = "Option::is_none")]
        parent_id: Option<ActorId>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "WireActor")]
pub struct Actor {
    #[serde(flatten)]
    pub kind: ActorKind,
    pub id: ActorId,
    pub name: String,
    /// Effective permissions for this observation. Only owner-resolved actors authorize work.
    pub grants: Grants,
}

impl Actor {
    /// Applies the owner-selected profile after delegation and run-specific restrictions.
    pub fn with_grants(mut self, grants: Grants) -> Self {
        self.grants = match self.kind {
            ActorKind::Human => Grants::HUMAN,
            ActorKind::Agent { parent_id: None } => grants.effective(),
            ActorKind::Agent { parent_id: Some(_) } => grants.intersect(self.grants),
        };
        self
    }

    /// Checks a tool operation independently of transport and resource scope.
    pub fn decision(&self, permission: Permission, target: &str) -> ToolPermissionMode {
        match self.kind {
            ActorKind::Human => ToolPermissionMode::Allow,
            ActorKind::Agent { .. } => self.grants.decision(permission, target),
        }
    }

    /// Protocol v1 still advertises a separate access object to existing clients.
    pub fn access_metadata(&self) -> serde_json::Value {
        match self.kind {
            ActorKind::Human => serde_json::json!({"role":"human","grants":Grants::HUMAN}),
            ActorKind::Agent { .. } => {
                serde_json::json!({"role":"agent","grants":{
                    "allow_read_file":self.grants.allow_read_file,
                    "allow_read_context":self.grants.allow_read_context,
                    "allow_drafts":self.grants.enabled(Permission::ProposeEdit)
                }})
            }
        }
    }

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
            kind: ActorKind::Human,
            grants: Grants::HUMAN,
            id: stable_uuid("teammates:actor:human", key).into(),
            name: name.trim().to_owned(),
        }
    }

    pub fn agent(replica: &str, agent: &str, name: Option<&str>) -> Self {
        let name = name.unwrap_or_else(|| agent.strip_prefix("native:").unwrap_or(agent));
        Self {
            grants: Grants::default(),
            kind: ActorKind::Agent { parent_id: None },
            // Preserve the original namespace so a profile keeps its previously assigned UUID.
            id: stable_uuid(
                "teammates:actor:ai_agent",
                format!("{replica}:agent:{agent}"),
            )
            .into(),
            name: name.trim().to_owned(),
        }
    }

    /// A fork receives a fresh identity and a snapshot of its immediate parent's policy.
    pub fn fork(&self) -> Result<Self> {
        ensure!(
            matches!(self.kind, ActorKind::Agent { .. }),
            "only agents can fork"
        );
        Ok(Self {
            kind: ActorKind::Agent {
                parent_id: Some(self.id),
            },
            id: ActorId::random(),
            ..self.clone()
        })
    }

    pub fn delegated_agent(&self, name: &str) -> Result<Self> {
        ensure!(Self::valid_name(name), "invalid delegated agent name");
        let mut child = self.fork()?;
        child.name = name.trim().to_owned();
        Ok(child)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireActor {
    kind: String,
    id: ActorId,
    name: String,
    parent_id: Option<ActorId>,
    #[serde(default)]
    grants: Grants,
}

impl TryFrom<WireActor> for Actor {
    type Error = anyhow::Error;
    fn try_from(value: WireActor) -> Result<Self> {
        let WireActor {
            kind,
            id,
            name,
            parent_id,
            grants,
        } = value;
        ensure!(Self::valid_name(&name), "invalid Actor name");
        ensure!(parent_id != Some(id), "an Actor cannot be its own parent");
        let kind = match kind.as_str() {
            "human" => {
                ensure!(parent_id.is_none(), "a human Actor cannot have a parent");
                ActorKind::Human
            }
            "agent" => ActorKind::Agent { parent_id },
            _ => anyhow::bail!("invalid Actor kind"),
        };
        let grants = match kind {
            ActorKind::Human => Grants::HUMAN,
            ActorKind::Agent { .. } => grants.effective(),
        };
        Ok(Self {
            kind,
            id,
            name,
            grants,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use uuid::Uuid;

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
            json!({"kind":"agent","id":parent.id,"name":"Lead","grants":Grants::default()})
        );
        let parent_id: ActorId = parent.id;
        let child = parent.delegated_agent("Reviewer")?;
        let value = json!(child);
        assert_eq!(
            value,
            json!({"kind":"agent","id":child.id.to_string(),"name":"Reviewer","parent_id":parent_id.to_string(),"grants":Grants::default()})
        );
        let restored: Actor = serde_json::from_value(value)?;
        assert_eq!(restored.id, child.id);
        assert_eq!(restored.kind, child.kind);
        Ok(())
    }

    #[test]
    fn forks_preserve_restrictions_and_link_each_generation() -> Result<()> {
        let mut root =
            Actor::agent("owner", "lead", None).with_grants(serde_json::from_value(json!({
                "tool_permissions":{"default":"deny","tools":{"read_file":{"default":"confirm"}}}
            }))?);
        let fork = root.fork()?;
        assert_ne!(root.id, fork.id);
        assert_eq!(root.name, fork.name);
        assert_eq!(
            fork.kind,
            ActorKind::Agent {
                parent_id: Some(root.id)
            }
        );
        root.grants = Grants::HUMAN;
        let child = fork.delegated_agent("Reviewer")?.with_grants(Grants::HUMAN);
        assert_eq!(
            child.kind,
            ActorKind::Agent {
                parent_id: Some(fork.id)
            }
        );
        assert_eq!(
            child.decision(Permission::ReadFile, "file"),
            ToolPermissionMode::Confirm
        );
        assert_eq!(
            child.decision(Permission::ReadContext, "file"),
            ToolPermissionMode::Deny
        );
        assert!(Actor::human("owner", "local", "Human").fork().is_err());
        assert!(root.delegated_agent(" ").is_err());
        Ok(())
    }

    #[test]
    fn grants_round_trip_without_changing_identity_or_parentage() -> Result<()> {
        let parent = Actor::agent("owner", "lead", None);
        let child = parent
            .with_grants(Grants::HUMAN)
            .delegated_agent("writer")?;
        let mut wire = json!(child);
        let restored: Actor = serde_json::from_value(wire.clone())?;
        assert_eq!(restored.kind, child.kind);
        assert_eq!(restored.id, child.id);
        assert_eq!(
            restored.decision(Permission::ProposeEdit, "demo"),
            ToolPermissionMode::Allow
        );
        wire.as_object_mut().unwrap().remove("grants");
        let legacy: Actor = serde_json::from_value(wire.clone())?;
        assert_eq!(legacy.grants, Grants::default());
        wire["grants"] = json!({"allow_drafts":true});
        let restricted: Actor = serde_json::from_value(wire.clone())?;
        assert!(!restricted.grants.allow_drafts);
        wire["grants"]["control"] = true.into();
        assert!(serde_json::from_value::<Actor>(wire).is_err());
        Ok(())
    }

    #[test]
    fn malformed_identity_and_unscoped_grants_are_rejected() {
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
