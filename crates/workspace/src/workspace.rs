//! Durable, replicated project text and annotations for Teammates.
//!
//! A [`Workspace`] owns a primary [`Thread`] and loads child threads on demand.
//! Each thread projects its Loro history into immutable [documents](Document).
//! SQLite stores checkpoints and operation receipts together. Workspace edits
//! leave project files and editor buffers untouched. Imported assignments never
//! start agents automatically.
//!
//! # Open a workspace and read a selection
//!
//! In a service, acquire the database owner lock before opening either store.
//! This example uses an isolated temporary directory with a single owner.
//!
//! ```
//! use protocol::Method;
//! use serde_json::json;
//! use store::Store;
//! use uuid::Uuid;
//! use workspace::Workspace;
//!
//! # fn main() -> anyhow::Result<()> {
//! let root = tempfile::tempdir()?;
//! let db = root.path().join("project.sqlite");
//! let _store = Store::open_workspace(&db, root.path())?;
//! let mut project = Workspace::open(&db, root.path())?;
//! let initial = project.primary().head().version().clone();
//! project.request(Method::DocumentOpen, json!({
//!     "op_id": Uuid::new_v4(),
//!     "path": "notes.txt",
//!     "text": "aλb"
//! }))?;
//!
//! let thread = project.primary();
//! assert!(thread.snapshot_at(&initial)?.documents().next().is_none());
//! let view = thread.head().documents().next().ok_or_else(|| anyhow::anyhow!("missing file"))?;
//! let pin = view.identifier();
//! assert_eq!(thread.document_at(&pin)?.text_in(1..3)?, "λ");
//! assert!(view.text_in(1..2).is_err());
//! # Ok(())
//! # }
//! ```
//!
//! # Choosing an API
//!
//! - Use [`Workspace::request`] for protocol operations. Browse heads, Delta history
//!   and fork points with [`Method::ThreadRead`], [`Method::ThreadHistory`] and
//!   [`Method::ThreadAncestry`] without opening child documents.
//! - Use [`Workspace::primary`] for the default thread, [`Workspace::thread`]
//!   for either kind, or [`Workspace::child`] when a child is required.
//!   [`Thread::id`] identifies the selection and [`Thread::parent`] returns the
//!   direct parent checkout captured at creation.
//! - [`Thread::head`] is the latest content node. Walk [`ThreadSnapshot::previous_version`]
//!   with [`Thread::snapshot_at`]. [`Thread::current_version`] includes service records.
//! - Fork through [`Method::ThreadFork`] with a stable operation ID. Use
//!   [`Thread::stage_fork`] only to include the fork in a larger transaction.
//! - Pair a [`DocumentView`] with its version when querying [`Thread::annotations_in`].
//!   All selection offsets count UTF-8 bytes in that version.
//! - Use [`Thread::validate_text_base`] before preparing a proposed edit.
//!   Selective undo is local to a document and session. Its effects persist,
//!   but reopening the database starts with empty undo stacks.
//! - Search across threads with [`Workspace::memory`] and review changes with
//!   [`Workspace::integration`].

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use loro::{CommitOptions, ExportMode, Frontiers, LoroDoc};
use protocol::{MAX_BUFFER_BYTES, MAX_FRAME_BYTES, Method, parse_uuid, stable_uuid};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub use self::memory::EVIDENCE_SCHEMA;
pub use self::projection::ThreadSnapshot;

mod actor;
mod anchor;
mod annotation;
mod context;
mod crdt;
mod document;
mod integration;
mod legacy;
mod memory;
mod mutation;
mod projection;
mod review;
mod thread;

use anchor::{AnchoredRange, validate_anchored_range};
use annotation::AnnotationRecord;
pub use annotation::{AnnotationSpan, Attachment};
use document::DocumentRecord;
pub use document::{Document, DocumentView, Edit};
use mutation::{Claim, Mutation, MutationOrigin, Rename, TextChange};
pub use protocol::{
    Actor, ActorId, AnnotationId, ClaimId, ClientId, ContextId, DeltaId, DocumentId, Identifier,
    OperationId, ReplicaId, ReplyId, RootId, RunId, TaskId, ThreadId, Version, VersionScope,
    WorkspaceId,
};
pub use thread::Thread;

const MAX_RESULT: usize = MAX_FRAME_BYTES - 2048;
const MAX_BODY: usize = 64 * 1024;
const MAX_SELECTION: usize = 64 * 1024;
const FORMAT: &str = "teammates-workspace-v2";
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

#[derive(Clone)]
struct WorkspaceContext {
    root: PathBuf,
    workspace_id: WorkspaceId,
    replica_id: ReplicaId,
    local_name: String,
}

fn observer_connection(db: &Path) -> Result<Connection> {
    let connection = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(std::time::Duration::from_secs(3))?;
    Ok(connection)
}

fn open_connection(db: &Path) -> Result<Connection> {
    let connection = Connection::open(db)?;
    connection.busy_timeout(Duration::from_secs(3))?;
    connection.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;")?;
    Ok(connection)
}

/// Owns a project's primary [thread](Thread), lazily loaded branches, and memory index.
///
/// Use [`Self::request`] for protocol dispatch or [`Self::primary`] for typed reads.
pub struct Workspace {
    memory: memory::Memory,
    primary: Thread,
    branches: BTreeMap<ThreadId, Thread>,
}

impl Workspace {
    /// Opens or restores the primary thread for the canonical project `root`.
    ///
    /// Hold the external owner lock and initialize `db` with [`store::Store::open`]
    /// first. Opening runs workspace migrations and validates the restored snapshot.
    ///
    /// # Errors
    ///
    /// Fails if the root is unavailable, the database belongs to another root,
    /// the schema or snapshot is incompatible, or storage or validation fails.
    pub fn open(db: &Path, root: &Path) -> Result<Self> {
        let root = fs::canonicalize(root).context("invalid_params: unavailable project root")?;
        let mut connection = open_connection(db)?;
        let saved_root: String = connection
            .query_row(
                "SELECT value FROM metadata WHERE key='project_root'",
                [],
                |r| r.get(0),
            )
            .context("storage: initialize the legacy store before the workspace")?;
        if saved_root != root.to_string_lossy() {
            bail!("root_mismatch: workspace database belongs to another project root");
        }
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(include_str!("../../../migrations/002_workspace.sql"))?;
        tx.execute_batch(include_str!(
            "../../../migrations/017_workspace_reviews.sql"
        ))?;
        let schema: String = tx.query_row(
            "SELECT value FROM workspace_meta WHERE key='schema_version'",
            [],
            |r| r.get(0),
        )?;
        if !matches!(
            schema.as_str(),
            "1" | "2" | "5" | protocol::WORKSPACE_SCHEMA
        ) {
            bail!("storage: unsupported workspace schema {schema}");
        }
        // Migration 003 backfills all changes into the legacy feed. Once branches
        // exist only the scoped triggers in 008 may publish new changes.
        if matches!(schema.as_str(), "1" | "2") {
            tx.execute_batch(include_str!("../../../migrations/003_shared.sql"))?;
        }
        let replica_id = match tx
            .query_row(
                "SELECT value FROM workspace_meta WHERE key='replica_id'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            Some(id) => ReplicaId::parse(&id, "replica_id")?,
            None => {
                let id = ReplicaId::from(Uuid::new_v4());
                tx.execute(
                    "INSERT INTO workspace_meta VALUES ('replica_id',?)",
                    [id.to_string()],
                )?;
                id
            }
        };
        let state: Option<(String, Vec<u8>)> = tx
            .query_row(
                "SELECT workspace_id,snapshot FROM workspace_state WHERE singleton=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let doc = LoroDoc::new(); // Fresh process peer; never reuse a concurrent writer's peer.
        let workspace_id = match state {
            Some((id, snapshot)) => {
                doc.import(&snapshot)?;
                if require_record(&doc, "identity", "workspace")?["format"] != FORMAT {
                    bail!(
                        "unsupported_format: this workspace predates UUID keys. Open a new database and retain the original for export"
                    );
                }
                WorkspaceId::parse(&id, "workspace_id")?
            }
            None => {
                let id = WorkspaceId::from(Uuid::new_v4());
                insert_record(
                    &doc,
                    "identity",
                    "workspace",
                    &json!({"workspace_id":id,"format":FORMAT}),
                )?;
                doc.commit_with(CommitOptions::new().origin("teammates/meta"));
                tx.execute(
                    "INSERT INTO workspace_state VALUES (1,?,?,?)",
                    params![
                        id.to_string(),
                        doc.export(ExportMode::Snapshot)?,
                        Version::current(VersionScope::primary(id), &doc).to_string(),
                    ],
                )?;
                // A schema-only database already has migration 014's tables, but
                // its primary version exists only after creating the first LoroDoc.
                if schema == protocol::WORKSPACE_SCHEMA {
                    tx.execute(
                        "INSERT INTO thread_metadata(kind,version,created_at,updated_at)
                         SELECT 'primary',version,?1,?1 FROM workspace_state WHERE singleton=1",
                        [now()],
                    )?;
                }
                id
            }
        };
        if schema == "1" {
            thread::upgrade(&tx, workspace_id)?;
        }
        if matches!(schema.as_str(), "1" | "2") {
            tx.execute_batch(include_str!("../../../migrations/008_thread_tree.sql"))?;
        }
        if schema != protocol::WORKSPACE_SCHEMA {
            tx.execute_batch(include_str!("../../../migrations/014_thread_metadata.sql"))?;
        }
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS monitored_file_deltas
             ON thread_deltas(thread_id, json_extract(metadata,'$.file_id'), sequence) WHERE source='local';",
        )?;
        tx.commit()?;
        Self::restore_workspace(connection, root, workspace_id, replica_id, doc)
    }

