mod actor;
mod identity;
mod method;

mod permission;
pub use actor::{Actor, ActorKind};
pub use identity::*;
pub use method::Method;
pub use permission::{Access, Grants, Permission};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::ops::Range;
use uuid::{Builder, Uuid};

pub fn parse_uuid(value: &str, field: &str) -> anyhow::Result<Uuid> {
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

pub const WORKSPACE_SCHEMA: &str = "5";
pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_BUFFER_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BufferLease {
    pub editor_id: String,
    pub bufnr: u64,
    pub generation: String,
    pub changedtick: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Snapshot {
    pub id: String,
    pub session_id: String,
    pub path: String,
    pub lines: Vec<String>,
    pub content_hash: String,
    pub endofline: bool,
    pub fileformat: String,
    pub lease: BufferLease,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub title: String,
    pub root: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub session_id: String,
    pub snapshot_id: String,
    pub prompt: String,
    pub agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<Actor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<Access>,
    pub status: String,
    pub generation: String,
    pub answer: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Proposal {
    pub id: String,
    pub session_id: String,
    pub run_id: String,
    pub run_generation: String,
    pub base: Snapshot,
    pub replacement_lines: Vec<String>,
    pub reason: String,
    pub status: String,
    pub apply_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub sequence: String,
    pub id: String,
    pub session_id: String,
    pub run_id: Option<String>,
    pub kind: String,
    pub payload: Value,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureParams {
    pub session_id: String,
    pub path: String,
    pub lines: Vec<String>,
    pub endofline: bool,
    pub fileformat: String,
    pub lease: BufferLease,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartParams {
    pub selection: Option<RunSelection>,
    pub session_id: String,
    pub snapshot_id: String,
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
