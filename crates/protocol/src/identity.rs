#![allow(
    clippy::disallowed_types,
    reason = "This module owns the UUID representation for registered identifiers."
)]

use std::fmt;

use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
pub use loro::Frontiers;
use serde::{Deserialize, Serialize, Serializer};
use sha2::{Digest, Sha256};
use uuid::{Builder, Uuid};

fn parse_uuid(value: &str, field: &str) -> Result<Uuid> {
    let invalid = || anyhow::anyhow!("invalid_params: {field} must be a canonical UUID");
    let id = Uuid::parse_str(value).map_err(|_| invalid())?;
    if id.is_nil() || id.hyphenated().encode_lower(&mut Uuid::encode_buffer()) != value {
        return Err(invalid());
    }
    Ok(id)
}

/// Domain separation keeps deterministic UUIDs distinct across kinds of records.
fn stable_uuid(domain: &str, key: impl AsRef<[u8]>) -> Uuid {
    let digest = Sha256::new()
        .chain_update(domain)
        .chain_update([0])
        .chain_update(key)
        .finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    Builder::from_custom_bytes(bytes).into_uuid()
}

/// Validate a wire field whose semantic type is selected dynamically.
pub fn validate_uuid(value: &str, field: &str) -> Result<()> {
    parse_uuid(value, field).map(drop)
}

mod sealed {
    pub trait Registered {}
}

/// Only types declared in this module can identify an entity.
pub trait EntityId: sealed::Registered + Copy + Ord + fmt::Display {
    type Version: Clone + fmt::Debug + Eq + Serialize + serde::de::DeserializeOwned;
    fn parse(value: &str, field: &str) -> Result<Self>;
}

macro_rules! identifier {
    (@version) => { Version };
    (@version $version:ty) => { $version };
    ($($name:ident $(=> $version:ty)?),+ $(,)?) => {$(
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String")]
        pub struct $name(Uuid);

        impl $name {
            pub fn parse(value: &str, field: &str) -> Result<Self> {
                parse_uuid(value, field).map(Self)
            }

            pub fn random() -> Self {
                Self(Uuid::new_v4())
            }

            pub fn derive(domain: &str, key: impl AsRef<[u8]>) -> Self {
                Self(stable_uuid(domain, key))
            }
        }

        impl sealed::Registered for $name {}
        impl EntityId for $name {
            type Version = identifier!(@version $($version)?);
            fn parse(value: &str, field: &str) -> Result<Self> {
                Self::parse(value, field)
            }
        }

        impl TryFrom<String> for $name {
            type Error = anyhow::Error;
            fn try_from(value: String) -> Result<Self> { Self::parse(&value, stringify!($name)) }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(formatter)
            }
        }
    )+

    #[cfg(test)]
    const REGISTERED_IDS: &[&str] = &[$(stringify!($name)),+];

    #[test]
    fn registered_ids_use_canonical_strings() -> Result<()> {
        $(
            let id = $name::random();
            let text = id.to_string();
            assert_eq!($name::parse(&text, "id")?, id);
            assert_eq!(serde_json::to_value(id)?, text);
            assert_eq!(serde_json::from_value::<$name>(serde_json::json!(text))?, id);
            assert!($name::parse("00000000-0000-0000-0000-000000000000", "id").is_err());
            assert!($name::parse("ABCDEF01-0000-4000-8000-000000000001", "id").is_err());
        )+
        Ok(())
    }
    };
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
    Publication => PublishedVersion,
    RunId,
    TaskId,
    ClientId,
    ClaimId,
    ReplyId,
    ContextId,
    OperationId,
    ReplicaId,
    RootId,
    ReviewSourceId,
    ReviewCandidateId,
    ReadReceiptId,
    ReviewGrant,
    IntegrationCandidateId,
    VerificationId,
    ProposalId,
    EventId,
    InvocationReceiptId,
    ApplyToken,
    OfferId,
    ResponsibilityId,
    OccurrenceId,
    StreamId,
    ConnectionId,
    ServerGenerationId,
    RigSessionId,
    MessageId,
    ToolCallId,
    SemanticFileId,
);

/// A scoped Loro checkout, including detached states with no publication.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Version {
    pub thread_id: ThreadId,
    #[serde(with = "frontiers")]
    pub frontiers: Frontiers,
}

impl Version {
    pub fn new(thread_id: ThreadId, frontiers: Frontiers) -> Self {
        Self {
            thread_id,
            frontiers,
        }
    }
}

/// Only publication identifiers carry a local log position. Decoding a pin
/// does not establish membership in a Thread's admitted history.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishedVersion {
    #[serde(flatten)]
    pub checkout: Version,
    pub revision: u64,
}

/// An entity observed at a particular checkout. Keep the stable UUID alone
/// for routing and storage. The owning thread checks the thread ID and
/// history when resolving the version.
///
/// ```compile_fail
/// use protocol::Identifier;
/// fn unregistered(_: Identifier<String>) {}
/// ```
///
/// ```compile_fail
/// use protocol::{ReviewCandidateId, IntegrationCandidateId};
/// let _: ReviewCandidateId = IntegrationCandidateId::random();
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identifier<Id: EntityId> {
    pub uuid: Id,
    pub version: Id::Version,
}

