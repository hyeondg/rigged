use std::cmp::Ordering;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use protocol::{Method, OperationId, ThreadId, Version, VersionScope, WorkspaceId};
use rusqlite::{Connection, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Actor, AnnotationId, DeltaId, DocumentId, LoroDoc, MutationOrigin, RunId, TaskId,
    ThreadSnapshot, branch, checked, crdt, require_record, stable_uuid, string,
};

/// A branch of project history with its own Loro state and document projections.
///
/// A thread can contain many files and discussions. A [`crate::ThreadSpan`] locates
/// one discussion within a file. Keep version tokens with their originating thread.
pub struct Thread {
    pub(super) branch: Option<branch::Branch>,
    pub(super) connection: Connection,
    pub(super) context: Arc<super::WorkspaceContext>,
    pub(super) doc: LoroDoc,
    pub(super) snapshot: ThreadSnapshot,
    pub(super) undo: crdt::UndoState,
}

/// A detached edit's base and result can both differ from the published heads.
pub(super) struct DeltaVersions {
    pub base: Version,
    pub authored: Version,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Delta {
    pub(super) delta_id: DeltaId,
    method: Method,
    actor: Option<Actor>,
    run_id: Option<RunId>,
    pub(super) task_id: Option<TaskId>,
    file_id: Option<DocumentId>,
    discussion_id: Option<AnnotationId>,
    base_version: Option<Version>,
    authored_version: Option<Version>,
}

fn root_thread(workspace: WorkspaceId) -> ThreadId {
    stable_uuid("thread", workspace.to_string()).into()
}

fn delta_id(scope: VersionScope, operation: &str) -> DeltaId {
    stable_uuid("delta", format!("{scope}/{operation}")).into()
}

impl Delta {
    pub(super) fn from_record(
        remote: &LoroDoc,
        scope: VersionScope,
        operation: &str,
        record: &Value,
    ) -> Result<Self> {
        OperationId::parse(operation, "op_id")?;
        ensure!(
            record["scope"] == scope.to_string(),
            "thread_mismatch: operation outside the selected Thread"
        );
        let id = delta_id(scope, operation);
        let method = Method::from_wire(string(record, "method")?);
        ensure!(
            method.is_workspace_mutation() && method != Method::WorkspaceImport,
            "invalid_params: invalid Delta method"
        );
        let metadata = record
            .get("delta")
            .context("invalid_params: missing Delta")?;
        let delta: Self =
            serde_json::from_value(metadata.clone()).context("invalid_params: invalid Delta")?;
        ensure!(
            delta.delta_id == id && delta.method == method,
            "invalid_params: inconsistent Delta identity"
        );
        if let Some(file) = &delta.file_id {
            require_record(remote, "documents", &file.to_string())?;
        }
        if let Some(discussion) = &delta.discussion_id {
            require_record(remote, "annotations", &discussion.to_string())?;
        }
        let base = delta
            .base_version
            .as_ref()
            .context("invalid_params: missing Delta base")?
            .checked_frontiers(scope)?;
        let authored = delta
            .authored_version
            .as_ref()
            .context("invalid_params: missing authored version")?
            .checked_frontiers(scope)?;
        ensure!(
            matches!(
                remote.cmp_frontiers(base, authored),
                Ok(Some(Ordering::Equal | Ordering::Less))
            ),
            "invalid_params: invalid Delta ancestry"
        );
        ensure!(
            matches!(
                remote.cmp_frontiers(authored, &remote.state_frontiers()),
                Ok(Some(Ordering::Equal | Ordering::Less))
            ),
            "invalid_params: authored version outside the imported history"
        );
        Ok(delta)
    }

