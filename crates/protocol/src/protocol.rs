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

pub fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    let field = value[key]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("invalid_params: {key} is required"))?;
    anyhow::ensure!(
        !field.trim().is_empty() && field.len() <= 1024 && !field.contains('\0'),
        "invalid_params: {key} must contain 1..1024 bytes without NUL"
    );
    Ok(field)
}

/// Keep the shared cursor contiguous across a cutover without disclosing old
/// execution IDs. Changing the persisted sequence would invalidate offline journals.
pub fn project_workspace_changes(page: &mut Value) {
    if let Some(events) = page["events"].as_array_mut() {
        for event in events {
            if matches!(
                event["method"].as_str(),
                Some(
                    "task.created"
                        | "task.updated"
                        | "permission.granted"
                        | "permission.revoked"
                        | "proposal.prepared"
                        | "proposal.committed"
                )
            ) {
                *event = serde_json::json!({
                    "method":"workspace.checkpoint", "sequence":event["sequence"], "frontiers":event["frontiers"]
                });
            }
        }
    }
}

pub const WORKSPACE_SCHEMA: &str = "12";
pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_BUFFER_BYTES: usize = 1024 * 1024;

mod snapshot;
pub use snapshot::*;

mod lifecycle;
pub use lifecycle::{Event, Proposal, Run, RunSelection, Session};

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
