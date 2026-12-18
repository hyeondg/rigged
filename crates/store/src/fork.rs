use anyhow::{Context, Result};
use protocol::{ThreadId, Version};
use rusqlite::{Transaction, params};
use serde_json::Value;

use super::now;

/// The immutable checkpoint prepared by the workspace.
/// A dependent run and its fork must either both commit or both roll back.
pub struct StagedFork {
    receipt: Value,
    snapshot: Vec<u8>,
}

impl StagedFork {
    pub fn new(receipt: Value, snapshot: Vec<u8>) -> Self {
        Self { receipt, snapshot }
    }

    pub fn receipt(&self) -> &Value {
        &self.receipt
    }

    pub fn into_receipt(self) -> Value {
        self.receipt
    }

    pub fn persist(&self, tx: &Transaction<'_>, operation: &str, fingerprint: &str) -> Result<()> {
        let id = self.receipt["thread_id"]
            .as_str()
            .context("missing fork thread_id")?;
        let parent = self.receipt["parent"]["thread_id"]
            .as_str()
            .context("missing parent thread_id")?;
        let parent_delta = match self.receipt["parent"].get("delta_id") {
            Some(Value::Null) => None,
            Some(Value::String(id)) => Some(id),
            _ => anyhow::bail!("missing parent Delta"),
        };
        let origin = self.receipt["version"]
            .as_str()
            .context("missing fork version")?;
        Version::parse_for_thread(origin, ThreadId::parse(id, "thread_id")?)?;
        let workspace = self.receipt["workspace_id"]
            .as_str()
            .context("missing fork workspace_id")?;
        tx.execute(
            "INSERT INTO thread_forks(thread_id,workspace_id,parent_id,parent_delta_id,origin,op_id,fingerprint,receipt)
             VALUES(?,?,?,?,?,?,?,?)",
            params![id,workspace,parent,parent_delta,origin,operation,fingerprint,serde_json::to_string(&self.receipt)?])?;
        tx.execute(
            "INSERT INTO thread_heads VALUES(?,?,?)",
            params![id, origin, self.snapshot],
        )?;
        let created_at = now();
        tx.execute(
            "INSERT INTO workspace_views VALUES(?,?)",
            params![origin, created_at],
        )?;
        let kind = if operation.starts_with("subagent-fork:") {
            "subagent"
        } else if operation.starts_with("scheduled:") {
            "scheduled"
        } else {
            "fork"
        };
        tx.execute(
            "INSERT INTO thread_metadata(branch_id,kind,version,created_at,updated_at)
             VALUES(?1,?2,?3,?4,?4)",
            params![id, kind, origin, created_at],
        )?;
        Ok(())
    }
}
