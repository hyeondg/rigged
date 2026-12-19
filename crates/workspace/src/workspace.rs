//! Durable, shared project text and annotations for Teammates.
//!
//! A [`Workspace`] owns a primary [`Thread`] and loads child threads on demand.
//! A [`ThreadView`] reads immutable [documents](Document) through a workspace
//! cache. [`Thread::snapshot`] reconstructs content independently of that cache.
//! SQLite stores checkpoints and operation receipts together. Workspace edits
//! leave project files and editor buffers untouched.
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
//! use workspace::Workspace;
//!
//! # fn main() -> anyhow::Result<()> {
//! let root = tempfile::tempdir()?;
//! let db = root.path().join("project.sqlite");
//! let _store = Store::open_workspace(&db, root.path())?;
//! let mut project = Workspace::open(&db, root.path())?;
//! let initial = project.primary().head_frontiers().clone();
//! project.request(Method::DocumentOpen, json!({
//!     "op_id": protocol::OperationId::random(),
//!     "path": "notes.txt",
//!     "text": "aλb"
//! }))?;
//!
//! let thread = project.primary();
//! let delta = thread.deltas().first().ok_or_else(|| anyhow::anyhow!("missing publication"))?;
//! assert_eq!(delta.transition().before.frontiers(), &initial);
//! assert_eq!(delta.transition().after.frontiers(), &thread.current_frontiers());
//! assert!(thread.snapshot_at(&initial)?.documents().next().is_none());
//! let view = thread.cached_snapshot()?.documents().next().ok_or_else(|| anyhow::anyhow!("missing file"))?;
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
//! - [`Thread::head_frontiers`] identifies the latest content. Walk [`Thread::previous_frontiers`]
//!   with [`Thread::snapshot_at`]. [`Thread::current_frontiers`] includes service records.
//! - Fork through [`Method::ThreadFork`] with a stable operation ID. Use
//!   [`Thread::stage_fork`] only to include the fork in a larger transaction.
//! - Pair a [`DocumentView`] with its frontiers when querying [`ThreadView::annotations_in`].
//!   All selection offsets count UTF-8 bytes in that frontiers.
//! - Use [`ThreadView::validate_text_base`] before preparing a proposed edit.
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

use anyhow::{Context, Result, anyhow, bail, ensure};
use loro::{CommitOptions, ExportMode, Frontiers, LoroDoc};
use protocol::{EntityId, MAX_BUFFER_BYTES, MAX_FRAME_BYTES, Method, validate_uuid};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub use self::memory::EVIDENCE_SCHEMA;
use self::projection::ProjectionCache;
pub use self::projection::ThreadSnapshot;

mod actor;
mod anchor;
mod annotation;
mod context;
mod crdt;
mod document;
mod history;
mod integration;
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
use mutation::{AppliedMutation, Claim, Mutation, MutationOrigin, Rename, TextChange};
pub use protocol::{
    Actor, ActorId, AnnotationId, ClaimId, ClientId, ContextId, DeltaId, DocumentId, Identifier,
    OperationId, Publication, ReplicaId, ReplyId, RootId, RunId, TaskId, ThreadId, Version,
    WorkspaceId,
};
pub use thread::{Delta, Thread, Transition};

const MAX_RESULT: usize = MAX_FRAME_BYTES - 2048;
const MAX_BODY: usize = 64 * 1024;
const MAX_SELECTION: usize = 64 * 1024;
const FORMAT: &str = "teammates-thread-v3";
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

pub struct WorkspaceStore {
    connection: Connection,
    root: PathBuf,
    workspace_id: WorkspaceId,
    replica_id: ReplicaId,
    local_name: String,
}

fn load_checkpoint(snapshot: &[u8], frontiers: &str) -> Result<LoroDoc> {
    let doc = LoroDoc::new();
    doc.import(snapshot)?;
    if protocol::encode_frontiers(&doc.state_frontiers()) != frontiers {
        bail!("storage: inconsistent Thread checkpoint");
    }
    Ok(doc)
}

fn check_workspace_schema(connection: &Connection) -> Result<()> {
    let schema: String = connection.query_row(
        "SELECT value FROM workspace_meta WHERE key='schema_version'",
        [],
        |r| r.get(0),
    )?;
    if schema != protocol::WORKSPACE_SCHEMA {
        bail!("storage: unsupported workspace schema {schema}");
    }
    Ok(())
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
    store: WorkspaceStore,
    memory: memory::Memory,
    projections: ProjectionCache,
    primary: Thread,
    branches: BTreeMap<ThreadId, Thread>,
}

/// Read access to a Thread and the workspace's disposable projections.
#[derive(Clone, Copy)]
pub struct ThreadView<'a> {
    thread: &'a Thread,
    projections: &'a ProjectionCache,
}

impl std::ops::Deref for ThreadView<'_> {
    type Target = Thread;

    fn deref(&self) -> &Thread {
        self.thread
    }
}

/// Short-lived access to a selected Thread and the workspace's single writer.
pub struct WorkspaceSession<'a> {
    thread: &'a mut Thread,
    store: &'a mut WorkspaceStore,
    projections: &'a mut ProjectionCache,
}

impl WorkspaceSession<'_> {
    /// Read the selected Thread without releasing the session's writer borrow.
    pub fn view(&self) -> ThreadView<'_> {
        ThreadView {
            thread: self.thread,
            projections: self.projections,
        }
    }
}

impl std::ops::Deref for WorkspaceSession<'_> {
    type Target = Thread;
    fn deref(&self) -> &Thread {
        self.thread
    }
}

impl std::ops::DerefMut for WorkspaceSession<'_> {
    fn deref_mut(&mut self) -> &mut Thread {
        self.thread
    }
}

impl Workspace {
    pub fn store(&self) -> &WorkspaceStore {
        &self.store
    }

