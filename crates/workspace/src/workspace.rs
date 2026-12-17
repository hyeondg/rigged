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
//! let _store = Store::open(&db, root.path())?;
//! let mut project = Workspace::open(&db, root.path())?;
//! let initial = project.primary().head_version().to_owned();
//! project.request(Method::DocumentOpen, json!({
//!     "op_id": Uuid::new_v4(),
//!     "path": "notes.txt",
//!     "text": "aλb"
//! }))?;
//!
//! let thread = project.primary();
//! assert!(thread.documents_at_version(&initial)?.is_empty());
//! let documents = thread.documents()?;
//! let view = documents.first().ok_or_else(|| anyhow::anyhow!("missing file"))?;
//! assert_eq!(view.text_in(1..3)?, "λ");
//! assert!(view.text_in(1..2).is_err());
//! # Ok(())
//! # }
//! ```
//!
//! # Choosing an API
//!
//! - Route protocol messages through [`Workspace::request`] or select a branch
//!   by UUID with [`Workspace::scoped_thread`].
//! - Pair a [`DocumentView`] with its version when querying [`Thread::threads_in`].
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
pub use document::{Document, DocumentView, Edit};
use loro::cursor::{Cursor, PosType, Side};
use loro::{CommitOptions, ContainerTrait, ExportMode, Frontiers, LoroDoc, UndoManager};
use protocol::{MAX_BUFFER_BYTES, MAX_FRAME_BYTES, Method, parse_uuid, stable_uuid};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use self::projection::ThreadSnapshot;

mod actor;
mod branch;
mod context;
mod crdt;
mod document;
mod integration;
mod memory;
mod mutation;
use mutation::{Claim, Mutation, Rename, TextChange};
mod projection;
mod thread;
mod thread_index;
pub use protocol::{
    Actor, ActorId, AnnotationId, ClientId, DeltaId, DocumentId, RunId, TaskId, ThreadId,
    ThreadVersion, Version, WorkspaceId,
};
pub use thread_index::{Attachment, ThreadSpan};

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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DocumentRecord {
    document_id: Uuid,
    path: PathBuf,
    created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OriginalRange {
    document_id: Uuid,
    path: PathBuf,
    version: String,
    #[serde(flatten)]
    bytes: Range<usize>,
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
    annotation_id: Uuid,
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

#[derive(Default)]
struct Ledger {
    undo: Vec<(Frontiers, Frontiers)>,
    redo: Vec<(Frontiers, Frontiers)>,
}

/// Owns a project's primary [thread](Thread), lazily loaded branches, and memory index.
///
/// Use [`Self::request`] for protocol dispatch or [`Self::primary`] for typed reads.
pub struct Workspace {
    memory: memory::Memory,
    primary: Thread,
    branches: BTreeMap<ThreadId, Thread>,
}

/// A branch of project history with its own Loro state and document projections.
///
/// A thread can contain many files and discussions. A [`ThreadSpan`] locates
/// one discussion within a file. Keep version tokens with their originating thread.
pub struct Thread {
    branch: Option<branch::Branch>,
    ledgers: BTreeMap<(ClientId, DocumentId), Ledger>,
    connection: Connection,
    root: PathBuf,
    workspace_id: Uuid,
    local_name: String,
    replica_id: Uuid,
    doc: LoroDoc,
    snapshot: ThreadSnapshot,
    undo: BTreeMap<Uuid, UndoManager>,
}

enum MutationOrigin<'a> {
    System,
    Actor {
        actor: Actor,
        display_author: Option<&'a str>,
    },
    Agent {
        actor: Actor,
        run_id: RunId,
    },
    Integration {
        actor: Actor,
        run_id: Option<RunId>,
        approval: &'a integration::Approval<'a>,
    },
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
        let mut connection = Connection::open(db)?;
        connection.busy_timeout(Duration::from_secs(3))?;
        connection.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;")?;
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
        let schema: String = tx.query_row(
            "SELECT value FROM workspace_meta WHERE key='schema_version'",
            [],
            |r| r.get(0),
        )?;
        if !matches!(schema.as_str(), "1" | "2" | protocol::WORKSPACE_SCHEMA) {
            bail!("storage: unsupported workspace schema {schema}");
        }
        // Migration 003 backfills all changes into the legacy feed. Once branches
        // exist only the scoped triggers in 008 may publish new changes.
        if schema != protocol::WORKSPACE_SCHEMA {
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
            Some(id) => id,
            None => {
                let id = Uuid::new_v4().to_string();
                tx.execute("INSERT INTO workspace_meta VALUES ('replica_id',?)", [&id])?;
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
                id
            }
            None => {
                let id = Uuid::new_v4().to_string();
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
                        id,
                        doc.export(ExportMode::Snapshot)?,
                        version_of(parse_uuid(&id, "workspace_id")?, &doc),
                    ],
                )?;
                id
            }
        };
        if schema == "1" {
            thread::upgrade(&tx, &workspace_id)?;
        }
        if schema != protocol::WORKSPACE_SCHEMA {
            tx.execute_batch(include_str!("../../../migrations/008_thread_tree.sql"))?;
        }
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS monitored_file_deltas
             ON thread_deltas(thread_id, json_extract(metadata,'$.file_id'), sequence) WHERE source='local';",
        )?;
        tx.commit()?;
        let mut this = Thread {
            branch: None,
            connection,
            root,
            workspace_id: parse_uuid(&workspace_id, "workspace_id")?,
            local_name: format!("uid:{}", rustix::process::geteuid().as_raw()),
            replica_id: parse_uuid(&replica_id, "replica_id")?,
            doc,
            snapshot: ThreadSnapshot::default(),
            undo: BTreeMap::new(),
            ledgers: BTreeMap::new(),
        };
        validate_stored_ids(&this.doc)?;
        this.snapshot =
            this.validate_project_at(&this.doc, &this.workspace_id.to_string(), None, |_| true)?;
        Ok(Self {
            primary: this,
            branches: BTreeMap::new(),
            memory: memory::Memory::default(),
        })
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
        if self.is_child_request(&input)? {
            return self.with_branch(method, input);
        }
        self.primary.request(method, input)
    }
}

