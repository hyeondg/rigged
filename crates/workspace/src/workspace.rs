//! Durable replicated project text and annotations.
//!
//! The service must hold its external owner lock before opening this module.
//! One Loro document contains the complete project, including immutable domain
//! records. SQLite commits its full-history checkpoint and operation receipt
//! together. No operation writes an editor buffer, changes project files, or
//! executes an imported assignment. Ropey is a rebuildable UTF-8/text index.
//!
//! Undo is selective to local text edits in one document during this service
//! session. The effects are durable; public Loro undo stacks are not serialized.
//! History compaction is deliberately absent: historical cursors remain usable.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use loro::cursor::{Cursor, Side};
use loro::{CommitOptions, ContainerTrait, ExportMode, Frontiers, LoroDoc, UndoManager};
use protocol::{MAX_BUFFER_BYTES, MAX_FRAME_BYTES};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use self::projection::{DocumentSnapshot, WorkspaceSnapshot};

mod actor;
mod branch;
mod context;
mod integration;
mod memory;
mod projection;
mod thread;
mod thread_index;
pub use protocol::Actor;
pub use thread_index::ThreadSpan;

const MAX_RESULT: usize = MAX_FRAME_BYTES - 2048;
const MAX_BODY: usize = 64 * 1024;
const MAX_SELECTION: usize = 64 * 1024;
const FORMAT: &str = "rigged-workspace-v1";
const MAPS: &[&str] = &[
    "identity",
    "documents",
    "annotations",
    "replies",
    "bindings",
    "statuses",
    "renames",
    "retired",
    "operations",
    "assignments",
    "task_events",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentView {
    pub document_id: String,
    pub path: String,
    pub text: String,
    pub version: String,
    pub content_hash: String,
    pub byte_length: usize,
    pub line_count: usize,
    pub path_candidates: Vec<String>,
    #[serde(default)]
    pub retired: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DocumentRecord {
    document_id: String,
    path: String,
    created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OriginalRange {
    document_id: String,
    path: String,
    version: String,
    start: usize,
    end: usize,
    quote: String,
    start_cursor: String,
    end_cursor: String,
    #[serde(default = "default_range_policy")]
    range_policy: String,
    // Compressed original insertion identities, not parser/rope node IDs.
    origins: Vec<OriginSpan>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OriginSpan {
    peer: String,
    start: i32,
    end: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AnnotationRecord {
    annotation_id: String,
    body: String,
    author: String,
    original: OriginalRange,
    semantic: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    git_index: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    git_head: Option<String>,
    created_at: String,
}

#[derive(Debug, Deserialize)]
struct Edit {
    start: usize,
    end: usize,
    text: String,
}

#[derive(Default)]
struct Ledger {
    undo: Vec<(Frontiers, Frontiers)>,
    redo: Vec<(Frontiers, Frontiers)>,
}

pub struct Workspace {
    memory: memory::Cache,
    branch: Option<branch::Branch>,
    branches: BTreeMap<String, Workspace>,
    ledgers: BTreeMap<(String, String), Ledger>,
    connection: Connection,
    root: PathBuf,
    workspace_id: String,
    local_name: String,
    replica_id: String,
    doc: LoroDoc,
    snapshot: WorkspaceSnapshot,
    thread_indexes: BTreeMap<String, thread_index::ThreadIndex>,
    undo: BTreeMap<String, UndoManager>,
}

struct Admission<'a> {
    display_author: Option<&'a str>,
    actor: Option<Actor>,
    run_id: Option<&'a str>,
    approval: Option<&'a integration::Approval<'a>>,
}

impl Workspace {
    pub fn open(db: &Path, root: &Path) -> Result<Self> {
        let root = fs::canonicalize(root).context("invalid_params: unavailable project root")?;
        let mut connection = Connection::open(db)?;
        connection.busy_timeout(Duration::from_secs(3))?;
        connection.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;")?;
        let saved_root: String = connection
            .query_row("SELECT value FROM metadata WHERE key='project_root'", [], |r| r.get(0))
            .context("storage: initialize the legacy store before the workspace")?;
        if saved_root != root.to_string_lossy() {
            bail!("root_mismatch: workspace database belongs to another project root");
        }
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(include_str!("../../../migrations/002_workspace.sql"))?;
        let schema: String =
            tx.query_row("SELECT value FROM workspace_meta WHERE key='schema_version'", [], |r| r.get(0))?;
        if !matches!(schema.as_str(), "1" | "2" | "3") {
            bail!("storage: unsupported workspace schema {schema}");
        }
        // Migration 003 backfills all changes into the legacy feed. Once branches
        // exist only the scoped triggers in 008 may publish new changes.
        if schema != "3" {
            tx.execute_batch(include_str!("../../../migrations/003_shared.sql"))?;
        }
        let replica_id = match tx
            .query_row("SELECT value FROM workspace_meta WHERE key='replica_id'", [], |r| r.get::<_, String>(0))
            .optional()?
        {
            Some(id) => id,
            None => {
                let id = uuid();
                tx.execute("INSERT INTO workspace_meta VALUES ('replica_id',?)", [&id])?;
                id
            }
        };
        let state: Option<(String, Vec<u8>)> = tx
            .query_row("SELECT workspace_id,snapshot FROM workspace_state WHERE singleton=1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let doc = LoroDoc::new(); // Fresh process peer; never reuse a concurrent writer's peer.
        let workspace_id = match state {
            Some((id, snapshot)) => {
                doc.import(&snapshot)?;
                id
            }
            None => {
                let id = uuid();
                insert_record(&doc, "identity", "workspace", &json!({"workspace_id":id,"format":FORMAT}))?;
                doc.commit_with(CommitOptions::new().origin("rigged/meta"));
                tx.execute("INSERT INTO workspace_state VALUES (1,?,?,?)", params![
                    id,
                    doc.export(ExportMode::Snapshot)?,
                    version_of(&id, &doc),
                ])?;
                id
            }
        };
        if schema == "1" {
            thread::upgrade(&tx, &workspace_id)?;
        }
        if schema != "3" {
            tx.execute_batch(include_str!("../../../migrations/008_thread_tree.sql"))?;
        }
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS monitored_file_deltas
             ON thread_deltas(thread_id, json_extract(metadata,'$.file_id'), sequence) WHERE source='local';",
        )?;
        tx.commit()?;
        let mut this = Self {
            memory: memory::Cache::default(),
            branch: None,
            branches: BTreeMap::new(),
            connection,
            root,
            workspace_id,
            local_name: format!("uid:{}", rustix::process::geteuid().as_raw()),
            replica_id,
            doc,
            snapshot: WorkspaceSnapshot::default(),
            thread_indexes: BTreeMap::new(),
            undo: BTreeMap::new(),
            ledgers: BTreeMap::new(),
        };
        this.snapshot = this.validate_project_at(&this.doc, &this.workspace_id, |_| true)?;
        Ok(this)
    }

    pub fn replica_id(&self) -> String {
        self.replica_id.clone()
    }

    /// Check a proposal base before a separate application journal is prepared.
    /// Mutation entry points repeat this check before writing native text ops.
    pub fn validate_text_base(&self, document_id: &str, base_version: &str) -> Result<()> {
        let current = self.document_view(&self.doc, document_id)?;
        self.validate_base(document_id, &current.text, base_version)
    }

    pub fn head_version(&self) -> &str {
        &self.snapshot.version
    }

    pub fn unambiguous_documents(&self) -> impl Iterator<Item = (&str, &str, &str, &ropey::Rope)> {
        let mut claimed = BTreeSet::new();
        let mut conflicts = BTreeSet::new();
        for document in self.snapshot.documents.values().filter(|doc| !doc.retired) {
            for path in &document.path_candidates {
                if !claimed.insert(path) {
                    conflicts.insert(path);
                }
            }
        }
        self.snapshot.documents.iter().filter_map(move |(id, doc)| {
            (!doc.retired && doc.path_candidates.len() == 1 && !conflicts.contains(&doc.path)).then_some((
                id.as_str(),
                doc.path.as_str(),
                doc.content_hash.as_str(),
                &doc.text,
            ))
        })
    }

    pub fn documents(&self) -> Result<Vec<DocumentView>> {
        self.documents_at(&self.doc)
    }

    pub fn documents_at_version(&self, version: &str) -> Result<Vec<DocumentView>> {
        self.documents_at(&self.at_version(version)?)
    }

    pub fn document(&self, id: &str, version: Option<&str>) -> Result<DocumentView> {
        let doc = self.observed_version(version)?;
        self.document_view(&doc, id)
    }

    pub fn visit_annotations(&self, version: &str, mut visit: impl FnMut(Value) -> Result<()>) -> Result<()> {
        let doc = self.at_version(version)?;
        for id in read_map(&doc, "annotations")?.keys() {
            visit(self.annotation_view(&doc, id)?)?;
        }
        Ok(())
    }

    pub fn annotation(&self, id: &str, version: Option<&str>) -> Result<Value> {
        let doc = self.observed_version(version)?;
        self.annotation_view(&doc, id)
    }

    /// Capture native anchors and an immutable quote for a semantic adapter.
    pub fn capture_range(&self, id: &str, version: &str, start: usize, end: usize) -> Result<Value> {
        let historical = self.at_version(version)?;
        Ok(serde_json::to_value(self.original_range(&historical, id, start, end)?)?)
    }

    /// Trusted service integration for replicated assignment/task records.
    /// Merely importing or reading a record never dispatches work.
    pub fn put_record(&mut self, namespace: &str, id: &str, value: Value) -> Result<()> {
        if !matches!(namespace, "assignments" | "task_events") {
            bail!("invalid_params: unsupported service record namespace");
        }
        check_identifier(id, "record id")?;
        self.request(
            "workspace.record",
            json!({
                "op_id": format!("record:{namespace}:{id}"), "namespace": namespace,
                "record_id": id, "value": value,
            }),
        )?;
        Ok(())
    }

    pub fn records(&self, namespace: &str) -> Result<Vec<Value>> {
        if !matches!(namespace, "assignments" | "task_events") {
            bail!("invalid_params: unsupported service record namespace");
        }
        Ok(read_map(&self.doc, namespace)?.into_values().collect())
    }

    pub fn cursor(&self) -> Result<Value> {
        if let Some(branch) = &self.branch {
            return self.branch_cursor(branch);
        }
        let sequence: i64 =
            self.connection.query_row("SELECT coalesce(max(sequence),0) FROM publications", [], |r| r.get(0))?;
        Ok(
            json!({"stream_id":self.replica_id,"workspace_id":self.workspace_id,"sequence":sequence,"version":self.version()}),
        )
    }

    fn changes(&self, input: &Value) -> Result<Value> {
        let mut head = self.cursor()?;
        let after = integer(input, "after")? as i64;
        if input["stream_id"] != head["stream_id"] || after < 0 || after > head["sequence"].as_i64().unwrap() {
            bail!("resnapshot: invalid stream or cursor")
        }
        if let Some(branch) = &self.branch {
            return self.branch_changes(branch, after, head);
        }
        let mut sql = self.connection.prepare(
            "SELECT sequence,method,after_version,client,coalesce(external_id,c.op_id),
                    document_id,annotation_id,subject
             FROM publications c LEFT JOIN shared_operations USING(op_id)
             WHERE sequence>? ORDER BY sequence LIMIT 64",
        )?;
        let rows = sql
            .query_map([after], |r| {
                Ok(json!({
                    "sequence":r.get::<_,i64>(0)?, "method":r.get::<_,String>(1)?,
                    "version":r.get::<_,String>(2)?, "client_instance_id":r.get::<_,Option<String>>(3)?,
                    "op_id":r.get::<_,Option<String>>(4)?, "document_id":r.get::<_,Option<String>>(5)?,
                    "annotation_id":r.get::<_,Option<String>>(6)?, "subject":r.get::<_,Option<String>>(7)?
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        head["events"] = rows.into();
        checked(head)
    }

    pub fn retry_annotation(&self, input: &Value) -> Result<Option<Value>> {
        let saved = self
            .connection
            .query_row(
                "SELECT fingerprint,request_hash,result_json FROM workspace_receipts
             LEFT JOIN annotation_inputs USING(op_id) WHERE op_id=?",
                [string(input, "op_id")?],
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
            )
            .optional()?;
        let Some((public, old, encoded)) = saved else {
            return Ok(None);
        };
        let result: Value = serde_json::from_str(&encoded)?;
        let matches = if let Some(public) = public {
            public == hash(&serde_json::to_vec(input)?)
        } else {
            // Legacy receipts hashed host-derived evidence. Reconstruct the
            // legacy input from that receipt without consulting today's parser.
            let mut legacy = input.clone();
            legacy["semantic"] = result["semantic"].clone();
            let candidate = json!({"method":"annotation.create","params":legacy});
            old == hash(&serde_json::to_vec(&candidate)?)
        };
        if !matches {
            bail!("idempotency_conflict: annotation parameters changed")
        }
        Ok(Some(result))
    }

    pub fn request(&mut self, method: &str, input: Value) -> Result<Value> {
        if self.is_child_request(&input)? {
            return self.with_branch(method, input);
        }
        let actor = (method != "workspace.record" || input["namespace"] == "assignments").then(|| self.local_actor());
        self.request_with_receipt(method, input, None, actor, None, |_| Ok(()))
    }

    pub fn request_with_receipt(
        &mut self,
        method: &str,
        input: Value,
        display_author: Option<&str>,
        actor: Option<Actor>,
        run_id: Option<&str>,
        enrich: impl FnOnce(&mut Value) -> Result<()>,
    ) -> Result<Value> {
        self.admit(method, input, Admission { display_author, actor, run_id, approval: None }, enrich)
    }

    fn admit(
        &mut self,
        method: &str,
        input: Value,
        admission: Admission<'_>,
        enrich: impl FnOnce(&mut Value) -> Result<()>,
    ) -> Result<Value> {
        let Admission { display_author, actor, run_id, approval } = admission;
        let input = if input.is_null() { json!({}) } else { input };
        if !input.is_object() {
            bail!("invalid_params: params must be an object");
        }
        self.check_thread_scope(&input)?;
        match method {
            "thread.fork" => return self.fork_thread(&input),
            "thread.children" => return self.thread_children(&input),
            "worktree.list" => return self.worktree_list(&input),
            "thread.read" => return self.thread_read(),
            "thread.history" => return self.thread_history(&input),
            "context.selection" | "context.page" | "context.read" => return self.context(method, &input, None),
            "workspace.status" => return self.status(),
            "workspace.subscribe" => return self.cursor(),
            "workspace.changes" => return self.changes(&input),
            "workspace.page" => {
                let v = string(&input, "version")?;
                let doc = self.at_version(v)?;
                let key = string(&input, "kind")?;
                if !matches!(key, "documents" | "annotations") {
                    bail!("invalid_params: unknown page")
                }
                let ids: Vec<_> = read_map(&doc, key)?.into_keys().skip(integer(&input, "offset")?).take(128).collect();
                return checked(json!({"version":v,"ids":ids}));
            }
            "document.read" => {
                return checked(serde_json::to_value(
                    self.document(string(&input, "document_id")?, optional_string(&input, "version")?)?,
                )?);
            }
            "document.list" => {
                return checked(json!({
                    "documents": self.document_metadata()?, "version": self.version(),
                }));
            }
            "workspace.export" => return self.export(&input),
            "annotation.read" | "annotation.resolve" => {
                return checked(
                    self.annotation(string(&input, "annotation_id")?, optional_string(&input, "version")?)?,
                );
            }
            "annotation.list" => {
                let filter = optional_string(&input, "document_id")?;
                let mut annotations = Vec::new();
                let doc = self.observed_version(optional_string(&input, "version")?)?;
                for (id, record) in read_map(&doc, "annotations")? {
                    let annotation = self.annotation_view(&doc, &id)?;
                    let live_match = annotation["resolution"]["targets"]
                        .as_array()
                        .is_some_and(|targets| targets.iter().any(|target| target["document_id"].as_str() == filter));
                    if filter.is_none() || record["original"]["document_id"].as_str() == filter || live_match {
                        annotations.push(annotation);
                    }
                }
                return checked(json!({"annotations": annotations, "version":version_of(self.scope(),&doc)}));
            }
            _ => {}
        }
        if !matches!(
            method,
            "document.open"
                | "document.retire"
                | "document.edit_local"
                | "document.edit"
                | "document.replace"
                | "document.rename"
                | "document.undo"
                | "document.redo"
                | "workspace.import"
                | "annotation.create"
                | "annotation.reply"
                | "annotation.rebind"
                | "annotation.set_status"
                | "workspace.record"
        ) {
            bail!("method_not_found: unsupported workspace method {method}");
        }
        let mut input = input;
        self.qualify_mutation(&mut input)?;
        let op_id = string(&input, "op_id")?.to_owned();
        check_identifier(&op_id, "op_id")?;
        let used_for_fork = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM thread_forks WHERE parent_id=? AND op_id=?)",
            params![self.thread_id(), op_id],
            |row| row.get::<_, bool>(0),
        )?;
        if used_for_fork {
            bail!("idempotency_conflict: operation already used for a fork");
        }
        let mut public = input.clone();
        if method == "annotation.create" {
            public.as_object_mut().unwrap().remove("semantic");
        }
        let request_hash = hash(&serde_json::to_vec(&json!({"method":method,"params":public}))?);
        if let Some((previous, result)) = self
            .connection
            .query_row("SELECT request_hash,result_json FROM workspace_receipts WHERE op_id=?", [&op_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .optional()?
        {
            if previous != request_hash {
                bail!("idempotency_conflict: op_id was used for different parameters");
            }
            return Ok(serde_json::from_str(&result)?);
        }
        if let Some(previous) = read_record(&self.doc, "operations", &op_id)? {
            if previous["request_hash"].as_str() != Some(&request_hash) {
                bail!("idempotency_conflict: replicated op_id has different parameters");
            }
            return Ok(json!({"already_applied":true,"op_id":op_id,"version":self.version()}));
        }
        // A retry after a login change must match the original receipt. Only
        // new records get the current display name, after hashing the stable input.
        if let Some(name) = display_author {
            input["author"] = name.into();
        }
        // Retain a full rollback checkpoint before any in-memory CRDT mutation.
        // Validation failures usually leave the frontier unchanged and preserve
        // undo stacks; a persistence failure resets ephemeral stacks on recovery.
        let before = self.doc.export(ExportMode::Snapshot)?;
        let before_version = self.version();
        let before_vv = self.doc.oplog_vv();
        let before_workspace = self.workspace_id.clone();
        let outcome = (|| -> Result<Value> {
            let mut deltas = Vec::new();
            let mut base = match method {
                "document.edit" | "document.replace" | "document.retire" => input["base_version"].as_str(),
                "annotation.create" => input["version"].as_str(),
                "document.rename" | "annotation.rebind" | "annotation.set_status" => input["observed_version"].as_str(),
                _ => None,
            }
            .unwrap_or(&before_version)
            .to_owned();
            let mut result = match method {
                "workspace.import" => self.import(&input, &mut deltas)?,
                _ => self.mutate(method, &input, &mut base)?,
            };
            if let Some(approval) = approval {
                if result["path"] != approval.candidate["path"] {
                    result = self.rename_document(&json!({"op_id":op_id,"document_id":input["document_id"],
                        "observed_version":before_version,"path":approval.candidate["path"],"author":input["author"]}))?;
                }
                approval.validate_result(&result)?;
            }
            // Transport receipt IDs stay local. Replicating a new CRDT event on
            // every import would create an endless synchronization ping-pong.
            if method != "workspace.import" {
                let mut delta = self.delta(method, &input, &result, base, actor, run_id)?;
                if let Some(approval) = approval {
                    delta.task_id = approval.candidate["draft"]["task_id"].as_str().map(str::to_owned);
                }
                insert_record(
                    &self.doc,
                    "operations",
                    &op_id,
                    &json!({"method":method,"request_hash":request_hash,"replica_id":self.replica_id,"delta":delta,
                        "document_id":input.get("document_id"),
                        "origin":optional_string(&input,"origin")?.unwrap_or("editor/unknown")}),
                )?;
                deltas.push(delta);
            }
            self.doc.commit_with(CommitOptions::new().origin("rigged/meta"));
            if let Some(id) = result.get("annotation_id").and_then(Value::as_str) {
                result = self.annotation_view(&self.doc, id)?;
            }
            // Response versions always include their operation's metadata.
            if let Some(object) = result.as_object_mut() {
                object.insert("version".into(), self.version().into());
                if method != "workspace.import"
                    && let Some(delta) = deltas.first()
                {
                    object.insert("delta_id".into(), delta.delta_id.clone().into());
                }
            }
            enrich(&mut result)?;
            let result = checked(result)?;
            // A local document command only changes its returned document.
            // Imports can change arbitrary text and path claims, even on bootstrap.
            let projection = self.validate_project_at(&self.doc, &self.workspace_id, |id| match method {
                "workspace.import" => true,
                "workspace.record" => false,
                method if method.starts_with("annotation.") => false,
                _ => result["document_id"].as_str().is_none_or(|changed| changed == id),
            })?;
            let snapshot = self.doc.export(ExportMode::Snapshot)?;
            let update = self.doc.export(ExportMode::updates(&before_vv))?;
            let after_version = self.version();
            let thread = self.thread_id();
            let tx = self.connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(approval) = approval {
                let current: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM thread_heads WHERE thread_id=? AND version=?) AND
                     COALESCE((SELECT version FROM thread_heads WHERE thread_id=?),
                     (SELECT version FROM workspace_state WHERE singleton=1))=?",
                    params![
                        string(approval.candidate, "source_thread_id")?,
                        string(approval.candidate, "source_version")?,
                        thread,
                        before_version
                    ],
                    |row| row.get(0),
                )?;
                if !current {
                    bail!("stale_approval: review preconditions changed");
                }
            }
            if let Some(branch) = &self.branch {
                let changed = tx.execute(
                    "UPDATE thread_heads SET snapshot=?,version=? WHERE thread_id=? AND version=?",
                    params![snapshot, after_version, branch.id, before_version],
                )?;
                if changed != 1 {
                    bail!("stale_version: child head advanced");
                }
            } else {
                tx.execute(
                    "UPDATE workspace_state SET workspace_id=?,snapshot=?,version=? WHERE singleton=1",
                    params![self.workspace_id, snapshot, after_version],
                )?;
            }
            tx.execute("INSERT INTO workspace_receipts VALUES (?,?,?,?)", params![
                op_id,
                request_hash,
                serde_json::to_string(&result)?,
                now()
            ])?;
            tx.execute("INSERT OR IGNORE INTO workspace_views VALUES (?,?)", params![after_version, now()])?;
            tx.execute("INSERT INTO workspace_changes(op_id,method,before_version,after_version,update_bytes,created_at,branch_id) VALUES (?,?,?,?,?,?,?)",
                params![op_id,method,before_version,after_version,update,now(),self.branch.as_ref().map(|b| &b.id)])?;
            let change = tx.last_insert_rowid();
            let source = if method == "workspace.import" { "imported" } else { "local" };
            for delta in deltas {
                delta.append(&tx, &thread, change, source)?;
            }
            if let Some(approval) = approval {
                approval.record(&tx, &op_id, &result)?;
            }
            if method == "annotation.create" {
                tx.execute("INSERT INTO annotation_inputs VALUES (?,?)", params![
                    op_id,
                    hash(&serde_json::to_vec(&public)?)
                ])?;
            }
            if let Some(client) = input["_client"].as_str() {
                tx.execute("INSERT INTO shared_operations VALUES (?,?,?,?,?,?,?)", params![
                    op_id,
                    client,
                    string(&input, "_external")?,
                    input["document_id"].as_str().or(result["document_id"].as_str()),
                    input["annotation_id"].as_str().or(result["annotation_id"].as_str()),
                    result["authored_version"].as_str(),
                    input["sequence"].as_i64()
                ])?;
            }
            if let Some(v) = result["authored_version"].as_str() {
                tx.execute("INSERT OR IGNORE INTO workspace_views VALUES (?,?)", params![v, now()])?;
            }
            tx.commit()?;
            self.snapshot = projection;
            self.invalidate_threads(method, result["document_id"].as_str().or(input["document_id"].as_str()));
            Ok(result)
        })();
        match outcome {
            Ok(value) => Ok(value),
            Err(error) => {
                if self.doc.is_detached() && self.doc.oplog_vv() == before_vv {
                    self.doc.try_checkout_to_latest()?;
                }
                if self.version() != before_version
                    || self.workspace_id != before_workspace
                    || self.doc.is_detached()
                    || self.doc.oplog_vv() != before_vv
                {
                    self.ledgers.clear();
                    let restored = LoroDoc::new();
                    restored.import(&before).context("storage: could not restore workspace checkpoint")?;
                    self.doc = restored;
                    self.workspace_id = before_workspace;
                    self.undo.clear();
                }
                Err(error)
            }
        }
    }

    fn mutate(&mut self, method: &str, input: &Value, authored_base: &mut String) -> Result<Value> {
        if method.starts_with("document.") && method != "document.open" {
            let id = string(input, "document_id")?;
            if read_record(&self.doc, "retired", id)?.is_some() {
                bail!("retired: document incarnation has ended")
            }
        }
        match method {
            "document.retire" => {
                let id = string(input, "document_id")?;
                let v = self.document_view(&self.doc, id)?;
                if v.version != string(input, "base_version")? || v.path_candidates.len() != 1 {
                    bail!("stale_version: refresh before retiring")
                }
                insert_record(&self.doc, "retired", id, &json!({"op_id":string(input,"op_id")?}))?;
                self.doc.commit_with(CommitOptions::new().origin("rigged/meta"));
                Ok(json!({"document_id":id,"retired":true}))
            }
            "document.open" => self.open_document(input),
            "document.edit_local" => self.local_edit(input, authored_base),
            "document.edit" => self.edit_document(input),
            "document.replace" => self.replace_document(input),
            "document.rename" => self.rename_document(input),
            "document.undo" | "document.redo" => self.undo_document(input, method == "document.redo"),
            "annotation.create" => self.create_annotation(input),
            "annotation.reply" => self.reply(input),
            "annotation.rebind" => self.rebind(input),
            "annotation.set_status" => self.set_status(input),
            "workspace.record" => {
                let namespace = string(input, "namespace")?;
                if !matches!(namespace, "assignments" | "task_events") {
                    bail!("invalid_params: invalid record namespace");
                }
                let id = string(input, "record_id")?;
                let value = input.get("value").context("invalid_params: missing record value")?;
                checked(value.clone())?;
                insert_record(&self.doc, namespace, id, value)?;
                self.doc.commit_with(CommitOptions::new().origin("rigged/meta"));
                Ok(json!({"record_id":id}))
            }
            _ => unreachable!(),
        }
    }

    fn version(&self) -> String {
        version_of(self.scope(), &self.doc)
    }

    fn at_version(&self, version: &str) -> Result<LoroDoc> {
        // The owner serializes reads. A reference clone is sufficient when
        // reading the latest snapshot, including normal editor refreshes.
        if version == self.version() {
            return Ok(self.doc.clone());
        }
        let frontiers = version_frontiers(self.scope(), version)?;
        let view =
            self.doc.fork_at(&frontiers).context("unavailable_history: version is not retained in this workspace")?;
        self.check_lineage(&view)?;
        Ok(view)
    }

    fn documents_at(&self, doc: &LoroDoc) -> Result<Vec<DocumentView>> {
        read_map(doc, "documents")?.keys().map(|id| self.document_view(doc, id)).collect()
    }

    fn document_metadata(&self) -> Result<Vec<Value>> {
        Ok(self
            .documents()?
            .into_iter()
            .map(|d| {
                json!({
                    "document_id":d.document_id,"path":d.path,"path_candidates":d.path_candidates,"retired":d.retired,
                    "content_hash":d.content_hash,"byte_length":d.byte_length,"line_count":d.line_count,
                })
            })
            .collect())
    }

    fn status(&self) -> Result<Value> {
        Ok(json!({"workspace_id":self.workspace_id,"thread_id":self.thread_id(),"replica_id":self.replica_id,
            "version":self.version(),"engine":"loro-1.20.0","index":"ropey",
            "documents":read_map(&self.doc,"documents")?.len(),
            "annotations":read_map(&self.doc,"annotations")?.len(),
            "history":"full","undo_scope":"local-document-current-service-session",
            "sync":"explicit-export-import","import_executes_assignments":false}))
    }

    fn open_document(&mut self, input: &Value) -> Result<Value> {
        let path = string(input, "path")?;
        validate_path(path)?;
        let found: Vec<_> = self
            .documents()?
            .into_iter()
            .filter(|d| !d.retired && d.path_candidates.iter().any(|p| p == path))
            .collect();
        if found.len() > 1 {
            bail!("ambiguous_path: multiple document identities use this path");
        }
        if let Some(document) = found.into_iter().next() {
            let mut value = serde_json::to_value(document)?;
            value["created"] = false.into();
            value["seed_conflict"] =
                input["text"].as_str().is_some_and(|t| t.replace("\r\n", "\n") != value["text"]).into();
            value["path_incarnation"] = value["document_id"].clone();
            return Ok(value);
        }
        let text = match optional_string(input, "text")? {
            Some(text) => text.to_owned(),
            None => {
                let source = fs::canonicalize(self.root.join(path))
                    .context("invalid_params: missing file; provide initial text")?;
                if !source.starts_with(&self.root) {
                    bail!("invalid_params: file resolves outside the project root");
                }
                fs::read_to_string(source).context("invalid_params: initial document must be UTF-8")?
            }
        };
        let text = text.replace("\r\n", "\n");
        validate_text(&text, MAX_BUFFER_BYTES, "document text")?;
        let id = uuid();
        let record = DocumentRecord { document_id: id.clone(), path: path.into(), created_at: now() };
        insert_record(&self.doc, "documents", &id, &serde_json::to_value(record)?)?;
        self.doc.get_text(text_root(&id)).insert_utf8(0, &text)?;
        self.doc.commit_with(CommitOptions::new().origin("rigged/meta"));
        let mut value = serde_json::to_value(self.document_view(&self.doc, &id)?)?;
        value["created"] = true.into();
        value["path_incarnation"] = id.into();
        value["seed_conflict"] = false.into();
        Ok(value)
    }

    fn local_edit(&mut self, input: &Value, authored_base: &mut String) -> Result<Value> {
        let client = string(input, "_client")?;
        let id = string(input, "document_id")?;
        let seq = integer(input, "sequence")?;
        let previous:i64=self.connection.query_row("SELECT coalesce(max(chain_sequence),0) FROM shared_operations WHERE client=? AND document_id=? AND authored_version IS NOT NULL",params![client,id],|r|r.get(0))?;
        if seq != previous as usize + 1 {
            bail!("dependency: expected sequence {}", previous + 1)
        }
        let base = if let Some(dep) = optional_string(input, "previous_op")? {
            self.connection.query_row("SELECT authored_version FROM shared_operations WHERE client=? AND document_id=? AND external_id=? AND chain_sequence=?",params![client,id,dep,previous],|r|r.get::<_,String>(0)).context("dependency: missing preceding authored edit")?
        } else {
            string(input, "base_version")?.to_owned()
        };
        version_frontiers(self.scope(), &base)?;
        let retained: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_views WHERE version=?)",
            [&base],
            |r| r.get(0),
        )?;
        if !retained {
            bail!("unavailable_history: unknown retained view")
        }
        if input.get("previous_op").is_some() && input.get("base_version").is_some() {
            bail!("dependency: supply exactly one source")
        }
        let owned: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_changes WHERE after_version=? AND branch_id IS ?)
              OR EXISTS(SELECT 1 FROM shared_operations WHERE authored_version=? AND client=? AND document_id=?)
              OR EXISTS(SELECT 1 FROM thread_forks WHERE thread_id=? AND initial_version=?)",
            params![base, self.branch.as_ref().map(|b| &b.id), base, client, id, self.thread_id(), base],
            |r| r.get(0),
        )?;
        if !owned {
            bail!("dependency: private authored source belongs to another chain")
        }
        authored_base.clone_from(&base);
        let before = self.doc.state_frontiers();
        // Checkout changes the native peer when detached editing is enabled.
        // Only the text delta is authored there. Metadata is committed at head.
        if base != self.version() {
            let encoded = base.strip_prefix(&format!("{}:", self.scope())).context("workspace_mismatch: wrong base")?;
            self.doc.set_detached_editing(true);
            self.doc.checkout(&Frontiers::decode(&BASE64.decode(encoded)?)?)?;
        }
        let current = self.document_view(&self.doc, id)?;
        if current.content_hash != string(input, "before_hash")? {
            bail!("preimage: wrong source hash")
        }
        self.apply_edits(input, current, true)?;
        let authored = self.version();
        self.doc.try_checkout_to_latest()?;
        let after = self.doc.state_frontiers();
        let key = (client.to_owned(), id.to_owned());
        if self.ledgers.len() >= 128 && !self.ledgers.contains_key(&key) {
            self.ledgers.pop_first();
        }
        let ledger = self.ledgers.entry(key).or_default();
        ledger.redo.clear();
        if ledger.undo.len() >= 100 {
            ledger.undo.remove(0);
        }
        ledger.undo.push((before, after));
        let mut view = serde_json::to_value(self.document_view(&self.doc, id)?)?;
        view["authored_version"] = authored.into();
        Ok(view)
    }

    fn edit_document(&mut self, input: &Value) -> Result<Value> {
        let id = string(input, "document_id")?.to_owned();
        let current = self.document_view(&self.doc, &id)?;
        self.validate_base(&id, &current.text, string(input, "base_version")?)?;
        self.apply_edits(input, current, false)
    }

    fn apply_edits(&mut self, input: &Value, current: DocumentView, local: bool) -> Result<Value> {
        let id = current.document_id.clone();
        let mut edits: Vec<Edit> =
            serde_json::from_value(input.get("edits").cloned().context("invalid_params: missing edits")?)
                .context("invalid_params: invalid edit list")?;
        if edits.is_empty() || edits.len() > 1024 {
            bail!("invalid_params: expected between 1 and 1024 edits");
        }
        edits.sort_by_key(|e| (e.start, e.end));
        let mut previous_end = 0;
        let mut previous_start = None;
        let mut index = self.projected(&self.doc, &id)?.text.clone();
        for edit in &edits {
            validate_range(&current.text, edit.start, edit.end)?;
            validate_text(&edit.text, MAX_BUFFER_BYTES, "edit text")?;
            if edit.start < previous_end || previous_start == Some(edit.start) {
                bail!("invalid_params: edit ranges overlap or share an ambiguous insertion position");
            }
            previous_end = edit.end;
            previous_start = Some(edit.start);
        }
        for edit in edits.iter().rev() {
            let start = index.byte_to_char(edit.start);
            let end = index.byte_to_char(edit.end);
            index.remove(start..end);
            index.insert(start, &edit.text);
        }
        if index.len_bytes() > MAX_BUFFER_BYTES {
            bail!("invalid_params: resulting document exceeds 1 MiB");
        }
        // Admit the worst-case actual JSON result before touching the CRDT.
        let mut predicted = current.clone();
        predicted.text = index.to_string();
        predicted.byte_length = index.len_bytes();
        predicted.line_count = index.len_lines();
        if predicted.text.contains("\r\n") || (local && hash(predicted.text.as_bytes()) != string(input, "after_hash")?)
        {
            bail!("postimage: invalid normalized result")
        }
        checked(serde_json::to_value(predicted)?)?;
        let is_agent = optional_string(input, "origin")?.is_some_and(|origin| origin.starts_with("agent"));
        if is_agent || local {
            self.pause_undo();
        } else {
            self.enable_text_undo(&id);
        }
        // A separate native peer lets local undo transform over agent effects
        // exactly as over effects imported from another editor replica.
        let agent_branch = is_agent.then(|| self.doc.fork());
        let target = agent_branch.as_ref().unwrap_or(&self.doc);
        let text = target.get_text(text_root(&id));
        for edit in edits.iter().rev() {
            text.delete_utf8(edit.start, edit.end - edit.start)?;
            text.insert_utf8(edit.start, &edit.text)?;
        }
        target.commit_with(CommitOptions::new().origin("rigged/text"));
        if let Some(branch) = agent_branch {
            self.doc.import_with(&branch.export(ExportMode::updates(&self.doc.oplog_vv()))?, "rigged/import")?;
        }
        self.pause_undo();
        Ok(serde_json::to_value(self.document_view(&self.doc, &id)?)?)
    }

    fn replace_document(&mut self, input: &Value) -> Result<Value> {
        let id = string(input, "document_id")?.to_owned();
        let current = self.document_view(&self.doc, &id)?;
        self.validate_base(&id, &current.text, string(input, "base_version")?)?;
        let normalized = string(input, "text")?.replace("\r\n", "\n");
        let replacement = normalized.as_str();
        validate_text(replacement, MAX_BUFFER_BYTES, "replacement text")?;
        let mut predicted = current;
        predicted.text = replacement.into();
        checked(serde_json::to_value(predicted)?)?;
        let is_agent = optional_string(input, "origin")?.is_some_and(|origin| origin.starts_with("agent"));
        if is_agent {
            self.pause_undo();
        } else {
            self.enable_text_undo(&id);
        }
        let agent_branch = is_agent.then(|| self.doc.fork());
        let target = agent_branch.as_ref().unwrap_or(&self.doc);
        // Native diff retains unchanged insertion identities across separated
        // edits; replacing the entire text with delete/insert would lose them.
        target
            .get_text(text_root(&id))
            .update(replacement, loro::UpdateOptions { timeout_ms: Some(2000.0), use_refined_diff: true })
            .map_err(|error| anyhow!("invalid_params: replacement diff failed: {error:?}"))?;
        target.commit_with(CommitOptions::new().origin("rigged/text"));
        if let Some(branch) = agent_branch {
            self.doc.import_with(&branch.export(ExportMode::updates(&self.doc.oplog_vv()))?, "rigged/import")?;
        }
        self.pause_undo();
        Ok(serde_json::to_value(self.document_view(&self.doc, &id)?)?)
    }

    fn validate_base(&self, id: &str, current_text: &str, version: &str) -> Result<()> {
        let historical = self.at_version(version)?;
        let base = self.document_view(&historical, id)?;
        let before = read_map(&historical, "operations")?;
        let text_operation_since_base = read_map(&self.doc, "operations")?.iter().any(|(op, record)| {
            record["document_id"].as_str() == Some(id)
                && !before.contains_key(op)
                && matches!(
                    record["method"].as_str(),
                    Some(
                        "document.edit_local"
                            | "document.edit"
                            | "document.replace"
                            | "document.undo"
                            | "document.redo"
                    )
                )
        });
        if base.text != current_text || text_operation_since_base {
            bail!("stale_version: document changed; preserve local edits and reconcile against a fresh read");
        }
        Ok(())
    }

    fn rename_document(&mut self, input: &Value) -> Result<Value> {
        let id = string(input, "document_id")?;
        self.document_view(&self.doc, id)?;
        let path = string(input, "path")?;
        validate_path(path)?;
        if self
            .documents()?
            .iter()
            .any(|d| !d.retired && d.document_id != id && d.path_candidates.iter().any(|p| p == path))
        {
            bail!("path_conflict: another document uses the destination path");
        }
        let observed = self.observed(input)?;
        self.document_view(&observed, id)?;
        self.write_rename(&self.doc, &observed, id, path, string(input, "op_id")?, &author(input)?)?;
        self.doc.commit_with(CommitOptions::new().origin("rigged/meta"));
        Ok(serde_json::to_value(self.document_view(&self.doc, id)?)?)
    }

    fn write_rename(
        &self,
        target: &LoroDoc,
        observed: &LoroDoc,
        id: &str,
        path: &str,
        operation: &str,
        author: &str,
    ) -> Result<()> {
        let existing = read_map(observed, "renames")?;
        let supersedes: Vec<_> =
            existing.iter().filter(|(_, v)| v["document_id"].as_str() == Some(id)).map(|(id, _)| id.clone()).collect();
        insert_record(
            target,
            "renames",
            operation,
            &json!({
                "document_id":id,"path":path,"supersedes":supersedes,"author":author,
            }),
        )
    }

    fn enable_text_undo(&mut self, id: &str) {
        self.pause_undo();
        let manager = self.undo.entry(id.into()).or_insert_with(|| {
            let mut manager = UndoManager::new(&self.doc);
            manager.set_merge_interval(0);
            manager.set_max_undo_steps(100);
            manager.add_exclude_origin_prefix("rigged/meta");
            manager
        });
        manager.resume();
    }

    fn pause_undo(&self) {
        for manager in self.undo.values() {
            manager.pause();
        }
    }

    fn undo_document(&mut self, input: &Value, redo: bool) -> Result<Value> {
        let id = string(input, "document_id")?.to_owned();
        self.document_view(&self.doc, &id)?;
        self.pause_undo();
        if let Some(client) = input["_client"].as_str() {
            let ledger = self
                .ledgers
                .get_mut(&(client.into(), id.clone()))
                .context("undo_unavailable: history resets on server restart")?;
            let (from, to) =
                if redo { (&mut ledger.redo, &mut ledger.undo) } else { (&mut ledger.undo, &mut ledger.redo) };
            let (a, b) = from.last().context("undo_unavailable: empty stack")?;
            let head = self.doc.state_frontiers();
            // The recorded interval contains only the merged text effect, never metadata.
            let mut inverse = self.doc.inner().diff(b, a)?;
            inverse.transform(&self.doc.inner().diff(b, &head)?, true);
            self.doc.inner().apply_diff(inverse)?;
            self.doc.commit_with(CommitOptions::new().origin("rigged/text"));
            from.pop();
            to.push((head, self.doc.state_frontiers()));
            return Ok(serde_json::to_value(self.document_view(&self.doc, &id)?)?);
        }
        let manager =
            self.undo.get_mut(&id).context("undo_unavailable: no local text history in this service session")?;
        if (redo && !manager.can_redo()) || (!redo && !manager.can_undo()) {
            bail!("undo_unavailable: no local text step is available");
        }
        manager.resume();
        let changed = if redo { manager.redo()? } else { manager.undo()? };
        manager.pause();
        self.doc.commit_with(CommitOptions::new().origin("rigged/meta"));
        let mut value = serde_json::to_value(self.document_view(&self.doc, &id)?)?;
        value["changed"] = changed.into();
        Ok(value)
    }

    fn export(&self, input: &Value) -> Result<Value> {
        let document = self.observed_version(optional_string(input, "version")?)?;
        let mut envelope = json!({"format":FORMAT,"workspace_id":self.workspace_id,
            "version":version_of(self.scope(),&document),"data":BASE64.encode(document.export(ExportMode::Snapshot)?)});
        if let Some(branch) = &self.branch {
            envelope["thread_id"] = branch.id.clone().into();
        }
        checked(envelope)
    }

    fn import(&mut self, input: &Value, deltas: &mut Vec<thread::Delta>) -> Result<Value> {
        let envelope = input.get("envelope").context("invalid_params: missing sync envelope")?;
        if string(envelope, "format")? != FORMAT {
            bail!("invalid_params: unsupported sync envelope");
        }
        let remote_id = string(envelope, "workspace_id")?;
        self.check_packet_scope(envelope, remote_id)?;
        check_identifier(remote_id, "workspace_id")?;
        let bytes = BASE64.decode(string(envelope, "data")?).context("invalid_params: invalid sync base64")?;
        if bytes.len() > MAX_FRAME_BYTES {
            bail!("invalid_params: sync payload exceeds the frame budget");
        }
        let remote = LoroDoc::new();
        remote.import(&bytes).context("invalid_params: invalid Loro snapshot")?;
        if remote.export_pending_updates()?.is_some() {
            bail!("invalid_params: sync envelope is not causally complete");
        }
        self.check_lineage(&remote)?;
        self.validate_project_at(&remote, remote_id, |_| true)?;
        let adopting = remote_id != self.workspace_id;
        if adopting {
            if self
                .connection
                .query_row("SELECT EXISTS(SELECT 1 FROM thread_forks)", [], |row| row.get::<_, bool>(0))?
            {
                bail!("workspace_mismatch: existing forks prevent adoption");
            }
            for namespace in MAPS.iter().filter(|name| **name != "identity") {
                if !read_map(&self.doc, namespace)?.is_empty() {
                    bail!("workspace_mismatch: bootstrap only an empty workspace or import its own workspace id");
                }
            }
        }
        let candidate = if adopting { remote.fork() } else { self.doc.fork() };
        // Reject conflicting immutable IDs before a LWW map could obscure one.
        let mut expected_records = BTreeMap::new();
        for namespace in MAPS {
            let local = if adopting { BTreeMap::new() } else { read_map(&self.doc, namespace)? };
            let mut expected = local.clone();
            for (id, value) in read_map(&remote, namespace)? {
                if let Some(previous) = local.get(&id)
                    && previous != &value
                {
                    bail!("idempotency_conflict: imported immutable {namespace} record differs for {id}");
                }
                if *namespace == "operations" && !local.contains_key(&id) {
                    if let Some(branch) = &self.branch
                        && !id.starts_with(&format!("branch/{}/", branch.id))
                    {
                        bail!("thread_mismatch: operation outside the selected Thread");
                    }
                    let scope = self.branch.as_ref().map_or(remote_id, |branch| &branch.id);
                    deltas.push(thread::Delta::from_record(&remote, scope, &id, &value)?);
                }
                expected.insert(id, value);
            }
            expected_records.insert(*namespace, expected);
        }
        let before = self.doc.oplog_vv();
        if !adopting {
            candidate.import(&bytes)?;
        }
        if candidate.export_pending_updates()?.is_some() {
            bail!("invalid_params: unresolved sync dependencies");
        }
        for (namespace, expected) in expected_records {
            if read_map(&candidate, namespace)? != expected {
                bail!("idempotency_conflict: import deletes or overwrites immutable {namespace} records");
            }
        }
        self.validate_project_at(&candidate, remote_id, |_| true)?;
        // Validation uses an isolated fork so malformed imports cannot destroy
        // the live service's ephemeral undo stacks before SQLite admission.
        if adopting {
            self.doc = candidate;
            self.workspace_id = remote_id.into();
            self.undo.clear();
        } else {
            self.doc.import_with(&bytes, "rigged/import")?;
        }
        Ok(json!({"workspace_id":self.workspace_id,"changed":before!=self.doc.oplog_vv(),
            "documents":self.document_metadata()?}))
    }

    fn validate_capture(&self, input: &Value, doc: &LoroDoc, range: &OriginalRange) -> Result<()> {
        if input.get("_client").is_some() && range.start == range.end {
            bail!("invalid_params: empty selection")
        }
        if let Some(expected) = optional_string(input, "source_hash")?
            && self.document_view(doc, &range.document_id)?.content_hash != expected
        {
            bail!("source_mismatch: captured text differs")
        }
        if optional_string(input, "quote")?.is_some_and(|q| q != range.quote) {
            bail!("source_mismatch: selected quotation differs")
        }
        Ok(())
    }

    fn create_annotation(&mut self, input: &Value) -> Result<Value> {
        let body = string(input, "body")?;
        validate_text(body, MAX_BODY, "annotation body")?;
        if body.trim().is_empty() {
            bail!("invalid_params: annotation body must not be empty");
        }
        let version = string(input, "version")?;
        let historical = self.at_version(version)?;
        let original = self.original_range(
            &historical,
            string(input, "document_id")?,
            integer(input, "start")?,
            integer(input, "end")?,
        )?;
        self.validate_capture(input, &historical, &original)?;
        let id = uuid();
        let annotation = AnnotationRecord {
            annotation_id: id.clone(),
            body: body.into(),
            author: author(input)?,
            original,
            git_head: optional_string(input, "git_head")?.map(str::to_owned),
            git_index: optional_string(input, "index")?.map(str::to_owned),
            semantic: input.get("semantic").cloned().unwrap_or(Value::Null),
            created_at: now(),
        };
        checked(serde_json::to_value(&annotation)?)?;
        insert_record(&self.doc, "annotations", &id, &serde_json::to_value(annotation)?)?;
        self.doc.commit_with(CommitOptions::new().origin("rigged/meta"));
        self.annotation_view(&self.doc, &id)
    }

    fn reply(&mut self, input: &Value) -> Result<Value> {
        let id = string(input, "annotation_id")?;
        require_record(&self.doc, "annotations", id)?;
        let body = string(input, "body")?;
        validate_text(body, MAX_BODY, "reply body")?;
        if body.trim().is_empty() {
            bail!("invalid_params: reply body must not be empty");
        }
        insert_record(
            &self.doc,
            "replies",
            string(input, "op_id")?,
            &json!({
                "reply_id":string(input,"op_id")?,"annotation_id":id,"body":body,
                "author":author(input)?,"created_at":now(),
            }),
        )?;
        self.doc.commit_with(CommitOptions::new().origin("rigged/meta"));
        self.annotation_view(&self.doc, id)
    }

    fn observed(&self, input: &Value) -> Result<LoroDoc> {
        self.observed_version(optional_string(input, "observed_version")?)
    }

    fn observed_version(&self, version: Option<&str>) -> Result<LoroDoc> {
        match version {
            Some(v) => self.at_version(v),
            None => Ok(self.doc.clone()),
        }
    }

    fn rebind(&mut self, input: &Value) -> Result<Value> {
        let id = string(input, "annotation_id")?;
        require_record(&self.doc, "annotations", id)?;
        let supersedes = claim_ids(input, "supersedes")?;
        let observed = self.observed(input)?;
        require_record(&observed, "annotations", id)?;
        validate_supersedes(&observed, "bindings", id, &supersedes)?;
        let historical = self.at_version(string(input, "version")?)?;
        let target = self.original_range(
            &historical,
            string(input, "document_id")?,
            integer(input, "start")?,
            integer(input, "end")?,
        )?;
        self.validate_capture(input, &historical, &target)?;
        insert_record(
            &self.doc,
            "bindings",
            string(input, "op_id")?,
            &json!({
                "claim_id":string(input,"op_id")?,"annotation_id":id,"target":target,
                "supersedes":supersedes,"evidence":input.get("evidence").cloned().unwrap_or(json!({"kind":"explicit"})),
                "author":author(input)?,"created_at":now(),
            }),
        )?;
        self.doc.commit_with(CommitOptions::new().origin("rigged/meta"));
        self.annotation_view(&self.doc, id)
    }

    fn set_status(&mut self, input: &Value) -> Result<Value> {
        let id = string(input, "annotation_id")?;
        require_record(&self.doc, "annotations", id)?;
        let status = string(input, "status")?;
        if !matches!(status, "open" | "resolved") {
            bail!("invalid_params: status must be open or resolved");
        }
        let observed = self.observed(input)?;
        require_record(&observed, "annotations", id)?;
        let supersedes = if input.get("supersedes").is_some() {
            claim_ids(input, "supersedes")?
        } else {
            active_claims(&observed, "statuses", id)?.into_iter().map(|(id, _)| id).collect()
        };
        validate_supersedes(&observed, "statuses", id, &supersedes)?;
        let observed_reply_ids: Vec<String> = read_map(&observed, "replies")?
            .into_iter()
            .filter(|(_, reply)| reply["annotation_id"].as_str() == Some(id))
            .map(|(id, _)| id)
            .collect();
        insert_record(
            &self.doc,
            "statuses",
            string(input, "op_id")?,
            &json!({
                "claim_id":string(input,"op_id")?,"annotation_id":id,"status":status,
                "supersedes":supersedes,"observed_reply_ids":observed_reply_ids,
                "author":author(input)?,"created_at":now(),
            }),
        )?;
        self.doc.commit_with(CommitOptions::new().origin("rigged/meta"));
        self.annotation_view(&self.doc, id)
    }

    fn validate_project_at(
        &self,
        doc: &LoroDoc,
        workspace_id: &str,
        refresh: impl Fn(&str) -> bool,
    ) -> Result<WorkspaceSnapshot> {
        let identity = require_record(doc, "identity", "workspace")?;
        if identity["workspace_id"].as_str() != Some(workspace_id) || identity["format"].as_str() != Some(FORMAT) {
            bail!("workspace_mismatch: envelope identity does not match the replicated workspace");
        }
        let mut documents = BTreeMap::new();
        for id in read_map(doc, "documents")?.into_keys() {
            let previous = self.snapshot.documents.get(&id);
            let document = match previous {
                Some(document) if !refresh(&id) => Arc::clone(document),
                _ => DocumentSnapshot::project(doc, &id, previous)?,
            };
            documents.insert(id, document);
        }
        let mut attachments = thread_index::ThreadDirectory::default();
        for (id, record) in read_map(doc, "annotations")? {
            let annotation: AnnotationRecord =
                serde_json::from_value(record).context("invalid_params: invalid replicated annotation")?;
            if annotation.annotation_id != id {
                bail!("invalid_params: annotation identity mismatch");
            }
            require_record(doc, "documents", &annotation.original.document_id)?;
            validate_text(&annotation.body, MAX_BODY, "replicated annotation body")?;
            validate_original_range(doc, workspace_id, &annotation.original)?;
            attachments.original(annotation.original.document_id, id);
        }
        for namespace in ["bindings", "statuses", "replies"] {
            let records = read_map(doc, namespace)?;
            for record in records.values() {
                let id = string(record, "annotation_id")?;
                require_record(doc, "annotations", id)?;
                if namespace != "replies" {
                    validate_supersedes(doc, namespace, id, &claim_ids(record, "supersedes")?)?;
                    if namespace == "bindings" {
                        let target: OriginalRange = serde_json::from_value(record["target"].clone())?;
                        validate_original_range(doc, workspace_id, &target)?;
                    } else if !matches!(record["status"].as_str(), Some("open" | "resolved")) {
                        bail!("invalid_params: invalid replicated annotation status");
                    }
                } else {
                    validate_text(string(record, "body")?, MAX_BODY, "replicated reply")?;
                }
            }
            if namespace != "replies" {
                validate_claim_dag(&records, namespace)?;
            }
            if namespace == "bindings" {
                attachments.bind(records)?;
            }
        }
        let scope = self.branch.as_ref().map_or(workspace_id, |branch| &branch.id);
        Ok(WorkspaceSnapshot { version: version_of(scope, doc), documents, attachments })
    }
}

fn text_root(id: &str) -> String {
    format!("text:{id}")
}
fn default_range_policy() -> String {
    "surviving-origin-span-excluding-outer-insertions".into()
}
fn map_root(namespace: &str) -> String {
    format!("rigged.{namespace}")
}
fn version_frontiers(expected: &str, version: &str) -> Result<Frontiers> {
    let (workspace, encoded) = version.split_once(':').context("invalid_params: invalid version token")?;
    if workspace != expected {
        bail!("invalid_params: version belongs to another workspace");
    }
    Frontiers::decode(&BASE64.decode(encoded).context("invalid_params: invalid version encoding")?)
        .context("invalid_params: invalid version frontiers")
}

fn version_of(workspace: &str, doc: &LoroDoc) -> String {
    format!("{workspace}:{}", BASE64.encode(doc.state_frontiers().encode()))
}
fn uuid() -> String {
    Uuid::new_v4().to_string()
}
fn now() -> String {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis().to_string()
}
fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn checked(value: Value) -> Result<Value> {
    if serde_json::to_vec(&value)?.len() > MAX_RESULT {
        bail!("invalid_params: serialized workspace result exceeds the JSON frame budget");
    }
    Ok(value)
}
fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value.get(key).and_then(Value::as_str).ok_or_else(|| anyhow!("invalid_params: {key} must be a string"))
}
fn optional_string<'a>(value: &'a Value, key: &str) -> Result<Option<&'a str>> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        _ => bail!("invalid_params: {key} must be a string"),
    }
}
fn integer(value: &Value, key: &str) -> Result<usize> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| anyhow!("invalid_params: {key} must be a nonnegative byte offset"))
}
fn author(value: &Value) -> Result<String> {
    let author = optional_string(value, "author")?.unwrap_or("editor/unknown");
    validate_text(author, 256, "author")?;
    Ok(author.into())
}
fn validate_text(text: &str, limit: usize, label: &str) -> Result<()> {
    if text.len() > limit {
        bail!("invalid_params: {label} exceeds {limit} bytes");
    }
    if text.contains('\0') {
        bail!("invalid_params: {label} contains NUL");
    }
    Ok(())
}
fn check_identifier(id: &str, label: &str) -> Result<()> {
    if id.is_empty() || id.len() > 256 || id.chars().any(char::is_control) {
        bail!("invalid_params: invalid {label}");
    }
    Ok(())
}
fn validate_path(path: &str) -> Result<()> {
    if path.is_empty()
        || path.len() > 4096
        || path.contains('\\')
        || path.contains('\0')
        || path.split('/').any(|part| part.is_empty() || part == ".")
        || Path::new(path).components().any(|c| !matches!(c, Component::Normal(_)))
    {
        bail!("invalid_params: path must be a clean relative project path");
    }
    Ok(())
}
fn validate_range(text: &str, start: usize, end: usize) -> Result<()> {
    if start > end || end > text.len() || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
        bail!("invalid_params: range must be ordered UTF-8 byte boundaries within the document");
    }
    Ok(())
}
fn read_map(doc: &LoroDoc, namespace: &str) -> Result<BTreeMap<String, Value>> {
    let mut result = BTreeMap::new();
    let mut error = None;
    doc.get_map(map_root(namespace)).for_each(|key, value| {
        match value.into_value().ok().and_then(|v| v.into_string().ok()) {
            Some(encoded) => match serde_json::from_str(encoded.as_str()) {
                Ok(value) => {
                    result.insert(key.to_owned(), value);
                }
                Err(e) => error = Some(anyhow!("invalid_params: invalid replicated {namespace} JSON: {e}")),
            },
            None => {
                error = Some(anyhow!("invalid_params: replicated {namespace} records must be immutable JSON strings"))
            }
        }
    });
    if let Some(error) = error {
        return Err(error);
    }
    Ok(result)
}
fn read_record(doc: &LoroDoc, namespace: &str, id: &str) -> Result<Option<Value>> {
    let Some(value) = doc.get_map(map_root(namespace)).get(id) else {
        return Ok(None);
    };
    let encoded = value
        .into_value()
        .ok()
        .and_then(|v| v.into_string().ok())
        .context("invalid_params: replicated record must be a JSON string")?;
    Ok(Some(serde_json::from_str(encoded.as_str()).context("invalid_params: invalid replicated record JSON")?))
}
fn require_record(doc: &LoroDoc, namespace: &str, id: &str) -> Result<Value> {
    read_record(doc, namespace, id)?.ok_or_else(|| anyhow!("not_found: {namespace} record {id} does not exist"))
}
fn insert_record(doc: &LoroDoc, namespace: &str, id: &str, value: &Value) -> Result<()> {
    if let Some(previous) = read_record(doc, namespace, id)? {
        if previous != *value {
            bail!("idempotency_conflict: immutable {namespace} record already exists with different content");
        }
        return Ok(());
    }
    doc.get_map(map_root(namespace)).insert(id, serde_json::to_string(value)?)?;
    Ok(())
}
fn claim_ids(value: &Value, key: &str) -> Result<Vec<String>> {
    match value.get(key) {
        None => Ok(vec![]),
        Some(value) => {
            serde_json::from_value(value.clone()).context("invalid_params: supersedes must be a list of claim ids")
        }
    }
}
fn validate_supersedes(doc: &LoroDoc, namespace: &str, annotation: &str, ids: &[String]) -> Result<()> {
    for id in ids {
        let claim = require_record(doc, namespace, id)?;
        if claim["annotation_id"].as_str() != Some(annotation) {
            bail!("invalid_params: superseded claim belongs to another annotation");
        }
    }
    Ok(())
}
fn validate_claim_dag(records: &BTreeMap<String, Value>, namespace: &str) -> Result<()> {
    let mut remaining: BTreeMap<String, BTreeSet<String>> = records
        .iter()
        .map(|(id, record)| Ok((id.clone(), claim_ids(record, "supersedes")?.into_iter().collect())))
        .collect::<Result<_>>()?;
    while !remaining.is_empty() {
        let ready: BTreeSet<String> =
            remaining.iter().filter(|(_, parents)| parents.is_empty()).map(|(id, _)| id.clone()).collect();
        if ready.is_empty() {
            bail!("invalid_params: cyclic or missing superseded claims in {namespace}");
        }
        remaining.retain(|id, _| !ready.contains(id));
        for parents in remaining.values_mut() {
            parents.retain(|id| !ready.contains(id));
        }
    }
    Ok(())
}
fn active_claims(doc: &LoroDoc, namespace: &str, annotation: &str) -> Result<Vec<(String, Value)>> {
    let claims: Vec<_> = read_map(doc, namespace)?
        .into_iter()
        .filter(|(_, v)| v["annotation_id"].as_str() == Some(annotation))
        .collect();
    unsuperseded(claims)
}