    pub fn edit_primary(&mut self) -> WorkspaceSession<'_> {
        WorkspaceSession {
            thread: &mut self.primary,
            store: &mut self.store,
            projections: &mut self.projections,
        }
    }

    pub fn select(&mut self, id: &str) -> Result<WorkspaceSession<'_>> {
        self.select_id(ThreadId::parse(id, "thread_id")?)
    }

    pub fn select_child(&mut self, id: &str) -> Result<WorkspaceSession<'_>> {
        let session = self.select(id)?;
        ensure!(
            session.parent().is_some(),
            "thread_mismatch: explicit child required"
        );
        Ok(session)
    }

    fn select_id(&mut self, id: ThreadId) -> Result<WorkspaceSession<'_>> {
        if id == self.primary.id() {
            return Ok(self.edit_primary());
        }
        self.load_child(id)?;
        let thread = self
            .branches
            .get_mut(&id)
            .context("thread_mismatch: unknown Thread")?;
        Ok(WorkspaceSession {
            thread,
            store: &mut self.store,
            projections: &mut self.projections,
        })
    }

    pub fn cursor(&self) -> Result<Value> {
        self.store.primary_cursor(&self.primary)
    }

    /// Opens or restores the primary thread for the canonical project `root`.
    ///
    /// Hold the external owner lock and initialize `db` with [`store::Store::open_workspace`]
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
            .context("storage: initialize the store before the workspace")?;
        if saved_root != root.to_string_lossy() {
            bail!("root_mismatch: workspace database belongs to another project root");
        }
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !tx.table_exists(None, "workspace_meta")? {
            tx.execute_batch(include_str!("../../../migrations/019_workspace.sql"))?;
            tx.execute_batch(include_str!(
                "../../../migrations/021_thread_publications.sql"
            ))?;
        }
        check_workspace_schema(&tx)?;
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
                let id = ReplicaId::random();
                tx.execute(
                    "INSERT INTO workspace_meta VALUES ('replica_id',?)",
                    [id.to_string()],
                )?;
                id
            }
        };
        let state: Option<(String, Vec<u8>, String)> = tx
            .query_row(
                "SELECT workspace_id,snapshot,frontiers FROM workspace_state WHERE singleton=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let (workspace_id, doc) = match state {
            Some((id, snapshot, frontiers)) => {
                let id = WorkspaceId::parse(&id, "workspace_id")?;
                let doc = load_checkpoint(&snapshot, &frontiers)?;
                (id, doc)
            }
            None => {
                let doc = LoroDoc::new();
                let id = WorkspaceId::random();
                insert_record(
                    &doc,
                    "identity",
                    "workspace",
                    &json!({"workspace_id":id,"format":FORMAT}),
                )?;
                doc.commit_with(CommitOptions::new().origin("teammates/meta"));
                store::insert_publication(
                    &tx,
                    &Identifier::publication(
                        Version::new(id.primary_thread_id(), doc.state_frontiers()),
                        0,
                    ),
                )?;
                tx.execute(
                    "INSERT INTO workspace_state(singleton,workspace_id,origin,snapshot,frontiers) VALUES (1,?1,?3,?2,?3)",
                    params![
                        id.to_string(),
                        doc.export(ExportMode::Snapshot)?,
                        protocol::encode_frontiers(&doc.state_frontiers()),
                    ],
                )?;
                tx.execute(
                    "INSERT INTO thread_metadata(kind,frontiers,created_at,updated_at)
                         SELECT 'primary',frontiers,?1,?1 FROM workspace_state WHERE singleton=1",
                    [now()],
                )?;
                (id, doc)
            }
        };
        tx.commit()?;
        Self::restore_workspace(connection, root, workspace_id, replica_id, doc)
    }

    /// Restore a read-only projection for staging atomic, colocated Thread forks.
    pub fn observe(db: &Path, root: &Path) -> Result<Self> {
        let connection = observer_connection(db)?;
        connection.execute_batch("BEGIN")?;
        check_workspace_schema(&connection)?;
        let (id, snapshot, replica, frontiers): (String, Vec<u8>, String, String) = connection.query_row(
            "SELECT workspace_id,snapshot,(SELECT value FROM workspace_meta WHERE key='replica_id'),frontiers
             FROM workspace_state WHERE singleton=1 AND (SELECT value FROM metadata WHERE key='project_root')=?",
            [root.to_string_lossy().as_ref()], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
        ).context("root_mismatch: no workspace checkpoint at this root")?;
        let workspace_id = WorkspaceId::parse(&id, "workspace_id")?;
        let doc = load_checkpoint(&snapshot, &frontiers)?;
        let workspace = Self::restore_workspace(
            connection,
            root.to_path_buf(),
            workspace_id,
            ReplicaId::parse(&replica, "replica_id")?,
            doc,
        )?;
        workspace.store.connection.execute_batch("COMMIT")?;
        Ok(workspace)
    }

    fn restore_workspace(
        connection: Connection,
        root: std::path::PathBuf,
        workspace_id: WorkspaceId,
        replica_id: ReplicaId,
        doc: LoroDoc,
    ) -> Result<Self> {
        let store = WorkspaceStore {
            connection,
            root,
            workspace_id,
            local_name: format!("uid:{}", rustix::process::geteuid().as_raw()),
            replica_id,
        };
        let primary = store.restore(workspace_id.primary_thread_id(), doc, None)?;
        let projections = ProjectionCache::default();
        projections.snapshot(&primary)?;
        Ok(Self {
            store,
            projections,
            primary,
            branches: BTreeMap::new(),
            memory: memory::Memory::default(),
        })
    }

    pub fn clear_observed_branches(&mut self) -> Result<()> {
        anyhow::ensure!(
            self.store.connection.is_readonly("main")?,
            "expected read-only observer"
        );
        self.branches.clear();
        self.evict_projections();
        Ok(())
    }

    /// Canonical project directory for local language server mirrors.
    pub fn root(&self) -> &Path {
        &self.store.root
    }

    /// Borrows the primary Thread for reads at its head or a retained frontiers.
    pub fn primary(&self) -> ThreadView<'_> {
        ThreadView {
            thread: &self.primary,
            projections: &self.projections,
        }
    }

    /// Release cached documents and annotation indexes. Existing snapshots
    /// remain valid and future reads rebuild from committed history.
    pub fn evict_projections(&mut self) {
        self.projections.clear();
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
            return self.edit_primary().thread_query(method, &input);
        }
        if let Some(id) = self.requested_child(&input)? {
            return self.select_id(id)?.request_child(method, input, None);
        }
        self.edit_primary().request(method, input)
    }
}

impl WorkspaceStore {
    /// Returns the persistent ID of this database replica, shared by its branches.
    pub fn replica_id(&self) -> String {
        self.replica_id.to_string()
    }
}