    pub(super) fn append(
        &self,
        tx: &Transaction<'_>,
        thread: &str,
        change: i64,
        source: &str,
    ) -> Result<()> {
        tx.execute(
            "INSERT INTO thread_deltas(thread_id,delta_id,change_sequence,source,metadata)
                    VALUES (?,?,?,?,?)",
            params![
                thread,
                self.delta_id.to_string(),
                change,
                source,
                serde_json::to_string(self)?
            ],
        )?;
        Ok(())
    }
}

pub(super) fn upgrade(tx: &Transaction<'_>, workspace: WorkspaceId) -> Result<()> {
    tx.execute_batch(include_str!("../../../migrations/007_thread_deltas.sql"))?;
    let thread = root_thread(workspace).to_string();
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
            delta_id: delta_id(VersionScope::primary(workspace), &operation),
            method: Method::from_wire(row.get_ref(2)?.as_str()?),
            actor: None,
            run_id: None,
            task_id: None,
            file_id: row
                .get::<_, Option<String>>(3)?
                .as_deref()
                .map(|id| DocumentId::parse(id, "file_id"))
                .transpose()?,
            discussion_id: row
                .get::<_, Option<String>>(4)?
                .as_deref()
                .map(|id| AnnotationId::parse(id, "discussion_id"))
                .transpose()?,
            base_version: None,
            authored_version: row
                .get::<_, Option<String>>(5)?
                .as_deref()
                .map(Version::parse)
                .transpose()?,
        };
        delta.append(tx, &thread, row.get(0)?, "legacy")?;
    }
    Ok(())
}

impl Thread {
    /// Returns the workspace's root thread UUID, even when called on a child.
    pub fn default_thread_id(&self) -> String {
        self.primary_thread_id().to_string()
    }

    pub(super) fn primary_thread_id(&self) -> ThreadId {
        root_thread(self.context.workspace_id)
    }

    /// Accepts a missing `thread_id` or one matching this thread.
    ///
    /// # Errors
    ///
    /// Fails when the supplied field differs from this thread's ID.
    pub fn check_thread_scope(&self, input: &Value) -> Result<()> {
        if let Some(thread) = input.get("thread_id") {
            ensure!(
                thread.as_str() == Some(self.thread_id().as_str()),
                "thread_mismatch: expected the default Thread"
            );
        }
        Ok(())
    }

    /// Submits a document replacement attributed to the run and its recorded actor.
    /// If the run lacks an actor, derives one from its agent ID and `name`.
    ///
    /// # Errors
    ///
    /// Fails for an invalid run UUID or a rejected or unpersistable replacement.
    pub fn apply_agent_edit(
        &mut self,
        edit: Value,
        run: &protocol::Run,
        name: Option<&str>,
    ) -> Result<Value> {
        let actor = run
            .actor
            .clone()
            .unwrap_or_else(|| self.agent_actor(&run.agent_id, name));
        self.admit(
            Method::DocumentReplace,
            edit,
            MutationOrigin::Agent {
                actor,
                run_id: RunId::parse(&run.id, "run_id")?,
            },
            |_| Ok(()),
        )
    }

