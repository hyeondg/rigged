use std::cmp::Ordering;

use anyhow::{Context, Result, ensure};
use rusqlite::{Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{LoroDoc, Workspace, check_identifier, checked, hash, require_record, string, version_frontiers};

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Actor {
    Human { id: String },
    AiAgent { id: String },
    Subagent { id: String, parent_id: String },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Delta {
    pub(super) delta_id: String,
    method: String,
    actor: Option<Actor>,
    run_id: Option<String>,
    pub(super) task_id: Option<String>,
    file_id: Option<String>,
    discussion_id: Option<String>,
    base_version: Option<String>,
    authored_version: Option<String>,
}

fn root_thread(workspace: &str) -> String {
    format!("thread:{}", hash(workspace.as_bytes()))
}

fn delta_id(workspace: &str, operation: &str) -> String {
    format!("delta:{}", hash(format!("{workspace}\0{operation}").as_bytes()))
}

impl Delta {
    pub(super) fn from_record(remote: &LoroDoc, workspace: &str, operation: &str, record: &Value) -> Result<Self> {
        check_identifier(operation, "op_id")?;
        let id = delta_id(workspace, operation);
        let method = string(record, "method")?;
        check_identifier(method, "method")?;
        // An older replica can still send a v1 operation after the owner has upgraded.
        let Some(metadata) = record.get("delta") else {
            return Ok(Self {
                delta_id: id,
                method: method.to_owned(),
                file_id: record["document_id"].as_str().map(str::to_owned),
                actor: None,
                run_id: None,
                task_id: None,
                discussion_id: None,
                base_version: None,
                authored_version: None,
            });
        };
        let delta: Self = serde_json::from_value(metadata.clone()).context("invalid_params: invalid Delta")?;
        ensure!(delta.delta_id == id && delta.method == method, "invalid_params: inconsistent Delta identity");
        if let Some(actor) = &delta.actor {
            let id = match actor {
                Actor::Human { id } | Actor::AiAgent { id } => id,
                Actor::Subagent { id, parent_id } => {
                    check_identifier(parent_id, "parent_id")?;
                    id
                }
            };
            ensure!(
                !id.is_empty() && id.len() <= 512 && !id.chars().any(char::is_control),
                "invalid_params: invalid Actor identity"
            );
        }
        if let Some(run) = &delta.run_id {
            check_identifier(run, "run_id")?;
        }
        if let Some(task) = &delta.task_id {
            check_identifier(task, "task_id")?;
        }
        if let Some(file) = &delta.file_id {
            require_record(remote, "documents", file)?;
        }
        if let Some(discussion) = &delta.discussion_id {
            require_record(remote, "annotations", discussion)?;
        }
        let base =
            version_frontiers(workspace, delta.base_version.as_deref().context("invalid_params: missing Delta base")?)?;
        let authored = version_frontiers(
            workspace,
            delta.authored_version.as_deref().context("invalid_params: missing authored version")?,
        )?;
        ensure!(
            matches!(remote.cmp_frontiers(&base, &authored), Ok(Some(Ordering::Equal | Ordering::Less))),
            "invalid_params: invalid Delta ancestry"
        );
        ensure!(
            matches!(
                remote.cmp_frontiers(&authored, &remote.state_frontiers()),
                Ok(Some(Ordering::Equal | Ordering::Less))
            ),
            "invalid_params: authored version outside the imported history"
        );
        Ok(delta)
    }

    pub(super) fn append(&self, tx: &Transaction<'_>, thread: &str, change: i64, source: &str) -> Result<()> {
        tx.execute(
            "INSERT INTO thread_deltas(thread_id,delta_id,change_sequence,source,metadata)
                    VALUES (?,?,?,?,?)",
            params![thread, self.delta_id, change, source, serde_json::to_string(self)?],
        )?;
        Ok(())
    }
}

pub(super) fn upgrade(tx: &Transaction<'_>, workspace: &str) -> Result<()> {
    tx.execute_batch(include_str!("../../migrations/007_thread_deltas.sql"))?;
    let thread = root_thread(workspace);
    // Legacy receipts identify what the owner admitted. They cannot prove who
    // authored text or whether an offline writer had observed the owner head.
    let mut statement = tx.prepare(
        "SELECT c.sequence,c.op_id,c.method,
        coalesce(s.document_id,json_extract(r.result_json,'$.document_id'),json_extract(r.result_json,'$.original.document_id')),
        coalesce(s.annotation_id,json_extract(r.result_json,'$.annotation_id')),s.authored_version
        FROM workspace_changes c JOIN workspace_receipts r USING(op_id)
        LEFT JOIN shared_operations s USING(op_id) ORDER BY c.sequence",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let operation: String = row.get(1)?;
        let delta = Delta {
            delta_id: delta_id(workspace, &operation),
            method: row.get(2)?,
            actor: None,
            run_id: None,
            task_id: None,
            file_id: row.get(3)?,
            discussion_id: row.get(4)?,
            base_version: None,
            authored_version: row.get(5)?,
        };
        delta.append(tx, &thread, row.get(0)?, "legacy")?;
    }
    Ok(())
}

impl Workspace {
    pub fn default_thread_id(&self) -> String {
        root_thread(&self.workspace_id)
    }

    pub(crate) fn check_thread_scope(&self, input: &Value) -> Result<()> {
        if let Some(thread) = input.get("thread_id") {
            ensure!(thread.as_str() == Some(self.thread_id().as_str()), "thread_mismatch: expected the default Thread");
        }
        Ok(())
    }

    pub(crate) fn human_actor(&self, principal: &str) -> Actor {
        // A UID or token name belongs to one owner, while a GitHub user ID
        // already has a global namespace.
        let id = if principal.starts_with("github:") {
            principal.to_owned()
        } else {
            format!("{}:{principal}", self.replica_id)
        };
        Actor::Human { id }
    }

    pub(crate) fn local_actor(&self) -> Actor {
        self.human_actor(&format!("uid:{}", rustix::process::geteuid().as_raw()))
    }

    pub(crate) fn apply_agent_edit(&mut self, edit: Value, run: &crate::protocol::Run) -> Result<Value> {
        let actor = Actor::AiAgent { id: format!("{}:agent:{}", self.replica_id, run.agent_id) };
        self.request_with_receipt("document.replace", edit, None, Some(actor), Some(&run.id), |_| Ok(()))
    }

    pub(super) fn delta(
        &self,
        method: &str,
        input: &Value,
        result: &Value,
        base: String,
        actor: Option<Actor>,
        run: Option<&str>,
    ) -> Result<Delta> {
        let file = result["document_id"].as_str().or_else(|| result["original"]["document_id"].as_str());
        let file = if method == "annotation.rebind" { input["document_id"].as_str() } else { file };
        let mut delta = Delta {
            delta_id: delta_id(self.scope(), string(input, "op_id")?),
            method: method.to_owned(),
            actor,
            run_id: run.map(str::to_owned),
            task_id: None,
            file_id: file.map(str::to_owned),
            discussion_id: result["annotation_id"].as_str().map(str::to_owned),
            base_version: Some(base),
            authored_version: Some(
                result["authored_version"].as_str().map(str::to_owned).unwrap_or_else(|| self.version()),
            ),
        };
        if method == "workspace.record" {
            let record = &input["value"];
            if input["namespace"] == "assignments" {
                delta.task_id = input["record_id"].as_str().map(str::to_owned);
                delta.file_id = record["document_id"].as_str().map(str::to_owned);
                delta.discussion_id = record["annotation_id"].as_str().map(str::to_owned);
            } else {
                delta.task_id = record["task_id"].as_str().map(str::to_owned);
                delta.run_id = record["run_id"].as_str().map(str::to_owned);
            }
        }
        Ok(delta)
    }

    pub(super) fn thread_read(&self) -> Result<Value> {
        let thread = self.thread_id();
        let last: i64 = self.connection.query_row(
            "SELECT coalesce(max(sequence),0) FROM thread_history_entries WHERE thread_id=?",
            [&thread],
            |r| r.get(0),
        )?;
        Ok(json!({"workspace_id":self.workspace_id,"thread_id":thread,"parent":self.branch.as_ref().map(|b| &b.parent),
            "version":self.version(),"root_id":self.root_id(),"stream_id":self.stream_id(),"through":last}))
    }

    pub(super) fn thread_history(&self, input: &Value) -> Result<Value> {
        let thread = string(input, "thread_id")?;
        let head = self.thread_read()?;
        ensure!(string(input, "stream_id")? == self.stream_id(), "resnapshot: wrong history stream");
        let bound = head["through"].as_i64().context("missing history head")?;
        let number = |field: &str, default: i64| -> Result<i64> {
            match input.get(field) {
                None => Ok(default),
                Some(value) => {
                    value.as_i64().filter(|v| *v >= 0).context("invalid_params: expected nonnegative integer")
                }
            }
        };
        let after = number("after", 0)?;
        let through = number("through", bound)?;
        ensure!(after <= through && through <= bound, "resnapshot: invalid history cursor");
        let limit = number("limit", 64)?.clamp(1, 64);
        let mut statement = self.connection.prepare(
            "SELECT e.sequence,d.source,d.metadata,c.before_version,c.after_version,d.thread_id
            FROM thread_history_entries e JOIN thread_deltas d USING(delta_id)
            JOIN workspace_changes c ON c.sequence=d.change_sequence
            WHERE e.thread_id=? AND e.sequence>? AND e.sequence<=? ORDER BY e.sequence LIMIT ?",
        )?;
        let mut rows = statement.query(params![thread, after, through, limit])?;
        let mut items = Vec::new();
        let mut next = after;
        while let Some(row) = rows.next()? {
            let mut item: Value = serde_json::from_str(row.get_ref(2)?.as_str()?)?;
            next = row.get(0)?;
            if let Some(id) = self.integration_id(string(&item, "delta_id")?)? {
                item["candidate_id"] = id.into();
            }
            item["sequence"] = next.into();
            item["source"] = row.get::<_, String>(1)?.into();
            item["before_version"] = row.get::<_, String>(3)?.into();
            item["after_version"] = row.get::<_, String>(4)?.into();
            let origin: String = row.get(5)?;
            item["inherited"] = (origin != thread).into();
            item["origin_thread_id"] = origin.into();
            items.push(item);
        }
        checked(json!({"thread_id":thread,"stream_id":self.stream_id(),"through":through,
            "next":next,"done":next>=through,"items":items}))
    }
}
