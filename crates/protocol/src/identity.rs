use std::fmt;

use crate::parse_uuid;
use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
pub use loro::Frontiers;
use serde::{Deserialize, Serialize, Serializer};
use uuid::Uuid;

macro_rules! identifier {
    ($($name:ident),+ $(,)?) => {$(
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "Uuid")]
        pub struct $name(Uuid);

        impl $name {
            pub fn parse(value: &str, field: &str) -> Result<Self> {
                parse_uuid(value, field).map(Self)
            }

            pub fn uuid(self) -> Uuid {
                self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = anyhow::Error;
            fn try_from(value: String) -> Result<Self> { Self::parse(&value, stringify!($name)) }
        }
        impl From<$name> for Uuid {
            fn from(id: $name) -> Uuid { id.0 }
        }

        impl From<Uuid> for $name {
            fn from(id: Uuid) -> Self { Self(id) }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(formatter)
            }
        }
    )+};
}

identifier!(
    SessionId,
    SnapshotId,
    WorkspaceId,
    ThreadId,
    DocumentId,
    AnnotationId,
    ActorId,
    DeltaId,
    RunId,
    TaskId,
    ClientId,
    ClaimId,
    ReplyId,
    ContextId,
    OperationId,
    ReplicaId,
    RootId,
);

/// An entity observed at a particular checkout. Keep the stable UUID alone
/// for routing and storage. The owning thread checks the thread ID and
/// history when resolving the version.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, bound(deserialize = "Id: From<Uuid>"))]
pub struct Identifier<Id: Into<Uuid> = Uuid> {
    #[serde(deserialize_with = "entity_uuid")]
    pub uuid: Id,
    pub thread_id: ThreadId,
    #[serde(with = "frontiers")]
    pub frontiers: Frontiers,
}

fn entity_uuid<'de, Id: From<Uuid>, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Id, D::Error> {
    let value = String::deserialize(deserializer)?;
    parse_uuid(&value, "uuid")
        .map(Id::from)
        .map_err(serde::de::Error::custom)
}

impl WorkspaceId {
    /// All replicas derive the same primary Thread ID from the workspace identity.
    pub fn primary_thread_id(self) -> ThreadId {
        crate::stable_uuid("thread", self.to_string()).into()
    }
}

impl ActorId {
    pub fn random() -> Self {
        Self(Uuid::new_v4())
    }
}

/// Canonical base64 for a causal position. The owning Thread is selected separately.
pub fn encode_frontiers(value: &Frontiers) -> String {
    BASE64.encode(value.encode())
}

pub fn decode_frontiers(encoded: &str) -> Result<Frontiers> {
    let bytes = BASE64
        .decode(encoded)
        .context("invalid_params: invalid frontier encoding")?;
    let value = Frontiers::decode(&bytes).context("invalid_params: invalid Loro frontiers")?;
    ensure!(
        value.encode() == bytes,
        "invalid_params: noncanonical frontiers"
    );
    Ok(value)
}

pub mod frontiers {
    use super::*;
    use serde::{Deserializer, de::Error};

    pub fn serialize<S: Serializer>(value: &Frontiers, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&encode_frontiers(value))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Frontiers, D::Error> {
        decode_frontiers(&String::deserialize(deserializer)?).map_err(D::Error::custom)
    }

    pub mod optional {
        use super::*;

        pub fn serialize<S: Serializer>(
            value: &Option<Frontiers>,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            value.as_ref().map(encode_frontiers).serialize(serializer)
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<Option<Frontiers>, D::Error> {
            Option::<String>::deserialize(deserializer)?
                .as_deref()
                .map(decode_frontiers)
                .transpose()
                .map_err(D::Error::custom)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loro::LoroDoc;

    #[test]
    fn a_pin_changes_without_rekeying_the_entity() -> Result<()> {
        let doc = LoroDoc::new();
        let thread_id = ThreadId::from(Uuid::new_v4());
        let uuid = DocumentId::from(Uuid::new_v4());
        let before = Identifier {
            uuid,
            thread_id,
            frontiers: doc.state_frontiers(),
        };
        doc.get_text("text").insert(0, "abc")?;
        let after = Identifier {
            uuid,
            thread_id,
            frontiers: doc.state_frontiers(),
        };
        assert_ne!(before, after);
        assert_eq!(before.uuid, after.uuid);
        let mut wire = serde_json::to_value(&after)?;
        assert_eq!(wire["uuid"], uuid.to_string());
        assert_eq!(wire["frontiers"], encode_frontiers(&after.frontiers));
        assert_eq!(
            serde_json::from_value::<Identifier<DocumentId>>(wire.clone())?,
            after
        );
        wire["uuid"] = format!("{uuid}@1").into();
        assert!(serde_json::from_value::<Identifier>(wire).is_err());
        assert!(DocumentId::parse(&format!("{uuid}@1"), "document_id").is_err());
        assert!(decode_frontiers(&format!("{uuid}@1:AA==")).is_err());
        Ok(())
    }

    #[test]
    fn frontiers_are_canonical_and_have_no_thread_prefix() -> Result<()> {
        assert_eq!(encode_frontiers(&Frontiers::new()), "AA==");
        assert_eq!(encode_frontiers(&decode_frontiers("AQEA")?), "AQEA");
        for token in ["10000000-0000-4000-8000-000000000001:AA==", "!", "AAA=", ""] {
            assert!(decode_frontiers(token).is_err(), "{token}");
        }
        Ok(())
    }

    #[test]
    fn ids_and_frontiers_retain_wire_identity() -> Result<()> {
        let uuid = Uuid::new_v4();
        let id = DocumentId::from(uuid);
        assert_eq!(serde_json::to_value(id)?, serde_json::to_value(uuid)?);
        assert!(
            serde_json::from_value::<DocumentId>(serde_json::json!(uuid.simple().to_string()))
                .is_err()
        );
        assert!(serde_json::from_value::<ThreadId>(serde_json::json!(Uuid::nil())).is_err());
        let doc = LoroDoc::new();
        doc.get_text("test").insert(0, "ok")?;
        let workspace = WorkspaceId::from(Uuid::new_v4());
        let primary = workspace.primary_thread_id();
        let fork = ThreadId::from(Uuid::new_v4());
        let pin = Identifier {
            uuid: id,
            thread_id: primary,
            frontiers: doc.state_frontiers(),
        };
        let other = Identifier {
            thread_id: fork,
            ..pin.clone()
        };
        assert_eq!(pin.frontiers, other.frontiers);
        assert_ne!(pin, other);
        Ok(())
    }
}