impl ThreadView<'_> {
    /// Check a proposal base before a separate application journal is prepared.
    /// Mutation entry points repeat this check before writing native text ops.
    ///
    /// # Errors
    ///
    /// Rejects an unavailable base, a changed content hash, or an intervening text
    /// operation on this document, even if an undo restored the original bytes.
    pub fn validate_text_base(&self, document_id: &str, base_frontiers: &str) -> Result<()> {
        let current = self.projected(&self.doc, document_id)?;
        self.validate_base(
            document_id,
            &current,
            &protocol::decode_frontiers(base_frontiers)?,
        )
    }

    /// Reads every document at an exact revision, including disputed and retired files.
    /// Pass `None` for the current revision or use [`ThreadSnapshot::documents`]
    /// to read a content node without resolving a revision.
    ///
    /// # Errors
    ///
    /// Fails if the revision or any document cannot be resolved.
    pub fn documents(&self, frontiers: Option<&str>) -> Result<Vec<DocumentView>> {
        let doc = self.observed_frontiers(frontiers)?;
        maps::DOCUMENTS
            .read(&doc)?
            .keys()
            .map(|id| self.document_view(&doc, &id.to_string()))
            .collect()
    }

    /// Reads a document by ID and pairs it with the observed frontiers.
    /// Pass `None` for the current head. The returned [`DocumentView`] owns an
    /// [`Arc<Document>`] and its observed frontiers. Clones share the same buffer.
    ///
    /// # Errors
    ///
    /// Fails if the frontiers or document cannot be resolved.
    pub fn document(&self, id: &str, frontiers: Option<&str>) -> Result<DocumentView> {
        let doc = self.observed_frontiers(frontiers)?;
        self.document_view(&doc, id)
    }

    /// Reopens a [`DocumentView::identifier`] against this thread's retained history.
    /// The checkout validates the pin’s Thread ID and fork lineage.
    pub fn document_at(&self, pin: &Identifier<DocumentId>) -> Result<DocumentView> {
        anyhow::ensure!(
            pin.version.thread_id == self.id(),
            "thread_mismatch: foreign document pin"
        );
        self.document_view(
            &self.checkout(&pin.version.frontiers)?,
            &pin.uuid.to_string(),
        )
    }

    /// Visits each annotation as it appeared at `frontiers`.
    ///
    /// # Errors
    ///
    /// Stops at the first frontiers, projection, or callback error. Earlier callback
    /// side effects are preserved.
    pub fn visit_annotations(
        &self,
        frontiers: &str,
        mut visit: impl FnMut(Value) -> Result<()>,
    ) -> Result<()> {
        let doc = self.at_frontiers(frontiers)?;
        for id in maps::ANNOTATIONS.read(&doc)?.keys() {
            visit(self.annotation_view(&doc, &id.to_string())?)?;
        }
        Ok(())
    }

    /// Resolves a discussion by annotation ID at `frontiers` or the current head.
    ///
    /// # Errors
    ///
    /// Fails if the ID, frontiers, or stored annotation cannot be resolved.
    pub fn annotation(&self, id: &str, frontiers: Option<&str>) -> Result<Value> {
        AnnotationId::parse(id, "annotation_id")?;
        let doc = self.observed_frontiers(frontiers)?;
        self.annotation_view(&doc, id)
    }
}
impl WorkspaceSession<'_> {
    /// Trusted service integration for assignment/task records.
    /// Reading a record never dispatches work.
    ///
    /// # Errors
    ///
    /// Fails for namespaces other than `assignments` and `task_events`, invalid
    /// UUIDs, conflicting retries, or a failed write.
    pub fn put_record(&mut self, namespace: &str, id: &str, value: Value) -> Result<()> {
        if !matches!(namespace, "assignments" | "task_events") {
            bail!("invalid_params: unsupported service record namespace");
        }
        validate_uuid(id, "record id")?;
        self.request(
            Method::WorkspaceRecord,
            json!({
                "op_id": OperationId::derive(namespace, id), "namespace": namespace,
                "record_id": id, "value": value,
            }),
        )?;
        Ok(())
    }
}
impl Thread {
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
}
impl WorkspaceSession<'_> {
    /// Returns a subscription checkpoint containing the stream, sequence, and frontiers.
    /// Resume changes against the same stream. Branches have distinct streams.
    ///
    /// # Errors
    ///
    /// Fails if the publication sequence cannot be read.
    pub fn cursor(&self) -> Result<Value> {
        if let Some(child) = self.child_id() {
            return self.branch_cursor(child);
        }
        self.store.primary_cursor(self.thread)
    }
}
impl WorkspaceStore {
    fn primary_cursor(&self, thread: &Thread) -> Result<Value> {
        let sequence: i64 = self.connection.query_row(
            "SELECT coalesce(max(sequence),0) FROM publications",
            [],
            |r| r.get(0),
        )?;
        Ok(
            json!({"stream_id":self.replica_id.stream_for(None),"workspace_id":self.workspace_id,"sequence":sequence,"frontiers":protocol::encode_frontiers(&thread.current_frontiers())}),
        )
    }
}
impl WorkspaceSession<'_> {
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
        let mut sql = self.store.connection.prepare(
            "SELECT sequence,method,after_frontiers,client,coalesce(external_id,c.op_id),
                    document_id,annotation_id,subject
             FROM publications c LEFT JOIN shared_operations USING(op_id)
             WHERE sequence>? ORDER BY sequence LIMIT 64",
        )?;
        let rows = sql
            .query_map([after], |r| {
                Ok(json!({
                    "sequence":r.get::<_,i64>(0)?, "method":r.get::<_,String>(1)?,
                    "frontiers":r.get::<_,String>(2)?, "client_instance_id":r.get::<_,Option<String>>(3)?,
                    "op_id":r.get::<_,Option<String>>(4)?, "document_id":r.get::<_,Option<String>>(5)?,
                    "annotation_id":r.get::<_,Option<String>>(6)?, "subject":r.get::<_,Option<String>>(7)?
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for event in &rows {
            for field in ["op_id", "client_instance_id"] {
                if let Some(id) = event[field].as_str() {
                    validate_uuid(id, field)?;
                }
            }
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
        OperationId::parse(operation, "op_id")?;
        let saved = self
            .store
            .connection
            .query_row(
                "SELECT fingerprint,result_json FROM workspace_receipts
             LEFT JOIN annotation_inputs USING(op_id) WHERE op_id=?",
                [operation],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((fingerprint, encoded)) = saved else {
            return Ok(None);
        };
        let expected = hash(&serde_json::to_vec(input)?);
        if fingerprint.as_deref() != Some(expected.as_str()) {
            bail!("idempotency_conflict: annotation parameters changed");
        }
        Ok(Some(serde_json::from_str(&encoded)?))
    }

    fn request(&mut self, method: Method, input: Value) -> Result<Value> {
        let origin = if method == Method::WorkspaceRecord && input["namespace"] != "assignments" {
            MutationOrigin::System
        } else {
            MutationOrigin::Actor {
                actor: self.store.local_actor(),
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
        let approval = match &origin {
            MutationOrigin::Integration { approval, .. } => Some(*approval),
            _ => None,
        };
        let display_author = match &origin {
            MutationOrigin::Actor { display_author, .. } => *display_author,
            MutationOrigin::Integration { approval, .. } => Some(approval.approver.name.as_str()),
            _ => None,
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
            Method::WorktreeList => return self.view().worktree_list(&input),
            Method::ContextSelection | Method::ContextPage | Method::ContextRead => {
                return self.view().context(method, &input, None);
            }
            Method::WorkspaceStatus => return self.status(),
            Method::WorkspaceSubscribe => return self.cursor(),
            Method::WorkspaceChanges => return self.changes(&input),
            Method::WorkspacePage => {
                let v = string(&input, "frontiers")?;
                let doc = self.at_frontiers(v)?;
                let key = string(&input, "kind")?;
                if !matches!(key, "documents" | "annotations") {
                    bail!("invalid_params: unknown page")
                }
                let ids: Vec<_> = read_wire_map(&doc, key)?
                    .into_keys()
                    .skip(integer(&input, "offset")?)
                    .take(128)
                    .collect();
                return checked(json!({"frontiers":v,"ids":ids}));
            }
            Method::DocumentRead => {
                return checked(serde_json::to_value(self.view().document(
                    string(&input, "document_id")?,
                    optional_string(&input, "frontiers")?,
                )?)?);
            }
            Method::DocumentList => {
                let frontiers = optional_string(&input, "frontiers")?;
                let observed = self.observed_frontiers(frontiers)?;
                return checked(json!({
                    "documents": self.view().document_metadata(frontiers)?, "frontiers": protocol::encode_frontiers(&observed.state_frontiers()),
                }));
            }
            Method::AnnotationRead | Method::AnnotationResolve => {
                return checked(self.view().annotation(
                    string(&input, "annotation_id")?,
                    optional_string(&input, "frontiers")?,
                )?);
            }
            Method::AnnotationList => {
                let filter = optional_string(&input, "document_id")?;
                let mut annotations = Vec::new();
                let doc = self.observed_frontiers(optional_string(&input, "frontiers")?)?;
                for (id, record) in maps::ANNOTATIONS.read(&doc)? {
                    let annotation = self.view().annotation_view(&doc, &id.to_string())?;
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
                    json!({"annotations": annotations, "frontiers":protocol::encode_frontiers(&doc.state_frontiers())}),
                );
            }
            _ => {}
        }
        if !method.is_workspace_mutation() {
            bail!("method_not_found: unsupported workspace method {method}");
        }
        let mut input = input;
        let operation = self.qualified_operation_id(&input)?;
        let op_id = operation.to_string();
        if self.child_id().is_some() {
            input["op_id"] = json!(op_id);
        }
        let used_for_fork = self.store.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM thread_forks WHERE parent_id=? AND op_id=?)",
            params![self.id().to_string(), op_id],
            |row| row.get::<_, bool>(0),
        )?;
        if used_for_fork {
            bail!("idempotency_conflict: operation already used for a fork");
        }
        let mut public = input.clone();
        if method == Method::AnnotationCreate {
            public.as_object_mut().unwrap().remove("semantic");
        }
        let request_hash = hash(&serde_json::to_vec(
            &json!({"method":method,"params":public}),
        )?);
        if let Some((previous, result)) = self
            .store
            .connection
            .query_row(
                "SELECT request_hash,result_json FROM workspace_receipts WHERE op_id=?",
                [&op_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        {
            if previous != request_hash {
                bail!("idempotency_conflict: op_id was used for different parameters");
            }
            return Ok(serde_json::from_str(&result)?);
        }
        ensure!(
            read_record(&self.doc, "operations", &op_id)?.is_none(),
            "storage: operation has no matching receipt"
        );
        // A retry after a login change must match the original receipt. Only
        // new records get the current display name, after hashing the stable input.
        if let Some(name) = display_author {
            input["author"] = name.into();
        }
        // Retain a full rollback checkpoint before any in-memory CRDT mutation.
        // Validation failures usually leave the frontier unchanged and preserve
        // undo stacks; a persistence failure resets ephemeral stacks on recovery.
        let previous = self.view().cached_snapshot()?;
        let before = self.doc.export(ExportMode::Snapshot)?;
        let before_frontiers = self.current_frontiers();
        ensure!(
            &before_frontiers == self.last_publication().frontiers(),
            "storage: Delta history differs from Thread head"
        );
        let before_vv = self.doc.oplog_vv();
        let outcome = (|| -> Result<Value> {
            let mut staged = None;
            let command = Mutation::parse(method, &input, operation, &before_frontiers)?;
            let mut applied = self.mutate(command, &before_frontiers, &mut staged)?;
            if let Some(approval) = approval {
                if applied.result["path"] != approval.candidate["path"] {
                    applied.result = self.rename_document(Rename {
                        document: DocumentId::parse(string(&input, "document_id")?, "document_id")?,
                        claim_id: ClaimId::from_operation(operation),
                        path: Path::new(string(approval.candidate, "path")?),
                        observed: before_frontiers.clone(),
                        author: author(&input)?,
                    })?;
                    applied.authored.after = Version::new(self.id(), self.current_frontiers());
                }
                approval.validate_result(&applied.result)?;
            }
            let (delta, record) =
                self.commit_operation(method, &input, operation, origin, &request_hash, &applied)?;
            let mut result = applied.result;
            if let Some(id) = result.get("annotation_id").and_then(Value::as_str) {
                result = self.view().annotation_view(&self.doc, id)?;
            }
            let authored_frontiers = if method == Method::DocumentEditLocal {
                Some(string(&record["authored"]["after"], "frontiers")?)
            } else {
                None
            };
            let transition = delta.transition();
            let after_frontiers = protocol::encode_frontiers(transition.after.frontiers());
            if let Some(object) = result.as_object_mut() {
                object.insert("frontiers".into(), json!(after_frontiers));
                object.insert("delta_id".into(), json!(delta.id()));
                if let Some(authored) = authored_frontiers {
                    object.insert("authored_frontiers".into(), authored.into());
                }
            }
            enrich(&mut result)?;
            let result = checked(result)?;
            // A local document command only changes its returned document.
            let projection = if projection::advances(&self.doc, transition)? {
                Some(ThreadSnapshot::project(
                    &self.doc,
                    self.workspace_id,
                    self.id(),
                    transition.after.frontiers().clone(),
                    Some(&previous),
                    staged.as_ref(),
                    |id| match method {
                        method if method.is_annotation() => false,
                        _ => result["document_id"]
                            .as_str()
                            .is_none_or(|changed| changed == id),
                    },
                )?)
            } else {
                None
            };
            let snapshot = self.doc.export(ExportMode::Snapshot)?;
            let update = self.doc.export(ExportMode::updates(&before_vv))?;
            let thread_id = self.id();
            let before_frontiers = protocol::encode_frontiers(transition.before.frontiers());
            let thread = self.id().to_string();
            let child_id = self.child_id();
            let tx = self
                .store
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(approval) = approval {
                let current: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM thread_heads WHERE thread_id=? AND frontiers=?) AND
                     COALESCE((SELECT frontiers FROM thread_heads WHERE thread_id=?),
                     (SELECT frontiers FROM workspace_state WHERE singleton=1))=?",
                    params![
                        string(approval.candidate, "source_thread_id")?,
                        string(approval.candidate, "source_frontiers")?,
                        thread,
                        before_frontiers
                    ],
                    |row| row.get(0),
                )?;
                if !current {
                    bail!("stale_approval: review preconditions changed");
                }
            }
            let changed = if let Some(child) = child_id {
                tx.execute(
                    "UPDATE thread_heads SET snapshot=?,frontiers=? WHERE thread_id=? AND frontiers=?",
                    params![snapshot, after_frontiers, child.to_string(), before_frontiers],
                )?
            } else {
                tx.execute(
                    "UPDATE workspace_state SET snapshot=?,frontiers=? WHERE singleton=1 AND frontiers=?",
                    params![snapshot, after_frontiers, before_frontiers],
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
                "INSERT OR IGNORE INTO workspace_views VALUES (?,?,?)",
                params![thread_id.to_string(), after_frontiers, now()],
            )?;
            tx.execute("INSERT INTO workspace_changes(op_id,method,before_frontiers,after_frontiers,update_bytes,created_at,branch_id) VALUES (?,?,?,?,?,?,?)",
                params![op_id,method.as_str(),before_frontiers,after_frontiers,update,now(),child_id.map(|id| id.to_string())])?;
            let change = tx.last_insert_rowid();
            history::append_delta(&tx, change, &delta, &record)?;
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
                        authored_frontiers,
                        input["sequence"].as_i64(),
                        thread
                    ],
                )?;
            }
            if let Some(authored) = authored_frontiers {
                tx.execute(
                    "INSERT OR IGNORE INTO workspace_views VALUES (?,?,?)",
                    params![thread_id.to_string(), authored, now()],
                )?;
            }
            tx.commit()?;
            let file = delta.file_id();
            self.thread.append_publication(delta, projection.is_some());
            if let Some(projection) = projection {
                self.projections.publish(projection, method, file);
            }
            Ok(result)
        })();
        match outcome {
            Ok(value) => Ok(value),
            Err(error) => {
                if self.doc.is_detached() && self.doc.oplog_vv() == before_vv {
                    self.doc.try_checkout_to_latest()?;
                }
                if self.current_frontiers() != before_frontiers
                    || self.doc.is_detached()
                    || self.doc.oplog_vv() != before_vv
                {
                    let restored = LoroDoc::new();
                    restored
                        .import(&before)
                        .context("storage: could not restore workspace checkpoint")?;
                    self.doc = restored;
                    self.undo = Default::default();
                }
                Err(error)
            }
        }
    }

    fn mutate(
        &mut self,
        command: Mutation<'_>,
        before: &Frontiers,
        staged: &mut Option<Arc<Document>>,
    ) -> Result<AppliedMutation> {
        let base = command.base().unwrap_or(before).clone();
        let result = match command {
            Mutation::Open { path, seed } => self.open_document(path, seed, staged),
            Mutation::Rename(rename) => self.rename_document(rename),
            Mutation::Document { id, change } => {
                let id = id.to_string();
                let id = id.as_str();
                self.require_live(id)?;
                match change {
                    TextChange::Retire { base, operation } => {
                        let view = self.view().document_view(&self.doc, id)?;
                        if view.version.frontiers != base || view.path_candidates.len() != 1 {
                            bail!("stale_version: refresh before retiring")
                        }
                        insert_record(&self.doc, "retired", id, &json!({"op_id":operation}))?;
                        self.doc
                            .commit_with(CommitOptions::new().origin("teammates/meta"));
                        Ok(json!({"document_id":id,"retired":true}))
                    }
                    TextChange::Local(edit) => return self.local_edit(id, edit, staged),
                    TextChange::Edit { base, edits, agent } => {
                        let current = self.view().projected(&self.doc, id)?;
                        self.view().validate_base(id, &current, &base)?;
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
                    annotation_id: AnnotationId::random(),
                    body: body.into(),
                    author,
                    original: capture.resolve(&self.view())?,
                    git_head: head.map(str::to_owned),
                    git_index: index.map(str::to_owned),
                    semantic: semantic.cloned().unwrap_or(Value::Null),
                    created_at: now(),
                };
                self.create_annotation(annotation)
            }
            Mutation::Reply {
                annotation,
                reply_id,
                author,
                body,
            } => self.reply(annotation, reply_id, author, body),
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
        }?;
        Ok(AppliedMutation {
            result,
            authored: Transition {
                before: Version::new(self.id(), base),
                after: Version::new(self.id(), self.current_frontiers()),
            },
        })
    }
}
impl Thread {
    fn require_live(&self, id: &str) -> Result<()> {
        if read_record(&self.doc, "retired", id)?.is_some() {
            bail!("retired: document incarnation has ended")
        }
        Ok(())
    }

    /// Current Loro revision for optimistic writes and receipts.
    /// Service records may change it without advancing [`Self::head_frontiers`].
    pub fn current_frontiers(&self) -> Frontiers {
        self.doc.state_frontiers()
    }

    fn at_frontiers(&self, frontiers: &str) -> Result<LoroDoc> {
        self.checkout(&protocol::decode_frontiers(frontiers)?)
    }

    fn checkout(&self, frontiers: &Frontiers) -> Result<LoroDoc> {
        // The owner serializes reads. A reference clone is sufficient at the head.
        if frontiers == &self.doc.state_frontiers() {
            return Ok(self.doc.clone());
        }
        let view = self
            .doc
            .fork_at(frontiers)
            .context("unavailable_history: frontiers are not retained in this workspace")?;
        anyhow::ensure!(
            view.state_frontiers() == *frontiers,
            "unavailable_history: inexact checkout"
        );
        self.check_lineage(&view)?;
        Ok(view)
    }
}

impl ThreadView<'_> {
    fn document_metadata(&self, frontiers: Option<&str>) -> Result<Vec<Value>> {
        Ok(self
            .documents(frontiers)?
            .into_iter()
            .map(|d| {
                json!({
                    "document_id":d.id,"path":d.path,"path_candidates":d.path_candidates,"retired":d.retired,
                    "content_hash":d.content_hash,"byte_length":d.byte_length(),"line_count":d.line_count(),
                })
            })
            .collect())
    }
}
impl WorkspaceSession<'_> {
    fn status(&self) -> Result<Value> {
        Ok(
            json!({"workspace_id":self.store.workspace_id,"thread_id":self.id(),"replica_id":self.store.replica_id,
            "frontiers":protocol::encode_frontiers(&self.current_frontiers()),"engine":"loro-1.20.0","index":"zed-rope","tree":"gpui_sum_tree",
            "documents":maps::DOCUMENTS.read(&self.doc)?.len(),
            "annotations":maps::ANNOTATIONS.read(&self.doc)?.len(),
            "history":"full","undo_scope":"local-document-current-service-session",
            "sync":"editor-journal"}),
        )
    }
}
impl Thread {
    fn observed_frontiers(&self, frontiers: Option<&str>) -> Result<LoroDoc> {
        match frontiers {
            Some(v) => self.at_frontiers(v),
            None => Ok(self.doc.clone()),
        }
    }
}

fn text_root(id: &str) -> String {
    format!("text:{id}")
}
fn map_root(namespace: &str) -> String {
    format!("teammates.{namespace}")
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
            validate_record_ids(namespace, &id, &value)?;
        }
    }
    Ok(())
}