    /// Restore a read-only projection for staging atomic, colocated Thread forks.
    pub fn observe(db: &Path, root: &Path) -> Result<Self> {
        let connection = observer_connection(db)?;
        connection.execute_batch("BEGIN")?;
        let (id, snapshot, replica): (String, Vec<u8>, String) = connection.query_row(
            "SELECT workspace_id,snapshot,(SELECT value FROM workspace_meta WHERE key='replica_id')
             FROM workspace_state WHERE singleton=1 AND (SELECT value FROM metadata WHERE key='project_root')=?",
            [root.to_string_lossy().as_ref()], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
        ).context("root_mismatch: no workspace checkpoint at this root")?;
        let doc = LoroDoc::new();
        doc.import(&snapshot)?;
        let workspace = Self::restore_workspace(
            connection,
            root.to_path_buf(),
            WorkspaceId::parse(&id, "workspace_id")?,
            ReplicaId::parse(&replica, "replica_id")?,
            doc,
        )?;
        workspace.primary.connection.execute_batch("COMMIT")?;
        Ok(workspace)
    }

    fn restore_workspace(
        connection: Connection,
        root: std::path::PathBuf,
        workspace_id: WorkspaceId,
        replica_id: ReplicaId,
        doc: LoroDoc,
    ) -> Result<Self> {
        let context = Arc::new(WorkspaceContext {
            root,
            workspace_id,
            local_name: format!("uid:{}", rustix::process::geteuid().as_raw()),
            replica_id,
        });
        Ok(Self {
            primary: Thread::restore(connection, context, doc, None)?,
            branches: BTreeMap::new(),
            memory: memory::Memory::default(),
        })
    }

    pub fn clear_observed_branches(&mut self) -> Result<()> {
        anyhow::ensure!(
            self.primary.connection.is_readonly("main")?,
            "expected read-only observer"
        );
        self.branches.clear();
        Ok(())
    }

    /// Canonical project directory for local language server mirrors.
    pub fn root(&self) -> &Path {
        &self.primary.context.root
    }

    /// Borrows the default thread for reads at its head or a retained version.
    pub fn primary(&self) -> &Thread {
        &self.primary
    }

    /// Borrows the default thread for mutations and queries that populate indexes.
    pub fn primary_mut(&mut self) -> &mut Thread {
        &mut self.primary
    }

    /// Dispatches a protocol request to the primary thread or the specified `thread_id`.
    ///
    /// Use [`Self::memory`] and [`Self::integration`] for operations requiring
    /// additional services. For retried writes, preserve the original `op_id` and input.
    ///
    /// # Errors
    ///
    /// Returns routing, validation, execution, or persistence errors from the selected thread.
    pub fn request(&mut self, method: Method, input: Value) -> Result<Value> {
        if method.is_thread_query() {
            let input = if input.is_null() { json!({}) } else { input };
            if !input.is_object() {
                bail!("invalid_params: params must be an object");
            }
            validate_ids(&input)?;
            return self.primary.thread_query(method, &input);
        }
        if let Some(id) = self.requested_child(&input)? {
            return self.load_child(id)?.request_child(method, input, None);
        }
        self.primary.request(method, input)
    }
}

impl Thread {
    /// Returns the persistent ID of this database replica, shared by its branches.
    pub fn replica_id(&self) -> String {
        self.context.replica_id.to_string()
    }

    /// Check a proposal base before a separate application journal is prepared.
    /// Mutation entry points repeat this check before writing native text ops.
    ///
    /// # Errors
    ///
    /// Rejects an unavailable base, a changed content hash, or an intervening text
    /// operation on this document, even if an undo restored the original bytes.
    pub fn validate_text_base(&self, document_id: &str, base_version: &str) -> Result<()> {
        let current = self.projected(&self.doc, document_id)?;
        self.validate_base(document_id, &current, &Version::parse(base_version)?)
    }

    /// Reads every document at an exact revision, including disputed and retired files.
    /// Pass `None` for the current revision or use [`ThreadSnapshot::documents`]
    /// to read a content node without resolving a revision.
    ///
    /// # Errors
    ///
    /// Fails if the revision or any document cannot be resolved.
    pub fn documents(&self, version: Option<&str>) -> Result<Vec<DocumentView>> {
        let doc = self.observed_version(version)?;
        read_map::<DocumentId>(&doc, "documents")?
            .keys()
            .map(|id| self.document_view(&doc, &id.to_string()))
            .collect()
    }

    /// Reads a document by ID and pairs it with the observed version.
    /// Pass `None` for the current head. The returned [`DocumentView`] owns an
    /// [`Arc<Document>`] and its observed version. Clones share the same buffer.
    ///
    /// # Errors
    ///
    /// Fails if the version or document cannot be resolved.
    pub fn document(&self, id: &str, version: Option<&str>) -> Result<DocumentView> {
        let doc = self.observed_version(version)?;
        self.document_view(&doc, id)
    }

    /// Reopens a [`DocumentView::identifier`] against this thread's retained history.
    /// The checkout validates the version namespace and fork lineage.
    pub fn document_at(&self, pin: &Identifier<DocumentId>) -> Result<DocumentView> {
        self.document_view(&self.checkout(&pin.version)?, &pin.uuid.to_string())
    }

    /// Visits each annotation as it appeared at `version`.
    ///
    /// # Errors
    ///
    /// Stops at the first version, projection, or callback error. Earlier callback
    /// side effects are preserved.
    pub fn visit_annotations(
        &self,
        version: &str,
        mut visit: impl FnMut(Value) -> Result<()>,
    ) -> Result<()> {
        let doc = self.at_version(version)?;
        for id in read_map::<AnnotationId>(&doc, "annotations")?.keys() {
            visit(self.annotation_view(&doc, &id.to_string())?)?;
        }
        Ok(())
    }

    /// Resolves a discussion by annotation ID at `version` or the current head.
    ///
    /// # Errors
    ///
    /// Fails if the ID, version, or stored annotation cannot be resolved.
    pub fn annotation(&self, id: &str, version: Option<&str>) -> Result<Value> {
        AnnotationId::parse(id, "annotation_id")?;
        let doc = self.observed_version(version)?;
        self.annotation_view(&doc, id)
    }

    /// Trusted service integration for replicated assignment/task records.
    /// Merely importing or reading a record never dispatches work.
    ///
    /// # Errors
    ///
    /// Fails for namespaces other than `assignments` and `task_events`, invalid
    /// UUIDs, conflicting retries, or a failed write.
    pub fn put_record(&mut self, namespace: &str, id: &str, value: Value) -> Result<()> {
        if !matches!(namespace, "assignments" | "task_events") {
            bail!("invalid_params: unsupported service record namespace");
        }
        parse_uuid(id, "record id")?;
        self.request(
            Method::WorkspaceRecord,
            json!({
                "op_id": stable_uuid(namespace, id), "namespace": namespace,
                "record_id": id, "value": value,
            }),
        )?;
        Ok(())
    }

    /// Reads the current values in `assignments` or `task_events` without dispatching work.
    ///
    /// # Errors
    ///
    /// Fails for other namespaces or unreadable records.
    pub fn records(&self, namespace: &str) -> Result<Vec<Value>> {
        if !matches!(namespace, "assignments" | "task_events") {
            bail!("invalid_params: unsupported service record namespace");
        }
        Ok(read_wire_map(&self.doc, namespace)?.into_values().collect())
    }

    /// Returns a subscription checkpoint containing the stream, sequence, and version.
    /// Resume changes against the same stream. Branches have distinct streams.
    ///
    /// # Errors
    ///
    /// Fails if the publication sequence cannot be read.
    pub fn cursor(&self) -> Result<Value> {
        if let Some(child) = self.child_id() {
            return self.branch_cursor(child);
        }
        let sequence: i64 = self.connection.query_row(
            "SELECT coalesce(max(sequence),0) FROM publications",
            [],
            |r| r.get(0),
        )?;
        Ok(
            json!({"stream_id":self.context.replica_id,"workspace_id":self.context.workspace_id,"sequence":sequence,"version":self.current_version()}),
        )
    }

