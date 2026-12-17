use std::fmt;

use crate::parse_uuid;
use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use loro::{Frontiers, LoroDoc};
use serde::{Deserialize, Serialize};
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
    TurnId,
    TaskId,
    ClientId,
    ClaimId,
    ReplyId,
    ContextId,
    OperationId,
    ReplicaId,
    RootId,
    VersionScope
);

// The primary thread uses the workspace namespace. A fork uses its own thread ID.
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Version {
    scope: VersionScope,
    frontiers: Frontiers,
}

impl Version {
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

    pub fn current(scope: impl Into<VersionScope>, doc: &LoroDoc) -> Self {
        Self {
            scope: scope.into(),
            frontiers: doc.state_frontiers(),
        }
    }

    pub fn scope(&self) -> VersionScope {
        self.scope
    }

    pub fn frontiers(&self) -> &Frontiers {
        &self.frontiers
    }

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

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ThreadVersion {
    pub thread_id: ThreadId,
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