fn unsuperseded(claims: Vec<(String, Value)>) -> Result<Vec<(String, Value)>> {
    let superseded: BTreeSet<String> = claims
        .iter()
        .map(|(_, v)| claim_ids(v, "supersedes"))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    Ok(claims.into_iter().filter(|(id, _)| !superseded.contains(id)).collect())
}

impl Workspace {
    fn projected(&self, doc: &LoroDoc, id: &str) -> Result<Arc<DocumentSnapshot>> {
        let previous = self.snapshot.documents.get(id);
        if self.snapshot.version == version_of(self.scope(), doc) {
            return previous.cloned().with_context(|| format!("not_found: documents record {id} does not exist"));
        }
        DocumentSnapshot::project(doc, id, previous)
    }

    fn document_view(&self, doc: &LoroDoc, id: &str) -> Result<DocumentView> {
        Ok(self.projected(doc, id)?.view(id, version_of(self.scope(), doc)))
    }

    fn original_range(&self, doc: &LoroDoc, id: &str, start: usize, end: usize) -> Result<OriginalRange> {
        let view = self.projected(doc, id)?;
        let quote = view.text_in(start, end)?;
        if end - start > MAX_SELECTION {
            bail!("invalid_params: annotation selection exceeds 64 KiB");
        }
        let index = &view.text;
        let first = index.byte_to_char(start);
        let last = index.byte_to_char(end);
        let text = doc.get_text(text_root(id));
        let start_cursor =
            text.get_cursor(first, Side::Right).context("invalid_params: cannot anchor selection start")?;
        let end_cursor = text.get_cursor(last, Side::Left).context("invalid_params: cannot anchor selection end")?;
        let mut origins: Vec<OriginSpan> = Vec::new();
        for position in first..last {
            if let Some(id) = text.get_cursor(position, Side::Middle).and_then(|c| c.id) {
                let peer = id.peer.to_string();
                if let Some(previous) = origins.last_mut()
                    && previous.peer == peer
                    && previous.end == id.counter
                {
                    previous.end += 1;
                    continue;
                }
                origins.push(OriginSpan { peer, start: id.counter, end: id.counter + 1 });
            }
        }
        Ok(OriginalRange {
            document_id: id.into(),
            path: view.path.clone(),
            version: version_of(self.scope(), doc),
            start,
            end,
            quote: quote.to_string(),
            start_cursor: BASE64.encode(start_cursor.encode()),
            end_cursor: BASE64.encode(end_cursor.encode()),
            range_policy: default_range_policy(),
            origins,
        })
    }
}

