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
/// for routing and storage. The owning thread checks scope and history when
/// resolving the version, including the distinct primary routing namespace.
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

/// UUID namespace for version tokens and deterministic Delta IDs.
///
/// Select the expected scope from the owning thread. The serialized UUID
/// contains no role tag and cannot establish ancestry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct VersionScope(Uuid);

impl VersionScope {
    /// Keeps the workspace namespace used by pre-fork history.
    pub fn primary(workspace: WorkspaceId) -> Self {
        Self(workspace.0)
    }

    /// Uses the child's routing ID as its version namespace.
    pub fn fork(thread: ThreadId) -> Self {
        Self(thread.0)
    }
}

impl fmt::Display for VersionScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl ActorId {
    pub fn random() -> Self {
        Self(Uuid::new_v4())
    }
}

/// A Loro checkout identified by its namespace and causal frontiers.
/// Display and Serde use the same opaque `<scope UUID>:<base64 frontiers>` token.
/// Equality includes both fields. Use the owning history for causal ordering.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Version {
    scope: VersionScope,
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
        let (scope, encoded) = token
            .split_once(':')
            .context("invalid_params: invalid version token")?;
        let scope = VersionScope(parse_uuid(scope, "version scope")?);
        let frontiers = Frontiers::decode(
            &BASE64
                .decode(encoded)
                .context("invalid_params: invalid version encoding")?,
        )
        .context("invalid_params: invalid version frontiers")?;
        Ok(Self { scope, frontiers })
    }

    /// Captures the current checkout, which may be detached from the latest state.
    /// The caller supplies the namespace of the thread that owns `doc`.
    pub fn current(scope: VersionScope, doc: &LoroDoc) -> Self {
        Self {
            scope,
            frontiers: doc.state_frontiers(),
        }
    }

    /// Returns the token namespace, which differs from the primary thread's routing ID.
    pub fn scope(&self) -> VersionScope {
        self.scope
    }

    /// Borrows the causal position without checking its namespace. Inherited anchors
    /// retain their original namespace. Validate their origin against the lineage first.
    pub fn frontiers(&self) -> &Frontiers {
        &self.frontiers
    }

    /// Borrows the position after checking its namespace.
    /// The caller must still check history availability and fork ancestry.
    ///
    /// # Errors
    ///
    /// Rejects a scope mismatch, including between siblings in the same workspace.
    pub fn checked_frontiers(&self, expected: VersionScope) -> Result<&Frontiers> {
        ensure!(
            self.scope == expected,
            "invalid_params: version belongs to another workspace or thread"
        );
        Ok(&self.frontiers)
    }

    /// Consumes the token and returns its frontiers for the expected namespace.
    /// The caller must still check history availability and fork ancestry.
    ///
    /// # Errors
    ///
    /// Rejects a scope mismatch, including between siblings in the same workspace.
    pub fn into_checked_frontiers(self, expected: VersionScope) -> Result<Frontiers> {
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
            self.scope,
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
        let scope = VersionScope::primary(WorkspaceId::from(Uuid::new_v4()));
        let uuid = DocumentId::from(Uuid::new_v4());
        let before = Identifier {
            uuid,
            version: Version::current(scope, &doc),
        };
        doc.get_text("text").insert(0, "abc")?;
        let after = Identifier {
            uuid,
            version: Version::current(scope, &doc),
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
    fn existing_version_tokens_round_trip_verbatim() -> Result<()> {
        let workspace = WorkspaceId::parse("10000000-0000-4000-8000-000000000001", "workspace_id")?;
        let primary = VersionScope::primary(workspace);
        let empty = "10000000-0000-4000-8000-000000000001:AA==";
        assert_eq!(
            Version::current(primary, &LoroDoc::new()).to_string(),
            empty
        );
        let token = "10000000-0000-4000-8000-000000000001:AQEA";
        let version = Version::parse(token)?;
        assert_eq!(version.scope(), primary);
        assert_eq!(version.to_string(), token);
        assert_eq!(serde_json::to_value(&version)?, token);
        assert!(Version::parse(&format!("{}:AA==", Uuid::nil())).is_err());
        assert!(Version::parse("10000000000040008000000000000001:AA==").is_err());
        Ok(())
    }

    #[test]
    fn ids_and_versions_retain_wire_identity() -> Result<()> {
        let scope = Uuid::new_v4();
        let id = DocumentId::from(scope);
        assert_eq!(serde_json::to_value(id)?, serde_json::to_value(scope)?);
        assert!(
            serde_json::from_value::<DocumentId>(serde_json::json!(scope.simple().to_string()))
                .is_err()
        );
        assert!(serde_json::from_value::<ThreadId>(serde_json::json!(Uuid::nil())).is_err());
        let doc = LoroDoc::new();
        doc.get_text("test").insert(0, "ok")?;
        let workspace = WorkspaceId::from(scope);
        let thread = ThreadId::from(Uuid::new_v4());
        let primary = VersionScope::primary(workspace);
        let fork = VersionScope::fork(thread);
        let version = Version::current(primary, &doc);
        let child = Version::current(fork, &doc);
        assert_eq!(child.frontiers(), version.frontiers());
        assert!(child.checked_frontiers(primary).is_err());
        let token = version.to_string();
        assert_eq!(serde_json::to_value(&version)?, token);
        assert_eq!(serde_json::to_value(primary)?, workspace.to_string());
        assert_eq!(serde_json::to_value(fork)?, thread.to_string());
        let parsed: Version = serde_json::from_value(serde_json::json!(token))?;
        assert_eq!(parsed, version);
        assert!(token.starts_with(&format!("{workspace}:")));
        assert!(parsed.into_checked_frontiers(fork).is_err());
        assert!(Version::parse(&format!("{scope}:!")).is_err());
        Ok(())
    }
}
