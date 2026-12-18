//! Local execution authority is deliberately separate from replicated comments.
//! Importing a task record cannot obtain a grant or start another agent run.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Assignment {
    pub id: String,
    pub op_id: String,
    pub annotation_id: String,
    pub agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<protocol::Actor>,
    pub executor_replica: String,
    pub document_id: String,
    pub base_version: String,
    pub instruction: String,
    pub mode: String,
    pub grant_id: Option<String>,
    pub status: String,
    pub run_id: Option<String>,
    pub detail: Option<String>,
}

/// Local edit permissions and durable application intents have no job lifecycle.
pub struct Effects<'a> {
    connection: &'a Connection,
}

impl Effects<'_> {
    pub fn grant(&self, value: &Value) -> Result<Value> {
        let op = string(value, "op_id")?;
        let document = string(value, "document_id")?;
        let agent = string(value, "agent_id")?;
        let ttl = value["ttl_seconds"].as_u64().unwrap_or(3600);
        ensure!(
            (1..=86_400).contains(&ttl),
            "invalid_params: direct-edit grant TTL must be 1..86400 seconds"
        );
        let fingerprint =
            fingerprint(&json!({"document_id":document,"agent_id":agent,"ttl_seconds":ttl}))?;
        let saved: Option<(String, String, i64, bool)> = self
            .connection
            .query_row(
                "SELECT id,fingerprint,expires,revoked FROM execution_grants WHERE op_id=?",
                [op],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        if let Some((id, previous, expires, revoked)) = saved {
            ensure!(
                previous == fingerprint,
                "operation_reused: grant op_id already has different parameters"
            );
            return Ok(
                json!({"id":id,"document_id":document,"agent_id":agent,"mode":"direct","expires_unix_seconds":expires,"revoked":revoked}),
            );
        }
        let id = Uuid::new_v4().to_string();
        let expires = now() + ttl as i64;
        self.connection.execute(
            "INSERT INTO execution_grants (id,op_id,fingerprint,document_id,agent_id,expires) VALUES (?,?,?,?,?,?)",
            params![id, op, fingerprint, document, agent, expires],
        )?;
        Ok(
            json!({"id":id,"document_id":document,"agent_id":agent,"mode":"direct","expires_unix_seconds":expires,"revoked":false}),
        )
    }

    pub fn revoke(&self, id: &str) -> Result<Value> {
        ensure!(
            self.connection
                .execute("UPDATE execution_grants SET revoked=1 WHERE id=?", [id])?
                > 0,
            "not_found: direct-edit grant is unknown"
        );
        Ok(json!({"id":id,"revoked":true}))
    }

    pub fn authorize(&self, grant: &str, document: &str, agent: &str) -> Result<()> {
        let valid: bool = self.connection.query_row("SELECT EXISTS(SELECT 1 FROM execution_grants WHERE id=? AND document_id=? AND agent_id=? AND revoked=0 AND expires>?)", params![grant, document, agent, now()], |r| r.get(0))?;
        ensure!(
            valid,
            "permission_denied: a current local grant for this agent and document is required"
        );
        Ok(())
    }

    pub fn commit_journal(
        &self,
        op_id: &str,
        input: &Value,
    ) -> Result<Option<(Value, Option<Value>)>> {
        let saved: Option<(String, String, Option<String>)> = self
            .connection
            .query_row(
                "SELECT fingerprint,intent,result FROM canonical_commits WHERE op_id=?",
                [op_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        match saved {
            Some((previous, intent, result)) => {
                ensure!(
                    previous == fingerprint(input)?,
                    "operation_reused: commit op_id already has different parameters"
                );
                Ok(Some((
                    serde_json::from_str(&intent)?,
                    result.map(|s| serde_json::from_str(&s)).transpose()?,
                )))
            }
            None => Ok(None),
        }
    }

    pub fn journal_commit(
        &self,
        op_id: &str,
        proposal: &str,
        input: &Value,
        intent: &Value,
    ) -> Result<()> {
        self.connection.execute(
            "INSERT INTO canonical_commits(op_id,proposal_id,fingerprint,intent) VALUES (?,?,?,?)",
            params![
                op_id,
                proposal,
                fingerprint(input)?,
                serde_json::to_string(intent)?
            ],
        )?;
        Ok(())
    }

    pub fn finish_commit(&self, op_id: &str, result: &Value) -> Result<()> {
        self.connection.execute(
            "UPDATE canonical_commits SET result=? WHERE op_id=?",
            params![serde_json::to_string(result)?, op_id],
        )?;
        Ok(())
    }
}

pub struct Assignments {
    connection: Connection,
}

impl Assignments {
    pub fn open(db: &Path) -> Result<Self> {
        let connection = Connection::open(db)?;
        connection.busy_timeout(std::time::Duration::from_secs(3))?;
        connection.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS execution_grants (
                id TEXT PRIMARY KEY, op_id TEXT NOT NULL UNIQUE, fingerprint TEXT NOT NULL,
                document_id TEXT NOT NULL, agent_id TEXT NOT NULL,
                expires INTEGER NOT NULL, revoked INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE IF NOT EXISTS task_assignments (
                id TEXT PRIMARY KEY, op_id TEXT NOT NULL UNIQUE, fingerprint TEXT NOT NULL,
                run_id TEXT UNIQUE, record TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS canonical_commits (
                op_id TEXT PRIMARY KEY, proposal_id TEXT NOT NULL UNIQUE,
                fingerprint TEXT NOT NULL, intent TEXT NOT NULL, result TEXT);",
        )?;
        if connection.table_exists(None, "publications")? {
            connection.execute_batch(include_str!(
                "../../../migrations/004_execution_publications.sql"
            ))?;
        }
        let mut value = Self { connection };
        // Starting may have crossed a network boundary before a crash. Never
        // automatically replay it merely because a local receipt is incomplete.
        for mut task in value.list()? {
            if matches!(task.status.as_str(), "queued" | "starting" | "running") {
                task.status = "interrupted".into();
                task.detail = Some("Executor restarted; explicit new assignment required".into());
                value.save(&task)?;
            }
        }
        Ok(value)
    }

    pub fn effects(&self) -> Effects<'_> {
        Effects {
            connection: &self.connection,
        }
    }

    pub fn previous(&self, op_id: &str, input: &Value) -> Result<Option<Assignment>> {
        let saved: Option<(String, String)> = self
            .connection
            .query_row(
                "SELECT fingerprint,record FROM task_assignments WHERE op_id=?",
                [op_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match saved {
            Some((previous, record)) => {
                ensure!(
                    previous == fingerprint(input)?,
                    "operation_reused: assignment op_id already has different parameters"
                );
                Ok(Some(serde_json::from_str(&record)?))
            }
            None => Ok(None),
        }
    }

    pub fn insert(&mut self, assignment: &Assignment, input: &Value) -> Result<()> {
        self.connection.execute(
            "INSERT INTO task_assignments VALUES (?,?,?,?,?)",
            params![
                assignment.id,
                assignment.op_id,
                fingerprint(input)?,
                assignment.run_id,
                serde_json::to_string(assignment)?
            ],
        )?;
        Ok(())
    }

    pub fn save(&mut self, assignment: &Assignment) -> Result<()> {
        ensure!(
            self.connection.execute(
                "UPDATE task_assignments SET run_id=?,record=? WHERE id=?",
                params![
                    assignment.run_id,
                    serde_json::to_string(assignment)?,
                    assignment.id
                ]
            )? == 1,
            "not_found: task assignment is unknown"
        );
        Ok(())
    }

    pub fn for_run(&self, id: &str) -> Result<Option<Assignment>> {
        let text: Option<String> = self
            .connection
            .query_row(
                "SELECT record FROM task_assignments WHERE run_id=?",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        text.map(|s| serde_json::from_str(&s).map_err(Into::into))
            .transpose()
    }

    pub fn get(&self, id: &str) -> Result<Assignment> {
        let text: String = self.connection.query_row(
            "SELECT record FROM task_assignments WHERE id=?",
            [id],
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&text)?)
    }

    pub fn list(&self) -> Result<Vec<Assignment>> {
        let mut statement = self
            .connection
            .prepare("SELECT record FROM task_assignments ORDER BY rowid")?;
        let values = statement
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        values
            .into_iter()
            .map(|s| serde_json::from_str(&s).map_err(Into::into))
            .collect()
    }
}

pub fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    let field = value[key]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("invalid_params: {key} is required"))?;
    ensure!(
        !field.trim().is_empty() && field.len() <= 1024 && !field.contains('\0'),
        "invalid_params: {key} must contain 1..1024 bytes without NUL"
    );
    Ok(field)
}

fn fingerprint(value: &Value) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(value)?)))
}
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grants_are_local_scoped_revocable_and_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let assignments = Assignments::open(&temp.path().join("tasks.db")).unwrap();
        let store = assignments.effects();
        let input = json!({"op_id":"grant-1","agent_id":"teammates","document_id":"doc-1"});
        let grant = store.grant(&input).unwrap();
        assert_eq!(grant, store.grant(&input).unwrap());
        let id = grant["id"].as_str().unwrap();
        assert!(store.authorize(id, "doc-1", "teammates").is_ok());
        assert!(store.authorize(id, "doc-1", "review").is_err());
        assert!(store.authorize(id, "doc-2", "teammates").is_err());
        assert!(
            store
                .grant(&json!({"op_id":"grant-1","agent_id":"teammates","document_id":"doc-2"}))
                .is_err()
        );
        store.revoke(id).unwrap();
        assert!(store.authorize(id, "doc-1", "teammates").is_err());
    }
}