fn validate_original_range(doc: &LoroDoc, workspace: &str, range: &OriginalRange) -> Result<()> {
    require_record(doc, "documents", &range.document_id)?;
    validate_text(&range.quote, MAX_SELECTION, "original quote")?;
    if range.start > range.end
        || range.end - range.start != range.quote.len()
        || range.range_policy != default_range_policy()
    {
        bail!("invalid_params: invalid original annotation range");
    }
    let (id, encoded) = range.version.split_once(':').context("invalid_params: invalid annotation version")?;
    if id != workspace && !read_record(doc, "identity", id)?.is_some_and(|v| v["thread_id"] == id) {
        bail!("workspace_mismatch: annotation version belongs to another workspace");
    }
    Frontiers::decode(&BASE64.decode(encoded)?)?;
    let container = doc.get_text(text_root(&range.document_id)).id();
    for encoded in [&range.start_cursor, &range.end_cursor] {
        let cursor = Cursor::decode(&BASE64.decode(encoded)?)?;
        if cursor.container != container {
            bail!("invalid_params: annotation cursor belongs to another document");
        }
    }
    let mut count = 0usize;
    for span in &range.origins {
        span.peer.parse::<u64>().context("invalid_params: invalid insertion peer")?;
        if span.start < 0 || span.end < span.start {
            bail!("invalid_params: invalid insertion identity span");
        }
        count = count.checked_add((span.end - span.start) as usize).context("invalid_params: oversized origin span")?;
        if count > MAX_SELECTION {
            bail!("invalid_params: oversized origin spans");
        }
    }
    if count != range.quote.chars().count() {
        bail!("invalid_params: original insertion identities do not match quote length");
    }
    Ok(())
}