impl Thread {
    /// Returns the persistent UUID of this database replica, shared by its branches.
    pub fn replica_id(&self) -> String {
        self.replica_id.to_string()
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
        self.validate_base(document_id, &current, base_version)
    }

    /// Borrows the opaque version of the current projection. Copy it before a write
    /// to read the same state later with [`Self::documents_at_version`].
    pub fn head_version(&self) -> &str {
        &self.snapshot.version
    }

    /// Yields `(id, path, content_hash, rope)` for active documents with a unique path.
    ///
    /// Excludes documents with multiple candidates and paths claimed by another
    /// active document. Use [`Self::documents`] to inspect conflicts.
    pub fn unambiguous_documents(&self) -> impl Iterator<Item = (Uuid, &Path, &str, &text::Rope)> {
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
            (!doc.retired && doc.path_candidates.len() == 1 && !conflicts.contains(&doc.path))
                .then_some((
                    *id,
                    doc.path.as_path(),
                    doc.content_hash.as_str(),
                    doc.rope(),
                ))
        })
    }

    /// Projects all documents at the head, including retired and disputed entries.
    ///
    /// # Errors
    ///
    /// Fails if a stored record cannot be read or projected.
    pub fn documents(&self) -> Result<Vec<DocumentView>> {
        self.documents_at(&self.doc)
    }

    /// Projects all documents at one retained version without moving the head.
    ///
    /// # Errors
    ///
    /// Fails for an invalid, foreign, or unavailable version or an invalid projection.
    pub fn documents_at_version(&self, version: &str) -> Result<Vec<DocumentView>> {
        self.documents_at(&self.at_version(version)?)
    }

    /// Shares the document at `version`, defaulting to the head. Use [`Self::document`]
    /// when the caller also needs the version token.
    ///
    /// # Errors
    ///
    /// Fails if the version or document cannot be resolved.
    pub fn document_snapshot(&self, id: &str, version: Option<&str>) -> Result<Arc<Document>> {
        self.projected(&self.observed_version(version)?, id)
    }

    /// Reads a document by UUID and pairs it with the observed version.
    /// Pass `None` for the current head.
    ///
    /// # Errors
    ///
    /// Fails if the version or document cannot be resolved.
    pub fn document(&self, id: &str, version: Option<&str>) -> Result<DocumentView> {
        let doc = self.observed_version(version)?;
        self.document_view(&doc, id)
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
        for id in read_map(&doc, "annotations")?.keys() {
            visit(self.annotation_view(&doc, &id.to_string())?)?;
        }
        Ok(())
    }

    /// Resolves a discussion by annotation UUID at `version` or the current head.
    ///
    /// # Errors
    ///
    /// Fails if the ID, version, or stored annotation cannot be resolved.
    pub fn annotation(&self, id: &str, version: Option<&str>) -> Result<Value> {
        parse_uuid(id, "annotation_id")?;
        let doc = self.observed_version(version)?;
        self.annotation_view(&doc, id)
    }

    /// Capture native anchors and an immutable quote for a semantic adapter.
    ///
    /// The half-open range uses UTF-8 bytes at `version`.
    ///
    /// # Errors
    ///
    /// Fails for unavailable history, invalid document IDs or byte boundaries,
    /// selections over 64 KiB, or anchors that cannot be encoded.
    pub fn capture_range(&self, id: &str, version: &str, range: Range<usize>) -> Result<Value> {
        let historical = self.at_version(version)?;
        Ok(serde_json::to_value(self.original_range(
            &historical,
            id,
            range,
        )?)?)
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
        Ok(read_map(&self.doc, namespace)?.into_values().collect())
    }

    /// Returns a subscription checkpoint containing the stream, sequence, and version.
    /// Resume changes against the same stream. Branches have distinct streams.
    ///
    /// # Errors
    ///
    /// Fails if the publication sequence cannot be read.
    pub fn cursor(&self) -> Result<Value> {
        if let Some(branch) = &self.branch {
            return self.branch_cursor(branch);
        }
        let sequence: i64 = self.connection.query_row(
            "SELECT coalesce(max(sequence),0) FROM publications",
            [],
            |r| r.get(0),
        )?;
        Ok(
            json!({"stream_id":self.replica_id,"workspace_id":self.workspace_id,"sequence":sequence,"version":self.version()}),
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

    /// Looks up an annotation receipt before recomputing semantic evidence.
    /// Returns `Ok(None)` when no receipt exists for the operation.
    ///
    /// # Errors
    ///
    /// Fails if the operation ID is missing, the saved input differs, or the receipt
    /// cannot be read or decoded.
    pub fn retry_annotation(&self, input: &Value) -> Result<Option<Value>> {
        let saved = self
            .connection
            .query_row(
                "SELECT fingerprint,request_hash,result_json FROM workspace_receipts
             LEFT JOIN annotation_inputs USING(op_id) WHERE op_id=?",
                [string(input, "op_id")?],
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
        let result: Value = serde_json::from_str(&encoded)?;
        let matches = if let Some(public) = public {
            public == hash(&serde_json::to_vec(input)?)
        } else {
            // Legacy receipts hashed host-derived evidence. Reconstruct the
            // legacy input from that receipt without consulting today's parser.
            let mut legacy = input.clone();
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
        let (actor, display_author, run_id, approval) = match origin {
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
            Method::ThreadChildren => return self.thread_children(&input),
            Method::WorktreeList => return self.worktree_list(&input),
            Method::ThreadRead => return self.thread_read(),
            Method::ThreadHistory => return self.thread_history(&input),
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
                let ids: Vec<_> = read_map(&doc, key)?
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
                return checked(json!({
                    "documents": self.document_metadata()?, "version": self.version(),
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
                for (id, record) in read_map(&doc, "annotations")? {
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
                    json!({"annotations": annotations, "version":version_of(self.scope(),&doc)}),
                );
            }
            _ => {}
        }
        if !method.is_workspace_mutation() {
            bail!("method_not_found: unsupported workspace method {method}");
        }
        let mut input = input;
        let op_id = self.qualified_operation_id(&input)?.to_string();
        if self.branch.is_some() {
            input["op_id"] = json!(op_id);
        }
        let used_for_fork = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM thread_forks WHERE parent_id=? AND op_id=?)",
            params![self.thread_id(), op_id],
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
        let before_workspace = self.workspace_id;
        let outcome = (|| -> Result<Value> {
            let mut deltas = Vec::new();
            let mut base = match method {
                Method::DocumentEdit | Method::DocumentReplace | Method::DocumentRetire => {
                    input["base_version"].as_str()
                }
                Method::AnnotationCreate => input["version"].as_str(),
                Method::DocumentRename | Method::AnnotationRebind | Method::AnnotationSetStatus => {
                    input["observed_version"].as_str()
                }
                _ => None,
            }
            .unwrap_or(&before_version)
            .to_owned();
            let mut staged = None;
            let command = Mutation::parse(method, &input)?;
            let mut result = self.mutate(command, &mut base, &mut staged, &mut deltas)?;
            if let Some(approval) = approval {
                if result["path"] != approval.candidate["path"] {
                    result = self.rename_document(Rename {
                        document: DocumentId::parse(string(&input, "document_id")?, "document_id")?,
                        operation: &op_id,
                        path: Path::new(string(approval.candidate, "path")?),
                        observed: Some(&before_version),
                        author: author(&input)?,
                    })?;
                }
                approval.validate_result(&result)?;
            }
            // Transport receipt IDs stay local. Replicating a new CRDT event on
            // every import would create an endless synchronization ping-pong.
            if method != Method::WorkspaceImport {
                let mut delta = self.delta(method, &input, &result, base, actor, run_id)?;
                if let Some(approval) = approval {
                    delta.task_id = approval.candidate["draft"]["task_id"]
                        .as_str()
                        .map(|id| TaskId::parse(id, "task_id"))
                        .transpose()?;
                }
                insert_record(
                    &self.doc,
                    "operations",
                    &op_id,
                    &json!({"method":method,"request_hash":request_hash,"replica_id":self.replica_id,"scope":self.scope(),"delta":delta,
                        "document_id":input.get("document_id"),
                        "origin":optional_string(&input,"origin")?.unwrap_or("editor/unknown")}),
                )?;
                deltas.push(delta);
            }
            self.doc
                .commit_with(CommitOptions::new().origin("teammates/meta"));
            if let Some(id) = result.get("annotation_id").and_then(Value::as_str) {
                result = self.annotation_view(&self.doc, id)?;
            }
            // Response versions always include their operation's metadata.
            if let Some(object) = result.as_object_mut() {
                object.insert("version".into(), self.version().into());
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
            let projection = self.validate_project_at(
                &self.doc,
                &self.workspace_id.to_string(),
                staged.as_ref(),
                |id| match method {
                    Method::WorkspaceImport => true,
                    Method::WorkspaceRecord => false,
                    method if method.is_annotation() => false,
                    _ => result["document_id"]
                        .as_str()
                        .is_none_or(|changed| changed == id),
                },
            )?;
            let snapshot = self.doc.export(ExportMode::Snapshot)?;
            let update = self.doc.export(ExportMode::updates(&before_vv))?;
            let after_version = self.version();
            let thread = self.thread_id();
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
            if let Some(branch) = &self.branch {
                let changed = tx.execute(
                    "UPDATE thread_heads SET snapshot=?,version=? WHERE thread_id=? AND version=?",
                    params![
                        snapshot,
                        after_version,
                        branch.id.to_string(),
                        before_version
                    ],
                )?;
                if changed != 1 {
                    bail!("stale_version: child head advanced");
                }
            } else {
                tx.execute(
                    "UPDATE workspace_state SET workspace_id=?,snapshot=?,version=? WHERE singleton=1",
                    params![self.workspace_id.to_string(), snapshot, after_version],
                )?;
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
                params![op_id,method.as_str(),before_version,after_version,update,now(),self.branch.as_ref().map(|b| b.id.to_string())])?;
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
            self.snapshot.publish(
                projection,
                method,
                result["document_id"]
                    .as_str()
                    .or(input["document_id"].as_str()),
            );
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
                    restored
                        .import(&before)
                        .context("storage: could not restore workspace checkpoint")?;
                    self.doc = restored;
                    self.workspace_id = before_workspace;
                    self.undo.clear();
                }
                Err(error)
            }
        }
    }

    fn mutate(
        &mut self,
        command: Mutation<'_>,
        authored_base: &mut String,
        staged: &mut Option<Arc<Document>>,
        deltas: &mut Vec<thread::Delta>,
    ) -> Result<Value> {
        match command {
            Mutation::Import { envelope } => self.import(envelope, deltas),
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
                    TextChange::Local(edit) => self.local_edit(id, edit, authored_base, staged),
                    TextChange::Edit { base, edits, agent } => {
                        let current = self.projected(&self.doc, id)?;
                        self.validate_base(id, &current, base)?;
                        self.apply_edits(edits, current, agent, None, staged)
                    }
                    TextChange::Replace { base, text, agent } => {
                        self.replace_document(id, base, text, agent, staged)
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
                    annotation_id: Uuid::new_v4(),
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
        let view = self
            .doc
            .fork_at(&frontiers)
            .context("unavailable_history: version is not retained in this workspace")?;
        self.check_lineage(&view)?;
        Ok(view)
    }

    fn documents_at(&self, doc: &LoroDoc) -> Result<Vec<DocumentView>> {
        read_map(doc, "documents")?
            .keys()
            .map(|id| self.document_view(doc, &id.to_string()))
            .collect()
    }

    fn document_metadata(&self) -> Result<Vec<Value>> {
        Ok(self
            .documents()?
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
            json!({"workspace_id":self.workspace_id,"thread_id":self.thread_id(),"replica_id":self.replica_id,
            "version":self.version(),"engine":"loro-1.20.0","index":"zed-rope","tree":"gpui_sum_tree",
            "documents":read_map(&self.doc,"documents")?.len(),
            "annotations":read_map(&self.doc,"annotations")?.len(),
            "history":"full","undo_scope":"local-document-current-service-session",
            "sync":"explicit-export-import","import_executes_assignments":false}),
        )
    }

    fn export(&self, input: &Value) -> Result<Value> {
        let document = self.observed_version(optional_string(input, "version")?)?;
        let mut envelope = json!({"format":FORMAT,"workspace_id":self.workspace_id,
            "version":version_of(self.scope(),&document),"data":BASE64.encode(document.export(ExportMode::Snapshot)?)});
        if let Some(branch) = &self.branch {
            envelope["thread_id"] = json!(branch.id);
        }
        checked(envelope)
    }

    fn import(&mut self, envelope: &Value, deltas: &mut Vec<thread::Delta>) -> Result<Value> {
        if string(envelope, "format")? != FORMAT {
            bail!("invalid_params: unsupported sync envelope");
        }
        let remote_id = string(envelope, "workspace_id")?;
        self.check_packet_scope(envelope, remote_id)?;
        let remote_key = parse_uuid(remote_id, "workspace_id")?;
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
        self.validate_project_at(&remote, remote_id, None, |_| true)?;
        let adopting = remote_key != self.workspace_id;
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
        for namespace in MAPS {
            let local = if adopting {
                BTreeMap::new()
            } else {
                read_raw_map(&self.doc, namespace)?
            };
            let mut expected = local.clone();
            for (id, value) in read_raw_map(&remote, namespace)? {
                validate_record_ids(namespace, &id, &value)?;
                if let Some(previous) = local.get(&id)
                    && previous != &value
                {
                    bail!(
                        "idempotency_conflict: imported immutable {namespace} record differs for {id}"
                    );
                }
                if *namespace == "operations" && !local.contains_key(&id) {
                    if let Some(branch) = &self.branch
                        && value["scope"] != branch.id.to_string()
                    {
                        bail!("thread_mismatch: operation outside the selected Thread");
                    }
                    let scope = self.branch.as_ref().map_or(remote_key, |branch| branch.id);
                    deltas.push(thread::Delta::from_record(
                        &remote,
                        &scope.to_string(),
                        &id,
                        &value,
                    )?);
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
        self.validate_project_at(&candidate, remote_id, None, |_| true)?;
        // Validation uses an isolated fork so malformed imports cannot destroy
        // the live service's ephemeral undo stacks before SQLite admission.
        if adopting {
            self.doc = candidate;
            self.workspace_id = remote_key;
            self.undo.clear();
        } else {
            self.doc.import_with(&bytes, "teammates/import")?;
        }
        Ok(
            json!({"workspace_id":self.workspace_id,"changed":before!=self.doc.oplog_vv(),
            "documents":self.document_metadata()?}),
        )
    }

    fn create_annotation(&mut self, annotation: AnnotationRecord) -> Result<Value> {
        let id = annotation.annotation_id;
        checked(serde_json::to_value(&annotation)?)?;
        insert_record(
            &self.doc,
            "annotations",
            &id.to_string(),
            &serde_json::to_value(annotation)?,
        )?;
        self.doc
            .commit_with(CommitOptions::new().origin("teammates/meta"));
        self.annotation_view(&self.doc, &id.to_string())
    }

    fn reply(
        &mut self,
        annotation: AnnotationId,
        operation: &str,
        author: String,
        body: &str,
    ) -> Result<Value> {
        let id = annotation.to_string();
        let id = id.as_str();
        require_record(&self.doc, "annotations", id)?;
        validate_text(body, MAX_BODY, "reply body")?;
        if body.trim().is_empty() {
            bail!("invalid_params: reply body must not be empty");
        }
        insert_record(
            &self.doc,
            "replies",
            operation,
            &json!({
                "reply_id":operation,"annotation_id":id,"body":body,
                "author":author,"created_at":now(),
            }),
        )?;
        self.doc
            .commit_with(CommitOptions::new().origin("teammates/meta"));
        self.annotation_view(&self.doc, id)
    }

    fn observed_version(&self, version: Option<&str>) -> Result<LoroDoc> {
        match version {
            Some(v) => self.at_version(v),
            None => Ok(self.doc.clone()),
        }
    }

    fn rebind(
        &mut self,
        claim: Claim<'_>,
        capture: mutation::Capture<'_>,
        supersedes: Vec<Uuid>,
        evidence: Option<&Value>,
    ) -> Result<Value> {
        let id = claim.annotation.to_string();
        let id = id.as_str();
        require_record(&self.doc, "annotations", id)?;
        let observed = self.observed_version(claim.observed)?;
        require_record(&observed, "annotations", id)?;
        validate_supersedes(&observed, "bindings", id, &supersedes)?;
        let target = capture.resolve(self)?;
        let Claim {
            operation, author, ..
        } = claim;
        insert_record(
            &self.doc,
            "bindings",
            operation,
            &json!({
                "claim_id":operation,"annotation_id":id,"target":target,
                "supersedes":supersedes,"evidence":evidence.cloned().unwrap_or(json!({"kind":"explicit"})),
                "author":author,"created_at":now(),
            }),
        )?;
        self.doc
            .commit_with(CommitOptions::new().origin("teammates/meta"));
        self.annotation_view(&self.doc, id)
    }

    fn set_status(
        &mut self,
        claim: Claim<'_>,
        status: &str,
        supersedes: Option<Vec<Uuid>>,
    ) -> Result<Value> {
        let id = claim.annotation.to_string();
        let id = id.as_str();
        let Claim {
            operation, author, ..
        } = claim;
        require_record(&self.doc, "annotations", id)?;
        if !matches!(status, "open" | "resolved") {
            bail!("invalid_params: status must be open or resolved");
        }
        let observed = self.observed_version(claim.observed)?;
        require_record(&observed, "annotations", id)?;
        let supersedes = if let Some(ids) = supersedes {
            ids
        } else {
            active_claims(&observed, "statuses", id)?
                .into_iter()
                .map(|(id, _)| id)
                .collect()
        };
        validate_supersedes(&observed, "statuses", id, &supersedes)?;
        let observed_reply_ids: Vec<Uuid> = read_map(&observed, "replies")?
            .into_iter()
            .filter(|(_, reply)| reply["annotation_id"].as_str() == Some(id))
            .map(|(id, _)| id)
            .collect();
        insert_record(
            &self.doc,
            "statuses",
            operation,
            &json!({
                "claim_id":operation,"annotation_id":id,"status":status,
                "supersedes":supersedes,"observed_reply_ids":observed_reply_ids,
                "author":author,"created_at":now(),
            }),
        )?;
        self.doc
            .commit_with(CommitOptions::new().origin("teammates/meta"));
        self.annotation_view(&self.doc, id)
    }

    fn validate_project_at(
        &self,
        doc: &LoroDoc,
        workspace_id: &str,
        staged: Option<&Arc<Document>>,
        refresh: impl Fn(&str) -> bool,
    ) -> Result<ThreadSnapshot> {
        let identity = require_record(doc, "identity", "workspace")?;
        if identity["workspace_id"].as_str() != Some(workspace_id)
            || identity["format"].as_str() != Some(FORMAT)
        {
            bail!("workspace_mismatch: envelope identity does not match the replicated workspace");
        }
        let mut documents = BTreeMap::new();
        let staged_id = staged.map(|candidate| candidate.id);
        for key in read_map(doc, "documents")?.into_keys() {
            let id = key.to_string();
            let previous = if staged_id == Some(key) {
                staged
            } else {
                self.snapshot.documents.get(&key)
            };
            let document = match previous {
                Some(document) if !refresh(&id) => Arc::clone(document),
                _ => Document::project(doc, &id, previous)?,
            };
            documents.insert(key, document);
        }
        let mut attachments = thread_index::ThreadDirectory::default();
        for (id, record) in read_map(doc, "annotations")? {
            let annotation: AnnotationRecord = serde_json::from_value(record)
                .context("invalid_params: invalid replicated annotation")?;
            if annotation.annotation_id != id {
                bail!("invalid_params: annotation identity mismatch");
            }
            let document = documents
                .get(&annotation.original.document_id)
                .context("invalid_params: annotation references a missing document")?;
            validate_text(&annotation.body, MAX_BODY, "replicated annotation body")?;
            validate_original_range(doc, workspace_id, &annotation.original)?;
            attachments.original(document.id, annotation.annotation_id);
        }
        for namespace in ["bindings", "statuses", "replies"] {
            let records = read_map(doc, namespace)?;
            for (key, record) in &records {
                let field = if namespace == "replies" {
                    "reply_id"
                } else {
                    "claim_id"
                };
                if parse_uuid(string(record, field)?, field)? != *key {
                    bail!("invalid_params: mismatched {field}");
                }
                let id = string(record, "annotation_id")?;
                require_record(doc, "annotations", id)?;
                if namespace != "replies" {
                    validate_supersedes(doc, namespace, id, &claim_ids(record, "supersedes")?)?;
                    if namespace == "bindings" {
                        let target: OriginalRange =
                            serde_json::from_value(record["target"].clone())?;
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
        let scope = self
            .branch
            .as_ref()
            .map_or_else(|| workspace_id.to_string(), |branch| branch.id.to_string());
        Ok(ThreadSnapshot {
            version: version_of(parse_uuid(&scope, "version scope")?, doc),
            documents,
            attachments,
            thread_indexes: BTreeMap::new(),
        })
    }
}

fn text_root(id: &str) -> String {
    format!("text:{id}")
}
fn default_range_policy() -> String {
    "surviving-origin-span-excluding-outer-insertions".into()
}
fn map_root(namespace: &str) -> String {
    format!("teammates.{namespace}")
}
fn version_frontiers(expected: Uuid, version: &str) -> Result<Frontiers> {
    Version::parse(version)?.checked(expected)
}

fn version_of(scope: Uuid, doc: &LoroDoc) -> String {
    Version::current(scope, doc).to_string()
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
            validate_record_ids(namespace, &id, &value)?;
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

/// Checks recognized UUID fields on a request object, including the elements of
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
fn read_map(doc: &LoroDoc, namespace: &str) -> Result<BTreeMap<Uuid, Value>> {
    decode_map(doc, namespace, |key| parse_uuid(key, namespace))
}

// Replication also compares named Loro roots, including the workspace singleton.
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
        let record = key_of(key).and_then(|key| {
            let encoded = value.into_value().ok().and_then(|v| v.into_string().ok()).with_context(|| {
                format!("invalid_params: replicated {namespace} records must be immutable JSON strings")
            })?;
            let value = serde_json::from_str(encoded.as_str())
                .with_context(|| format!("invalid_params: invalid replicated {namespace} JSON"))?;
            Ok((key, value))
        });
        match record {
            Ok((key, value)) => {
                result.insert(key, value);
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
    let Some(value) = doc.get_map(map_root(namespace)).get(id) else {
        return Ok(None);
    };
    let encoded = value
        .into_value()
        .ok()
        .and_then(|v| v.into_string().ok())
        .context("invalid_params: replicated record must be a JSON string")?;
    Ok(Some(serde_json::from_str(encoded.as_str()).context(
        "invalid_params: invalid replicated record JSON",
    )?))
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
fn claim_ids(value: &Value, key: &str) -> Result<Vec<Uuid>> {
    match value.get(key) {
        None => Ok(vec![]),
        Some(value) => serde_json::from_value(value.clone())
            .context("invalid_params: supersedes must be a list of claim ids"),
    }
}
fn validate_supersedes(
    doc: &LoroDoc,
    namespace: &str,
    annotation: &str,
    ids: &[Uuid],
) -> Result<()> {
    for id in ids {
        let claim = require_record(doc, namespace, &id.to_string())?;
        if claim["annotation_id"].as_str() != Some(annotation) {
            bail!("invalid_params: superseded claim belongs to another annotation");
        }
    }
    Ok(())
}
fn validate_claim_dag(records: &BTreeMap<Uuid, Value>, namespace: &str) -> Result<()> {
    let mut remaining: BTreeMap<Uuid, BTreeSet<Uuid>> = records
        .iter()
        .map(|(id, record)| Ok((*id, claim_ids(record, "supersedes")?.into_iter().collect())))
        .collect::<Result<_>>()?;
    while !remaining.is_empty() {
        let ready: BTreeSet<Uuid> = remaining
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
fn active_claims(doc: &LoroDoc, namespace: &str, annotation: &str) -> Result<Vec<(Uuid, Value)>> {
    let claims: Vec<_> = read_map(doc, namespace)?
        .into_iter()
        .filter(|(_, v)| v["annotation_id"].as_str() == Some(annotation))
        .collect();
    unsuperseded(claims)
}

fn unsuperseded(claims: Vec<(Uuid, Value)>) -> Result<Vec<(Uuid, Value)>> {
    let superseded: BTreeSet<Uuid> = claims
        .iter()
        .map(|(_, v)| claim_ids(v, "supersedes"))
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
        let previous = self.snapshot.documents.get(&parse_uuid(id, "document_id")?);
        if self.snapshot.version == version_of(self.scope(), doc) {
            return previous
                .cloned()
                .with_context(|| format!("not_found: documents record {id} does not exist"));
        }
        Document::project(doc, id, previous)
    }

    fn document_view(&self, doc: &LoroDoc, id: &str) -> Result<DocumentView> {
        Ok(self.projected(doc, id)?.view(version_of(self.scope(), doc)))
    }

    fn original_range(
        &self,
        doc: &LoroDoc,
        id: &str,
        range: Range<usize>,
    ) -> Result<OriginalRange> {
        let view = self.projected(doc, id)?;
        if range.len() > MAX_SELECTION {
            bail!("invalid_params: annotation selection exceeds 64 KiB");
        }
        let quote = view.text_in(range.clone())?;
        let text = doc.get_text(text_root(id));
        let scalar = |byte| {
            text.convert_pos(byte, PosType::Bytes, PosType::Unicode)
                .context("invalid_params: invalid Loro text offset")
        };
        let first = scalar(range.start)?;
        let last = scalar(range.end)?;
        let start_cursor = text
            .get_cursor(first, Side::Right)
            .context("invalid_params: cannot anchor selection start")?;
        let end_cursor = text
            .get_cursor(last, Side::Left)
            .context("invalid_params: cannot anchor selection end")?;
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
                origins.push(OriginSpan {
                    peer,
                    start: id.counter,
                    end: id.counter + 1,
                });
            }
        }
        Ok(OriginalRange {
            document_id: view.id,
            path: view.path.clone(),
            version: version_of(self.scope(), doc),
            bytes: range,
            quote,
            start_cursor: BASE64.encode(start_cursor.encode()),
            end_cursor: BASE64.encode(end_cursor.encode()),
            range_policy: default_range_policy(),
            origins,
        })
    }
}

fn validate_original_range(doc: &LoroDoc, workspace: &str, range: &OriginalRange) -> Result<()> {
    require_record(doc, "documents", &range.document_id.to_string())?;
    validate_text(&range.quote, MAX_SELECTION, "original quote")?;
    if range.bytes.start > range.bytes.end
        || range.bytes.len() != range.quote.len()
        || range.range_policy != default_range_policy()
    {
        bail!("invalid_params: invalid original annotation range");
    }
    let id = Version::parse(&range.version)?.scope().to_string();
    if id != workspace && !read_record(doc, "identity", &id)?.is_some_and(|v| v["thread_id"] == id)
    {
        bail!("workspace_mismatch: annotation version belongs to another workspace");
    }
    let container = doc.get_text(text_root(&range.document_id.to_string())).id();
    for encoded in [&range.start_cursor, &range.end_cursor] {
        let cursor = Cursor::decode(&BASE64.decode(encoded)?)?;
        if cursor.container != container {
            bail!("invalid_params: annotation cursor belongs to another document");
        }
    }
    let mut count = 0usize;
    for span in &range.origins {
        span.peer
            .parse::<u64>()
            .context("invalid_params: invalid insertion peer")?;
        if span.start < 0 || span.end < span.start {
            bail!("invalid_params: invalid insertion identity span");
        }
        count = count
            .checked_add((span.end - span.start) as usize)
            .context("invalid_params: oversized origin span")?;
        if count > MAX_SELECTION {
            bail!("invalid_params: oversized origin spans");
        }
    }
    if count != range.quote.chars().count() {
        bail!("invalid_params: original insertion identities do not match quote length");
    }
    Ok(())
}

impl Thread {
    fn resolve_range(&self, doc: &LoroDoc, range: &OriginalRange) -> Result<Value> {
        let view = self.projected(doc, &range.document_id.to_string())?;
        self.resolve_in(doc, range, &view)
    }

    fn resolve_in(&self, doc: &LoroDoc, range: &OriginalRange, view: &Document) -> Result<Value> {
        let start = Cursor::decode(&BASE64.decode(&range.start_cursor)?)?;
        let end = Cursor::decode(&BASE64.decode(&range.end_cursor)?)?;
        let positions = match (doc.get_cursor_pos(&start), doc.get_cursor_pos(&end)) {
            (Ok(start), Ok(end)) => start.current.pos..end.current.pos,
            _ => {
                return Ok(
                    json!({"status":"unavailable_history","document_id":range.document_id,"path":view.path}),
                );
            }
        };
        let text = doc.get_text(text_root(&range.document_id.to_string()));
        let mut surviving = 0usize;
        let mut total = 0usize;
        let mut first_surviving = usize::MAX;
        let mut last_surviving = 0usize;
        for span in &range.origins {
            let peer = span
                .peer
                .parse::<u64>()
                .context("invalid_params: invalid origin peer")?;
            for counter in span.start..span.end {
                total += 1;
                let cursor =
                    Cursor::new(Some(loro::ID { peer, counter }), text.id(), Side::Middle, 0);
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
        let positions = if surviving > 0 {
            first_surviving..last_surviving + 1
        } else if total > 0 {
            positions.start..positions.start
        } else {
            positions
        };
        if positions.start > positions.end || positions.end > text.len_unicode() {
            return Ok(
                json!({"status":"ambiguous","document_id":range.document_id,"path":view.path}),
            );
        }
        let byte = |position| {
            text.convert_pos(position, PosType::Unicode, PosType::Bytes)
                .context("invalid_params: invalid Loro cursor offset")
        };
        let bytes = byte(positions.start)?..byte(positions.end)?;
        let quote = view.text_in(bytes.clone())?;
        let status = if total > 0 && surviving == 0 {
            "deleted"
        } else if surviving < total {
            "partially_deleted"
        } else if quote == range.quote {
            "present_unchanged"
        } else {
            "present_modified"
        };
        Ok(
            json!({"status":status,"document_id":range.document_id,"path":view.path,
        "version":version_of(self.scope(),doc),"start":bytes.start,"end":bytes.end,"quote":quote,
        "original_characters":total,"surviving_original_characters":surviving}),
        )
    }

    fn annotation_view(&self, doc: &LoroDoc, id: &str) -> Result<Value> {
        let annotation: AnnotationRecord =
            serde_json::from_value(require_record(doc, "annotations", id)?)?;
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
            targets
                .first()
                .and_then(|t| t["status"].as_str())
                .unwrap_or("unavailable_history")
                .to_owned()
        };
        let statuses = active_claims(doc, "statuses", id)?;
        let status_values: BTreeSet<_> = statuses
            .iter()
            .filter_map(|(_, v)| v["status"].as_str())
            .collect();
        let mut workflow = if status_values.len() > 1 {
            "conflicted"
        } else {
            status_values.first().copied().unwrap_or("open")
        };
        let claims: Vec<_> = read_map(doc, "bindings")?
            .into_values()
            .filter(|v| v["annotation_id"].as_str() == Some(id))
            .collect();
        let replies: Vec<_> = read_map(doc, "replies")?
            .into_values()
            .filter(|v| v["annotation_id"].as_str() == Some(id))
            .collect();
        let mut reopened_by_reply_ids = BTreeSet::new();
        if workflow == "resolved" {
            for (_, decision) in &statuses {
                let observed: BTreeSet<Uuid> = claim_ids(decision, "observed_reply_ids")?
                    .into_iter()
                    .collect();
                for reply in &replies {
                    let reply_id = parse_uuid(string(reply, "reply_id")?, "reply_id")?;
                    if !observed.contains(&reply_id) {
                        reopened_by_reply_ids.insert(reply_id);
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
        value["status_claims"] =
            serde_json::to_value(statuses.iter().map(|(_, v)| v).collect::<Vec<_>>())?;
        value["version"] = version_of(self.scope(), doc).into();
        value["resolution"] = json!({"status":status,"targets":targets,
        "claim_ids":active.iter().map(|(id,_)|id).collect::<Vec<_>>()});
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use store::Store;
    use tempfile::TempDir;

    use super::*;

    pub(super) struct TestWorkspace {
        pub(super) directory: TempDir,
        pub(super) root: PathBuf,
        pub(super) db: PathBuf,
        pub(super) workspace: Workspace,
    }

    impl TestWorkspace {
        pub(super) fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().join("project");
            fs::create_dir(&root).unwrap();
            let db = directory.path().join("state.sqlite3");
            drop(Store::open(&db, &root).unwrap());
            let workspace = Workspace::open(&db, &root).unwrap();
            Self {
                directory,
                root,
                db,
                workspace,
            }
        }

        pub(super) fn restart(&mut self) {
            self.workspace = Workspace::open(&self.db, &self.root).unwrap();
        }

        pub(super) fn request(&mut self, method: Method, mut input: Value) -> Value {
            if !input.as_object().unwrap().contains_key("op_id") {
                input["op_id"] = uuid().into();
            }
            self.workspace.request(method, input).unwrap()
        }

        pub(super) fn create(&mut self, path: impl AsRef<Path>, text: &str) -> Value {
            self.request(
                Method::DocumentOpen,
                json!({"path":path.as_ref(),"text":text}),
            )
        }

        pub(super) fn read(&self, id: &str) -> DocumentView {
            self.workspace.primary.document(id, None).unwrap()
        }

        pub(super) fn edit(&mut self, id: &str, range: Range<usize>, text: &str) -> Value {
            let base = self.read(id).version;
            self.request(
                Method::DocumentEdit,
                json!({"document_id":id,"base_version":base,
                "edits":[{"start":range.start,"end":range.end,"text":text}]}),
            )
        }

        pub(super) fn export(&mut self) -> Value {
            self.request(Method::WorkspaceExport, json!({}))
        }

        pub(super) fn import(&mut self, envelope: Value) -> Value {
            self.request(Method::WorkspaceImport, json!({"envelope":envelope}))
        }
    }

    #[test]
    fn workspace_keys_are_canonical_and_replayed_operations_keep_their_identity() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let before = instance.workspace.primary.version();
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
            assert_eq!(instance.workspace.primary.version(), before);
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
        assert_eq!(a.workspace.primary.documents().unwrap().len(), 1);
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
            .threads_in(id, &a.workspace.primary.version(), 0..13)
            .unwrap();
        assert!(matches!(
            before.as_slice(),
            [ThreadSpan {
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
            .threads_in(id, &a.workspace.primary.version(), 0..13)
            .unwrap();
        assert_eq!(candidates.len(), 2);
        assert!(candidates.iter().all(|span| span.attachment.ambiguous));
        assert_eq!(
            candidates,
            b.workspace
                .primary
                .threads_in(id, &b.workspace.primary.version(), 0..13)
                .unwrap()
        );
        let page = a.workspace.request(
            Method::ContextSelection,
            json!({"document_id":id,"version":a.workspace.primary.version(),"start":0,"end":13}),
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
            .documents_at_version(doc["version"].as_str().unwrap())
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
            serde_json::to_value(a.workspace.primary.documents().unwrap()).unwrap();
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
            a.workspace.primary.version(),
            before["version"].as_str().unwrap()
        );
        assert_eq!(
            serde_json::to_value(a.workspace.primary.documents().unwrap()).unwrap(),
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
            a.workspace.primary.version(),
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
    fn native_thread_index_tracks_origins_and_historical_bindings() -> Result<()> {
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
        let version = instance.workspace.primary.version();
        let original = instance.workspace.primary.threads_in(id, &version, 2..3)?;
        assert_eq!(original.len(), 1);
        assert!(
            instance
                .workspace
                .primary
                .threads_in(id, &version, 4..4)?
                .is_empty()
        );
        assert!(
            instance
                .workspace
                .primary
                .threads_in(other, &version, 1..2)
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
                .snapshot
                .thread_indexes
                .contains_key(&Uuid::parse_str(id)?)
        );
        instance.edit(id, 0..0, "한");
        let shifted = instance.workspace.primary.threads_in(
            id,
            &instance.workspace.primary.version(),
            4..5,
        )?;
        assert!(matches!(
            shifted.as_slice(),
            [ThreadSpan {
                range: Range { start: 4, end: 7 },
                ..
            }]
        ));
        instance.request(Method::DocumentUndo, json!({"document_id":id}));
        assert_eq!(
            instance.workspace.primary.threads_in(
                id,
                &instance.workspace.primary.version(),
                2..3
            )?,
            original
        );
        instance.request(Method::DocumentRedo, json!({"document_id":id}));
        assert_eq!(
            instance.workspace.primary.threads_in(
                id,
                &instance.workspace.primary.version(),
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
                .threads_in(id, &instance.workspace.primary.version(), 0..8)?
                .is_empty()
        );
        assert_eq!(
            instance.workspace.primary.threads_in(id, &version, 2..3)?,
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
                .threads_in(id, &instance.workspace.primary.version(), 4..5)?
                .is_empty()
        );
        let before = instance.workspace.primary.version();
        assert!(
            instance
                .workspace
                .primary
                .threads_in(other, &before, 0..7)?
                .is_empty()
        );
        instance.request(
            Method::AnnotationRebind,
            json!({
                "op_id":"5468b4f4-6091-50c7-9fa5-7776c0f54cba","annotation_id":thread_id,"version":before,"document_id":other,
                "start":3,"end":7,"supersedes":[]
            }),
        );
        let after = instance.workspace.primary.version();
        assert!(
            instance
                .workspace
                .primary
                .threads_in(id, &after, 0..8)?
                .is_empty()
        );
        let rebound = instance.workspace.primary.threads_in(other, &after, 3..3)?;
        assert!(
            matches!(rebound.as_slice(), [ThreadSpan{attachment: Attachment {claim_id:Some(claim),ambiguous:false,..},..}] if claim.to_string()=="5468b4f4-6091-50c7-9fa5-7776c0f54cba")
        );
        instance.restart();
        assert_eq!(
            instance.workspace.primary.threads_in(other, &after, 3..7)?,
            rebound
        );
        assert_eq!(
            instance.workspace.primary.threads_in(id, &version, 2..3)?,
            original
        );
        Ok(())
    }
}
