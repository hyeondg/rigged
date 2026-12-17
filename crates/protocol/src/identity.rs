use std::fmt;

use crate::parse_uuid;
use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use loro::{Frontiers, LoroDoc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

macro_rules! identifier {
    ($($(#[$attr:meta])* $name:ident),+ $(,)?) => {$(
        $(#[$attr])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "Uuid")]
        pub struct $name(Uuid);

        impl $name {
            pub fn parse(value: &str, field: &str) -> Result<Self> {
                parse_uuid(value, field).map(Self)
            }

            pub fn into_uuid(self) -> Uuid {
                self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = anyhow::Error;
            fn try_from(value: String) -> Result<Self> { Self::parse(&value,stringify!($name)) }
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
    /// UUID namespace for version tokens and deterministic Delta IDs.
    ///
    /// The primary thread uses its [`WorkspaceId`] for compatibility with pre-fork
    /// history. A child uses its own [`ThreadId`]. The UUID carries no role tag,
    /// so select the expected scope from the owning thread independently.
    VersionScope
);

impl From<WorkspaceId> for VersionScope {
    fn from(id: WorkspaceId) -> Self {
        Self(id.0)
    }
}

impl From<ThreadId> for VersionScope {
    fn from(id: ThreadId) -> Self {
        Self(id.0)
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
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
        let scope = VersionScope::parse(scope, "version scope")?;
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
    pub fn current(scope: impl Into<VersionScope>, doc: &LoroDoc) -> Self {
        Self {
            scope: scope.into(),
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

    /// Consumes the token and returns its frontiers for the expected namespace.
    /// The caller must still check history availability and fork ancestry.
    ///
    /// # Errors
    ///
    /// Rejects a scope mismatch, including between siblings in the same workspace.
    pub fn checked(self, expected: impl Into<VersionScope>) -> Result<Frontiers> {
        ensure!(
            self.scope == expected.into(),
            "invalid_params: version belongs to another workspace"
        );
        Ok(self.frontiers)
    }
}

impl TryFrom<String> for Version {
    type Error = anyhow::Error;
    fn try_from(value: String) -> Result<Self> {
        Self::parse(&value)
    }
}

impl From<Version> for String {
    fn from(version: Version) -> Self {
        version.to_string()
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

/// A thread routing key paired with a pinned checkout for fork links and memory queries.
/// Deserialization validates each field separately. The workspace checks the pair
/// against the selected thread when opening the checkout.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ThreadVersion {
    /// Selects the thread whose history contains the checkout.
    pub thread_id: ThreadId,
    /// Identifies the checkout in that thread's version namespace.
    pub version: Version,
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let version = Version::current(workspace, &doc);
        let child = Version::current(thread, &doc);
        assert_eq!(child.frontiers(), version.frontiers());
        assert!(child.checked(workspace).is_err());
        let token = version.to_string();
        let parsed: Version = serde_json::from_value(serde_json::json!(token))?;
        assert_eq!(parsed, version);
        assert!(token.starts_with(&format!("{workspace}:")));
        assert!(parsed.checked(thread).is_err());
        assert!(Version::parse(&format!("{scope}:!")).is_err());
        Ok(())
    }
}
