use anyhow::{Context, Result};
use rusqlite::{Transaction, params};
use serde_json::Value;

use super::now;

/// The immutable checkpoint and history boundary prepared by the workspace.
/// A dependent run and its fork must either both commit or both roll back.
pub struct StagedFork {
    receipt: Value,
    inherited: i64,
    snapshot: Vec<u8>,
}

impl StagedFork {
    pub fn new(receipt: Value, inherited: i64, snapshot: Vec<u8>) -> Self {
        Self {
            receipt,
            inherited,
            snapshot,
        }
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
        let base = self.receipt["parent"]["version"]
            .as_str()
            .context("missing parent version")?;
        let initial = self.receipt["version"]
            .as_str()
            .context("missing fork version")?;
        let workspace = self.receipt["workspace_id"]
            .as_str()
            .context("missing fork workspace_id")?;
        tx.execute(
            "INSERT INTO thread_forks(thread_id,workspace_id,parent_id,parent_version,initial_version,op_id,fingerprint,receipt)
             VALUES(?,?,?,?,?,?,?,?)",
            params![id,workspace,parent,base,initial,operation,fingerprint,serde_json::to_string(&self.receipt)?])?;
        tx.execute(
            "INSERT INTO thread_heads VALUES(?,?,?)",
            params![id, initial, self.snapshot],
        )?;
        let created_at = now();
        tx.execute(
            "INSERT INTO workspace_views VALUES(?,?)",
            params![initial, created_at],
        )?;
        let kind = if operation.starts_with("subagent-fork:") {
            "subagent"
        } else if operation.starts_with("scheduled:") {
            "scheduled"
        } else {
            "fork"
        };
        tx.execute(
            "INSERT INTO thread_metadata(branch_id,parent_id,kind,version,created_at,updated_at,inherited_through)
             VALUES(?1,?2,?3,?4,?5,?5,?6)",
            params![id, parent, kind, initial, created_at, self.inherited],
        )?;
        tx.execute(
            "INSERT INTO thread_history_entries SELECT ?,sequence,delta_id FROM thread_history_entries
            WHERE thread_id=? AND sequence<=? ORDER BY sequence",
            params![id, parent, self.inherited],
        )?;
        Ok(())
    }
}
