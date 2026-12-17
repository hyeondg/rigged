use crate::{ActorId, Grants, Permission, stable_uuid};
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
        if matches!(self.kind, ActorKind::Agent { .. }) {
            self.grants = grants.effective();
        }
        self
    }

    /// Checks a tool operation independently of transport and resource scope.
    pub fn allows(&self, permission: Permission) -> bool {
        match self.kind {
            ActorKind::Human => true,
            ActorKind::Agent { .. } => self.grants.allows(permission),
        }
    }

    /// Protocol v1 still advertises a separate access object to existing clients.
    pub fn access_metadata(&self) -> serde_json::Value {
        match self.kind {
            ActorKind::Human => serde_json::json!({"role":"human","grants":Grants::HUMAN}),
            ActorKind::Agent { .. } => {
                serde_json::json!({"role":"agent","grants":self.grants.effective()})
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

    pub fn delegated_agent(name: &str, parent_id: ActorId) -> Self {
        Self {
            grants: Grants::default(),
            kind: ActorKind::Agent {
                parent_id: Some(parent_id),
            },
            id: ActorId::random(),
            name: name.trim().to_owned(),
        }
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
        let child = Actor::delegated_agent("Reviewer", parent_id);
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
    fn grants_round_trip_without_changing_identity_or_parentage() -> Result<()> {
        let parent = Actor::agent("owner", "lead", None);
        let child = Actor::delegated_agent("writer", parent.id).with_grants(Grants::HUMAN);
        let mut wire = json!(child);
        let restored: Actor = serde_json::from_value(wire.clone())?;
        assert_eq!(restored.kind, child.kind);
        assert_eq!(restored.id, child.id);
        assert!(restored.allows(Permission::ProposeEdit));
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