    fn changes(&self, input: &Value) -> Result<Value> {
        let mut head = self.cursor()?;
        let after = integer(input, "after")? as i64;
        if input["stream_id"] != head["stream_id"]
            || after < 0
            || after > head["sequence"].as_i64().unwrap()
        {
            bail!("resnapshot: invalid stream or cursor")
        }
        if let Some(child) = self.child_id() {
            return self.branch_changes(child, after, head);
        }
        let mut sql = self.connection.prepare(
            "SELECT sequence,method,after_version,client,coalesce(external_id,c.op_id),
                    document_id,annotation_id,subject
             FROM publications c LEFT JOIN shared_operations USING(op_id)
             WHERE sequence>? ORDER BY sequence LIMIT 64",
        )?;
        let mut rows = sql
            .query_map([after], |r| {
                Ok(json!({
                    "sequence":r.get::<_,i64>(0)?, "method":r.get::<_,String>(1)?,
                    "version":r.get::<_,String>(2)?, "client_instance_id":r.get::<_,Option<String>>(3)?,
                    "op_id":r.get::<_,Option<String>>(4)?, "document_id":r.get::<_,Option<String>>(5)?,
                    "annotation_id":r.get::<_,Option<String>>(6)?, "subject":r.get::<_,Option<String>>(7)?
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for event in &mut rows {
            legacy::reference(&mut event["op_id"])?;
            legacy::reference(&mut event["client_instance_id"])?;
        }
        head["events"] = rows.into();
        checked(head)
    }

    /// Looks up an annotation receipt before recomputing semantic evidence.
    /// Returns `Ok(None)` when no receipt exists for the operation.
    ///
    /// # Errors
    ///
    /// Fails if the operation ID is missing, the saved input differs, or the receipt
    /// cannot be read or decoded.
    pub fn retry_annotation(&self, input: &Value) -> Result<Option<Value>> {
        let operation = string(input, "op_id")?;
        let original = legacy::original(
            &self.doc.get_map(map_root("operations")),
            "operations",
            operation,
        )?;
        let saved = self
            .connection
            .query_row(
                "SELECT fingerprint,request_hash,result_json FROM workspace_receipts
             LEFT JOIN annotation_inputs USING(op_id) WHERE op_id=?",
                [original.as_deref().unwrap_or(operation)],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((public, old, encoded)) = saved else {
            return Ok(None);
        };
        let result = legacy::receipt(&encoded)?;
        let mut input = input.clone();
        if let Some(original) = original {
            input["op_id"] = json!(original);
        }
        let matches = if let Some(public) = public {
            public == hash(&serde_json::to_vec(&input)?)
        } else {
            // Legacy receipts hashed host-derived evidence. Reconstruct the
            // legacy input from that receipt without consulting today's parser.
            let mut legacy = input;
            legacy["semantic"] = result["semantic"].clone();
            let candidate = json!({"method":Method::AnnotationCreate,"params":legacy});
            old == hash(&serde_json::to_vec(&candidate)?)
        };
        if !matches {
            bail!("idempotency_conflict: annotation parameters changed")
        }
        Ok(Some(result))
    }

    fn request(&mut self, method: Method, input: Value) -> Result<Value> {
        let origin = if method == Method::WorkspaceRecord && input["namespace"] != "assignments" {
            MutationOrigin::System
        } else {
            MutationOrigin::Actor {
                actor: self.local_actor(),
                display_author: None,
            }
        };
        self.admit(method, input, origin, |_| Ok(()))
    }

    /// Dispatches a request with explicit actor attribution and a result callback.
    ///
    /// For a fresh mutation, `enrich` runs before the result is checked and saved.
    /// A matching replay returns the saved result without rerunning the callback.
    ///
    /// # Errors
    ///
    /// Propagates request, callback, size limit, and storage failures. A reused
    /// operation ID with incompatible input causes an idempotency conflict.
    pub fn request_with_receipt(
        &mut self,
        method: Method,
        input: Value,
        display_author: Option<&str>,
        actor: Actor,
        enrich: impl FnOnce(&mut Value) -> Result<()>,
    ) -> Result<Value> {
        self.admit(
            method,
            input,
            MutationOrigin::Actor {
                actor,
                display_author,
            },
            enrich,
        )
    }

    fn admit(
        &mut self,
        method: Method,
        input: Value,
        origin: MutationOrigin<'_>,
        enrich: impl FnOnce(&mut Value) -> Result<()>,
    ) -> Result<Value> {
        let review = match &origin {
            MutationOrigin::Review { approval, .. } => Some(*approval),
            _ => None,
        };
        let (actor, display_author, run_id, approval) = match origin {
            MutationOrigin::Review { actor, .. } => (Some(actor), None, None, None),
            MutationOrigin::System => (None, None, None, None),
            MutationOrigin::Actor {
                actor,
                display_author,
            } => (Some(actor), display_author, None, None),
            MutationOrigin::Agent { actor, run_id } => (Some(actor), None, Some(run_id), None),
            MutationOrigin::Integration {
                actor,
                run_id,
                approval,
            } => (
                Some(actor),
                Some(approval.approver.name.as_str()),
                run_id,
                Some(approval),
            ),
        };
        let input = if input.is_null() { json!({}) } else { input };
        if !input.is_object() {
            bail!("invalid_params: params must be an object");
        }
        validate_ids(&input)?;
        self.check_thread_scope(&input)?;
        match method {
            Method::ThreadFork => return self.fork_thread(&input),
            method if method.is_thread_query() => return self.thread_query(method, &input),
            Method::WorktreeList => return self.worktree_list(&input),
            Method::ContextSelection | Method::ContextPage | Method::ContextRead => {
                return self.context(method, &input, None);
            }
            Method::WorkspaceStatus => return self.status(),
            Method::WorkspaceSubscribe => return self.cursor(),
            Method::WorkspaceChanges => return self.changes(&input),
            Method::WorkspacePage => {
                let v = string(&input, "version")?;
                let doc = self.at_version(v)?;
                let key = string(&input, "kind")?;
                if !matches!(key, "documents" | "annotations") {
                    bail!("invalid_params: unknown page")
                }
                let ids: Vec<_> = read_wire_map(&doc, key)?
                    .into_keys()
                    .skip(integer(&input, "offset")?)
                    .take(128)
                    .collect();
                return checked(json!({"version":v,"ids":ids}));
            }
            Method::DocumentRead => {
                return checked(serde_json::to_value(self.document(
                    string(&input, "document_id")?,
                    optional_string(&input, "version")?,
                )?)?);
            }
            Method::DocumentList => {
                let version = optional_string(&input, "version")?;
                let observed = self.observed_version(version)?;
                return checked(json!({
                    "documents": self.document_metadata(version)?, "version": Version::current(self.scope(), &observed),
                }));
            }
            Method::WorkspaceExport => return self.export(&input),
            Method::AnnotationRead | Method::AnnotationResolve => {
                return checked(self.annotation(
                    string(&input, "annotation_id")?,
                    optional_string(&input, "version")?,
                )?);
            }
            Method::AnnotationList => {
                let filter = optional_string(&input, "document_id")?;
                let mut annotations = Vec::new();
                let doc = self.observed_version(optional_string(&input, "version")?)?;
                for (id, record) in read_map::<AnnotationId>(&doc, "annotations")? {
                    let annotation = self.annotation_view(&doc, &id.to_string())?;
                    let live_match =
                        annotation["resolution"]["targets"]
                            .as_array()
                            .is_some_and(|targets| {
                                targets
                                    .iter()
                                    .any(|target| target["document_id"].as_str() == filter)
                            });
                    if filter.is_none()
                        || record["original"]["document_id"].as_str() == filter
                        || live_match
                    {
                        annotations.push(annotation);
                    }
                }
                return checked(
                    json!({"annotations": annotations, "version":Version::current(self.scope(),&doc)}),
                );
            }
            _ => {}
        }
        if !method.is_workspace_mutation() {
            bail!("method_not_found: unsupported workspace method {method}");
        }
        let mut input = input;
        let op_id = self.qualified_operation_id(&input)?.to_string();
        if self.child_id().is_some() {
            input["op_id"] = json!(op_id);
        }
        let used_for_fork = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM thread_forks WHERE parent_id=? AND op_id=?)",
            params![self.id().to_string(), op_id],
            |row| row.get::<_, bool>(0),
        )?;
        if used_for_fork {
            bail!("idempotency_conflict: operation already used for a fork");
        }
        let mut public = input.clone();
        // Receipts and fingerprints are immutable. Reconstruct the original
        // request only when this UUID already names a legacy operation.
        let original = legacy::original(
            &self.doc.get_map(map_root("operations")),
            "operations",
            &op_id,
        )?;
        if let Some(raw) = &original {
            public["op_id"] = json!(raw);
        }
        let receipt_key = original.as_deref().unwrap_or(&op_id);
        if method == Method::AnnotationCreate {
            public.as_object_mut().unwrap().remove("semantic");
        }
        let request_hash = hash(&serde_json::to_vec(
            &json!({"method":method,"params":public}),
        )?);
        if let Some((previous, result)) = self
            .connection
            .query_row(
                "SELECT request_hash,result_json FROM workspace_receipts WHERE op_id=?",
                [receipt_key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        {
            if previous != request_hash {
                bail!("idempotency_conflict: op_id was used for different parameters");
            }
            return legacy::receipt(&result);
        }
        if let Some(previous) = read_record(&self.doc, "operations", receipt_key)? {
            if previous["request_hash"].as_str() != Some(&request_hash) {
                bail!("idempotency_conflict: replicated op_id has different parameters");
            }
            return Ok(
                json!({"already_applied":true,"op_id":op_id,"version":self.current_version()}),
            );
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
        let before_version = self.current_version();
        let before_vv = self.doc.oplog_vv();
        let before_context = Arc::clone(&self.context);
        let outcome = (|| -> Result<Value> {
            let mut deltas = Vec::new();
            let mut staged = None;
            // Imports carry the original Deltas. Replicating a new operation on
            // each import would create an endless synchronization loop.
            let mut result = if method == Method::WorkspaceImport {
                let envelope = input
                    .get("envelope")
                    .context("invalid_params: missing sync envelope")?;
                self.import(envelope, &mut deltas)?
            } else {
                let command = Mutation::parse(method, &input, &before_version)?;
                let mut delta = thread::Delta::local(
                    self.scope(),
                    &op_id,
                    method,
                    actor,
                    run_id,
                    command.base().cloned(),
                );
                let mut result = self.mutate(command, &mut delta, &mut staged)?;
                if let Some(approval) = approval {
                    if result["path"] != approval.candidate["path"] {
                        result = self.rename_document(Rename {
                            document: DocumentId::parse(
                                string(&input, "document_id")?,
                                "document_id",
                            )?,
                            operation: &op_id,
                            path: Path::new(string(approval.candidate, "path")?),
                            observed: before_version.clone(),
                            author: author(&input)?,
                        })?;
                    }
                    approval.validate_result(&result)?;
                    delta.task_id = approval.candidate["draft"]["task_id"]
                        .as_str()
                        .map(|id| TaskId::parse(id, "task_id"))
                        .transpose()?;
                }
                delta.finish(self, &before_version, &input, &result)?;
                insert_record(
                    &self.doc,
                    "operations",
                    &op_id,
                    &json!({"method":method,"request_hash":request_hash,"replica_id":self.context.replica_id,"scope":self.scope(),"delta":delta,
                        "document_id":input.get("document_id"),
                        "origin":optional_string(&input,"origin")?.unwrap_or("editor/unknown")}),
                )?;
                deltas.push(delta);
                result
            };
            self.doc
                .commit_with(CommitOptions::new().origin("teammates/meta"));
            if let Some(id) = result.get("annotation_id").and_then(Value::as_str) {
                result = self.annotation_view(&self.doc, id)?;
            }
            // Response versions always include their operation's metadata.
            let after_version = self.current_version();
            if let Some(object) = result.as_object_mut() {
                object.insert("version".into(), json!(after_version));
                if method != Method::WorkspaceImport
                    && let Some(delta) = deltas.first()
                {
                    object.insert("delta_id".into(), json!(delta.delta_id));
                }
            }
            enrich(&mut result)?;
            let result = checked(result)?;
            // A local document command only changes its returned document.
            // Imports can change arbitrary text and path claims, even on bootstrap.
            let projection = if projection::advances(&self.doc, &before_version, &after_version)? {
                Some(self.validate_project_at(
                    &self.doc,
                    self.context.workspace_id,
                    staged.as_ref(),
                    |id| {
                        match method {
                            Method::WorkspaceImport => true,
                            method if method.is_annotation() => false,
                            _ => result["document_id"]
                                .as_str()
                                .is_none_or(|changed| changed == id),
                        }
                    },
                )?)
            } else {
                None
            };
            let snapshot = self.doc.export(ExportMode::Snapshot)?;
            let update = self.doc.export(ExportMode::updates(&before_vv))?;
            let before_version = before_version.to_string();
            let after_version = after_version.to_string();
            let thread = self.id().to_string();
            let child_id = self.child_id();
            let tx = self
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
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
            let changed = if let Some(child) = child_id {
                tx.execute(
                    "UPDATE thread_heads SET snapshot=?,version=? WHERE thread_id=? AND version=?",
                    params![snapshot, after_version, child.to_string(), before_version],
                )?
            } else {
                tx.execute(
                    "UPDATE workspace_state SET workspace_id=?,snapshot=?,version=? WHERE singleton=1 AND version=?",
                    params![self.context.workspace_id.to_string(), snapshot, after_version, before_version],
                )?
            };
            if changed != 1 {
                bail!("stale_version: thread head advanced");
            }
            if let Some(review) = review {
                review.record(&tx, &op_id, &result)?;
            }
            tx.execute(
                "INSERT INTO workspace_receipts VALUES (?,?,?,?)",
                params![op_id, request_hash, serde_json::to_string(&result)?, now()],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO workspace_views VALUES (?,?)",
                params![after_version, now()],
            )?;
            tx.execute("INSERT INTO workspace_changes(op_id,method,before_version,after_version,update_bytes,created_at,branch_id) VALUES (?,?,?,?,?,?,?)",
                params![op_id,method.as_str(),before_version,after_version,update,now(),child_id.map(|id| id.to_string())])?;
            let change = tx.last_insert_rowid();
            let source = if method == Method::WorkspaceImport {
                "imported"
            } else {
                "local"
            };
            for delta in deltas {
                delta.append(&tx, &thread, change, source)?;
            }
            if let Some(approval) = approval {
                approval.record(&tx, &op_id, &result)?;
            }
            if method == Method::AnnotationCreate {
                tx.execute(
                    "INSERT INTO annotation_inputs VALUES (?,?)",
                    params![op_id, hash(&serde_json::to_vec(&public)?)],
                )?;
            }
            if let Some(client) = input["_client"].as_str() {
                tx.execute(
                    "INSERT INTO shared_operations VALUES (?,?,?,?,?,?,?,?)",
                    params![
                        op_id,
                        client,
                        string(&input, "_external")?,
                        input["document_id"]
                            .as_str()
                            .or(result["document_id"].as_str()),
                        input["annotation_id"]
                            .as_str()
                            .or(result["annotation_id"].as_str()),
                        result["authored_version"].as_str(),
                        input["sequence"].as_i64(),
                        thread
                    ],
                )?;
            }
            if let Some(v) = result["authored_version"].as_str() {
                tx.execute(
                    "INSERT OR IGNORE INTO workspace_views VALUES (?,?)",
                    params![v, now()],
                )?;
            }
            tx.commit()?;
            if let Some(projection) = projection {
                self.head.publish(
                    projection,
                    method,
                    result["document_id"]
                        .as_str()
                        .or(input["document_id"].as_str()),
                );
            }
            Ok(result)
        })();
        match outcome {
            Ok(value) => Ok(value),
            Err(error) => {
                if self.doc.is_detached() && self.doc.oplog_vv() == before_vv {
                    self.doc.try_checkout_to_latest()?;
                }
                if self.current_version() != before_version
                    || self.context.workspace_id != before_context.workspace_id
                    || self.doc.is_detached()
                    || self.doc.oplog_vv() != before_vv
                {
                    let restored = LoroDoc::new();
                    restored
                        .import(&before)
                        .context("storage: could not restore workspace checkpoint")?;
                    self.doc = restored;
                    self.context = before_context;
                    self.undo = Default::default();
                }
                Err(error)
            }
        }
    }

    fn mutate(
        &mut self,
        command: Mutation<'_>,
        delta: &mut thread::Delta,
        staged: &mut Option<Arc<Document>>,
    ) -> Result<Value> {
        match command {
            Mutation::Open { path, seed } => self.open_document(path, seed, staged),
            Mutation::Rename(rename) => self.rename_document(rename),
            Mutation::Document { id, change } => {
                let id = id.to_string();
                let id = id.as_str();
                self.require_live(id)?;
                match change {
                    TextChange::Retire { base, operation } => {
                        let view = self.document_view(&self.doc, id)?;
                        if view.version != base || view.path_candidates.len() != 1 {
                            bail!("stale_version: refresh before retiring")
                        }
                        insert_record(&self.doc, "retired", id, &json!({"op_id":operation}))?;
                        self.doc
                            .commit_with(CommitOptions::new().origin("teammates/meta"));
                        Ok(json!({"document_id":id,"retired":true}))
                    }
                    TextChange::Local(edit) => self.local_edit(id, edit, delta, staged),
                    TextChange::Edit { base, edits, agent } => {
                        let current = self.projected(&self.doc, id)?;
                        self.validate_base(id, &current, &base)?;
                        self.apply_edits(edits, current, agent, None, staged)
                    }
                    TextChange::Replace { base, text, agent } => {
                        self.replace_document(id, &base, text, agent, staged)
                    }
                    TextChange::Undo { client, redo } => self.undo_document(id, client, redo),
                }
            }
            Mutation::Create {
                capture,
                body,
                author,
                head,
                index,
                semantic,
            } => {
                validate_text(body, MAX_BODY, "annotation body")?;
                if body.trim().is_empty() {
                    bail!("invalid_params: annotation body must not be empty");
                }
                let annotation = AnnotationRecord {
                    annotation_id: Uuid::new_v4().into(),
                    body: body.into(),
                    author,
                    original: capture.resolve(self)?,
                    git_head: head.map(str::to_owned),
                    git_index: index.map(str::to_owned),
                    semantic: semantic.cloned().unwrap_or(Value::Null),
                    created_at: now(),
                };
                self.create_annotation(annotation)
            }
            Mutation::Reply {
                annotation,
                operation,
                author,
                body,
            } => self.reply(annotation, operation, author, body),
            Mutation::Rebind {
                claim,
                capture,
                supersedes,
                evidence,
            } => self.rebind(claim, capture, supersedes, evidence),
            Mutation::Status {
                claim,
                status,
                supersedes,
            } => self.set_status(claim, status, supersedes),
            Mutation::Record {
                namespace,
                id,
                value,
            } => {
                if !matches!(namespace, "assignments" | "task_events") {
                    bail!("invalid_params: invalid record namespace");
                }
                validate_ids(value)?;
                checked(value.clone())?;
                insert_record(&self.doc, namespace, id, value)?;
                self.doc
                    .commit_with(CommitOptions::new().origin("teammates/meta"));
                Ok(json!({"record_id":id}))
            }
        }
    }

    fn require_live(&self, id: &str) -> Result<()> {
        if read_record(&self.doc, "retired", id)?.is_some() {
            bail!("retired: document incarnation has ended")
        }
        Ok(())
    }

    /// Current Loro revision for replication, optimistic writes and receipts.
    /// Service records may change it without advancing [`Self::head`].
    pub fn current_version(&self) -> Version {
        Version::current(self.scope(), &self.doc)
    }

    fn at_version(&self, version: &str) -> Result<LoroDoc> {
        self.checkout(&Version::parse(version)?)
    }

    fn checkout(&self, version: &Version) -> Result<LoroDoc> {
        let frontiers = version.checked_frontiers(self.scope())?;
        // The owner serializes reads. A reference clone is sufficient at the head.
        if frontiers == &self.doc.state_frontiers() {
            return Ok(self.doc.clone());
        }
        let view = self
            .doc
            .fork_at(frontiers)
            .context("unavailable_history: version is not retained in this workspace")?;
        self.check_lineage(&view)?;
        Ok(view)
    }

    fn document_metadata(&self, version: Option<&str>) -> Result<Vec<Value>> {
        Ok(self
            .documents(version)?
            .into_iter()
            .map(|d| {
                json!({
                    "document_id":d.id,"path":d.path,"path_candidates":d.path_candidates,"retired":d.retired,
                    "content_hash":d.content_hash,"byte_length":d.byte_length(),"line_count":d.line_count(),
                })
            })
            .collect())
    }

    fn status(&self) -> Result<Value> {
        Ok(
            json!({"workspace_id":self.context.workspace_id,"thread_id":self.id(),"replica_id":self.context.replica_id,
            "version":self.current_version(),"engine":"loro-1.20.0","index":"zed-rope","tree":"gpui_sum_tree",
            "documents":read_map::<DocumentId>(&self.doc,"documents")?.len(),
            "annotations":read_map::<AnnotationId>(&self.doc,"annotations")?.len(),
            "history":"full","undo_scope":"local-document-current-service-session",
            "sync":"explicit-export-import","import_executes_assignments":false}),
        )
    }

    fn export(&self, input: &Value) -> Result<Value> {
        let document = self.observed_version(optional_string(input, "version")?)?;
        let mut envelope = json!({"format":FORMAT,"workspace_id":self.context.workspace_id,
            "version":Version::current(self.scope(),&document),"data":BASE64.encode(document.export(ExportMode::Snapshot)?)});
        if let Some(child) = self.child_id() {
            envelope["thread_id"] = json!(child);
        }
        checked(envelope)
    }

    fn import(&mut self, envelope: &Value, deltas: &mut Vec<thread::Delta>) -> Result<Value> {
        if string(envelope, "format")? != FORMAT {
            bail!("invalid_params: unsupported sync envelope");
        }
        let remote_id = string(envelope, "workspace_id")?;
        let remote_key = WorkspaceId::parse(remote_id, "workspace_id")?;
        self.check_packet_scope(envelope, remote_key)?;
        let bytes = BASE64
            .decode(string(envelope, "data")?)
            .context("invalid_params: invalid sync base64")?;
        if bytes.len() > MAX_FRAME_BYTES {
            bail!("invalid_params: sync payload exceeds the frame budget");
        }
        let remote = LoroDoc::new();
        remote
            .import(&bytes)
            .context("invalid_params: invalid Loro snapshot")?;
        if remote.export_pending_updates()?.is_some() {
            bail!("invalid_params: sync envelope is not causally complete");
        }
        self.check_lineage(&remote)?;
        self.validate_project_at(&remote, remote_key, None, |_| true)?;
        let adopting = remote_key != self.context.workspace_id;
        if adopting {
            if self.connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM thread_forks)",
                [],
                |row| row.get::<_, bool>(0),
            )? {
                bail!("workspace_mismatch: existing forks prevent adoption");
            }
            for namespace in MAPS.iter().filter(|name| **name != "identity") {
                if !read_raw_map(&self.doc, namespace)?.is_empty() {
                    bail!(
                        "workspace_mismatch: bootstrap only an empty workspace or import its own workspace id"
                    );
                }
            }
        }
        let candidate = if adopting {
            remote.fork()
        } else {
            self.doc.fork()
        };
        // Reject conflicting immutable IDs before a LWW map could obscure one.
        let mut expected_records = BTreeMap::new();
        let mut anchor_history = None;
        for namespace in MAPS {
            let local = if adopting {
                BTreeMap::new()
            } else {
                read_raw_map(&self.doc, namespace)?
            };
            let mut expected = local.clone();
            for (id, value) in read_raw_map(&remote, namespace)? {
                legacy::validate(namespace, &id, &value)?;
                if let Some(previous) = local.get(&id)
                    && previous != &value
                {
                    bail!(
                        "idempotency_conflict: imported immutable {namespace} record differs for {id}"
                    );
                }
                if !local.contains_key(&id) && matches!(*namespace, "annotations" | "bindings") {
                    let field = if *namespace == "annotations" {
                        "original"
                    } else {
                        "target"
                    };
                    let range: AnchoredRange = serde_json::from_value(value[field].clone())?;
                    range.verify_import(anchor_history.get_or_insert_with(|| remote.fork()))?;
                }
                if *namespace == "operations" && !local.contains_key(&id) {
                    let scope = self.scope_for_workspace(remote_key);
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
            if read_raw_map(&candidate, namespace)? != expected {
                bail!(
                    "idempotency_conflict: import deletes or overwrites immutable {namespace} records"
                );
            }
        }
        self.validate_project_at(&candidate, remote_key, None, |_| true)?;
        // Validation uses an isolated fork so malformed imports cannot destroy
        // the live service's ephemeral undo stacks before SQLite admission.
        if adopting {
            self.doc = candidate;
            Arc::make_mut(&mut self.context).workspace_id = remote_key;
            self.undo = Default::default();
        } else {
            self.doc.import_with(&bytes, "teammates/import")?;
        }
        Ok(
            json!({"workspace_id":self.context.workspace_id,"changed":before!=self.doc.oplog_vv(),
            "documents":self.document_metadata(None)?}),
        )
    }

    fn observed_version(&self, version: Option<&str>) -> Result<LoroDoc> {
        match version {
            Some(v) => self.at_version(v),
            None => Ok(self.doc.clone()),
        }
    }

    fn validate_project_at(
        &self,
        doc: &LoroDoc,
        workspace_id: WorkspaceId,
        staged: Option<&Arc<Document>>,
        refresh: impl Fn(&str) -> bool,
    ) -> Result<ThreadSnapshot> {
        ThreadSnapshot::project(
            doc,
            workspace_id,
            self.scope_for_workspace(workspace_id),
            Some(self.head()),
            staged,
            refresh,
        )
    }
}

fn text_root(id: &str) -> String {
    format!("text:{id}")
}
fn map_root(namespace: &str) -> String {
    format!("teammates.{namespace}")
}
#[cfg(test)]
fn uuid() -> String {
    Uuid::new_v4().to_string()
}
fn now() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string()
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
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("invalid_params: {key} must be a string"))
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
fn validate_stored_ids(doc: &LoroDoc) -> Result<()> {
    for namespace in MAPS {
        for (id, value) in read_raw_map(doc, namespace)? {
            legacy::validate(namespace, &id, &value)?;
        }
    }
    Ok(())
}

fn validate_record_ids(namespace: &str, key: &str, value: &Value) -> Result<()> {
    // The sole singleton is a named Loro root, not an entity key.
    if namespace != "identity" || key != "workspace" {
        parse_uuid(key, namespace)?;
    }
    validate_ids(value)?;
    match namespace {
        "identity" => validate_ids(&value["parent"])?,
        "annotations" => validate_ids(&value["original"])?,
        "bindings" => validate_ids(&value["target"])?,
        "operations" => {
            parse_uuid(string(value, "scope")?, "scope")?;
            validate_ids(&value["delta"])?;
        }
        "assignments" | "task_events" => {
            if let Some(id) = value.get("id")
                && id != key
            {
                bail!("invalid_params: mismatched {namespace} record id");
            }
        }
        _ => {}
    }
    Ok(())
}

/// Checks recognized ID fields on a request object, including the elements of
/// `supersedes` and `observed_reply_ids`. Other fields and non-objects pass through.
///
/// # Errors
///
/// Fails for malformed IDs or lists. A present `op_id` cannot be null.
///
/// # Examples
///
/// ```
/// use serde_json::json;
/// use workspace::validate_ids;
///
/// assert!(validate_ids(&json!({"op_id": null})).is_err());
/// assert!(validate_ids(&json!({"document_id": "invalid"})).is_err());
/// assert!(validate_ids(&json!({"supersedes": []})).is_ok());
/// ```
pub fn validate_ids(input: &Value) -> Result<()> {
    if !input.is_object() {
        return Ok(());
    }
    for field in [
        "workspace_id",
        "replica_id",
        "root_id",
        "thread_id",
        "source_thread_id",
        "file_id",
        "document_id",
        "annotation_id",
        "discussion_id",
        "claim_id",
        "reply_id",
        "record_id",
        "delta_id",
        "context_id",
        "candidate_id",
        "verification_id",
        "op_id",
        "previous_op",
        "_client",
        "_external",
        "stream_id",
        "client_instance_id",
        "run_id",
        "task_id",
        "grant_id",
        "proposal_id",
        "assignment_id",
        "executor_replica",
        "responsibility_id",
        "offer_id",
    ] {
        if let Some(value) = input
            .get(field)
            .filter(|value| field == "op_id" || !value.is_null())
        {
            parse_uuid(
                value
                    .as_str()
                    .with_context(|| format!("invalid_params: expected a UUID for {field}"))?,
                field,
            )?;
        }
    }
    for field in ["supersedes", "observed_reply_ids"] {
        if let Some(ids) = input.get(field) {
            for value in ids
                .as_array()
                .context("invalid_params: expected UUID list")?
            {
                parse_uuid(
                    value.as_str().context("invalid_params: expected UUID")?,
                    field,
                )?;
            }
        }
    }
    Ok(())
}

fn validate_path(path: &Path) -> Result<()> {
    let raw = path
        .to_str()
        .context("invalid_params: document path must be UTF-8")?;
    // Path::components normalizes repeated separators and interior dots.
    if raw.is_empty()
        || raw.len() > 4096
        || raw.contains('\\')
        || raw.contains('\0')
        || raw.split('/').any(|part| part.is_empty() || part == ".")
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        bail!("invalid_params: path must be a clean relative project path");
    }
    Ok(())
}
fn read_map<K: From<Uuid> + Ord>(doc: &LoroDoc, namespace: &str) -> Result<BTreeMap<K, Value>> {
    decode_map(doc, namespace, |key, value| {
        legacy::project(namespace, value)?;
        legacy::key(namespace, key).map(K::from)
    })
}

fn read_wire_map(doc: &LoroDoc, namespace: &str) -> Result<BTreeMap<String, Value>> {
    decode_map(doc, namespace, |key, value| {
        legacy::project(namespace, value)?;
        Ok(legacy::key(namespace, key)?.to_string())
    })
}

// Replication also compares named Loro roots, including the workspace singleton.
fn read_raw_map(doc: &LoroDoc, namespace: &str) -> Result<BTreeMap<String, Value>> {
    let records = decode_map(doc, namespace, |key, _| Ok(key.to_owned()))?;
    if namespace == "operations" {
        for raw in records.keys().filter(|raw| raw.contains('@')) {
            if records.contains_key(&legacy::key(namespace, raw)?.to_string()) {
                bail!("idempotency_conflict: ambiguous legacy operation alias");
            }
        }
    }
    Ok(records)
}

fn decode_map<K: Ord>(
    doc: &LoroDoc,
    namespace: &str,
    key_of: impl Fn(&str, &mut Value) -> Result<K>,
) -> Result<BTreeMap<K, Value>> {
    let mut result = BTreeMap::new();
    let mut error = None;
    doc.get_map(map_root(namespace)).for_each(|key, value| {
        let record = (|| -> Result<_> {
            let encoded = value.into_value().ok().and_then(|v| v.into_string().ok()).with_context(|| {
                format!("invalid_params: replicated {namespace} records must be immutable JSON strings")
            })?;
            let mut value = serde_json::from_str(encoded.as_str())
                .with_context(|| format!("invalid_params: invalid replicated {namespace} JSON"))?;
            Ok((key_of(key, &mut value)?, value))
        })();
        match record {
            Ok((key, value)) => {
                if result.insert(key, value).is_some() {
                    error = Some(anyhow!("idempotency_conflict: duplicate {namespace} identity"));
                }
            }
            Err(e) => error = Some(e),
        }
    });
    if let Some(error) = error {
        return Err(error);
    }
    Ok(result)
}
fn read_record(doc: &LoroDoc, namespace: &str, id: &str) -> Result<Option<Value>> {
    let map = doc.get_map(map_root(namespace));
    let value = match map.get(id) {
        Some(value) => value,
        None => {
            let Some(raw) = legacy::original(&map, namespace, id)? else {
                return Ok(None);
            };
            map.get(&raw).context("storage: missing legacy record")?
        }
    };
    let encoded = value
        .into_value()
        .ok()
        .and_then(|v| v.into_string().ok())
        .context("invalid_params: replicated record must be a JSON string")?;
    let mut value = serde_json::from_str(encoded.as_str())
        .context("invalid_params: invalid replicated record JSON")?;
    legacy::project(namespace, &mut value)?;
    Ok(Some(value))
}
fn require_record(doc: &LoroDoc, namespace: &str, id: &str) -> Result<Value> {
    read_record(doc, namespace, id)?
        .ok_or_else(|| anyhow!("not_found: {namespace} record {id} does not exist"))
}
fn insert_record(doc: &LoroDoc, namespace: &str, id: &str, value: &Value) -> Result<()> {
    validate_record_ids(namespace, id, value)?;
    if let Some(previous) = read_record(doc, namespace, id)? {
        if previous != *value {
            bail!(
                "idempotency_conflict: immutable {namespace} record already exists with different content"
            );
        }
        return Ok(());
    }
    doc.get_map(map_root(namespace))
        .insert(id, serde_json::to_string(value)?)?;
    Ok(())
}
fn record_ids<K: serde::de::DeserializeOwned>(value: &Value, key: &str) -> Result<Vec<K>> {
    match value.get(key) {
        None => Ok(vec![]),
        Some(value) => serde_json::from_value(value.clone())
            .with_context(|| format!("invalid_params: {key} must be a list of IDs")),
    }
}
fn validate_supersedes(
    doc: &LoroDoc,
    namespace: &str,
    annotation: &str,
    ids: &[ClaimId],
) -> Result<()> {
    for id in ids {
        let claim = require_record(doc, namespace, &id.to_string())?;
        if claim["annotation_id"].as_str() != Some(annotation) {
            bail!("invalid_params: superseded claim belongs to another annotation");
        }
    }
    Ok(())
}
fn validate_claim_dag(records: &BTreeMap<ClaimId, Value>, namespace: &str) -> Result<()> {
    let mut remaining: BTreeMap<ClaimId, BTreeSet<ClaimId>> = records
        .iter()
        .map(|(id, record)| Ok((*id, record_ids(record, "supersedes")?.into_iter().collect())))
        .collect::<Result<_>>()?;
    while !remaining.is_empty() {
        let ready: BTreeSet<ClaimId> = remaining
            .iter()
            .filter(|(_, parents)| parents.is_empty())
            .map(|(id, _)| *id)
            .collect();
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
fn active_claims(
    doc: &LoroDoc,
    namespace: &str,
    annotation: &str,
) -> Result<Vec<(ClaimId, Value)>> {
    let claims: Vec<_> = read_map::<ClaimId>(doc, namespace)?
        .into_iter()
        .filter(|(_, v)| v["annotation_id"].as_str() == Some(annotation))
        .collect();
    unsuperseded(claims)
}

fn unsuperseded(claims: Vec<(ClaimId, Value)>) -> Result<Vec<(ClaimId, Value)>> {
    let superseded: BTreeSet<ClaimId> = claims
        .iter()
        .map(|(_, v)| record_ids(v, "supersedes"))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    Ok(claims
        .into_iter()
        .filter(|(id, _)| !superseded.contains(id))
        .collect())
}

impl Thread {
    fn projected(&self, doc: &LoroDoc, id: &str) -> Result<Arc<Document>> {
        let previous = self
            .head
            .documents
            .get(&DocumentId::parse(id, "document_id")?);
        if self.head.version() == &Version::current(self.scope(), doc) {
            return previous
                .cloned()
                .with_context(|| format!("not_found: documents record {id} does not exist"));
        }
        Document::project(doc, id, previous)
    }

    fn document_view(&self, doc: &LoroDoc, id: &str) -> Result<DocumentView> {
        Ok(self
            .projected(doc, id)?
            .view(Version::current(self.scope(), doc)))
    }
}

#[cfg(test)]
mod test_support;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestWorkspace;
    #[test]
    fn workspace_keys_are_canonical_and_replayed_operations_keep_their_identity() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let before = instance.workspace.primary.current_version();
        for invalid in [
            "open",
            "thread-2a17698f-394f-4894-bcec-258d1e6c2100",
            "2a17698f394f4894bcec258d1e6c2100",
            "2A17698F-394F-4894-BCEC-258D1E6C2100",
            "00000000-0000-0000-0000-000000000000",
        ] {
            let result = instance.workspace.request(
                Method::DocumentOpen,
                json!({"op_id":invalid,"path":"demo","text":"a"}),
            );
            assert!(result.is_err());
            assert_eq!(instance.workspace.primary.current_version(), before);
        }
        let request = json!({"op_id":Uuid::new_v4(),"path":"demo","text":"a"});
        let file = instance
            .workspace
            .request(Method::DocumentOpen, request.clone())?;
        let head = instance.workspace.request(Method::ThreadRead, json!({}))?;
        for key in ["workspace_id", "thread_id", "root_id", "stream_id"] {
            parse_uuid(string(&head, key)?, key)?;
        }
        let child = instance.request(Method::ThreadFork, json!({"version":head["version"]}));
        parse_uuid(string(&child, "thread_id")?, "thread_id")?;
        parse_uuid(string(&file, "delta_id")?, "delta_id")?;
        instance.restart();
        assert_eq!(
            instance.workspace.request(Method::DocumentOpen, request)?,
            file
        );
        Ok(())
    }

    #[test]
    fn unicode_anchors_survive_edits_restart_and_keep_original_deletion_evidence() {
        let mut a = TestWorkspace::new();
        let doc = a.create("unicode.rs", "ab한🙂z");
        let id = doc["document_id"].as_str().unwrap();
        let annotation = a.request(
            Method::AnnotationCreate,
            json!({
                "document_id":id,"version":doc["version"],"start":2,"end":9,"body":"Inspect Unicode",
                "semantic":{"symbol_id":"symbol-1","intent":"selected_subtree"},
            }),
        );
        let annotation_id = annotation["annotation_id"].as_str().unwrap();
        assert_eq!(annotation["original"]["quote"], "한🙂");
        a.edit(id, 0..0, "é");
        a.restart();
        let attached = a.workspace.primary.annotation(annotation_id, None).unwrap();
        assert_eq!(attached["resolution"]["status"], "present_unchanged");
        assert_eq!(attached["resolution"]["targets"][0]["start"], 4);
        assert_eq!(attached["resolution"]["targets"][0]["end"], 11);
        assert_eq!(attached["semantic"]["symbol_id"], "symbol-1");
        a.edit(id, 4..11, "");
        let deleted = a.workspace.primary.annotation(annotation_id, None).unwrap();
        assert_eq!(deleted["resolution"]["status"], "deleted");
        assert_eq!(deleted["original"]["quote"], "한🙂");
        assert_eq!(deleted["original"]["start"], 2);
        assert_eq!(
            a.workspace
                .primary
                .document(id, Some(doc["version"].as_str().unwrap()))
                .unwrap()
                .text(),
            "ab한🙂z"
        );
    }

    #[test]
    fn idempotent_retry_is_exact_and_mismatched_retry_is_rejected() {
        let mut a = TestWorkspace::new();
        let input = json!({"op_id":protocol::stable_uuid("test","create-once"),"path":"a.txt","text":"original"});
        let first = a
            .workspace
            .request(Method::DocumentOpen, input.clone())
            .unwrap();
        assert_eq!(
            a.workspace
                .request(Method::DocumentOpen, input.clone())
                .unwrap(),
            first
        );
        a.restart();
        assert_eq!(
            a.workspace.request(Method::DocumentOpen, input).unwrap(),
            first
        );
        let conflicting = a
            .workspace
            .request(
                Method::DocumentOpen,
                json!({
                    "op_id":protocol::stable_uuid("test","create-once"),"path":"a.txt","text":"different",
                }),
            )
            .unwrap_err();
        assert!(conflicting.to_string().starts_with("idempotency_conflict:"));
        assert_eq!(a.workspace.primary.documents(None).unwrap().len(), 1);
    }

    #[test]
    fn concurrent_rebindings_remain_ambiguous_until_explicitly_acknowledged() -> Result<()> {
        let mut a = TestWorkspace::new();
        let doc = a.create("a.rs", "one two three");
        let id = doc["document_id"].as_str().unwrap();
        let annotation = a.request(
            Method::AnnotationCreate,
            json!({"document_id":id,"version":doc["version"],
            "start":0,"end":3,"body":"Question"}),
        );
        let annotation_id = annotation["annotation_id"].as_str().unwrap();
        let mut b = TestWorkspace::new();
        b.import(a.export());
        a.request(
            Method::AnnotationRebind,
            json!({"op_id":"10000000-0000-4000-8000-000000000001","annotation_id":annotation_id,
            "document_id":id,"version":a.read(id).version,"start":4,"end":7,"supersedes":[]}),
        );
        b.request(
            Method::AnnotationRebind,
            json!({"op_id":"10000000-0000-4000-8000-000000000002","annotation_id":annotation_id,
            "document_id":id,"version":b.read(id).version,"start":8,"end":13,"supersedes":[]}),
        );
        let before = a
            .workspace
            .primary
            .annotations_in(id, &a.workspace.primary.current_version(), 0..13)
            .unwrap();
        assert!(matches!(
            before.as_slice(),
            [AnnotationSpan {
                attachment: Attachment {
                    ambiguous: false,
                    ..
                },
                ..
            }]
        ));
        let ea = a.export();
        let eb = b.export();
        a.import(eb);
        b.import(ea);
        let candidates = a
            .workspace
            .primary
            .annotations_in(id, &a.workspace.primary.current_version(), 0..13)
            .unwrap();
        assert_eq!(candidates.len(), 2);
        assert!(candidates.iter().all(|span| span.attachment.ambiguous));
        assert_eq!(
            candidates,
            b.workspace
                .primary
                .annotations_in(id, &b.workspace.primary.current_version(), 0..13)
                .unwrap()
        );
        let page = a.workspace.request(
            Method::ContextSelection,
            json!({"document_id":id,"version":a.workspace.primary.current_version(),"start":0,"end":13}),
        )?;
        assert_eq!(page["total"], 1);
        assert_eq!(page["threads"][0]["matches"], json!(candidates));
        let merged = a.workspace.primary.annotation(annotation_id, None).unwrap();
        assert_eq!(merged["resolution"]["status"], "ambiguous");
        assert_eq!(
            merged["resolution"]["claim_ids"],
            json!([
                "10000000-0000-4000-8000-000000000001",
                "10000000-0000-4000-8000-000000000002"
            ])
        );
        assert_eq!(
            merged["resolution"],
            b.workspace.primary.annotation(annotation_id, None).unwrap()["resolution"]
        );
        let resolved = a.request(
            Method::AnnotationRebind,
            json!({"annotation_id":annotation_id,"document_id":id,
            "version":a.read(id).version,"start":4,"end":7,"supersedes":["10000000-0000-4000-8000-000000000001","10000000-0000-4000-8000-000000000002"]}),
        );
        assert_eq!(resolved["resolution"]["status"], "present_unchanged");
        assert_eq!(resolved["claims"].as_array().unwrap().len(), 3);
        assert_eq!(resolved["original"]["quote"], "one");
        Ok(())
    }

    #[test]
    fn selected_span_excludes_external_boundary_insertions_and_keeps_internal_insertions() {
        let mut a = TestWorkspace::new();
        let doc = a.create("a.txt", "a한🙂z");
        let id = doc["document_id"].as_str().unwrap();
        let annotation = a.request(
            Method::AnnotationCreate,
            json!({"document_id":id,"version":doc["version"],
            "start":1,"end":8,"body":"Selected span"}),
        );
        let annotation_id = annotation["annotation_id"].as_str().unwrap();
        a.edit(id, 8..8, "outside-right");
        a.edit(id, 1..1, "outside-left");
        let resolved = a.workspace.primary.annotation(annotation_id, None).unwrap();
        assert_eq!(resolved["resolution"]["targets"][0]["quote"], "한🙂");
        assert_eq!(resolved["resolution"]["status"], "present_unchanged");
        let start = resolved["resolution"]["targets"][0]["start"]
            .as_u64()
            .unwrap() as usize;
        a.edit(id, start + 3..start + 3, "inside");
        let resolved = a.workspace.primary.annotation(annotation_id, None).unwrap();
        assert_eq!(resolved["resolution"]["targets"][0]["quote"], "한inside🙂");
        assert_eq!(resolved["resolution"]["status"], "present_modified");
        let at_creation = a
            .workspace
            .primary
            .documents(Some(doc["version"].as_str().unwrap()))
            .unwrap();
        assert_eq!(at_creation[0].text(), "a한🙂z");
    }

    #[test]
    fn import_cannot_delete_an_existing_immutable_claim() {
        let mut a = TestWorkspace::new();
        let doc = a.create("a.txt", "abc");
        let annotation = a.request(
            Method::AnnotationCreate,
            json!({"document_id":doc["document_id"],
            "version":doc["version"],"start":0,"end":1,"body":"Retain evidence"}),
        );
        let before = a.export();
        let before_documents =
            serde_json::to_value(a.workspace.primary.documents(None).unwrap()).unwrap();
        let before_annotation = a
            .workspace
            .primary
            .annotation(annotation["annotation_id"].as_str().unwrap(), None)
            .unwrap();
        let before_records: BTreeMap<_, _> = MAPS
            .iter()
            .map(|namespace| {
                (
                    *namespace,
                    read_raw_map(&a.workspace.primary.doc, namespace).unwrap(),
                )
            })
            .collect();
        let forged = LoroDoc::new();
        forged
            .import(&BASE64.decode(before["data"].as_str().unwrap()).unwrap())
            .unwrap();
        forged
            .get_map(map_root("annotations"))
            .delete(annotation["annotation_id"].as_str().unwrap())
            .unwrap();
        forged.commit();
        let bad = json!({"format":FORMAT,"workspace_id":before["workspace_id"],
            "data":BASE64.encode(forged.export(ExportMode::Snapshot).unwrap())});
        let error = a
            .workspace
            .request(
                Method::WorkspaceImport,
                json!({"op_id":"d1172a64-4525-5ebe-a264-95c2002a2a98","envelope":bad}),
            )
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("deletes or overwrites immutable")
        );
        // Native snapshots are not canonical encodings: reading a previously lazy
        // empty container can change exported bytes without creating an operation.
        // Compare causal frontiers and authoritative records to test atomicity.
        assert_eq!(
            a.workspace.primary.current_version().to_string(),
            before["version"].as_str().unwrap()
        );
        assert_eq!(
            serde_json::to_value(a.workspace.primary.documents(None).unwrap()).unwrap(),
            before_documents
        );
        assert_eq!(
            a.workspace
                .primary
                .annotation(annotation["annotation_id"].as_str().unwrap(), None)
                .unwrap(),
            before_annotation
        );
        for (namespace, records) in &before_records {
            assert_eq!(
                read_raw_map(&a.workspace.primary.doc, namespace).unwrap(),
                *records
            );
        }
        let rejected_receipts: i64 = a
            .workspace
            .primary.connection
            .query_row(
                "SELECT count(*) FROM workspace_receipts WHERE op_id='d1172a64-4525-5ebe-a264-95c2002a2a98'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rejected_receipts, 0);
        a.restart();
        assert_eq!(
            a.workspace.primary.current_version().to_string(),
            before["version"].as_str().unwrap()
        );
        assert_eq!(
            a.workspace
                .primary
                .annotation(annotation["annotation_id"].as_str().unwrap(), None)
                .unwrap(),
            before_annotation
        );
    }

    #[test]
    fn concurrent_reply_reopens_resolution_without_discarding_the_decision() {
        let mut a = TestWorkspace::new();
        let document = a.create("a.txt", "text");
        let annotation = a.request(
            Method::AnnotationCreate,
            json!({"document_id":document["document_id"],
            "version":document["version"],"start":0,"end":4,"body":"Discussion"}),
        );
        let id = annotation["annotation_id"].as_str().unwrap();
        let mut b = TestWorkspace::new();
        b.import(a.export());
        let resolved = a.request(
            Method::AnnotationSetStatus,
            json!({"annotation_id":id,"status":"resolved"}),
        );
        assert_eq!(resolved["status"], "resolved");
        b.request(
            Method::AnnotationReply,
            json!({"op_id":"f325110d-846a-5ce9-86be-880123410e3c","annotation_id":id,"body":"An additional concern"}),
        );
        let ea = a.export();
        let eb = b.export();
        a.import(eb);
        b.import(ea);
        for replica in [&a, &b] {
            let thread = replica.workspace.primary.annotation(id, None).unwrap();
            assert_eq!(thread["status"], "open");
            assert_eq!(
                thread["reopened_by_reply_ids"],
                json!(["f325110d-846a-5ce9-86be-880123410e3c"])
            );
            assert_eq!(thread["status_claims"][0]["status"], "resolved");
        }
        let resolved = a.request(
            Method::AnnotationSetStatus,
            json!({"annotation_id":id,"status":"resolved"}),
        );
        assert_eq!(resolved["status"], "resolved");
        assert_eq!(
            resolved["status_claims"][0]["observed_reply_ids"],
            json!(["f325110d-846a-5ce9-86be-880123410e3c"])
        );
    }

    #[test]
    fn root_binding_immutable_records_and_replicated_assignments() {
        let mut a = TestWorkspace::new();
        a.create("a.txt", "a");
        a.workspace
            .primary
            .put_record(
                "assignments",
                "d948145e-89d9-56a6-a328-ec0b501e40b8",
                json!({"assignment_id":"d948145e-89d9-56a6-a328-ec0b501e40b8",
            "executor_replica":a.workspace.primary.replica_id(),"agent":"reviewer"}),
            )
            .unwrap();
        assert!(
            a.workspace
                .primary
                .put_record(
                    "assignments",
                    "d948145e-89d9-56a6-a328-ec0b501e40b8",
                    json!({"different":true})
                )
                .is_err()
        );
        let mut b = TestWorkspace::new();
        b.import(a.export());
        assert_eq!(
            a.workspace.primary.records("assignments").unwrap(),
            b.workspace.primary.records("assignments").unwrap()
        );
        let wrong_root = a.directory.path().join("wrong-root");
        fs::create_dir(&wrong_root).unwrap();
        assert!(
            Workspace::open(&a.db, &wrong_root)
                .err()
                .unwrap()
                .to_string()
                .starts_with("root_mismatch:")
        );
        let connection = Connection::open(&a.db).unwrap();
        assert!(
            connection
                .execute("DELETE FROM workspace_receipts", [])
                .is_err()
        );
        assert!(
            connection
                .execute("UPDATE workspace_changes SET method='tampered'", [])
                .is_err()
        );
    }

    #[test]
    fn native_annotation_index_tracks_origins_and_historical_bindings() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let first = instance.create("one.rs", "abcde");
        let second = instance.create("two.rs", "한🙂");
        let id = string(&first, "document_id")?;
        let other = string(&second, "document_id")?;
        let note = instance.request(
            Method::AnnotationCreate,
            json!({
                "document_id":id,"version":first["version"],"start":1,"end":4,"body":"check"
            }),
        );
        let thread_id = string(&note, "annotation_id")?;
        let version = instance.workspace.primary.current_version();
        let original = instance
            .workspace
            .primary
            .annotations_in(id, &version, 2..3)?;
        assert_eq!(original.len(), 1);
        assert!(
            instance
                .workspace
                .primary
                .annotations_in(id, &version, 4..4)?
                .is_empty()
        );
        assert!(
            instance
                .workspace
                .primary
                .annotations_in(other, &version, 1..2)
                .is_err()
        );
        instance.request(
            Method::AnnotationReply,
            json!({"annotation_id":thread_id,"body":"reply"}),
        );
        assert!(
            instance
                .workspace
                .primary
                .head
                .annotation_indexes
                .contains_key(&DocumentId::parse(id, "document_id")?)
        );
        instance.edit(id, 0..0, "한");
        let shifted = instance.workspace.primary.annotations_in(
            id,
            &instance.workspace.primary.current_version(),
            4..5,
        )?;
        assert!(matches!(
            shifted.as_slice(),
            [AnnotationSpan {
                range: Range { start: 4, end: 7 },
                ..
            }]
        ));
        instance.request(Method::DocumentUndo, json!({"document_id":id}));
        assert_eq!(
            instance.workspace.primary.annotations_in(
                id,
                &instance.workspace.primary.current_version(),
                2..3
            )?,
            original
        );
        instance.request(Method::DocumentRedo, json!({"document_id":id}));
        assert_eq!(
            instance.workspace.primary.annotations_in(
                id,
                &instance.workspace.primary.current_version(),
                4..5
            )?,
            shifted
        );
        instance.edit(id, 4..7, "bcd");
        assert_eq!(instance.read(id).text(), "한abcde");
        assert!(
            instance
                .workspace
                .primary
                .annotations_in(id, &instance.workspace.primary.current_version(), 0..8)?
                .is_empty()
        );
        assert_eq!(
            instance
                .workspace
                .primary
                .annotations_in(id, &version, 2..3)?,
            original
        );
        instance.request(Method::DocumentUndo, json!({"document_id":id}));
        // Undo restores the bytes using new insertion IDs, not the deleted origins.
        assert_eq!(instance.read(id).text(), "한abcde");
        assert_eq!(
            instance.workspace.primary.annotation(thread_id, None)?["resolution"]["status"],
            "deleted"
        );
        assert!(
            instance
                .workspace
                .primary
                .annotations_in(id, &instance.workspace.primary.current_version(), 4..5)?
                .is_empty()
        );
        let before = instance.workspace.primary.current_version();
        assert!(
            instance
                .workspace
                .primary
                .annotations_in(other, &before, 0..7)?
                .is_empty()
        );
        instance.request(
            Method::AnnotationRebind,
            json!({
                "op_id":"5468b4f4-6091-50c7-9fa5-7776c0f54cba","annotation_id":thread_id,"version":before,"document_id":other,
                "start":3,"end":7,"supersedes":[]
            }),
        );
        let after = instance.workspace.primary.current_version();
        assert!(
            instance
                .workspace
                .primary
                .annotations_in(id, &after, 0..8)?
                .is_empty()
        );
        let rebound = instance
            .workspace
            .primary
            .annotations_in(other, &after, 3..3)?;
        assert!(
            matches!(rebound.as_slice(), [AnnotationSpan{attachment: Attachment {claim_id:Some(claim),ambiguous:false,..},..}] if claim.to_string()=="5468b4f4-6091-50c7-9fa5-7776c0f54cba")
        );
        instance.restart();
        assert_eq!(
            instance
                .workspace
                .primary
                .annotations_in(other, &after, 3..7)?,
            rebound
        );
        assert_eq!(
            instance
                .workspace
                .primary
                .annotations_in(id, &version, 2..3)?,
            original
        );
        Ok(())
    }
}
