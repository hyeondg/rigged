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

/// Preconditions for applying a proposal to a live editor buffer.
/// Workspace captures supply a synthetic lease and use document version checks for approval.
#[derive(Debug, Serialize, Deserialize)]
pub struct BufferLease {
    /// Editor instance that owns the attachment.
    pub editor_id: String,
    /// Positive buffer number local to that instance.
    pub bufnr: u64,
    /// Decimal attachment epoch, changed on reattachment.
    pub generation: String,
    /// Decimal editor change counter at capture time.
    pub changedtick: String,
}

/// Persisted input to a run and the preimage of any resulting proposal.
/// The store validates [`CaptureParams`] and assigns the capture ID and digest.
/// A workspace document and version, when known, are stored separately.
#[derive(Debug, Serialize, Deserialize)]
pub struct Snapshot {
    /// Unique capture ID, even when two captures share the same blob.
    pub id: String,
    /// Session allowed to start runs from this capture.
    pub session_id: String,
    /// Clean, forward-slash path relative to the service root at capture time.
    pub path: String,
    /// Nonempty sequence of UTF-8 lines without LF or NUL.
    pub lines: Vec<String>,
    /// Lowercase SHA-256 of `lines.join("\n")` before applying [`Self::endofline`].
    pub content_hash: String,
    /// Append one LF after joining lines. Workspace captures already encode
    /// any final LF as a trailing empty line and set this flag to false.
    pub endofline: bool,
    /// Editor line-ending convention (`unix` or `dos`). Workspace captures use `unix`.
    pub fileformat: String,
    /// Buffer freshness checks for editor-side application.
    pub lease: BufferLease,
}

impl Snapshot {
    /// Reconstructs the captured text with LF separators, including the final LF if present.
    pub fn text(&self) -> String {
        self.render_lines(&self.lines)
    }

    fn render_lines(&self, lines: &[String]) -> String {
        let mut text = lines.join("\n");
        if self.endofline {
            text.push('\n');
        }
        text
    }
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

#[derive(Debug, Serialize, Deserialize)]
pub struct Proposal {
    pub id: String,
    pub session_id: String,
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
        self.base.render_lines(&self.replacement_lines)
    }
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

/// Unvalidated input to `buffer.capture`. See [`Snapshot`] for field semantics.
/// The store computes the content hash and assigns a fresh capture ID.
#[derive(Debug, Serialize, Deserialize)]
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
