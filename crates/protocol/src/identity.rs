use std::fmt;

use crate::parse_uuid;
use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use loro::{Frontiers, LoroDoc};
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
    pub version: Version,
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

/// A Loro checkout identified by its Thread ID and causal frontiers.
/// Display and Serde use the same opaque `<thread UUID>:<base64 frontiers>` token.
/// Equality includes both fields. Use the owning history for causal ordering.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Version {
    thread_id: ThreadId,
    frontiers: Frontiers,
}

impl Version {
    /// Decodes a token without consulting any workspace or retained history.
    ///
    /// # Errors
    ///
    /// Rejects a missing separator, a noncanonical or nil UUID, invalid base64,
    /// or a payload Loro cannot decode as frontiers.
    pub fn parse(token: &str) -> Result<Self> {
        let (thread_id, encoded) = token
            .split_once(':')
            .context("invalid_params: invalid version token")?;
        let thread_id = ThreadId::parse(thread_id, "version thread_id")?;
        let frontiers = Frontiers::decode(
            &BASE64
                .decode(encoded)
                .context("invalid_params: invalid version encoding")?,
        )
        .context("invalid_params: invalid version frontiers")?;
        Ok(Self {
            thread_id,
            frontiers,
        })
    }

    /// Decodes a version and checks the owning Thread before resolving history.
    pub fn parse_for_thread(token: &str, thread_id: ThreadId) -> Result<Self> {
        let version = Self::parse(token)?;
        version.checked_frontiers(thread_id)?;
        Ok(version)
    }

    /// Captures the current checkout, which may be detached from the latest state.
    pub fn current(thread_id: ThreadId, doc: &LoroDoc) -> Self {
        Self {
            thread_id,
            frontiers: doc.state_frontiers(),
        }
    }

    /// Returns the ID of the Thread that owns this checkout.
    pub fn thread_id(&self) -> ThreadId {
        self.thread_id
    }

    /// Borrows the causal position without checking the Thread ID. Inherited anchors
    /// retain their originating Thread ID. Validate their origin against the lineage first.
    pub fn frontiers(&self) -> &Frontiers {
        &self.frontiers
    }

    /// Borrows the position after checking the Thread ID.
    /// The caller must still check history availability and fork ancestry.
    ///
    /// # Errors
    ///
    /// Rejects a Thread ID mismatch, including between siblings in the same workspace.
    pub fn checked_frontiers(&self, expected: ThreadId) -> Result<&Frontiers> {
        ensure!(
            self.thread_id == expected,
            "invalid_params: version belongs to another workspace or thread"
        );
        Ok(&self.frontiers)
    }

    /// Consumes the token and returns its frontiers for the expected Thread.
    /// The caller must still check history availability and fork ancestry.
    ///
    /// # Errors
    ///
    /// Rejects a Thread ID mismatch, including between siblings in the same workspace.
    pub fn into_checked_frontiers(self, expected: ThreadId) -> Result<Frontiers> {
        self.checked_frontiers(expected)?;
        Ok(self.frontiers)
    }
}

impl TryFrom<String> for Version {
    type Error = anyhow::Error;
    fn try_from(value: String) -> Result<Self> {
        Self::parse(&value)
    }
}

impl Serialize for Version {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}:{}",
            self.thread_id,
            BASE64.encode(self.frontiers.encode())
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pin_changes_without_rekeying_the_entity() -> Result<()> {
        let doc = LoroDoc::new();
        let thread_id = ThreadId::from(Uuid::new_v4());
        let uuid = DocumentId::from(Uuid::new_v4());
        let before = Identifier {
            uuid,
            version: Version::current(thread_id, &doc),
        };
        doc.get_text("text").insert(0, "abc")?;
        let after = Identifier {
            uuid,
            version: Version::current(thread_id, &doc),
        };
        assert_ne!(before, after);
        assert_eq!(before.uuid, after.uuid);
        let mut wire = serde_json::to_value(&after)?;
        assert_eq!(wire["uuid"], uuid.to_string());
        assert_eq!(wire["version"], after.version.to_string());
        assert_eq!(
            serde_json::from_value::<Identifier<DocumentId>>(wire.clone())?,
            after
        );
        wire["uuid"] = format!("{uuid}@1").into();
        assert!(serde_json::from_value::<Identifier>(wire).is_err());
        assert!(DocumentId::parse(&format!("{uuid}@1"), "document_id").is_err());
        assert!(Version::parse(&format!("{uuid}@1:AA==")).is_err());
        Ok(())
    }

    #[test]
    fn version_tokens_encode_the_thread_id() -> Result<()> {
        let primary = ThreadId::parse("10000000-0000-4000-8000-000000000001", "thread_id")?;
        let empty = "10000000-0000-4000-8000-000000000001:AA==";
        assert_eq!(
            Version::current(primary, &LoroDoc::new()).to_string(),
            empty
        );
        let token = "10000000-0000-4000-8000-000000000001:AQEA";
        let version = Version::parse(token)?;
        assert_eq!(version.thread_id(), primary);
        assert_eq!(version.to_string(), token);
        assert_eq!(serde_json::to_value(&version)?, token);
        assert!(Version::parse(&format!("{}:AA==", Uuid::nil())).is_err());
        assert!(Version::parse("10000000000040008000000000000001:AA==").is_err());
        Ok(())
    }

    #[test]
    fn ids_and_versions_retain_wire_identity() -> Result<()> {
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
        let version = Version::current(primary, &doc);
        let child = Version::current(fork, &doc);
        assert_eq!(child.frontiers(), version.frontiers());
        assert!(child.checked_frontiers(primary).is_err());
        let token = version.to_string();
        assert_eq!(serde_json::to_value(&version)?, token);
        assert_ne!(version, child);
        let parsed: Version = serde_json::from_value(serde_json::json!(token))?;
        assert_eq!(parsed, version);
        assert!(token.starts_with(&format!("{primary}:")));
        assert!(Version::parse_for_thread(&format!("{workspace}:AA=="), primary).is_err());
        assert!(parsed.into_checked_frontiers(fork).is_err());
        assert!(Version::parse(&format!("{primary}:!")).is_err());
        Ok(())
    }
}
