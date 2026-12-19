use anyhow::{Context, Result};
use protocol::{Identifier, Publication, ThreadId, Version};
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
        let parent: Identifier<Publication> =
            serde_json::from_value(self.receipt["parent"].clone())?;
        let parent_id = parent.thread_id().to_string();
        let matches: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM thread_publications
             WHERE thread_id=? AND revision=? AND publication_id=? AND frontiers=?)",
            params![
                parent_id,
                i64::try_from(parent.revision())?,
                parent.uuid.to_string(),
                protocol::encode_frontiers(parent.frontiers())
            ],
            |row| row.get(0),
        )?;
        anyhow::ensure!(matches, "storage: fork parent is not a publication");
        let origin = self.receipt["frontiers"]
            .as_str()
            .context("missing fork frontiers")?;
        let child = Identifier::publication(
            Version::new(
                ThreadId::parse(id, "thread_id")?,
                protocol::decode_frontiers(origin)?,
            ),
            0,
        );
        anyhow::ensure!(
            self.receipt["origin"] == serde_json::to_value(&child)?,
            "storage: inconsistent child origin"
        );
        insert_publication(tx, &child)?;
        let workspace = self.receipt["workspace_id"]
            .as_str()
            .context("missing fork workspace_id")?;
        tx.execute(
            "INSERT INTO thread_forks(thread_id,workspace_id,parent_id,parent_publication_id,origin,op_id,fingerprint,receipt)
             VALUES(?,?,?,?,?,?,?,?)",
            params![id,workspace,parent_id,parent.uuid.to_string(),origin,operation,fingerprint,serde_json::to_string(&self.receipt)?])?;
        tx.execute(
            "INSERT INTO thread_heads VALUES(?,?,?)",
            params![id, origin, self.snapshot],
        )?;
        let created_at = now();
        tx.execute(
            "INSERT INTO workspace_views VALUES(?,?,?)",
            params![id, origin, created_at],
        )?;
        let kind = if operation.starts_with("subagent-fork:") {
            "subagent"
        } else if operation.starts_with("scheduled:") {
            "scheduled"
        } else {
            "fork"
        };
        tx.execute(
            "INSERT INTO thread_metadata(branch_id,kind,frontiers,created_at,updated_at)
             VALUES(?1,?2,?3,?4,?4)",
            params![id, kind, origin, created_at],
        )?;
        Ok(())
    }
}

/// Inserted in the same transaction as the origin or Delta that establishes it.
pub fn insert_publication(tx: &Transaction<'_>, pin: &Identifier<Publication>) -> Result<()> {
    tx.execute(
        "INSERT INTO thread_publications(thread_id,revision,publication_id,frontiers) VALUES (?,?,?,?)",
        params![pin.thread_id().to_string(),i64::try_from(pin.revision())?,pin.uuid.to_string(),protocol::encode_frontiers(pin.frontiers())],
    )?;
    Ok(())
}
