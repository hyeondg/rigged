use serde::{Deserialize, Serialize};
use serde_json::Value;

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
    pub provider: String,
    pub model: String,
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
pub struct StartParams {
    pub selection: Option<RunSelection>,
    pub session_id: String,
    pub snapshot_id: String,
    pub prompt: String,
    #[serde(default = "default_provider")]
    pub provider: String,
    #[serde(default = "default_model")]
    pub model: String,
    pub mock_replacement_lines: Option<Vec<String>>,
    #[serde(default)]
    pub mock_delay_ms: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunSelection {
    pub document_id: String,
    pub version: String,
    pub start: usize,
    pub end: usize,
}

fn default_provider() -> String {
    "openai".into()
}
fn default_model() -> String {
    "gpt-4.1-mini".into()
}

#[derive(Debug, Deserialize)]
pub struct Request {
    pub v: u32,
    pub id: String,
    pub method: String,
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