impl Workspace {
    fn resolve_range(&self, doc: &LoroDoc, range: &OriginalRange) -> Result<Value> {
        let view = self.projected(doc, &range.document_id)?;
        self.resolve_in(doc, range, &view)
    }

    fn resolve_in(&self, doc: &LoroDoc, range: &OriginalRange, view: &DocumentSnapshot) -> Result<Value> {
        let index = &view.text;
        let start = Cursor::decode(&BASE64.decode(&range.start_cursor)?)?;
        let end = Cursor::decode(&BASE64.decode(&range.end_cursor)?)?;
        let (start, end) = match (doc.get_cursor_pos(&start), doc.get_cursor_pos(&end)) {
            (Ok(start), Ok(end)) => (start.current.pos, end.current.pos),
            _ => {
                return Ok(json!({"status":"unavailable_history","document_id":range.document_id,"path":view.path}));
            }
        };
        let text = doc.get_text(text_root(&range.document_id));
        let mut surviving = 0usize;
        let mut total = 0usize;
        let mut first_surviving = usize::MAX;
        let mut last_surviving = 0usize;
        for span in &range.origins {
            let peer = span.peer.parse::<u64>().context("invalid_params: invalid origin peer")?;
            for counter in span.start..span.end {
                total += 1;
                let cursor = Cursor::new(Some(loro::ID { peer, counter }), text.id(), Side::Middle, 0);
                if let Ok(position) = doc.get_cursor_pos(&cursor)
                    && position.update.is_none()
                {
                    surviving += 1;
                    first_surviving = first_surviving.min(position.current.pos);
                    last_surviving = last_surviving.max(position.current.pos);
                }
            }
        }
        // Native cursors refer to characters, not universal left/right boundary
        // affinities. Bound a nonempty selection by its surviving origin IDs so an
        // insertion immediately after its last character does not enter the span.
        let (start, end) = if surviving > 0 {
            (first_surviving, last_surviving + 1)
        } else if total > 0 {
            (start, start)
        } else {
            (start, end)
        };
        if start > index.len_chars() || end > index.len_chars() || start > end {
            return Ok(json!({"status":"ambiguous","document_id":range.document_id,"path":view.path}));
        }
        let start = index.char_to_byte(start);
        let end = index.char_to_byte(end);
        let quote = view.text_in(start, end)?.to_string();
        let status = if total > 0 && surviving == 0 {
            "deleted"
        } else if surviving < total {
            "partially_deleted"
        } else if quote == range.quote {
            "present_unchanged"
        } else {
            "present_modified"
        };
        Ok(json!({"status":status,"document_id":range.document_id,"path":view.path,
        "version":version_of(self.scope(),doc),"start":start,"end":end,"quote":quote,
        "original_characters":total,"surviving_original_characters":surviving}))
    }