fn validate_record_ids(namespace: &str, key: &str, value: &Value) -> Result<()> {
    // The sole singleton is a named Loro root, not an entity key.
    if namespace != "identity" || key != "workspace" {
        validate_uuid(key, namespace)?;
    }
    validate_ids(value)?;
    match namespace {
        "identity" if key != "workspace" => {
            serde_json::from_value::<Identifier<Publication>>(value["parent"].clone())
                .context("storage: invalid fork parent")?;
        }
        "annotations" => validate_ids(&value["original"])?,
        "bindings" => validate_ids(&value["target"])?,
        "operations" => {
            ThreadId::parse(string(value, "thread_id")?, "thread_id")?;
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
    // An obsolete optional selector must never turn a historical read into a live one.
    for field in [
        "version",
        "base_version",
        "observed_version",
        "expected_version",
        "source_version",
        "target_version",
        "authored_version",
        "before_version",
        "after_version",
    ] {
        if input.get(field).is_some() {
            bail!("invalid_params: unsupported checkout field {field}");
        }
    }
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
            validate_uuid(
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
                validate_uuid(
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
// Keep the decoder with its namespace so a caller cannot read replies as claims.
mod maps {
    use std::marker::PhantomData;

    use super::*;

    #[derive(Clone, Copy)]
    pub(super) struct RecordMap<K>(&'static str, PhantomData<K>);

    impl<K: EntityId> RecordMap<K> {
        pub(super) fn name(self) -> &'static str {
            self.0
        }

        pub(super) fn read(self, doc: &LoroDoc) -> Result<BTreeMap<K, Value>> {
            decode_map(doc, self.0, |key| K::parse(key, self.0))
        }
    }

    pub(super) const DOCUMENTS: RecordMap<DocumentId> = RecordMap("documents", PhantomData);
    pub(super) const ANNOTATIONS: RecordMap<AnnotationId> = RecordMap("annotations", PhantomData);
    pub(super) const REPLIES: RecordMap<ReplyId> = RecordMap("replies", PhantomData);
    pub(super) const BINDINGS: RecordMap<ClaimId> = RecordMap("bindings", PhantomData);
    pub(super) const STATUSES: RecordMap<ClaimId> = RecordMap("statuses", PhantomData);
    pub(super) const RENAMES: RecordMap<ClaimId> = RecordMap("renames", PhantomData);
    pub(super) const OPERATIONS: RecordMap<OperationId> = RecordMap("operations", PhantomData);
}

fn read_wire_map(doc: &LoroDoc, namespace: &str) -> Result<BTreeMap<String, Value>> {
    decode_map(doc, namespace, |key| {
        validate_uuid(key, namespace)?;
        Ok(key.to_owned())
    })
}

fn read_raw_map(doc: &LoroDoc, namespace: &str) -> Result<BTreeMap<String, Value>> {
    decode_map(doc, namespace, |key| Ok(key.to_owned()))
}

fn decode_map<K: Ord>(
    doc: &LoroDoc,
    namespace: &str,
    key_of: impl Fn(&str) -> Result<K>,
) -> Result<BTreeMap<K, Value>> {
    let mut result = BTreeMap::new();
    let mut error = None;
    doc.get_map(map_root(namespace)).for_each(|key, value| {
        let record = (|| -> Result<_> {
            let encoded = value
                .into_value()
                .ok()
                .and_then(|v| v.into_string().ok())
                .with_context(|| {
                    format!(
                        "invalid_params: stored {namespace} records must be immutable JSON strings"
                    )
                })?;
            let value = serde_json::from_str(encoded.as_str())
                .with_context(|| format!("invalid_params: invalid stored {namespace} JSON"))?;
            Ok((key_of(key)?, value))
        })();
        match record {
            Ok((key, value)) => {
                if result.insert(key, value).is_some() {
                    error = Some(anyhow!(
                        "idempotency_conflict: duplicate {namespace} identity"
                    ));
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
    let Some(value) = map.get(id) else {
        return Ok(None);
    };
    let encoded = value
        .into_value()
        .ok()
        .and_then(|v| v.into_string().ok())
        .context("invalid_params: stored record must be a JSON string")?;
    let value = serde_json::from_str(encoded.as_str())
        .context("invalid_params: invalid stored record JSON")?;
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
    claims: maps::RecordMap<ClaimId>,
    annotation: &str,
) -> Result<Vec<(ClaimId, Value)>> {
    let claims: Vec<_> = claims
        .read(doc)?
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

impl ThreadView<'_> {
    fn projected(&self, doc: &LoroDoc, id: &str) -> Result<Arc<Document>> {
        let key = DocumentId::parse(id, "document_id")?;
        if self.is_head_checkout(&doc.state_frontiers()) {
            return self
                .cached_snapshot()?
                .documents
                .get(&key)
                .cloned()
                .with_context(|| format!("not_found: documents record {id} does not exist"));
        }
        Document::project(doc, id, None)
    }

    fn document_view(&self, doc: &LoroDoc, id: &str) -> Result<DocumentView> {
        Ok(self
            .projected(doc, id)?
            .view(Version::new(self.id(), doc.state_frontiers())))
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
        let before = instance.workspace.primary.current_frontiers();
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
            assert_eq!(instance.workspace.primary.current_frontiers(), before);
        }
        let request = json!({"op_id":protocol::OperationId::random(),"path":"demo","text":"a"});
        let file = instance
            .workspace
            .request(Method::DocumentOpen, request.clone())?;
        let head = instance.workspace.request(Method::ThreadRead, json!({}))?;
        for key in ["workspace_id", "thread_id", "root_id", "stream_id"] {
            validate_uuid(string(&head, key)?, key)?;
        }
        let child = instance.request(Method::ThreadFork, json!({"frontiers":head["frontiers"]}));
        validate_uuid(string(&child, "thread_id")?, "thread_id")?;
        validate_uuid(string(&file, "delta_id")?, "delta_id")?;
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
                "document_id":id,"frontiers":doc["frontiers"],"start":2,"end":9,"body":"Inspect Unicode",
                "semantic":{"symbol_id":"symbol-1","intent":"selected_subtree"},
            }),
        );
        let annotation_id = annotation["annotation_id"].as_str().unwrap();
        assert_eq!(annotation["original"]["quote"], "한🙂");
        a.edit(id, 0..0, "é");
        a.restart();
        let attached = a
            .workspace
            .primary()
            .annotation(annotation_id, None)
            .unwrap();
        assert_eq!(attached["resolution"]["status"], "present_unchanged");
        assert_eq!(attached["resolution"]["targets"][0]["start"], 4);
        assert_eq!(attached["resolution"]["targets"][0]["end"], 11);
        assert_eq!(attached["semantic"]["symbol_id"], "symbol-1");
        a.edit(id, 4..11, "");
        let deleted = a
            .workspace
            .primary()
            .annotation(annotation_id, None)
            .unwrap();
        assert_eq!(deleted["resolution"]["status"], "deleted");
        assert_eq!(deleted["original"]["quote"], "한🙂");
        assert_eq!(deleted["original"]["start"], 2);
        assert_eq!(
            a.workspace
                .primary()
                .document(id, Some(doc["frontiers"].as_str().unwrap()))
                .unwrap()
                .text(),
            "ab한🙂z"
        );
    }

    #[test]
    fn idempotent_retry_is_exact_and_mismatched_retry_is_rejected() {
        let mut a = TestWorkspace::new();
        let input = json!({"op_id":protocol::OperationId::derive("test","create-once"),"path":"a.txt","text":"original"});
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
                    "op_id":protocol::OperationId::derive("test","create-once"),"path":"a.txt","text":"different",
                }),
            )
            .unwrap_err();
        assert!(conflicting.to_string().starts_with("idempotency_conflict:"));
        assert_eq!(a.workspace.primary().documents(None).unwrap().len(), 1);
    }

    #[test]
    fn concurrent_rebindings_remain_ambiguous_until_explicitly_acknowledged() -> Result<()> {
        let mut a = TestWorkspace::new();
        let doc = a.create("a.rs", "one two three");
        let id = doc["document_id"].as_str().unwrap();
        let annotation = a.request(
            Method::AnnotationCreate,
            json!({"document_id":id,"frontiers":doc["frontiers"],
            "start":0,"end":3,"body":"Question"}),
        );
        let annotation_id = annotation["annotation_id"].as_str().unwrap();
        a.request(
            Method::AnnotationRebind,
            json!({"op_id":"10000000-0000-4000-8000-000000000001","annotation_id":annotation_id,
            "document_id":id,"frontiers":protocol::encode_frontiers(&a.read(id).version.frontiers),"start":4,"end":7,"supersedes":[]}),
        );
        let before = a
            .workspace
            .primary()
            .annotations_in(id, &a.workspace.primary.current_frontiers(), 0..13)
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
        a.request(
            Method::AnnotationRebind,
            json!({"op_id":"10000000-0000-4000-8000-000000000002","annotation_id":annotation_id,
            "document_id":id,"frontiers":annotation["frontiers"],"start":8,"end":13,"supersedes":[]}),
        );
        let candidates = a
            .workspace
            .primary()
            .annotations_in(id, &a.workspace.primary.current_frontiers(), 0..13)
            .unwrap();
        assert_eq!(candidates.len(), 2);
        assert!(candidates.iter().all(|span| span.attachment.ambiguous));
        let page = a.workspace.request(
            Method::ContextSelection,
            json!({"document_id":id,"frontiers":protocol::encode_frontiers(&a.workspace.primary.current_frontiers()),"start":0,"end":13}),
        )?;
        assert_eq!(page["total"], 1);
        assert_eq!(page["threads"][0]["matches"], json!(candidates));
        let merged = a
            .workspace
            .primary()
            .annotation(annotation_id, None)
            .unwrap();
        assert_eq!(merged["resolution"]["status"], "ambiguous");
        assert_eq!(
            merged["resolution"]["claim_ids"],
            json!([
                "10000000-0000-4000-8000-000000000001",
                "10000000-0000-4000-8000-000000000002"
            ])
        );
        let resolved = a.request(
            Method::AnnotationRebind,
            json!({"annotation_id":annotation_id,"document_id":id,
            "frontiers":protocol::encode_frontiers(&a.read(id).version.frontiers),"start":4,"end":7,"supersedes":["10000000-0000-4000-8000-000000000001","10000000-0000-4000-8000-000000000002"]}),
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
            json!({"document_id":id,"frontiers":doc["frontiers"],
            "start":1,"end":8,"body":"Selected span"}),
        );
        let annotation_id = annotation["annotation_id"].as_str().unwrap();
        a.edit(id, 8..8, "outside-right");
        a.edit(id, 1..1, "outside-left");
        let resolved = a
            .workspace
            .primary()
            .annotation(annotation_id, None)
            .unwrap();
        assert_eq!(resolved["resolution"]["targets"][0]["quote"], "한🙂");
        assert_eq!(resolved["resolution"]["status"], "present_unchanged");
        let start = resolved["resolution"]["targets"][0]["start"]
            .as_u64()
            .unwrap() as usize;
        a.edit(id, start + 3..start + 3, "inside");
        let resolved = a
            .workspace
            .primary()
            .annotation(annotation_id, None)
            .unwrap();
        assert_eq!(resolved["resolution"]["targets"][0]["quote"], "한inside🙂");
        assert_eq!(resolved["resolution"]["status"], "present_modified");
        let at_creation = a
            .workspace
            .primary()
            .documents(Some(doc["frontiers"].as_str().unwrap()))
            .unwrap();
        assert_eq!(at_creation[0].text(), "a한🙂z");
    }

    #[test]
    fn concurrent_reply_reopens_resolution_without_discarding_the_decision() {
        let mut a = TestWorkspace::new();
        let document = a.create("a.txt", "text");
        let annotation = a.request(
            Method::AnnotationCreate,
            json!({"document_id":document["document_id"],
            "frontiers":document["frontiers"],"start":0,"end":4,"body":"Discussion"}),
        );
        let id = annotation["annotation_id"].as_str().unwrap();
        let resolved = a.request(
            Method::AnnotationSetStatus,
            json!({"annotation_id":id,"status":"resolved"}),
        );
        assert_eq!(resolved["status"], "resolved");
        a.request(
            Method::AnnotationReply,
            json!({"op_id":"f325110d-846a-5ce9-86be-880123410e3c","annotation_id":id,"body":"An additional concern"}),
        );
        a.restart();
        {
            let thread = a.workspace.primary().annotation(id, None).unwrap();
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
    fn root_binding_immutable_records_and_durable_assignments() {
        let mut a = TestWorkspace::new();
        a.create("a.txt", "a");
        let replica_id = a.workspace.store().replica_id();
        a.workspace
            .edit_primary()
            .put_record(
                "assignments",
                "d948145e-89d9-56a6-a328-ec0b501e40b8",
                json!({"assignment_id":"d948145e-89d9-56a6-a328-ec0b501e40b8",
            "executor_replica":replica_id,"agent":"reviewer"}),
            )
            .unwrap();
        assert!(
            a.workspace
                .edit_primary()
                .put_record(
                    "assignments",
                    "d948145e-89d9-56a6-a328-ec0b501e40b8",
                    json!({"different":true})
                )
                .is_err()
        );
        let records = a.workspace.primary.records("assignments").unwrap();
        a.restart();
        assert_eq!(a.workspace.primary.records("assignments").unwrap(), records);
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
                "document_id":id,"frontiers":first["frontiers"],"start":1,"end":4,"body":"check"
            }),
        );
        let thread_id = string(&note, "annotation_id")?;
        let frontiers = instance.workspace.primary.current_frontiers();
        let original = instance
            .workspace
            .primary()
            .annotations_in(id, &frontiers, 2..3)?;
        assert_eq!(original.len(), 1);
        assert!(
            instance
                .workspace
                .primary()
                .annotations_in(id, &frontiers, 4..4)?
                .is_empty()
        );
        assert!(
            instance
                .workspace
                .primary()
                .annotations_in(other, &frontiers, 1..2)
                .is_err()
        );
        instance.request(
            Method::AnnotationReply,
            json!({"annotation_id":thread_id,"body":"reply"}),
        );
        assert!(
            instance
                .workspace
                .projections
                .index(
                    instance.workspace.primary.id(),
                    instance.workspace.primary.head_frontiers(),
                    DocumentId::parse(id, "document_id")?
                )
                .is_some()
        );
        instance.edit(id, 0..0, "한");
        let shifted = instance.workspace.primary().annotations_in(
            id,
            &instance.workspace.primary.current_frontiers(),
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
            instance.workspace.primary().annotations_in(
                id,
                &instance.workspace.primary.current_frontiers(),
                2..3
            )?,
            original
        );
        instance.request(Method::DocumentRedo, json!({"document_id":id}));
        assert_eq!(
            instance.workspace.primary().annotations_in(
                id,
                &instance.workspace.primary.current_frontiers(),
                4..5
            )?,
            shifted
        );
        instance.edit(id, 4..7, "bcd");
        assert_eq!(instance.read(id).text(), "한abcde");
        assert!(
            instance
                .workspace
                .primary()
                .annotations_in(id, &instance.workspace.primary.current_frontiers(), 0..8)?
                .is_empty()
        );
        assert_eq!(
            instance
                .workspace
                .primary()
                .annotations_in(id, &frontiers, 2..3)?,
            original
        );
        instance.request(Method::DocumentUndo, json!({"document_id":id}));
        // Undo restores the bytes using new insertion IDs, not the deleted origins.
        assert_eq!(instance.read(id).text(), "한abcde");
        assert_eq!(
            instance.workspace.primary().annotation(thread_id, None)?["resolution"]["status"],
            "deleted"
        );
        assert!(
            instance
                .workspace
                .primary()
                .annotations_in(id, &instance.workspace.primary.current_frontiers(), 4..5)?
                .is_empty()
        );
        let before = instance.workspace.primary.current_frontiers();
        assert!(
            instance
                .workspace
                .primary()
                .annotations_in(other, &before, 0..7)?
                .is_empty()
        );
        instance.request(
            Method::AnnotationRebind,
            json!({
                "op_id":"5468b4f4-6091-50c7-9fa5-7776c0f54cba","annotation_id":thread_id,"frontiers":protocol::encode_frontiers(&before),"document_id":other,
                "start":3,"end":7,"supersedes":[]
            }),
        );
        let after = instance.workspace.primary.current_frontiers();
        assert!(
            instance
                .workspace
                .primary()
                .annotations_in(id, &after, 0..8)?
                .is_empty()
        );
        let rebound = instance
            .workspace
            .primary()
            .annotations_in(other, &after, 3..3)?;
        assert!(
            matches!(rebound.as_slice(), [AnnotationSpan{attachment: Attachment {claim_id:Some(claim),ambiguous:false,..},..}] if claim.to_string()=="5468b4f4-6091-50c7-9fa5-7776c0f54cba")
        );
        instance.restart();
        assert_eq!(
            instance
                .workspace
                .primary()
                .annotations_in(other, &after, 3..7)?,
            rebound
        );
        assert_eq!(
            instance
                .workspace
                .primary()
                .annotations_in(id, &frontiers, 2..3)?,
            original
        );
        Ok(())
    }
}