    pub(super) fn delta(
        &self,
        method: Method,
        input: &Value,
        result: &Value,
        versions: DeltaVersions,
        actor: Option<Actor>,
        run: Option<RunId>,
    ) -> Result<Delta> {
        let file = result["document_id"]
            .as_str()
            .or_else(|| result["original"]["document_id"].as_str());
        let file = if method == Method::AnnotationRebind {
            input["document_id"].as_str()
        } else {
            file
        };
        let mut delta = Delta {
            delta_id: delta_id(self.scope(), string(input, "op_id")?),
            method,
            actor,
            run_id: run,
            task_id: None,
            file_id: file
                .map(|id| DocumentId::parse(id, "file_id"))
                .transpose()?,
            discussion_id: result["annotation_id"]
                .as_str()
                .map(|id| AnnotationId::parse(id, "annotation_id"))
                .transpose()?,
            base_version: Some(versions.base),
            authored_version: Some(versions.authored),
        };
        if method == Method::WorkspaceRecord {
            let record = &input["value"];
            if input["namespace"] == "assignments" {
                delta.task_id = input["record_id"]
                    .as_str()
                    .map(|id| TaskId::parse(id, "record_id"))
                    .transpose()?;
                delta.file_id = record["document_id"]
                    .as_str()
                    .map(|id| DocumentId::parse(id, "document_id"))
                    .transpose()?;
                delta.discussion_id = record["annotation_id"]
                    .as_str()
                    .map(|id| AnnotationId::parse(id, "annotation_id"))
                    .transpose()?;
            } else {
                delta.task_id = record["task_id"]
                    .as_str()
                    .map(|id| TaskId::parse(id, "task_id"))
                    .transpose()?;
                delta.run_id = record["run_id"]
                    .as_str()
                    .map(|id| RunId::parse(id, "run_id"))
                    .transpose()?;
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
        Ok(
            json!({"workspace_id":self.context.workspace_id,"thread_id":thread,"parent":self.branch.as_ref().map(|b| &b.parent),
            "version":self.current_version(),"root_id":self.root_id(),"stream_id":self.stream_id(),"through":last}),
        )
    }

    pub(super) fn thread_history(&self, input: &Value) -> Result<Value> {
        let thread = string(input, "thread_id")?;
        let head = self.thread_read()?;
        ensure!(
            string(input, "stream_id")? == self.stream_id(),
            "resnapshot: wrong history stream"
        );
        let bound = head["through"].as_i64().context("missing history head")?;
        let number = |field: &str, default: i64| -> Result<i64> {
            match input.get(field) {
                None => Ok(default),
                Some(value) => value
                    .as_i64()
                    .filter(|v| *v >= 0)
                    .context("invalid_params: expected nonnegative integer"),
            }
        };
        let after = number("after", 0)?;
        let through = number("through", bound)?;
        ensure!(
            after <= through && through <= bound,
            "resnapshot: invalid history cursor"
        );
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
            super::actor::upgrade(&mut item)?;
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
        checked(
            json!({"thread_id":thread,"stream_id":self.stream_id(),"through":through,
            "next":next,"done":next>=through,"items":items}),
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::TestWorkspace;
    use crate::*;

    #[test]
    fn existing_primary_and_fork_delta_ids_are_stable() -> Result<()> {
        let workspace = WorkspaceId::parse("10000000-0000-4000-8000-000000000001", "workspace_id")?;
        let child = ThreadId::parse("20000000-0000-4000-8000-000000000002", "thread_id")?;
        let operation = "815b6a67-9450-55f4-b152-99850cdf8f00";
        assert_eq!(
            super::delta_id(VersionScope::primary(workspace), operation).to_string(),
            "835bf544-74f6-8c57-bc32-963f5b78f479"
        );
        assert_eq!(
            super::delta_id(VersionScope::fork(child), operation).to_string(),
            "cf82169f-7d0a-8e17-8b79-ba8fef1cf11f"
        );
        Ok(())
    }

    #[test]
    fn thread_history_tracks_authored_bases_across_client_chains_and_restarts() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("demo.rs", "ab");
        let doc = string(&file, "document_id")?;
        let first = json!({"_client":protocol::stable_uuid("test","neovim"),"_external":protocol::stable_uuid("test","one"),"op_id":protocol::stable_uuid("test","nvim-1"),"document_id":doc,
            "base_version":file["version"],"sequence":1,"before_hash":hash(b"ab"),"after_hash":hash(b"aNb"),
            "edits":[{"start":1,"end":1,"text":"N"}]});
        let second = json!({"_client":protocol::stable_uuid("test","vscode"),"_external":protocol::stable_uuid("test","one"),"op_id":protocol::stable_uuid("test","code-1"),"document_id":doc,
            "base_version":file["version"],"sequence":1,"before_hash":hash(b"ab"),"after_hash":hash(b"aVb"),
            "edits":[{"start":1,"end":1,"text":"V"}]});
        let third = json!({"_client":protocol::stable_uuid("test","vscode"),"_external":protocol::stable_uuid("test","two"),"op_id":protocol::stable_uuid("test","code-2"),"document_id":doc,
            "previous_op":protocol::stable_uuid("test","one"),"sequence":2,"before_hash":hash(b"aVb"),"after_hash":hash(b"aV!b"),
            "edits":[{"start":2,"end":2,"text":"!"}]});
        let nvim = instance
            .workspace
            .request(Method::DocumentEditLocal, first)?;
        let vscode = instance
            .workspace
            .request(Method::DocumentEditLocal, second)?;
        let next = instance
            .workspace
            .request(Method::DocumentEditLocal, third.clone())?;
        let snapshot = instance.workspace.request(Method::ThreadRead, json!({}))?;
        assert_eq!(snapshot["through"], 4);
        let history = instance
            .workspace
            .request(Method::ThreadHistory, snapshot.clone())?;
        let items = history["items"].as_array().context("missing history")?;
        assert_eq!(items.len(), 4);
        assert_eq!(items[1]["actor"]["kind"], "human");
        assert_eq!(items[1]["actor"], items[2]["actor"]);
        assert_ne!(items[1]["delta_id"], items[2]["delta_id"]);
        assert_eq!(items[2]["before_version"], nvim["version"]);
        assert_eq!(items[2]["base_version"], file["version"]);
        assert_eq!(items[3]["base_version"], vscode["authored_version"]);
        assert_eq!(items[3]["after_version"], next["version"]);
        assert_eq!(
            instance
                .workspace
                .primary
                .document(doc, Some(string(&items[3], "authored_version")?))?
                .text(),
            "aV!b"
        );
        instance.restart();
        assert_eq!(
            next,
            instance
                .workspace
                .request(Method::DocumentEditLocal, third)?
        );
        assert_eq!(
            history,
            instance
                .workspace
                .request(Method::ThreadHistory, snapshot.clone())?
        );
        let mut cursor = snapshot;
        cursor["limit"] = json!(2);
        let page = instance
            .workspace
            .request(Method::ThreadHistory, cursor.clone())?;
        assert_eq!(page["done"], false);
        instance.edit(doc, 0..0, "later");
        cursor["after"] = page["next"].clone();
        let last = instance
            .workspace
            .request(Method::ThreadHistory, cursor.clone())?;
        assert_eq!(last["done"], true);
        assert_eq!(last["items"], json!(items[2..]));
        cursor["stream_id"] = json!("wrong");
        assert!(
            instance
                .workspace
                .request(Method::ThreadHistory, cursor)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn thread_origins_replicate_once_without_conferring_local_authority() -> Result<()> {
        let mut first = TestWorkspace::new();
        let mut second = TestWorkspace::new();
        let file = first.create("demo.rs", "original");
        let doc = string(&file, "document_id")?;
        let note = first.request(
            Method::AnnotationCreate,
            json!({"version":file["version"],"document_id":doc,
            "start":0,"end":1,"body":"question","actor":{"kind":"ai_agent","id":"forged"},"author":"agent"}),
        );
        let root = first.workspace.request(Method::ThreadRead, json!({}))?;
        let history = first
            .workspace
            .request(Method::ThreadHistory, root.clone())?;
        let envelope = first.export();
        second.import(envelope.clone());
        second.import(envelope);
        let mirror = second.workspace.request(Method::ThreadRead, json!({}))?;
        assert_eq!(root["thread_id"], mirror["thread_id"]);
        assert_ne!(root["stream_id"], mirror["stream_id"]);
        second.restart();
        let remote = second.workspace.request(Method::ThreadHistory, mirror)?;
        let items = remote["items"].as_array().context("missing items")?;
        assert_eq!(items.len(), 2);
        for item in items {
            assert_eq!(item["source"], "imported");
            assert_eq!(item["actor"]["kind"], "human");
            assert_eq!(item["file_id"], doc);
            assert_eq!(item["actor"], history["items"][0]["actor"]);
        }
        assert!(
            items.iter().any(|v| v["delta_id"] == note["delta_id"]
                && v["discussion_id"] == note["annotation_id"])
        );
        assert!(items.iter().any(|v| v["delta_id"] == file["delta_id"]));
        assert!(
            second
                .workspace
                .request(Method::ThreadHistory, root)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn delta_admission_rolls_back_the_entire_mutation() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let before = instance.workspace.request(Method::ThreadRead, json!({}))?;
        let input =
            json!({"op_id":protocol::stable_uuid("test","test"),"path":"demo","text":"original"});
        let mut wrong = input.clone();
        wrong["thread_id"] = json!("unrelated");
        assert!(
            instance
                .workspace
                .request(Method::DocumentOpen, wrong)
                .is_err()
        );
        instance.workspace.primary.connection.execute_batch(
            "CREATE TEMP TRIGGER reject_delta BEFORE INSERT ON thread_deltas
            BEGIN SELECT RAISE(ABORT,'injected delta failure'); END;",
        )?;
        assert!(
            instance
                .workspace
                .request(Method::DocumentOpen, input.clone())
                .expect_err("must roll back")
                .to_string()
                .contains("injected delta failure")
        );
        assert!(instance.workspace.primary.documents()?.is_empty());
        instance.restart();
        assert_eq!(
            before,
            instance.workspace.request(Method::ThreadRead, json!({}))?
        );
        assert_eq!(instance.workspace.primary.cursor()?["sequence"], 0);
        let created = instance.workspace.request(Method::DocumentOpen, input)?;
        assert!(created["delta_id"].is_string());
        assert_eq!(instance.workspace.primary.cursor()?["sequence"], 1);
        assert!(
            instance
                .workspace
                .primary
                .connection
                .execute("DELETE FROM thread_deltas", [])
                .is_err()
        );
        assert!(
            instance
                .workspace
                .primary
                .connection
                .execute("UPDATE thread_deltas SET source='legacy'", [])
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn thread_upgrade_keeps_v1_receipts_and_discussion_sources() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("demo.rs", "before");
        let doc = string(&file, "document_id")?;
        let input = json!({"op_id":protocol::stable_uuid("test","comment"),"version":file["version"],"document_id":doc,"start":0,"end":2,"body":"why?"});
        let note = instance
            .workspace
            .request(Method::AnnotationCreate, input.clone())?;
        let cursor = instance.workspace.primary.cursor()?;
        instance.workspace.primary.connection.execute_batch(
            "DROP TRIGGER publish_workspace;
             DROP TRIGGER publish_branch;
             DROP TRIGGER append_thread_history;
             DROP TABLE thread_history_entries;
             DROP TABLE thread_updates;
             DROP INDEX thread_change_versions;
             ALTER TABLE workspace_changes DROP COLUMN branch_id;
             DROP TABLE thread_heads;
             DROP TABLE thread_forks;
             DROP TABLE thread_deltas;
             UPDATE workspace_meta SET value='1' WHERE key='schema_version';",
        )?;
        for _ in 0..2 {
            instance.restart();
            assert_eq!(cursor, instance.workspace.primary.cursor()?);
            assert_eq!(
                instance
                    .workspace
                    .request(Method::AnnotationCreate, input.clone())?,
                note
            );
            let head = instance.workspace.request(Method::ThreadRead, json!({}))?;
            let history = instance.workspace.request(Method::ThreadHistory, head)?;
            let item = &history["items"][1];
            assert_eq!(item["source"], "legacy");
            assert!(item["actor"].is_null());
            assert!(item["base_version"].is_null());
            assert_eq!(item["discussion_id"], note["annotation_id"]);
            assert_eq!(item["file_id"], doc);
            assert_eq!(item["delta_id"], note["delta_id"]);
            assert_eq!(
                instance
                    .workspace
                    .primary
                    .document(doc, Some(string(&file, "version")?))?
                    .text(),
                "before"
            );
        }
        Ok(())
    }

    #[test]
    fn thread_retirement_fences_delayed_edits_and_keeps_the_original_file() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("demo.rs", "a");
        let id = string(&file, "document_id")?;
        let retired = instance.request(
            Method::DocumentRetire,
            json!({"document_id":id, "base_version":file["version"]}),
        );
        let replacement = instance.create("demo.rs", "other");
        let snapshot = instance.workspace.request(Method::ThreadRead, json!({}))?;
        let delayed = json!({"_client":protocol::stable_uuid("test","editor"),"_external":protocol::stable_uuid("test","first"),"op_id":protocol::stable_uuid("test","edit-1"),"document_id":id,
            "sequence":1, "base_version":file["version"], "before_hash":hash(b"a"),"after_hash":hash(b"ab"),
            "edits":[{"start":1,"end":1,"text":"b"}]});
        let error = instance
            .workspace
            .request(Method::DocumentEditLocal, delayed)
            .expect_err("the original file was retired");
        assert!(error.to_string().starts_with("retired:"));
        assert_eq!(
            instance.workspace.request(Method::ThreadRead, json!({}))?,
            snapshot
        );
        let history = instance
            .workspace
            .request(Method::ThreadHistory, snapshot)?;
        let item = &history["items"][1];
        assert_eq!(item["delta_id"], retired["delta_id"]);
        assert_eq!(item["file_id"], id);
        assert_ne!(item["file_id"], replacement["document_id"]);
        let before = instance
            .workspace
            .primary
            .document(id, Some(string(item, "base_version")?))?;
        assert!(!before.retired);
        assert_eq!(before.text(), "a");
        assert!(
            instance
                .workspace
                .primary
                .document(id, Some(string(item, "authored_version")?))?
                .retired
        );
        Ok(())
    }

    #[test]
    fn thread_rejects_inconsistent_delta_metadata_before_adopting_a_replica() -> Result<()> {
        let mut first = TestWorkspace::new();
        let mut second = TestWorkspace::new();
        let original = second.workspace.request(Method::ThreadRead, json!({}))?;
        first.request(
            Method::DocumentOpen,
            json!({"op_id":"815b6a67-9450-55f4-b152-99850cdf8f00","path":"demo.rs","text":"a"}),
        );
        let record = require_record(
            &first.workspace.primary.doc,
            "operations",
            "815b6a67-9450-55f4-b152-99850cdf8f00",
        )?;
        for key in [
            "scope",
            "delta_id",
            "base_version",
            "authored_version",
            "method",
        ] {
            let mut altered = record.clone();
            if key == "scope" {
                // Keep the Delta and both tokens valid. Only its enclosing namespace differs.
                altered["scope"] = original["workspace_id"].clone();
            } else {
                altered["delta"][key] = json!("wrong");
                if key == "method" {
                    altered["method"] = json!("wrong");
                }
            }
            first
                .workspace
                .primary
                .doc
                .get_map(map_root("operations"))
                .insert(
                    "815b6a67-9450-55f4-b152-99850cdf8f00",
                    serde_json::to_string(&altered)?,
                )?;
            first.workspace.primary.doc.commit();
            let packet = first.export();
            let result = second.workspace.request(
                Method::WorkspaceImport,
                json!({"op_id":protocol::stable_uuid("test","attempt"),"envelope":packet}),
            );
            let error = result.expect_err("invalid Delta must fail");
            let prefix = if key == "scope" {
                "thread_mismatch:"
            } else {
                "invalid_params:"
            };
            assert!(error.to_string().starts_with(prefix), "{key}: {error}");
            assert_eq!(
                original,
                second.workspace.request(Method::ThreadRead, json!({}))?
            );
            assert!(second.workspace.primary.documents()?.is_empty());
        }
        Ok(())
    }
}
