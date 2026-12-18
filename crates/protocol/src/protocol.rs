mod actor;
mod identity;
mod method;

mod permission;
pub use actor::{Actor, ActorKind};
use anyhow::Result;
pub use identity::*;
pub use method::Method;
pub use permission::{Grants, Permission, ToolPermissionMode, ToolPermissions};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::ops::Range;
use uuid::{Builder, Uuid};

pub fn parse_uuid(value: &str, field: &str) -> Result<Uuid> {
    let invalid = || anyhow::anyhow!("invalid_params: {field} must be a canonical UUID");
    let id = Uuid::parse_str(value).map_err(|_| invalid())?;
    if id.is_nil() || id.hyphenated().encode_lower(&mut Uuid::encode_buffer()) != value {
        return Err(invalid());
    }
    Ok(id)
}

/// Domain separation keeps deterministic UUIDs distinct across kinds of records.
pub fn stable_uuid(domain: &str, key: impl AsRef<[u8]>) -> Uuid {
    let digest = Sha256::new()
        .chain_update(domain)
        .chain_update([0])
        .chain_update(key)
        .finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    Builder::from_custom_bytes(bytes).into_uuid()
}

pub const WORKSPACE_SCHEMA: &str = "6";
pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_BUFFER_BYTES: usize = 1024 * 1024;

mod snapshot;
pub use snapshot::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    pub title: String,
    pub root: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub session_id: SessionId,
    pub snapshot_id: SnapshotId,
    pub prompt: String,
    pub agent_id: String,
    #[serde(flatten, with = "run_actor")]
    pub actor: Option<Actor>,
    pub status: String,
    pub generation: String,
    pub answer: Option<String>,
}

impl Run {
    /// Missing historical attribution and human identities cannot authorize agent tools.
    pub fn agent(&self) -> Result<&Actor> {
        self.actor
            .as_ref()
            .filter(|actor| matches!(actor.kind, ActorKind::Agent { .. }))
            .ok_or_else(|| anyhow::anyhow!("permission_denied: missing agent identity"))
    }
}

// Keep the v1 access projection at the wire boundary. A second role is never authoritative.
mod run_actor {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        actor: &Option<Actor>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut fields = serializer.serialize_map(None)?;
        if let Some(actor) = actor {
            fields.serialize_entry("actor", actor)?;
            fields.serialize_entry("access", &actor.access_metadata())?;
        }
        fields.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Actor>, D::Error> {
        #[derive(Deserialize)]
        struct Fields {
            actor: Option<Actor>,
        }
        Ok(Fields::deserialize(deserializer)?.actor)
    }
}

#[derive(Debug, Serialize)]
pub struct Proposal {
    pub id: String,
    pub session_id: SessionId,
    pub run_id: String,
    pub run_generation: String,
    /// Exact capture against which the edit was proposed.
    pub base: Snapshot,
    /// Complete replacement using the base capture's line representation.
    pub replacement_lines: Vec<String>,
    pub reason: String,
    pub status: String,
    pub apply_token: Option<String>,
}

impl Proposal {
    /// Reconstructs the proposed LF text using the base capture's final newline flag.
    pub fn replacement_text(&self) -> String {
        let mut text = self.replacement_lines.join("\n");
        if self.base.endofline() {
            text.push('\n');
        }
        text
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub sequence: String,
    pub id: String,
    pub session_id: SessionId,
    pub run_id: Option<String>,
    pub kind: String,
    pub payload: Value,
    pub created_at: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartParams {
    pub acp_prompt_key: Option<String>,
    pub selection: Option<RunSelection>,
    pub session_id: SessionId,
    pub snapshot_id: SnapshotId,
    pub prompt: String,
    #[serde(default)]
    pub agent_id: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunSelection {
    pub document_id: String,
    pub version: String,
    #[serde(flatten)]
    pub range: Range<usize>,
}

#[derive(Debug, Deserialize)]
pub struct Request {
    pub v: u32,
    pub id: String,
    pub method: Method,
    #[serde(default)]
    pub params: Value,
}

pub fn response(id: &str, result: impl Serialize) -> Value {
    serde_json::json!({"v": PROTOCOL_VERSION, "id": id, "result": result})
}

pub fn error(id: &str, code: &str, message: &str) -> Value {
    serde_json::json!({"v": PROTOCOL_VERSION, "id": id, "error": {"code": code, "message": message}})
}

pub fn notification(event: &str, data: impl Serialize) -> Value {
    serde_json::json!({"v": PROTOCOL_VERSION, "event": event, "data": data})
}