impl Identifier<Publication> {
    /// The immutable checkout determines the UUID. Its local ordinal is
    /// checked independently against the owning Thread's publication log.
    pub fn publication(checkout: Version, revision: u64) -> Self {
        let key = format!(
            "{}/{}",
            checkout.thread_id,
            encode_frontiers(&checkout.frontiers)
        );
        Self {
            uuid: Publication::derive("publication", key),
            version: PublishedVersion { checkout, revision },
        }
    }

    pub fn thread_id(&self) -> ThreadId {
        self.version.checkout.thread_id
    }

    pub fn frontiers(&self) -> &Frontiers {
        &self.version.checkout.frontiers
    }

    pub fn revision(&self) -> u64 {
        self.version.revision
    }
}

impl WorkspaceId {
    pub fn primary_thread_id(self) -> ThreadId {
        ThreadId::derive("thread", self.to_string())
    }

    pub fn root_id(self) -> RootId {
        RootId::derive("root", self.0.as_bytes())
    }
}

impl DocumentId {
    pub fn buffer_number(self) -> u64 {
        self.0.as_u64_pair().1.max(1)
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
    fn readme_lists_every_registered_id_once() {
        let documented: Vec<_> = include_str!("../README.md")
            .lines()
            .skip_while(|line| *line != "## Identifier registry")
            .skip(1)
            .take_while(|line| !line.starts_with("## "))
            .filter_map(|line| {
                line.strip_prefix("| `")?
                    .split_once("` |")
                    .map(|(name, _)| name)
            })
            .collect();
        assert_eq!(documented, REGISTERED_IDS);
    }

    #[test]
    fn a_pin_changes_without_rekeying_the_entity() -> Result<()> {
        let doc = LoroDoc::new();
        let thread_id = ThreadId::random();
        let uuid = DocumentId::random();
        let before = Identifier {
            uuid,
            version: Version::new(thread_id, doc.state_frontiers()),
        };
        doc.get_text("text").insert(0, "abc")?;
        let after = Identifier {
            uuid,
            version: Version::new(thread_id, doc.state_frontiers()),
        };
        assert_ne!(before, after);
        assert_eq!(before.uuid, after.uuid);
        let mut wire = serde_json::to_value(&after)?;
        assert_eq!(wire["uuid"], uuid.to_string());
        assert_eq!(
            wire["version"]["frontiers"],
            encode_frontiers(&after.version.frontiers)
        );
        assert_eq!(
            serde_json::from_value::<Identifier<DocumentId>>(wire.clone())?,
            after
        );
        wire["uuid"] = format!("{uuid}@1").into();
        assert!(serde_json::from_value::<Identifier<DocumentId>>(wire).is_err());
        assert!(DocumentId::parse(&format!("{uuid}@1"), "document_id").is_err());
        assert!(decode_frontiers(&format!("{uuid}@1:AA==")).is_err());
        Ok(())
    }

    #[test]
    fn publication_pins_require_a_scoped_version_and_revision() -> Result<()> {
        let thread = ThreadId::random();
        let checkout = Version::new(thread, Frontiers::new());
        let origin = Identifier::publication(checkout.clone(), 0);
        let wire = serde_json::to_value(&origin)?;
        assert_eq!(
            wire,
            serde_json::json!({"uuid":origin.uuid, "version":{"thread_id":thread, "frontiers":"AA==", "revision":0}})
        );
        assert_eq!(
            serde_json::from_value::<Identifier<Publication>>(wire.clone())?,
            origin
        );
        assert_ne!(
            origin.uuid,
            Identifier::publication(Version::new(ThreadId::random(), Frontiers::new()), 0).uuid
        );
        for key in ["thread_id", "frontiers", "revision"] {
            let mut damaged = wire.clone();
            damaged["version"]
                .as_object_mut()
                .context("missing version")?
                .remove(key);
            assert!(serde_json::from_value::<Identifier<Publication>>(damaged).is_err());
        }
        assert!(serde_json::from_value::<Identifier<DocumentId>>(wire).is_err());
        assert!(
            serde_json::from_value::<Identifier<DocumentId>>(serde_json::json!({
                "uuid":DocumentId::random(),"thread_id":thread,"frontiers":"AA=="
            }))
            .is_err()
        );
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
        let id = DocumentId::random();
        let uuid = id.0;
        assert_eq!(serde_json::to_value(id)?, serde_json::to_value(uuid)?);
        assert!(
            serde_json::from_value::<DocumentId>(serde_json::json!(uuid.simple().to_string()))
                .is_err()
        );
        assert!(serde_json::from_value::<ThreadId>(serde_json::json!(Uuid::nil())).is_err());
        let doc = LoroDoc::new();
        doc.get_text("test").insert(0, "ok")?;
        let workspace = WorkspaceId::random();
        let primary = workspace.primary_thread_id();
        let fork = ThreadId::random();
        let pin = Identifier {
            uuid: id,
            version: Version::new(primary, doc.state_frontiers()),
        };
        let other = Identifier {
            version: Version::new(fork, doc.state_frontiers()),
            ..pin.clone()
        };
        assert_eq!(pin.version.frontiers, other.version.frontiers);
        assert_ne!(pin, other);
        Ok(())
    }
}