    fn annotation_view(&self, doc: &LoroDoc, id: &str) -> Result<Value> {
        let annotation: AnnotationRecord = serde_json::from_value(require_record(doc, "annotations", id)?)?;
        let active = active_claims(doc, "bindings", id)?;
        let mut targets = Vec::new();
        if active.is_empty() {
            targets.push(self.resolve_range(doc, &annotation.original)?);
        } else {
            for (_, claim) in &active {
                let target: OriginalRange = serde_json::from_value(claim["target"].clone())?;
                targets.push(self.resolve_range(doc, &target)?);
            }
        }
        let status = if active.len() > 1 {
            "ambiguous".to_owned()
        } else {
            targets.first().and_then(|t| t["status"].as_str()).unwrap_or("unavailable_history").to_owned()
        };
        let statuses = active_claims(doc, "statuses", id)?;
        let status_values: BTreeSet<_> = statuses.iter().filter_map(|(_, v)| v["status"].as_str()).collect();
        let mut workflow =
            if status_values.len() > 1 { "conflicted" } else { status_values.first().copied().unwrap_or("open") };
        let claims: Vec<_> =
            read_map(doc, "bindings")?.into_values().filter(|v| v["annotation_id"].as_str() == Some(id)).collect();
        let replies: Vec<_> =
            read_map(doc, "replies")?.into_values().filter(|v| v["annotation_id"].as_str() == Some(id)).collect();
        let mut reopened_by_reply_ids = BTreeSet::new();
        if workflow == "resolved" {
            for (_, decision) in &statuses {
                let observed: BTreeSet<String> = claim_ids(decision, "observed_reply_ids")?.into_iter().collect();
                for reply in &replies {
                    let reply_id = string(reply, "reply_id")?;
                    if !observed.contains(reply_id) {
                        reopened_by_reply_ids.insert(reply_id.to_owned());
                    }
                }
            }
            if !reopened_by_reply_ids.is_empty() {
                workflow = "open";
            }
        }
        let mut value = serde_json::to_value(annotation)?;
        value["claims"] = claims.into();
        value["replies"] = replies.into();
        value["status"] = workflow.into();
        value["reopened_by_reply_ids"] = serde_json::to_value(reopened_by_reply_ids)?;
        value["status_claims"] = serde_json::to_value(statuses.iter().map(|(_, v)| v).collect::<Vec<_>>())?;
        value["version"] = version_of(self.scope(), doc).into();
        value["resolution"] = json!({"status":status,"targets":targets,
        "claim_ids":active.iter().map(|(id,_)|id).collect::<Vec<_>>()});
        Ok(value)
    }
}

#[cfg(test)]
mod tests;
