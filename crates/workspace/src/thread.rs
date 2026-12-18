use std::cmp::Ordering;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use loro::{CommitOptions, ExportMode, LoroDoc};
use protocol::{
    DocumentId, Identifier, Method, OperationId, RootId, ThreadId, Version, WorkspaceId,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use store::StagedFork;
use uuid::Uuid;

use super::history::{DeltaLog, History, Segment};
use super::{
    Actor, AnnotationId, DeltaId, MutationOrigin, RunId, TaskId, ThreadSnapshot, Workspace,
    checked, crdt, hash, insert_record, optional_string, read_map, require_record, stable_uuid,
    string,
};

/// Owns a linear log of Deltas admitted on this Thread. One publication
/// can admit several Deltas. At the origin, [`Self::parent`] identifies the
/// immutable checkout from which the child was created.
pub struct Thread {
    fork: Option<ForkPoint>,
    pub(super) deltas: DeltaLog,
    pub(super) connection: Connection,
    pub(super) context: Arc<super::WorkspaceContext>,
    pub(super) doc: LoroDoc,
    pub(super) head: ThreadSnapshot,
    pub(super) undo: crdt::UndoState,
}

pub(super) struct ForkPoint {
    parent: Identifier<ThreadId>,
    /// The first child checkout, immediately after committing the fork marker.
    child: Identifier<ThreadId>,
}

impl ForkPoint {
    fn parent_json(&self) -> Value {
        json!({"thread_id": self.parent.uuid, "version": self.parent.version})
    }

    fn check_initial(&self, doc: &LoroDoc, through: &loro::Frontiers) -> Result<()> {
        ensure!(
            matches!(
                doc.cmp_frontiers(self.child.version.frontiers(), through),
                Ok(Some(Ordering::Equal | Ordering::Less))
            ),
            "thread_mismatch: missing child checkpoint"
        );
        Ok(())
    }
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

fn delta_id(thread_id: ThreadId, operation: &str) -> DeltaId {
    stable_uuid("delta", format!("{thread_id}/{operation}")).into()
}

impl Delta {
    pub(super) fn local(
        thread_id: ThreadId,
        operation: &str,
        method: Method,
        actor: Option<Actor>,
        run_id: Option<RunId>,
        base_version: Option<Version>,
    ) -> Self {
        Self {
            delta_id: delta_id(thread_id, operation),
            method,
            actor,
            run_id,
            task_id: None,
            file_id: None,
            discussion_id: None,
            base_version,
            authored_version: None,
        }
    }

    pub(super) fn record_edit(&mut self, base: Version, authored: Version) {
        self.base_version = Some(base);
        self.authored_version = Some(authored);
    }

    pub(super) fn finish(
        &mut self,
        thread: &Thread,
        before: &Version,
        input: &Value,
        result: &Value,
    ) -> Result<()> {
        // A detached edit already captured its own base and result before merging.
        self.base_version.get_or_insert_with(|| before.clone());
        self.authored_version
            .get_or_insert_with(|| thread.current_version());

        let record = &input["value"];
        let (file, discussion) = match self.method {
            Method::WorkspaceRecord if input["namespace"] == "assignments" => {
                self.task_id = input["record_id"]
                    .as_str()
                    .map(|id| TaskId::parse(id, "record_id"))
                    .transpose()?;
                (
                    record["document_id"].as_str(),
                    record["annotation_id"].as_str(),
                )
            }
            Method::WorkspaceRecord => {
                self.task_id = record["task_id"]
                    .as_str()
                    .map(|id| TaskId::parse(id, "task_id"))
                    .transpose()?;
                self.run_id = record["run_id"]
                    .as_str()
                    .map(|id| RunId::parse(id, "run_id"))
                    .transpose()?;
                (None, None)
            }
            Method::AnnotationRebind => (
                input["document_id"].as_str(),
                result["annotation_id"].as_str(),
            ),
            _ => (
                result["document_id"]
                    .as_str()
                    .or_else(|| result["original"]["document_id"].as_str()),
                result["annotation_id"].as_str(),
            ),
        };
        self.file_id = file
            .map(|id| DocumentId::parse(id, "file_id"))
            .transpose()?;
        self.discussion_id = discussion
            .map(|id| AnnotationId::parse(id, "annotation_id"))
            .transpose()?;
        Ok(())
    }

    pub(super) fn from_record(
        remote: &LoroDoc,
        thread_id: ThreadId,
        operation: &str,
        record: &Value,
    ) -> Result<Self> {
        OperationId::parse(operation, "op_id")?;
        ensure!(
            record["thread_id"] == thread_id.to_string(),
            "thread_mismatch: operation outside the selected Thread"
        );
        let id = delta_id(thread_id, operation);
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
            .checked_frontiers(thread_id)?;
        let authored = delta
            .authored_version
            .as_ref()
            .context("invalid_params: missing authored version")?
            .checked_frontiers(thread_id)?;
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
}

impl Thread {
    /// Identifies this edge. Use `workspace.primary().id()` for the root.
    pub fn id(&self) -> ThreadId {
        self.deltas.thread_id
    }

    /// The immutable direct parent and its checkout at fork time. The primary
    /// thread has no parent. This operation never opens the parent.
    pub fn parent(&self) -> Option<&Identifier<ThreadId>> {
        self.fork.as_ref().map(|fork| &fork.parent)
    }

    pub(super) fn primary_thread_id(&self) -> ThreadId {
        self.context.workspace_id.primary_thread_id()
    }

    /// Accepts a missing `thread_id` or one matching this thread.
    ///
    /// # Errors
    ///
    /// Fails when the supplied field differs from this thread's ID.
    pub fn check_thread_scope(&self, input: &Value) -> Result<()> {
        if let Some(thread) = input.get("thread_id") {
            ensure!(
                thread.as_str() == Some(self.id().to_string().as_str()),
                "thread_mismatch: request does not match the selected Thread"
            );
        }
        Ok(())
    }

    pub(super) fn child_id(&self) -> Option<ThreadId> {
        self.fork.as_ref().map(|fork| fork.child.uuid)
    }

    pub(super) fn root_id(&self) -> RootId {
        stable_uuid("root", self.context.workspace_id.uuid()).into()
    }

    pub(super) fn stream_for(&self, branch: Option<ThreadId>) -> String {
        branch.map_or_else(
            || self.replica_id(),
            |id| stable_uuid("stream", format!("{}/{id}", self.context.replica_id)).to_string(),
        )
    }
}

impl Workspace {
    /// Tests whether `thread_id` names a non-default thread without loading it.
    /// A missing field selects the primary thread. This does not establish existence.
    ///
    /// # Errors
    ///
    /// Fails if a supplied ID is malformed.
    pub fn is_child_request(&self, input: &Value) -> Result<bool> {
        Ok(self.requested_child(input)?.is_some())
    }

    pub(super) fn requested_child(&self, input: &Value) -> Result<Option<ThreadId>> {
        if input.get("thread_id").is_none() {
            return Ok(None);
        }
        let id = ThreadId::parse(string(input, "thread_id")?, "thread_id")?;
        Ok((id != self.primary.primary_thread_id()).then_some(id))
    }

    /// Resolves a primary or child routing ID. The first access to a child
    /// restores its Loro state, validates its lineage and caches the projections.
    /// Use [`Self::request`] with [`Method::ThreadRead`] for metadata alone.
    ///
    /// # Errors
    ///
    /// Fails if the ID is invalid or the requested branch cannot be restored.
    pub fn thread(&mut self, id: &str) -> Result<&mut Thread> {
        self.thread_by_id(ThreadId::parse(id, "thread_id")?)
    }

    pub(super) fn thread_by_id(&mut self, id: ThreadId) -> Result<&mut Thread> {
        if id == self.primary.primary_thread_id() {
            Ok(&mut self.primary)
        } else {
            self.load_child(id)
        }
    }

    /// Resolves a child ID and rejects the primary. Use this for child-only
    /// operations such as binding a connection or selecting an integration source.
    /// Use [`Self::thread`] when either kind is valid.
    ///
    /// # Errors
    ///
    /// Fails if the ID is malformed or does not identify a loadable child.
    pub fn child(&mut self, id: &str) -> Result<&mut Thread> {
        self.load_child(ThreadId::parse(id, "thread_id")?)
    }

    pub(super) fn load_child(&mut self, key: ThreadId) -> Result<&mut Thread> {
        Ok(match self.branches.entry(key) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(self.primary.load_branch(key)?)
            }
        })
    }
}

impl Thread {
    fn fork_point(&self, thread_id: ThreadId) -> Result<ForkPoint> {
        // Strictly decreasing ordinals prevent cycles without loading ancestor documents.
        let mut statement = self.connection.prepare_cached(
            "SELECT f.parent_id,f.parent_version,f.initial_version,
                    f.ordinal,p.ordinal AS parent_ordinal
             FROM thread_forks f JOIN thread_metadata m ON m.branch_id=f.thread_id
             LEFT JOIN thread_forks p ON p.thread_id=f.parent_id AND p.workspace_id=f.workspace_id
             WHERE f.thread_id=? AND f.workspace_id=?",
        )?;
        let mut rows = statement.query(params![
            thread_id.to_string(),
            self.context.workspace_id.to_string()
        ])?;
        let row = rows.next()?.context("thread_mismatch: unknown Thread")?;
        let parent_id = ThreadId::parse(row.get_ref("parent_id")?.as_str()?, "parent_id")?;
        let ordinal: i64 = row.get("ordinal")?;
        let parent_ordinal: Option<i64> = row.get("parent_ordinal")?;
        ensure!(
            parent_id == self.primary_thread_id()
                || parent_ordinal.is_some_and(|ancestor| ancestor < ordinal),
            "storage: invalid fork ancestry"
        );
        Ok(ForkPoint {
            parent: Identifier {
                uuid: parent_id,
                version: Version::parse_for_thread(
                    row.get_ref("parent_version")?.as_str()?,
                    parent_id,
                )?,
            },
            child: Identifier {
                uuid: thread_id,
                version: Version::parse_for_thread(
                    row.get_ref("initial_version")?.as_str()?,
                    thread_id,
                )?,
            },
        })
    }

    fn load_branch(&self, key: ThreadId) -> Result<Self> {
        let fork = self.fork_point(key)?;
        let (head, snapshot): (String, Vec<u8>) = self.connection.query_row(
            "SELECT version,snapshot FROM thread_heads WHERE thread_id=?",
            [key.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let doc = super::load_checkpoint(key, &snapshot, &head)?;
        let db = std::path::Path::new(
            self.connection
                .path()
                .context("storage: missing database path")?,
        );
        let connection = if self.connection.is_readonly("main")? {
            super::observer_connection(db)?
        } else {
            super::open_connection(db)?
        };
        Self::restore(connection, Arc::clone(&self.context), doc, Some(fork))
    }

    pub(super) fn restore(
        connection: Connection,
        context: Arc<super::WorkspaceContext>,
        doc: LoroDoc,
        fork: Option<ForkPoint>,
    ) -> Result<Self> {
        let child_id = fork.as_ref().map(|point| point.child.uuid);
        let thread_id = child_id.unwrap_or_else(|| context.workspace_id.primary_thread_id());
        let head =
            ThreadSnapshot::project(&doc, context.workspace_id, thread_id, None, None, |_| true)?;
        let mut thread = Self {
            fork,
            deltas: DeltaLog::new(thread_id),
            connection,
            context,
            head,
            doc,
            undo: Default::default(),
        };
        if let Some(fork) = &thread.fork {
            thread.validate_fork_path(&thread.doc, fork)?;
        } else {
            thread.check_lineage(&thread.doc)?;
        }
        thread.restore_head_version()?;
        super::validate_stored_ids(&thread.doc)?;
        Ok(thread)
    }

    fn validate_fork_path(&self, doc: &LoroDoc, fork: &ForkPoint) -> Result<()> {
        // A restored document has no trusted in-memory peer to compare against.
        // Match every native marker to its immutable SQLite edge instead.
        let mut markers = super::read_raw_map(doc, "identity")?;
        let mut through = doc.state_frontiers();
        let mut point = fork;
        let mut ancestor;
        loop {
            let key = point.child.uuid.to_string();
            let marker = markers
                .remove(&key)
                .context("storage: missing fork marker")?;
            ensure!(
                marker["thread_id"] == key && marker["parent"] == point.parent_json(),
                "storage: inconsistent fork marker"
            );
            point.check_initial(doc, &through)?;
            let initial = point.child.version.frontiers();
            ensure!(
                matches!(
                    doc.cmp_frontiers(point.parent.version.frontiers(), initial),
                    Ok(Some(Ordering::Less))
                ),
                "storage: invalid fork checkpoint"
            );
            if point.parent.uuid == self.primary_thread_id() {
                break;
            }
            through = point.parent.version.frontiers().clone();
            ancestor = self.fork_point(point.parent.uuid)?;
            point = &ancestor;
        }
        ensure!(
            markers.len() == 1 && markers.contains_key("workspace"),
            "storage: unexpected fork marker"
        );
        Ok(())
    }

    /// Dispatches a supported request on an already selected child thread.
    /// An explicit `thread_id` must match this child. Required method parameters
    /// still apply. The service supplies the display author. Prefer
    /// [`Workspace::request`] for ordinary requests.
    ///
    /// # Errors
    ///
    /// Fails on the primary thread, for unsupported operations, or when validation
    /// or execution of the branch request fails.
    pub fn request_child(
        &mut self,
        method: Method,
        mut input: Value,
        author: Option<&str>,
    ) -> Result<Value> {
        ensure!(
            self.fork.is_some(),
            "thread_mismatch: explicit child required"
        );
        ensure!(
            method.is_document()
                || method.is_thread()
                || matches!(
                    method,
                    Method::WorktreeList
                        | Method::ContextPage
                        | Method::ContextRead
                        | Method::WorkspaceStatus
                        | Method::WorkspaceSubscribe
                        | Method::WorkspaceChanges
                        | Method::WorkspacePage
                        | Method::WorkspaceExport
                        | Method::WorkspaceImport
                        | Method::AnnotationCreate
                        | Method::AnnotationList
                        | Method::AnnotationRead
                        | Method::AnnotationResolve
                        | Method::AnnotationReply
                        | Method::AnnotationRebind
                        | Method::AnnotationSetStatus
                ),
            "permission_denied: this operation is unavailable in child Threads"
        );
        if method == Method::DocumentOpen {
            string(&input, "text")?;
        }
        if method == Method::AnnotationCreate {
            input
                .as_object_mut()
                .context("invalid_params: object required")?
                .remove("semantic");
        }
        self.request_with_receipt(method, input, author, self.local_actor(), |_| Ok(()))
    }

    pub(super) fn qualified_operation_id(&self, input: &Value) -> Result<OperationId> {
        let operation = OperationId::parse(string(input, "op_id")?, "op_id")?;
        Ok(match self.child_id() {
            None => operation,
            Some(child) => stable_uuid("branch-operation", format!("{child}/{operation}")).into(),
        })
    }

    pub(super) fn check_packet_scope(&self, packet: &Value, workspace: WorkspaceId) -> Result<()> {
        if let Some(fork) = &self.fork {
            ensure!(
                workspace == self.context.workspace_id
                    && packet["thread_id"] == fork.child.uuid.to_string(),
                "thread_mismatch: foreign branch packet"
            );
        } else {
            ensure!(
                packet.get("thread_id").is_none(),
                "thread_mismatch: child packet on default Thread"
            );
        }
        Ok(())
    }

    pub(super) fn check_lineage(&self, document: &LoroDoc) -> Result<()> {
        // Check the native markers as well as the envelope. Relabelling a sibling
        // packet must never make its unrestricted text eligible for import.
        let identities = super::read_raw_map(document, "identity")?;
        if let Some(fork) = &self.fork {
            ensure!(
                identities == super::read_raw_map(&self.doc, "identity")?,
                "thread_mismatch: different fork ancestry"
            );
            fork.check_initial(document, &document.state_frontiers())?;
        } else {
            ensure!(
                identities.len() == 1 && identities.contains_key("workspace"),
                "thread_mismatch: unexpected branch ancestry"
            );
        }
        Ok(())
    }

    pub(super) fn require_published(&self, version: &Version) -> Result<()> {
        version.checked_frontiers(self.id())?;
        if self
            .fork
            .as_ref()
            .is_some_and(|fork| version == &fork.child.version)
            || version == &self.current_version()
        {
            return Ok(());
        }
        // A detached edit can lack its operation metadata. Use only published
        // checkpoints so the inherited prefix always includes its provenance.
        let retained: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_changes WHERE branch_id IS ?1 AND (after_version=?2 OR before_version=?2))",
            params![self.child_id().map(|id| id.to_string()), version.to_string()],
            |row| row.get(0),
        )?;
        ensure!(
            retained,
            "unavailable_history: expected an admitted Thread version"
        );
        Ok(())
    }

    pub(super) fn history_at(&self, version: &Version) -> Result<History> {
        let primary = self.primary_thread_id();
        let mut cursor = version.clone();
        let mut segments = Vec::new();
        loop {
            let id = cursor.thread_id();
            let log = if id == self.id() {
                self.deltas
            } else {
                DeltaLog::new(id)
            };
            let fork = (id != primary).then(|| self.fork_point(id)).transpose()?;
            let initial = fork.as_ref().map(|point| &point.child.version);
            let length = log.through(&self.connection, &cursor, initial)?;
            if let Some(point) = &fork {
                cursor = point.parent.version.clone();
            }
            segments.push(Segment {
                log,
                fork,
                length,
                offset: 0,
            });
            if id == primary {
                break;
            }
        }
        segments.reverse();
        let mut through = 0_i64;
        for segment in &mut segments {
            segment.offset = through;
            through = through
                .checked_add(segment.length)
                .context("storage: history overflow")?;
        }
        Ok(History { segments, through })
    }

    pub(super) fn fork_thread(&mut self, input: &Value) -> Result<Value> {
        let operation = self.qualified_operation_id(input)?.to_string();
        let used: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_receipts WHERE op_id=?)",
            [&operation],
            |row| row.get(0),
        )?;
        ensure!(
            !used && crate::read_record(&self.doc, "operations", &operation)?.is_none(),
            "idempotency_conflict: operation already used for a mutation"
        );
        let parent = self.id().to_string();
        let fingerprint = hash(&serde_json::to_vec(input)?);
        if let Some((previous, receipt)) = self
            .connection
            .query_row(
                "SELECT fingerprint,receipt FROM thread_forks WHERE parent_id=? AND op_id=?",
                params![parent, operation],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
        {
            ensure!(
                previous == fingerprint,
                "idempotency_conflict: fork parameters changed"
            );
            return Ok(serde_json::from_str(&receipt)?);
        }
        // Resolve an omitted cursor only after replaying any earlier receipt.
        let base = match input.get("version") {
            None => self.current_version(),
            Some(_) => Version::parse(string(input, "version")?)?,
        };
        let fork = self.stage_fork(&base, self.local_actor())?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        fork.persist(&tx, &operation, &fingerprint)?;
        tx.commit()?;
        Ok(fork.into_receipt())
    }

    /// Prepares a child at a published checkpoint in this thread. For an ordinary
    /// fork, use [`Workspace::request`] with [`Method::ThreadFork`] and a stable
    /// operation ID. Staging alone provides neither persistence nor retry handling.
    /// The caller can persist the returned [`store::StagedFork`] in a transaction.
    ///
    /// # Errors
    ///
    /// Fails if the base cannot be reconstructed in this lineage or the child
    /// snapshot or receipt cannot be produced.
    pub fn stage_fork(&self, base: &Version, actor: Actor) -> Result<StagedFork> {
        self.require_published(base)?;
        let child = self
            .doc
            .fork_at(base.frontiers())
            .context("unavailable_history: invalid fork point")?;
        self.check_lineage(&child)?;
        let id = ThreadId::from(Uuid::new_v4());
        let link = json!({"thread_id": self.id(), "version": base});
        let marker = json!({"thread_id":id,"parent":link,"actor":actor});
        insert_record(&child, "identity", &id.to_string(), &marker)?;
        child.commit_with(CommitOptions::new().origin("teammates/fork"));
        let initial = Version::current(id, &child);
        let snapshot = child.export(ExportMode::Snapshot)?;
        let receipt = checked(
            json!({"thread_id":id,"parent":link,"workspace_id":self.context.workspace_id,
            "root_id":self.root_id(),"version":initial,"actor":marker["actor"]}),
        )?;
        Ok(StagedFork::new(receipt, snapshot))
    }

    pub(super) fn worktree_list(&self, input: &Value) -> Result<Value> {
        let root = self.root_id();
        if let Some(requested) = input.get("root_id") {
            ensure!(
                requested == &root.to_string(),
                "root_mismatch: unknown root"
            );
        }
        let offset = usize::try_from(page_index(input, "offset")?)?;
        let version = optional_string(input, "version")?;
        ensure!(
            offset == 0 || version.is_some(),
            "invalid_params: pin the Worktree version before paging"
        );
        let doc = self.observed_version(version)?;
        let ids = read_map::<DocumentId>(&doc, "documents")?;
        ensure!(
            offset <= ids.len(),
            "invalid_params: invalid Worktree offset"
        );
        let mut files = Vec::new();
        for id in ids.keys().skip(offset).take(page_size(input)? as usize) {
            let view = self.projected(&doc, &id.to_string())?;
            files.push(json!({"file_id":id,"path":view.path,"path_candidates":view.path_candidates,
                 "content_hash":view.content_hash,"byte_length":view.rope().len(),"retired":view.retired}));
        }
        let next = offset + files.len();
        checked(
            json!({"workspace_id":self.context.workspace_id,"root_id":root,"thread_id":self.id(),
            "version":Version::current(self.id(),&doc),"files":files,"next":next,"done":next==ids.len()}),
        )
    }

    pub(super) fn branch_cursor(&self, child: ThreadId) -> Result<Value> {
        let sequence: i64 = self.connection.query_row(
            "SELECT coalesce(max(sequence),0) FROM thread_updates WHERE thread_id=?",
            [child.to_string()],
            |row| row.get(0),
        )?;
        Ok(
            json!({"thread_id":child,"workspace_id":self.context.workspace_id,"stream_id":self.stream_for(Some(child)),
            "sequence":sequence,"version":self.current_version()}),
        )
    }

    pub(super) fn branch_changes(
        &self,
        child: ThreadId,
        after: i64,
        mut head: Value,
    ) -> Result<Value> {
        let mut sql=self.connection.prepare(
            "SELECT u.sequence,c.method,c.after_version,s.client,coalesce(s.external_id,c.op_id),s.document_id,s.annotation_id
             FROM thread_updates u JOIN workspace_changes c USING(op_id) LEFT JOIN shared_operations s USING(op_id)
             WHERE u.thread_id=? AND u.sequence>? ORDER BY u.sequence LIMIT 64")?;
        let events = sql
            .query_map(params![child.to_string(), after], |row| {
                let client: Option<String> = row.get(3)?;
                Ok(
                    json!({"sequence":row.get::<_,i64>(0)?,"method":row.get::<_,String>(1)?,
                "version":row.get::<_,String>(2)?,"client_instance_id":client,
                "op_id":row.get::<_,String>(4)?,"document_id":row.get::<_,Option<String>>(5)?,
                "annotation_id":row.get::<_,Option<String>>(6)?}),
                )
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        head["events"] = events.into();
        checked(head)
    }
}

impl Thread {
    /// The caller verifies the execution generation before providing provenance.
    pub fn apply_agent_edit(&mut self, edit: Value, actor: Actor, run_id: RunId) -> Result<Value> {
        ensure!(
            matches!(actor.kind, protocol::ActorKind::Agent { .. }),
            "permission_denied: agent attribution required"
        );
        self.admit(
            Method::DocumentReplace,
            edit,
            MutationOrigin::Agent { actor, run_id },
            |_| Ok(()),
        )
    }
}

fn page_index(input: &Value, field: &str) -> Result<i64> {
    match input.get(field) {
        None => Ok(0),
        Some(value) => value
            .as_i64()
            .filter(|index| *index >= 0)
            .with_context(|| format!("invalid_params: expected nonnegative integer {field}")),
    }
}

fn page_size(input: &Value) -> Result<i64> {
    if input.get("limit").is_none() {
        return Ok(64);
    }
    Ok(page_index(input, "limit")?.clamp(1, 64))
}

const LIST_THREADS_QUERY: &str =
    "SELECT m.branch_id,f.parent_id,m.kind,m.version,m.created_at,m.updated_at
     FROM thread_metadata m LEFT JOIN thread_forks f ON f.thread_id=m.branch_id
     WHERE (?1 OR m.kind<>'subagent')
     ORDER BY m.updated_at DESC,m.revision DESC LIMIT ?2 OFFSET ?3";

fn page_bounds(input: &Value, head: i64, kind: &str) -> Result<(i64, i64)> {
    let after = page_index(input, "after")?;
    let through = if input.get("through").is_some() {
        page_index(input, "through")?
    } else {
        head
    };
    ensure!(
        after <= through && through <= head,
        "resnapshot: invalid {kind} cursor"
    );
    Ok((after, through))
}

impl Thread {
    pub(super) fn thread_query(&self, method: Method, input: &Value) -> Result<Value> {
        if method == Method::ThreadList {
            return self.list_threads(input);
        }
        let selected = match input.get("thread_id") {
            None if method != Method::ThreadHistory => self.id(),
            _ => ThreadId::parse(string(input, "thread_id")?, "thread_id")?,
        };
        let branch = (selected != self.primary_thread_id()).then_some(selected);
        if method == Method::ThreadChildren {
            if let Some(id) = branch {
                self.fork_point(id)?;
            }
            return self.thread_children(selected, input);
        }
        let token: String = self
            .connection
            .query_row(
                "SELECT version FROM thread_metadata WHERE branch_id IS ?",
                [branch.map(|id| id.to_string())],
                |row| row.get(0),
            )
            .optional()?
            .context("thread_mismatch: unknown Thread")?;
        let version = Version::parse_for_thread(&token, selected)?;
        let history = self.history_at(&version)?;
        if method == Method::ThreadAncestry {
            return self.thread_ancestry(selected, input, &history);
        }
        let tip = history.segments.last().context("storage: missing Thread")?;
        let parent = tip.fork.as_ref().map(ForkPoint::parent_json);
        let inherited_through = tip.offset;
        let through = history.through;
        let stream = self.stream_for(branch);
        let mut response = json!({
            "thread_id": selected, "stream_id": stream, "parent": parent,
            "inherited_through": inherited_through, "through": through,
        });
        if method == Method::ThreadHistory {
            ensure!(
                string(input, "stream_id")? == stream,
                "resnapshot: wrong history stream"
            );
            let (after, through) = page_bounds(input, through, "history")?;
            let (next, items) =
                history.page(&self.connection, after, through, page_size(input)?)?;
            response["through"] = through.into();
            response["next"] = next.into();
            response["done"] = (next >= through).into();
            response["items"] = items.into();
        } else {
            response["workspace_id"] = json!(self.context.workspace_id);
            response["root_id"] = json!(self.root_id());
            response["version"] = json!(version);
        }
        checked(response)
    }

    fn thread_children(&self, parent: ThreadId, input: &Value) -> Result<Value> {
        let parent = parent.to_string();
        let head: i64 = self.connection.query_row(
            "SELECT coalesce(max(ordinal),0) FROM thread_forks WHERE parent_id=?",
            [&parent],
            |row| row.get(0),
        )?;
        let (after, through) = page_bounds(input, head, "children")?;
        let mut statement = self.connection.prepare(
            "SELECT ordinal,receipt FROM thread_forks WHERE parent_id=? AND ordinal>? AND ordinal<=? ORDER BY ordinal LIMIT ?")?;
        let mut rows = statement.query(params![parent, after, through, page_size(input)?])?;
        let mut children = Vec::new();
        let mut next = after;
        while let Some(row) = rows.next()? {
            next = row.get(0)?;
            children.push(serde_json::from_str::<Value>(row.get_ref(1)?.as_str()?)?);
        }
        let done = next >= through || children.is_empty();
        checked(
            json!({"thread_id":parent,"through":through,"next":next,"done":done,"items":children}),
        )
    }

    fn list_threads(&self, input: &Value) -> Result<Value> {
        ensure!(
            self.child_id().is_none() && input.get("thread_id").is_none(),
            "invalid_params: thread.list is workspace-wide"
        );
        let include_subagents = match input.get("include_subagents") {
            None => false,
            Some(value) => value
                .as_bool()
                .context("invalid_params: expected boolean include_subagents")?,
        };
        let offset = page_index(input, "offset")?;
        let limit = page_size(input)?;
        let transaction = self.connection.unchecked_transaction()?;
        let revision: i64 =
            transaction.query_row("SELECT max(revision) FROM thread_metadata", [], |row| {
                row.get(0)
            })?;
        ensure!(
            if input.get("revision").is_some() {
                page_index(input, "revision")? == revision
            } else {
                offset == 0
            },
            "resnapshot: thread list changed or missing revision"
        );
        let mut statement = transaction.prepare(LIST_THREADS_QUERY)?;
        let mut rows = statement.query(params![include_subagents, limit + 1, offset])?;
        let mut items = Vec::new();
        while let Some(row) = rows.next()? {
            let branch = row
                .get::<_, Option<String>>(0)?
                .map(|id| ThreadId::parse(&id, "thread_id"))
                .transpose()?;
            let thread_id = branch.unwrap_or_else(|| self.primary_thread_id());
            let parent_id = row
                .get::<_, Option<String>>(1)?
                .map(|id| ThreadId::parse(&id, "parent_id"))
                .transpose()?;
            let version = Version::parse_for_thread(row.get_ref(3)?.as_str()?, thread_id)?;
            items.push(json!({
                "thread_id": thread_id, "version": version, "parent_id": parent_id,
                "kind": row.get_ref(2)?.as_str()?,
                "created_at": row.get::<_, i64>(4)?,
                "updated_at": row.get::<_, i64>(5)?,
            }));
        }
        let done = items.len() <= limit as usize;
        items.truncate(limit as usize);
        let next = offset + i64::try_from(items.len())?;
        checked(
            json!({"workspace_id":self.context.workspace_id,"revision":revision,
            "items":items,"next":next,"done":done}),
        )
    }

    fn thread_ancestry(
        &self,
        selected: ThreadId,
        input: &Value,
        history: &History,
    ) -> Result<Value> {
        let root = self.primary_thread_id();
        let limit = page_size(input)? as usize;
        let mut items = Vec::new();
        let mut current = selected;
        for segment in history.segments.iter().rev().take(limit) {
            let Some(point) = &segment.fork else { break };
            items.push(json!({
                "thread_id": point.child.uuid,
                "parent": point.parent_json(),
                "initial_version": point.child.version,
                "inherited_through": segment.offset,
            }));
            current = point.parent.uuid;
        }
        let next = (current != root).then_some(current);
        checked(
            json!({"workspace_id":self.context.workspace_id,"thread_id":selected,
            "primary_thread_id":root,"items":items,"next":next,"done":next.is_none()}),
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::TestWorkspace;
    use crate::*;

    #[test]
    fn delta_ids_use_the_routing_thread_id() -> Result<()> {
        let workspace = WorkspaceId::parse("10000000-0000-4000-8000-000000000001", "workspace_id")?;
        let child = ThreadId::parse("20000000-0000-4000-8000-000000000002", "thread_id")?;
        let operation = "815b6a67-9450-55f4-b152-99850cdf8f00";
        assert_eq!(
            super::delta_id(workspace.primary_thread_id(), operation).to_string(),
            "cfa0b971-39b9-8242-9c6d-d2845ab9c4ba"
        );
        assert_eq!(
            super::delta_id(child, operation).to_string(),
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
        assert_eq!(items[2]["authored_version"], vscode["authored_version"]);
        assert_ne!(items[2]["authored_version"], items[2]["after_version"]);
        assert_eq!(items[3]["base_version"], vscode["authored_version"]);
        assert_eq!(items[3]["authored_version"], next["authored_version"]);
        assert_eq!(items[3]["after_version"], next["version"]);
        let detached = Version::parse(string(&items[3], "authored_version")?)?;
        assert!(instance.workspace.primary().snapshot_at(&detached).is_err());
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
    fn fork_after_batch_import_inherits_all_and_only_the_admitted_batch() -> Result<()> {
        let mut source = TestWorkspace::new();
        source.create("one", "a");
        source.create("two", "b");
        let mut replica = TestWorkspace::new();
        let packet = source.export();
        let batch = replica.import(packet.clone());
        replica.import(packet);
        source.create("three", "c");
        replica.import(source.export());

        let child = replica.request(Method::ThreadFork, json!({"version":batch["version"]}));
        replica.restart();
        let head = replica.request(Method::ThreadRead, json!({"thread_id":child["thread_id"]}));
        assert_eq!(head["inherited_through"], 2);
        assert_eq!(head["through"], 2);
        let history = replica.request(Method::ThreadHistory, head);
        let items = history["items"].as_array().context("history")?;
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|item| item["inherited"] == true
            && item["source"] == "imported"
            && item["after_version"] == batch["version"]));
        Ok(())
    }

    #[test]
    fn delta_admission_rolls_back_the_entire_mutation() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let before = instance.workspace.request(Method::ThreadRead, json!({}))?;
        let recent = instance.workspace.request(Method::ThreadList, json!({}))?;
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
        assert!(instance.workspace.primary.documents(None)?.is_empty());
        instance.restart();
        assert_eq!(
            before,
            instance.workspace.request(Method::ThreadRead, json!({}))?
        );
        assert_eq!(
            instance.workspace.request(Method::ThreadList, json!({}))?,
            recent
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
                .execute("UPDATE thread_deltas SET source='imported'", [])
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn reject_noncanonical_operation_keys_and_references() -> Result<()> {
        let id = Uuid::new_v4().to_string();
        let invalid = format!("{id}@1");
        let doc = LoroDoc::new();
        doc.get_map(crate::map_root("operations"))
            .insert(&invalid, "{}")?;
        assert!(crate::read_wire_map(&doc, "operations").is_err());
        assert!(crate::read_record(&doc, "operations", &id)?.is_none());
        assert!(crate::validate_ids(&json!({"observed_reply_ids":[invalid]})).is_err());
        crate::validate_ids(&json!({"observed_reply_ids":[id]}))?;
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
        let operation = "815b6a67-9450-55f4-b152-99850cdf8f00";
        let workspace_id = first.workspace.primary.context.workspace_id;
        first.request(
            Method::DocumentOpen,
            json!({"op_id":operation,"path":"demo.rs","text":"a"}),
        );
        let record = require_record(&first.workspace.primary.doc, "operations", operation)?;
        for key in [
            "thread_id",
            "delta_id",
            "base_version",
            "authored_version",
            "method",
        ] {
            let mut altered = record.clone();
            if key == "thread_id" {
                // Keep the Delta and both tokens valid. Only its enclosing Thread ID differs.
                altered["thread_id"] = original["thread_id"].clone();
            } else if key == "delta_id" {
                altered["delta"][key] =
                    json!(stable_uuid("delta", format!("{workspace_id}/{operation}")));
            } else if key == "method" {
                altered["method"] = json!("wrong");
                altered["delta"]["method"] = json!("wrong");
            } else {
                let (_, frontiers) = string(&record["delta"], key)?
                    .split_once(':')
                    .context("missing Thread ID")?;
                altered["delta"][key] = json!(format!("{workspace_id}:{frontiers}"));
            }
            first
                .workspace
                .primary
                .doc
                .get_map(map_root("operations"))
                .insert(operation, serde_json::to_string(&altered)?)?;
            first.workspace.primary.doc.commit();
            let packet = first.export();
            let result = second.workspace.request(
                Method::WorkspaceImport,
                json!({"op_id":protocol::stable_uuid("test","attempt"),"envelope":packet}),
            );
            let error = result.expect_err("invalid Delta must fail");
            let prefix = if key == "thread_id" {
                "thread_mismatch:"
            } else {
                "invalid_params:"
            };
            assert!(error.to_string().starts_with(prefix), "{key}: {error}");
            assert_eq!(
                original,
                second.workspace.request(Method::ThreadRead, json!({}))?
            );
            assert!(second.workspace.primary.documents(None)?.is_empty());
        }
        Ok(())
    }

    fn fork(owner: &mut Workspace, parent: &Value, operation: &str) -> Result<Value> {
        owner.request(
            Method::ThreadFork,
            json!({"op_id":protocol::stable_uuid("test",operation),"thread_id":parent["thread_id"],"version":parent["version"]}),
        )
    }

    #[test]
    fn routing_distinguishes_the_selected_thread_from_the_primary() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let owner = &mut instance.workspace;
        let root = owner.request(Method::ThreadRead, json!({}))?;
        let child = fork(owner, &root, "child")?;
        let primary_id = string(&root, "thread_id")?;
        let child_id = string(&child, "thread_id")?;
        assert!(owner.thread(primary_id)?.parent().is_none());
        assert!(owner.child(primary_id).is_err());
        let selected = owner.thread(child_id)?;
        assert_eq!(selected.id().to_string(), child_id);
        assert_ne!(selected.id().to_string(), primary_id);
        let parent = selected.parent().context("missing parent")?;
        assert_eq!(parent.uuid.to_string(), primary_id);
        assert_eq!(parent.version.to_string(), string(&root, "version")?);
        assert_eq!(
            child["parent"],
            json!({"thread_id": parent.uuid, "version": parent.version})
        );
        assert!(selected.check_thread_scope(&root).is_err());
        assert!(
            selected
                .request_child(Method::ThreadList, json!({}), None)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn restore_rejects_a_missing_ancestor_even_with_a_consistent_head() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let owner = &mut instance.workspace;
        let root = owner.request(Method::ThreadRead, json!({}))?;
        let child = fork(owner, &root, "child")?;
        let leaf = fork(owner, &child, "leaf")?;
        let leaf_id = string(&leaf, "thread_id")?;
        let selected = owner.child(leaf_id)?;
        let damaged = selected.doc.fork();
        damaged
            .get_map(map_root("identity"))
            .delete(string(&child, "thread_id")?)?;
        damaged.commit();
        let version = Version::current(selected.id(), &damaged);
        selected.connection.execute(
            "UPDATE thread_heads SET snapshot=?,version=? WHERE thread_id=?",
            params![
                damaged.export(ExportMode::Snapshot)?,
                version.to_string(),
                leaf_id
            ],
        )?;
        instance.restart();
        let error = instance
            .workspace
            .child(leaf_id)
            .err()
            .context("accepted missing ancestor")?;
        assert!(error.to_string().contains("missing fork marker"), "{error}");
        assert!(instance.workspace.branches.is_empty());
        instance.workspace.child(string(&child, "thread_id")?)?;
        Ok(())
    }

    #[test]
    fn loaded_and_new_branches_share_updated_workspace_context() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let workspace = &mut owner.workspace;
        let head = workspace.request(Method::ThreadRead, json!({}))?;
        let first = fork(workspace, &head, "first")?;
        let first_id = string(&first, "thread_id")?;
        workspace.child(first_id)?;
        owner.workspace = owner.workspace.with_local_name("Reviewer".into())?;
        let workspace = &mut owner.workspace;
        let second = fork(workspace, &head, "second")?;
        let context = workspace.primary().context.clone();
        for id in [first_id, string(&second, "thread_id")?] {
            let child = workspace.child(id)?;
            assert!(Arc::ptr_eq(&context, &child.context));
            assert_eq!(child.local_name(), "Reviewer");
        }
        Ok(())
    }

    fn read(owner: &mut Workspace, branch: &Value, file: &Value) -> Result<Value> {
        owner.request(
            Method::DocumentRead,
            json!({"thread_id":branch["thread_id"],"document_id":file["document_id"]}),
        )
    }

    fn replace(owner: &mut Workspace, branch: &Value, file: &Value, text: &str) -> Result<Value> {
        owner.request(
            Method::DocumentReplace,
            json!({"thread_id":branch["thread_id"],"op_id":protocol::stable_uuid("test","same-command"),
            "document_id":file["document_id"],"base_version":branch["version"],"text":text}),
        )
    }

    #[test]
    fn thread_id_and_fork_ancestry_are_independent_checks() -> Result<()> {
        let mut instance = TestWorkspace::new();
        instance.create("file.txt", "base");
        let owner = &mut instance.workspace;
        let root = owner.request(Method::ThreadRead, json!({}))?;
        let child = fork(owner, &root, "child")?;
        let base = string(&root, "version")?;
        let (prefix, frontiers) = base.split_once(':').context("missing Thread ID")?;
        assert_eq!(prefix, string(&root, "thread_id")?);
        let workspace_id = string(&root, "workspace_id")?;
        assert_ne!(prefix, workspace_id);
        assert!(
            owner
                .primary
                .at_version(&format!("{workspace_id}:{frontiers}"))
                .is_err()
        );

        let id = string(&child, "thread_id")?;
        let branch = owner.thread(id)?;
        assert_eq!(branch.current_version().thread_id().to_string(), id);
        // The child retains the parent's operations, but its fork marker
        // did not exist at the inherited frontier.
        let original = Version::parse(base)?;
        assert!(branch.doc.fork_at(original.frontiers()).is_ok());
        assert!(original.into_checked_frontiers(branch.id()).is_err());
        let relabelled = format!("{id}:{frontiers}");
        assert!(
            Version::parse(&relabelled)?
                .into_checked_frontiers(branch.id())
                .is_ok()
        );
        let error = branch
            .at_version(&relabelled)
            .err()
            .context("accepted pre-fork state")?;
        assert!(error.to_string().starts_with("thread_mismatch:"));
        Ok(())
    }

    #[test]
    fn child_publication_keeps_primary_indexes_and_rejects_invalid_edits() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("file.txt", "한글");
        let id = string(&file, "document_id")?;
        let key = protocol::DocumentId::parse(id, "document_id")?;
        let owner = &mut instance.workspace;
        let parent = owner.request(Method::ThreadRead, json!({}))?;
        let child = fork(owner, &parent, "independent")?;
        let child_id = string(&child, "thread_id")?;
        let version = string(&parent, "version")?;
        owner
            .primary_mut()
            .annotations_in(id, &Version::parse(version)?, 0..6)?;
        let branch = owner.thread(child_id)?;
        let original = branch.current_version();
        branch.annotations_in(id, &original, 0..6)?;
        let invalid = json!({"thread_id":child_id,"op_id":Uuid::new_v4(),
            "document_id":id,"base_version":original,"edits":[{"start":1,"end":3,"text":"x"}]});
        assert!(owner.request(Method::DocumentEdit, invalid).is_err());
        let branch = owner.thread(child_id)?;
        assert_eq!(branch.current_version(), original);
        assert!(branch.head.annotation_indexes.contains_key(&key));
        replace(owner, &child, &file, "updated")?;
        assert!(
            !owner
                .thread(child_id)?
                .head
                .annotation_indexes
                .contains_key(&key)
        );
        assert_eq!(owner.primary().current_version().to_string(), version);
        assert!(owner.primary().head.annotation_indexes.contains_key(&key));
        assert_eq!(owner.primary().document(id, None)?.text(), "한글");
        Ok(())
    }

    #[test]
    fn forked_views_inherit_only_the_pinned_prefix_and_survive_restart() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("a.rs", "base");
        let note = instance.request(
            Method::AnnotationCreate,
            json!({"version":file["version"],"document_id":file["document_id"],"start":0,"end":2,"body":"why"}),
        );
        let owner = &mut instance.workspace;
        let pinned = owner.request(Method::ThreadRead, json!({}))?;
        replace(owner, &pinned, &file, "parent")?;
        let root_cursor = owner.primary.cursor()?;
        let left = fork(owner, &pinned, "left")?;
        let right = fork(owner, &pinned, "right")?;
        assert_ne!(left["version"], right["version"]);
        assert_eq!(read(owner, &left, &file)?["text"], "base");
        assert_eq!(left["root_id"], pinned["root_id"]);
        assert_eq!(left["parent"]["version"], pinned["version"]);
        let left_edit = replace(owner, &left, &file, "left")?;
        let right_edit = replace(owner, &right, &file, "right")?;
        assert_ne!(left_edit["delta_id"], right_edit["delta_id"]);
        let tip = owner.request(Method::ThreadRead, json!({"thread_id":left["thread_id"]}))?;
        let leaf = fork(owner, &tip, "left")?;
        replace(owner, &leaf, &file, "leaf")?;
        let reply = owner.request(
            Method::AnnotationReply,
            json!({"thread_id":left["thread_id"],"annotation_id":note["annotation_id"],"op_id":protocol::stable_uuid("test","late"),"body":"later"}),
        )?;
        assert_eq!(reply["replies"].as_array().context("replies")?.len(), 1);
        let left_renamed = owner.request(
            Method::DocumentRename,
            json!({"thread_id":left["thread_id"],"document_id":file["document_id"],
            "observed_version":reply["version"],"op_id":protocol::stable_uuid("test","rename"),"path":"b.rs"}),
        )?;
        assert_eq!(left_renamed["path"], "b.rs");
        assert_eq!(owner.primary.cursor()?, root_cursor);
        instance.restart();
        let owner = &mut instance.workspace;
        assert_eq!(root_cursor, owner.primary.cursor()?);
        assert_eq!(fork(owner, &pinned, "left")?, left);
        let latest = owner.request(Method::ThreadRead, json!({}))?;
        assert!(fork(owner, &latest, "left").is_err());
        let first = owner.request(Method::ThreadChildren, json!({"limit":1}))?;
        assert_eq!(first["items"], json!([left]));
        let last = owner.request(
            Method::ThreadChildren,
            json!({"after":first["next"],"through":first["through"]}),
        )?;
        assert_eq!(last["items"], json!([right]));
        assert_eq!(
            owner.request(
                Method::ThreadChildren,
                json!({"thread_id":left["thread_id"]})
            )?["items"],
            json!([leaf])
        );
        for (branch, text, path) in [
            (&pinned, "parent", "a.rs"),
            (&left, "left", "b.rs"),
            (&right, "right", "a.rs"),
            (&leaf, "leaf", "a.rs"),
        ] {
            let view = read(owner, branch, &file)?;
            assert_eq!(view["text"], text);
            assert_eq!(view["path"], path);
        }
        let manifest = owner.request(Method::WorktreeList, left.clone())?;
        assert_eq!(manifest["files"][0]["path"], "a.rs");
        assert_eq!(manifest["files"][0]["content_hash"], file["content_hash"]);
        let leaf_note = owner.request(
            Method::AnnotationRead,
            json!({"thread_id":leaf["thread_id"],"annotation_id":note["annotation_id"]}),
        )?;
        assert_eq!(leaf_note["replies"], json!([]));
        assert_eq!(leaf_note["original"], note["original"]);
        let head = owner.request(Method::ThreadRead, json!({"thread_id":leaf["thread_id"]}))?;
        let history = owner.request(Method::ThreadHistory, head)?;
        let items = history["items"].as_array().context("history")?;
        assert_eq!(items.len(), 4);
        assert!(items[..3].iter().all(|d| d["inherited"] == true));
        assert_eq!(items[2]["origin_thread_id"], left["thread_id"]);
        assert_eq!(items[2]["delta_id"], left_edit["delta_id"]);
        assert_eq!(items[3]["inherited"], false);
        assert_eq!(latest["through"], 3);
        assert!(!instance.root.join("b.rs").exists());
        Ok(())
    }

    #[test]
    fn historical_forks_keep_the_inherited_prefix_and_only_the_selected_local_edits() -> Result<()>
    {
        let mut instance = TestWorkspace::new();
        let file = instance.create("demo", "base");
        let owner = &mut instance.workspace;
        let root = owner.request(Method::ThreadRead, json!({}))?;
        let child = fork(owner, &root, "child")?;
        let edit = replace(owner, &child, &file, "first")?;
        let checkpoint =
            owner.request(Method::ThreadRead, json!({"thread_id":child["thread_id"]}))?;
        owner.request(Method::DocumentReplace, json!({
            "thread_id":child["thread_id"],"document_id":file["document_id"],
            "op_id":stable_uuid("test", "later-edit"),"base_version":checkpoint["version"],"text":"later"
        }))?;
        instance.restart();
        let owner = &mut instance.workspace;
        for (base, text, count) in [(&child, "base", 1), (&checkpoint, "first", 2)] {
            let leaf = fork(owner, base, text)?;
            let head = owner.request(Method::ThreadRead, json!({"thread_id":leaf["thread_id"]}))?;
            assert_eq!(head["inherited_through"], count);
            assert_eq!(head["through"], count);
            assert_eq!(read(owner, &leaf, &file)?["text"], text);
            let history = owner.request(Method::ThreadHistory, head)?;
            assert_eq!(history["items"][0]["delta_id"], file["delta_id"]);
            if count == 2 {
                assert_eq!(history["items"][1]["delta_id"], edit["delta_id"]);
            }
        }
        Ok(())
    }

    #[test]
    fn branch_journals_keep_independent_sequences_previous_operations_and_undo() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("demo", "ab");
        let owner = &mut instance.workspace;
        let base = owner.request(Method::ThreadRead, json!({}))?;
        let a = fork(owner, &base, "a")?;
        let b = fork(owner, &base, "b")?;
        let cursor = owner.request(Method::WorkspaceSubscribe, a.clone())?;
        let first = |branch: &Value, text: &str| {
            json!({"thread_id":branch["thread_id"],"op_id":protocol::stable_uuid("test","edit-1"),"_client":protocol::stable_uuid("test","editor"),"_external":protocol::stable_uuid("test","one"),
            "base_version":branch["version"],"sequence":1,"document_id":file["document_id"],"before_hash":hash(b"ab"),
            "after_hash":hash(format!("a{text}b").as_bytes()),"edits":[{"start":1,"end":1,"text":text}]})
        };
        let first_a = owner.request(Method::DocumentEditLocal, first(&a, "A"))?;
        let other = owner.request(Method::DocumentEditLocal, first(&b, "B"))?;
        let next = json!({"thread_id":a["thread_id"],"op_id":protocol::stable_uuid("test","edit-2"),"_client":protocol::stable_uuid("test","editor"),"_external":protocol::stable_uuid("test","two"),"previous_op":protocol::stable_uuid("test","one"),
            "sequence":2,"document_id":file["document_id"],"before_hash":hash(b"aAb"),"after_hash":hash(b"aA!b"),
            "edits":[{"start":2,"end":2,"text":"!"}]});
        let second = owner.request(Method::DocumentEditLocal, next.clone())?;
        assert_eq!(second["text"], "aA!b");
        assert_eq!(
            owner.request(Method::DocumentEditLocal, first(&b, "B"))?,
            other
        );
        let history = owner.request(Method::ThreadRead, a.clone())?;
        assert_eq!(
            owner.request(Method::ThreadHistory, history)?["items"][2]["base_version"],
            first_a["authored_version"]
        );
        let events = owner.request(
            Method::WorkspaceChanges,
            json!({"thread_id":a["thread_id"],"after":0,"stream_id":cursor["stream_id"]}),
        )?;
        assert_eq!(events["sequence"], 2);
        assert_eq!(
            events["events"][0]["client_instance_id"],
            protocol::stable_uuid("test", "editor").to_string()
        );
        assert_eq!(
            events["events"][1]["op_id"],
            protocol::stable_uuid("test", "two").to_string()
        );
        assert!(
            owner
                .request(
                    Method::WorkspaceChanges,
                    json!({"thread_id":b["thread_id"],"after":0,"stream_id":cursor["stream_id"]})
                )
                .is_err()
        );
        owner.request(Method::DocumentUndo,json!({"thread_id":a["thread_id"],"op_id":protocol::stable_uuid("test","undo"),"document_id":file["document_id"],"_client":protocol::stable_uuid("test","editor"),"_external":protocol::stable_uuid("test","undo")}))?;
        assert_eq!(read(owner, &a, &file)?["text"], "aAb");
        assert_eq!(read(owner, &b, &file)?["text"], "aBb");
        instance.restart();
        let owner = &mut instance.workspace;
        assert_eq!(owner.request(Method::DocumentEditLocal, next)?, second);
        assert_eq!(read(owner, &base, &file)?["text"], "ab");
        assert_eq!(owner.primary.cursor()?["sequence"], 1);
        assert_eq!(owner.request(Method::WorkspaceSubscribe, a)?["sequence"], 3);
        Ok(())
    }

    #[test]
    fn identical_native_operations_converge_in_opposite_orders_only_on_their_own_thread()
    -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("doc", "abc");
        let owner = &mut instance.workspace;
        let root = owner.request(Method::ThreadRead, json!({}))?;
        let child = fork(owner, &root, "child")?;
        let sibling = fork(owner, &root, "sibling")?;
        let copy = |label: &str| -> Result<Workspace> {
            let path = instance.directory.path().join(label);
            owner
                .primary
                .connection
                .execute("VACUUM INTO ?", [path.to_string_lossy()])?;
            Workspace::open(&path, &instance.root)
        };
        let mut first = copy("one")?;
        let mut second = copy("two")?;
        let mut reversed = copy("reversed")?;
        let writer = |replica: &mut Workspace, operation: &str, position: usize| -> Result<Value> {
            replica.request(
                Method::DocumentEdit,
                json!({"op_id":protocol::stable_uuid("test",operation),"thread_id":child["thread_id"],"base_version":child["version"],
                "document_id":file["document_id"],"edits":[{"start":position,"end":position,"text":operation}]}),
            )?;
            replica.request(
                Method::WorkspaceExport,
                json!({"thread_id":child["thread_id"]}),
            )
        };
        let a = writer(&mut first, "A", 1)?;
        let b = writer(&mut second, "B", 2)?;
        for (target, packets) in [(owner, [&a, &b, &a]), (&mut reversed, [&b, &a, &b])] {
            for (index, packet) in packets.into_iter().enumerate() {
                target.request(
                    Method::WorkspaceImport,
                    json!({"thread_id":child["thread_id"],"op_id":protocol::stable_uuid("import",index.to_string()),"envelope":packet}),
                )?;
            }
            let head = target.request(Method::ThreadRead, child.clone())?;
            assert_eq!(head["through"], 3);
            assert_eq!(read(target, &child, &file)?["text"], "aAbBc");
            for wrong in [&root, &sibling] {
                let mut packet = a.clone();
                if wrong == &root {
                    packet
                        .as_object_mut()
                        .context("envelope")?
                        .remove("thread_id");
                } else {
                    packet["thread_id"] = wrong["thread_id"].clone();
                }
                assert!(
                    target
                        .request(
                            Method::WorkspaceImport,
                            json!({"thread_id":wrong["thread_id"],"op_id":protocol::stable_uuid("test","forged"),"envelope":packet})
                        )
                        .is_err()
                );
                assert!(target.request(Method::DocumentRead,json!({"thread_id":wrong["thread_id"],"document_id":file["document_id"],"version":child["version"]})).is_err());
                assert_eq!(read(target, wrong, &file)?["text"], "abc");
            }
        }
        Ok(())
    }

    #[test]
    fn failed_forks_do_not_publish_a_partial_head_or_consume_a_receipt() -> Result<()> {
        let mut instance = TestWorkspace::new();
        instance.create("a", "abc");
        let owner = &mut instance.workspace;
        let root = owner.request(Method::ThreadRead, json!({}))?;
        owner.primary.connection.execute_batch(
            "CREATE TEMP TRIGGER abort_fork BEFORE INSERT ON thread_heads
            BEGIN SELECT RAISE(ABORT,'failed fork'); END;",
        )?;
        assert!(
            fork(owner, &root, "fork")
                .expect_err("fault injection")
                .to_string()
                .contains("failed fork")
        );
        assert_eq!(
            owner.request(Method::ThreadChildren, json!({}))?["items"],
            json!([])
        );
        owner
            .primary
            .connection
            .execute_batch("DROP TRIGGER abort_fork")?;
        let child = fork(owner, &root, "fork")?;
        assert_eq!(fork(owner, &root, "fork")?, child);
        assert_eq!(owner.request(Method::ThreadRead, json!({}))?, root);
        Ok(())
    }

    #[test]
    fn forks_and_writes_share_operation_identity_and_preserve_the_empty_root() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let owner = &mut instance.workspace;
        let empty = owner.request(Method::ThreadRead, json!({}))?;
        owner.request(
            Method::DocumentOpen,
            json!({"op_id":protocol::stable_uuid("test","first"),"path":"a","text":"hello"}),
        )?;
        assert!(fork(owner, &empty, "first").is_err());
        let child = fork(owner, &empty, "fork")?;
        assert!(
            owner
                .request(
                    Method::DocumentOpen,
                    json!({"op_id":protocol::stable_uuid("test","fork"),"path":"b","text":"no"})
                )
                .is_err()
        );
        assert_eq!(
            owner.request(Method::WorktreeList, child.clone())?["files"],
            json!([])
        );
        let head = owner.request(Method::ThreadRead, child.clone())?;
        assert_eq!(head["through"], 0);
        assert!(
            owner
                .request(
                    Method::WorktreeList,
                    json!({"thread_id":child["thread_id"],"root_id":"absent"})
                )
                .is_err()
        );
        assert!(
            owner
                .request(
                    Method::DocumentOpen,
                    json!({"thread_id":child["thread_id"],"op_id":protocol::stable_uuid("test","open"),"path":"a"})
                )
                .is_err()
        );
        assert!(
            owner
                .request(Method::from_wire("annotation.assign"), child)
                .is_err()
        );
        Ok(())
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::*;
    use crate::test_support::TestWorkspace;
    use protocol::stable_uuid;

    #[test]
    fn metadata_and_restore_reject_the_same_inconsistent_fork() -> Result<()> {
        let mut instance = TestWorkspace::new();
        instance.create("file", "base");
        let child = instance.request(Method::ThreadFork, json!({}));
        let id = string(&child, "thread_id")?;
        instance.request(
            Method::DocumentOpen,
            json!({"thread_id":id,"path":"local","text":"local"}),
        );
        instance.restart();
        let head = instance.request(Method::ThreadRead, json!({"thread_id":id}));
        assert_eq!(head["inherited_through"], 1);
        assert_eq!(head["through"], 2);
        let workspace = &mut instance.workspace;
        workspace
            .primary
            .connection
            .execute_batch("DROP TRIGGER thread_forks_no_update")?;
        workspace.primary.connection.execute(
            "UPDATE thread_forks SET parent_id=thread_id WHERE thread_id=?",
            [id],
        )?;
        for method in [
            Method::ThreadRead,
            Method::ThreadHistory,
            Method::ThreadAncestry,
            Method::ThreadChildren,
        ] {
            let error = workspace
                .request(method, head.clone())
                .expect_err("accepted a fork cycle");
            assert_eq!(error.to_string(), "storage: invalid fork ancestry");
        }
        let error = workspace.child(id).err().context("restored a fork cycle")?;
        assert_eq!(error.to_string(), "storage: invalid fork ancestry");
        assert!(workspace.branches.is_empty());
        Ok(())
    }

    #[test]
    fn history_and_children_validate_page_bounds_without_loading_documents() -> Result<()> {
        let mut instance = TestWorkspace::new();
        instance.create("file", "base");
        let head = instance.request(Method::ThreadRead, json!({}));
        instance.request(Method::ThreadFork, json!({}));
        let workspace = &mut instance.workspace;
        let missing_id = json!({"stream_id":head["stream_id"]});
        assert!(
            workspace
                .request(Method::ThreadHistory, missing_id)
                .is_err()
        );
        for method in [Method::ThreadHistory, Method::ThreadChildren] {
            let mut page = head.clone();
            page["limit"] = json!(0);
            let result = workspace.request(method, page.clone())?;
            assert_eq!(result["items"].as_array().context("items")?.len(), 1);
            for (field, value, expected) in [
                ("through", json!(2), "resnapshot:"),
                ("after", json!(2), "resnapshot:"),
                ("after", json!(-1), "invalid_params:"),
                ("through", Value::Null, "invalid_params:"),
                ("limit", json!(u64::MAX), "invalid_params:"),
            ] {
                let mut invalid = page.clone();
                invalid[field] = value;
                let error = workspace
                    .request(method, invalid)
                    .expect_err("accepted invalid page");
                assert!(error.to_string().starts_with(expected), "{error}");
            }
        }
        assert!(workspace.branches.is_empty());
        Ok(())
    }

    #[test]
    fn recent_threads_use_the_covering_index_and_an_indexed_parent_lookup() -> Result<()> {
        let instance = TestWorkspace::new();
        let connection = &instance.workspace.primary.connection;
        let mut statement =
            connection.prepare(&format!("EXPLAIN QUERY PLAN {LIST_THREADS_QUERY}"))?;
        let plan = statement
            .query_map(params![false, 64, 0], |row| row.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(plan.len(), 2, "{plan:?}");
        assert_eq!(plan[0], "SCAN m USING COVERING INDEX threads_list_metadata");
        assert!(
            plan[1].starts_with("SEARCH f USING INDEX") && plan[1].contains("(thread_id=?)"),
            "{plan:?}"
        );
        Ok(())
    }

    #[test]
    fn child_edits_advance_history_without_moving_the_fork_point() -> Result<()> {
        let mut instance = TestWorkspace::new();
        instance.create("source", "base");
        let fork = instance.request(Method::ThreadFork, json!({}));
        let id = string(&fork, "thread_id")?;
        let local = instance.request(
            Method::DocumentOpen,
            json!({"thread_id":id,"path":"local","text":"child edit"}),
        );
        instance.restart();

        let mut head = instance.request(Method::ThreadRead, json!({"thread_id":id}));
        assert_eq!(head["version"], local["version"]);
        assert_ne!(head["version"], fork["version"]);
        assert_eq!(head["inherited_through"], 1);
        assert_eq!(head["through"], 2);

        let ancestry = instance.request(Method::ThreadAncestry, json!({"thread_id":id}));
        let edge = &ancestry["items"][0];
        assert_eq!(edge["thread_id"], id);
        assert_eq!(edge["initial_version"], fork["version"]);
        assert_eq!(edge["parent"], fork["parent"]);

        head["after"] = head["inherited_through"].clone();
        let history = instance.request(Method::ThreadHistory, head);
        let items = history["items"].as_array().context("history")?;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["delta_id"], local["delta_id"]);
        Ok(())
    }

    #[test]
    fn nested_logs_store_only_local_deltas_and_page_across_empty_forks() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let first = instance.create("one", "one");
        let second = instance.create("two", "two");
        let root = instance.request(Method::ThreadRead, json!({}));
        let parent = instance.request(Method::ThreadFork, json!({}));
        let third = instance.request(
            Method::DocumentOpen,
            json!({
                "thread_id":parent["thread_id"], "path":"three", "text":"three"
            }),
        );
        let empty = instance.request(Method::ThreadFork, json!({"thread_id":parent["thread_id"]}));
        let leaf = instance.request(Method::ThreadFork, json!({"thread_id":empty["thread_id"]}));
        let selected = json!({"thread_id":leaf["thread_id"]});
        let fourth = instance.request(
            Method::DocumentOpen,
            json!({
                "thread_id":leaf["thread_id"], "path":"four", "text":"four"
            }),
        );
        let mut page = instance.request(Method::ThreadRead, selected.clone());
        assert_eq!(page["inherited_through"], 3);
        assert_eq!(page["through"], 4);
        let connection = &instance.workspace.primary.connection;
        for (thread, expected) in [(&root, 2), (&parent, 1), (&empty, 0), (&leaf, 1)] {
            let bounds: (i64, i64) = connection.query_row(
                "SELECT count(*),coalesce(max(position),0) FROM thread_deltas WHERE thread_id=?",
                [string(thread, "thread_id")?],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(bounds, (expected, expected));
        }
        instance.create("later", "parent");
        instance.request(
            Method::DocumentOpen,
            json!({
                "thread_id":empty["thread_id"], "path":"late", "text":"intermediate"
            }),
        );
        instance.restart();
        page["after"] = json!(1);
        page["limit"] = json!(2);
        let start = instance.request(Method::ThreadHistory, page.clone());
        assert_eq!(start["items"][0]["delta_id"], second["delta_id"]);
        assert_eq!(start["items"][1]["delta_id"], third["delta_id"]);
        assert_eq!(start["next"], 3);
        assert_eq!(start["done"], false);
        assert!(instance.workspace.branches.is_empty());
        instance.request(
            Method::DocumentOpen,
            json!({
                "thread_id":leaf["thread_id"], "path":"later", "text":"child"
            }),
        );
        page["after"] = start["next"].clone();
        let end = instance.request(Method::ThreadHistory, page);
        assert_eq!(end["items"].as_array().context("items")?.len(), 1);
        assert_eq!(end["items"][0]["delta_id"], fourth["delta_id"]);
        assert_eq!(end["items"][0]["sequence"], 4);
        assert_eq!(end["done"], true);
        let latest = instance.request(Method::ThreadRead, selected);
        assert_eq!(latest["through"], 5);
        let all = instance.request(Method::ThreadHistory, latest);
        assert_eq!(all["items"][0]["delta_id"], first["delta_id"]);
        Ok(())
    }

    #[test]
    fn cold_history_keeps_the_original_fork_points() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("file", "base");
        let root = instance.request(Method::ThreadRead, json!({}));
        let parent = instance.request(Method::ThreadFork, json!({}));
        let scope = json!({"thread_id":parent["thread_id"]});
        let edit = instance.request(
            Method::DocumentReplace,
            json!({
                "thread_id":parent["thread_id"],"document_id":file["document_id"],
                "base_version":parent["version"],"text":"fork"
            }),
        );
        let child = instance.request(Method::ThreadFork, scope.clone());
        instance.request(
            Method::DocumentReplace,
            json!({
                "thread_id":parent["thread_id"],"document_id":file["document_id"],
                "base_version":edit["version"],"text":"later"
            }),
        );
        instance.edit(string(&file, "document_id")?, 0..4, "advanced");
        let selected = json!({"thread_id":child["thread_id"]});
        let head = instance.request(Method::ThreadRead, selected.clone());
        let history = instance.request(Method::ThreadHistory, head.clone());
        assert_eq!(history["inherited_through"], 2);
        assert_eq!(history["items"][1]["delta_id"], edit["delta_id"]);
        let ancestry = instance.request(Method::ThreadAncestry, selected.clone());
        assert_eq!(
            ancestry["items"],
            json!([
                {"thread_id":child["thread_id"],"initial_version":child["version"],
                 "parent":{"thread_id":parent["thread_id"],"version":edit["version"]},"inherited_through":2},
                {"thread_id":parent["thread_id"],"initial_version":parent["version"],
                 "parent":{"thread_id":root["thread_id"],"version":root["version"]},"inherited_through":1}
            ])
        );
        for _ in 0..2 {
            instance.restart();
            let list = instance.request(Method::ThreadList, json!({}));
            assert_eq!(list["items"].as_array().context("list")?.len(), 3);
            assert_eq!(
                instance.request(Method::ThreadAncestry, selected.clone()),
                ancestry
            );
            assert_eq!(instance.request(Method::ThreadRead, selected.clone()), head);
            assert_eq!(
                instance.request(Method::ThreadHistory, head.clone()),
                history
            );
            assert_eq!(
                instance.request(Method::ThreadChildren, scope.clone())["items"],
                json!([child])
            );
            assert!(instance.workspace.branches.is_empty());
        }
        let view = instance.request(
            Method::DocumentRead,
            json!({
                "thread_id":child["thread_id"],"document_id":file["document_id"]
            }),
        );
        assert_eq!(view["text"], "fork");
        assert_eq!(instance.workspace.branches.len(), 1);
        Ok(())
    }

    #[test]
    fn head_forks_are_idempotent_and_list_pages_detect_activity() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let fork = json!({"op_id":stable_uuid("test","head-fork")});
        let root = instance.request(Method::ThreadRead, json!({}));
        let child = instance.request(Method::ThreadFork, fork.clone());
        assert_eq!(child["parent"]["version"], root["version"]);
        let first = instance.request(Method::ThreadList, json!({"limit":1}));
        assert_eq!(first["items"][0]["thread_id"], child["thread_id"]);
        assert_eq!(first["items"][0]["parent_id"], root["thread_id"]);
        assert_eq!(first["done"], false);
        let cursor = json!({"offset":first["next"],"revision":first["revision"]});
        let second = instance.request(Method::ThreadList, cursor.clone());
        assert_eq!(second["items"][0]["thread_id"], root["thread_id"]);
        assert_eq!(second["done"], true);
        let file = instance.create("a", "new");
        assert_eq!(instance.request(Method::ThreadFork, fork), child);
        let refreshed = instance.request(Method::ThreadList, json!({}));
        assert_eq!(refreshed["items"][0]["version"], file["version"]);
        assert_eq!(
            refreshed["items"][0]["created_at"],
            second["items"][0]["created_at"]
        );
        let error = instance
            .workspace
            .request(Method::ThreadList, cursor)
            .expect_err("the order has changed");
        assert!(error.to_string().starts_with("resnapshot:"));
        assert!(
            instance
                .workspace
                .request(
                    Method::ThreadAncestry,
                    json!({"thread_id":stable_uuid("test","absent")})
                )
                .is_err()
        );
        assert_eq!(
            instance.request(Method::ThreadAncestry, json!({}))["items"],
            json!([])
        );
        Ok(())
    }
}

#[cfg(test)]
mod history_tests {
    use crate::test_support::TestWorkspace;
    use crate::*;

    struct History(u64);

    impl History {
        fn pick(&mut self, length: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 as usize % length
        }

        fn range(&mut self, text: &str) -> Range<usize> {
            let offsets = text
                .char_indices()
                .map(|(offset, _)| offset)
                .chain([text.len()])
                .collect::<Vec<_>>();
            let first = self.pick(offsets.len());
            let last = first + self.pick((offsets.len() - first).min(6));
            offsets[first]..offsets[last]
        }

        fn edit(&mut self, instance: &mut TestWorkspace, id: &str, step: usize) {
            let mut expected = instance.read(id).text();
            let Range { start, end } = self.range(&expected);
            let fragments = ["한", "🙂", "e\u{301}", "\n", "ab", "", "{}", "\t", "é"];
            let inserted = match step % 7 {
                0 if end > start => &expected[start..end],
                _ if end == start => "β",
                _ => fragments[self.pick(fragments.len())],
            }
            .to_owned();
            expected.replace_range(start..end, &inserted);
            instance.edit(id, start..end, &inserted);
            assert_eq!(instance.read(id).text(), expected, "step {step}");
        }
    }

    // Derive the oracle from complete discussion views without consulting the
    // interval tree, its summary bounds or the selection pagination code.
    fn exhaustive(
        workspace: &mut crate::Workspace,
        version: &Version,
        id: &str,
    ) -> Result<Vec<AnnotationSpan>> {
        let result = workspace.request(Method::AnnotationList, json!({"version":version}))?;
        let mut spans = Vec::new();
        for note in result["annotations"]
            .as_array()
            .context("missing threads")?
        {
            let resolution = &note["resolution"];
            let claims = resolution["claim_ids"]
                .as_array()
                .context("missing claim IDs")?;
            for (position, target) in resolution["targets"]
                .as_array()
                .context("missing targets")?
                .iter()
                .enumerate()
            {
                if target["document_id"] != id
                    || !matches!(
                        target["status"].as_str(),
                        Some("present_unchanged" | "present_modified" | "partially_deleted")
                    )
                {
                    continue;
                }
                spans.push(AnnotationSpan {
                    attachment: Attachment {
                        annotation_id: AnnotationId::parse(
                            string(note, "annotation_id")?,
                            "annotation_id",
                        )?,
                        claim_id: claims
                            .get(position)
                            .and_then(Value::as_str)
                            .map(|id| ClaimId::parse(id, "claim_id"))
                            .transpose()?,
                        ambiguous: resolution["status"] == "ambiguous",
                    },
                    range: integer(target, "start")?..integer(target, "end")?,
                });
            }
        }
        spans.sort();
        Ok(spans)
    }

    fn check(
        workspace: &mut crate::Workspace,
        version: &Version,
        id: &str,
        ranges: &[Range<usize>],
    ) -> Result<()> {
        let all = exhaustive(workspace, version, id)?;
        let text = workspace
            .primary
            .document(id, Some(&version.to_string()))?
            .text();
        for &Range { start, end } in ranges {
            let expected = all
                .iter()
                .filter(|span| {
                    let selected = |offset| {
                        if start == end {
                            offset == start
                        } else {
                            (start..end).contains(&offset)
                        }
                    };
                    if span.range.start == span.range.end {
                        selected(span.range.start)
                    } else {
                        (span.range.start..span.range.end).any(selected)
                    }
                })
                .cloned()
                .collect::<Vec<_>>();
            let actual = workspace.primary.annotations_in(id, version, start..end)?;
            assert_eq!(actual, expected, "{id} {version} {start}..{end} {text:?}");
            let mut page = workspace.request(
                Method::ContextSelection,
                json!({"version":version,"document_id":id,"start":start,"end":end}),
            )?;
            assert_eq!(page["root"]["text"], text[start..end]);
            let mut ids = BTreeSet::new();
            let mut matches = Vec::new();
            loop {
                for thread in page["threads"].as_array().context("missing threads")? {
                    assert!(ids.insert(string(thread, "annotation_id")?.to_owned()));
                    matches.extend(
                        thread["matches"]
                            .as_array()
                            .context("missing matches")?
                            .iter()
                            .cloned(),
                    );
                }
                if page["next"].is_null() {
                    break;
                }
                assert_eq!(page["next"]["offset"], ids.len());
                page = workspace.request(Method::ContextPage, page["next"].take())?;
            }
            assert_eq!(ids.len(), integer(&page, "total")?);
            let mut expected_matches = Vec::with_capacity(expected.len());
            for span in expected {
                expected_matches.push(serde_json::to_value(span)?);
            }
            matches.sort_by_cached_key(Value::to_string);
            expected_matches.sort_by_cached_key(Value::to_string);
            assert_eq!(matches, expected_matches, "{version} {start}..{end}");
        }
        Ok(())
    }

    fn annotate(instance: &mut TestWorkspace, id: &str, range: Range<usize>) -> Result<String> {
        let note = instance.request(
            Method::AnnotationCreate,
            json!({"document_id":id,
            "version":instance.workspace.primary.current_version(),"start":range.start,"end":range.end,"body":"reason"}),
        );
        Ok(string(&note, "annotation_id")?.into())
    }

    #[test]
    fn attachments_follow_document_identity_after_path_reuse() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let original = Path::new("src/한글.rs");
        let renamed = Path::new("lib/한글.rs");
        let first = instance.create(original, "code");
        let id = string(&first, "document_id")?;
        let note = annotate(&mut instance, id, 0..4)?;
        let before = instance.workspace.primary.current_version();
        instance.request(
            Method::DocumentRename,
            json!({"document_id":id, "path":renamed}),
        );
        let second = instance.create(original, "code");
        instance.restart();
        let after = instance.workspace.primary.current_version();
        assert_eq!(
            instance
                .workspace
                .primary
                .document(id, Some(&before.to_string()))?
                .path,
            original
        );
        assert_eq!(instance.read(id).path, renamed);
        for version in [&before, &after] {
            let spans = instance
                .workspace
                .primary
                .annotations_in(id, version, 0..4)?;
            assert_eq!(spans.len(), 1);
            assert_eq!(
                spans
                    .first()
                    .context("missing attachment")?
                    .attachment
                    .annotation_id
                    .to_string(),
                note
            );
        }
        let other = string(&second, "document_id")?;
        assert!(
            instance
                .workspace
                .primary
                .annotations_in(other, &after, 0..4)?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn randomized_origins_and_bindings_match_exhaustive_resolution() -> Result<()> {
        for seed in [0xd5ed_76bc, 0xe721_f43a] {
            let mut history = History(seed);
            let mut instance = TestWorkspace::new();
            let first = instance.create("a.rs", "a🙂b\r\ncde\u{301}f한\r\n");
            let second = instance.create("b.rs", "hello\n");
            let ids = [
                string(&first, "document_id")?,
                string(&second, "document_id")?,
            ];
            let mut threads = Vec::new();
            for id in ids {
                let length = instance.read(id).byte_length();
                for range in [0..length, 0..0, 1..1, length..length, 0..1] {
                    threads.push(annotate(&mut instance, id, range)?);
                }
            }
            let mut retained = Vec::new();
            for step in 0..36 {
                let id = ids[history.pick(ids.len())];
                let thread = &threads[history.pick(threads.len())];
                match step % 9 {
                    1 => {
                        let range = history.range(&instance.read(id).text());
                        threads.push(annotate(&mut instance, id, range)?);
                    }
                    3 => {
                        let note = instance.workspace.primary.annotation(thread, None)?;
                        let Range { start, end } = history.range(&instance.read(id).text());
                        instance.request(
                            Method::AnnotationRebind,
                            json!({"document_id":id,"annotation_id":thread,"version":note["version"],
                            "start":start,"end":end,"supersedes":note["resolution"]["claim_ids"]}),
                        );
                    }
                    4 => {
                        instance.request(
                            Method::AnnotationReply,
                            json!({"annotation_id":thread,"body":"response"}),
                        );
                    }
                    6 => {
                        instance.edit(id, 0..0, "🦀");
                        instance.request(Method::DocumentUndo, json!({"document_id":id}));
                        let undone = instance.workspace.primary.current_version();
                        check(
                            &mut instance.workspace,
                            &undone,
                            id,
                            std::slice::from_ref(&(0..0)),
                        )?;
                        instance.request(Method::DocumentRedo, json!({"document_id":id}));
                    }
                    8 => instance.restart(),
                    _ => history.edit(&mut instance, id, step),
                }
                let version = instance.workspace.primary.current_version();
                for document in ids {
                    let text = instance.read(document).text();
                    let end = text.len();
                    let caret = history.range(&text).start;
                    let ranges = [0..end, end..end, caret..caret, history.range(&text)];
                    check(&mut instance.workspace, &version, document, &ranges)?;
                    if step % 12 == 0 {
                        retained.push((document, version.clone(), ranges));
                    }
                }
            }
            instance.restart();
            for (id, version, ranges) in retained {
                check(&mut instance.workspace, &version, id, &ranges)?;
            }
        }
        Ok(())
    }

    #[test]
    fn concurrent_selection_histories_converge_after_duplicate_import_and_restart() -> Result<()> {
        let mut history = History(0x77a1_90ed);
        let mut first = TestWorkspace::new();
        let mut second = TestWorkspace::new();
        let left = first.create("left.rs", "fn one() { 한(); }\n");
        let right = first.create("right.rs", "fn two() { one(); }\n");
        let ids = [
            string(&left, "document_id")?,
            string(&right, "document_id")?,
        ];
        let focal = annotate(&mut first, ids[0], 3..6)?;
        second.import(first.export());
        for round in 0..5 {
            let base = first.workspace.primary.annotation(&focal, None)?;
            for (side, instance) in [&mut first, &mut second].into_iter().enumerate() {
                let id = ids[side];
                let length = instance.read(id).byte_length();
                check(
                    &mut instance.workspace,
                    &Version::parse(string(&base, "version")?)?,
                    id,
                    std::slice::from_ref(&(0..length)),
                )?;
                for step in 0..3 {
                    history.edit(instance, id, step + round);
                }
                instance.edit(ids[0], 0..0, if side == 0 { "α" } else { "β" });
                let length = instance.read(id).byte_length();
                instance.request(Method::AnnotationRebind,json!({"document_id":id,"annotation_id":focal,
                    "version":instance.workspace.primary.current_version(),"start":0,"end":length,"supersedes":base["resolution"]["claim_ids"]}));
                instance.request(
                    Method::AnnotationReply,
                    json!({"annotation_id":focal,"body":format!("{side}-{round}")}),
                );
            }
            let pending = second.workspace.primary.current_version();
            assert!(
                first
                    .workspace
                    .primary
                    .annotations_in(ids[0], &pending, 0..0)
                    .is_err()
            );
            let from_first = first.export();
            let from_second = second.export();
            first.import(from_second.clone());
            second.import(from_first.clone());
            first.import(from_second);
            second.import(from_first);
            first.restart();
            let version = first.workspace.primary.current_version();
            assert_eq!(version, second.workspace.primary.current_version());
            assert_eq!(
                first.workspace.primary.annotation(&focal, None)?,
                second.workspace.primary.annotation(&focal, None)?
            );
            assert_eq!(
                first.workspace.primary.annotation(&focal, None)?["resolution"]["status"],
                "ambiguous"
            );
            for id in ids {
                let text = first.read(id).text();
                assert_eq!(text, second.read(id).text());
                let ranges = [0..text.len(), 0..0, history.range(&text)];
                for instance in [&mut first, &mut second] {
                    check(&mut instance.workspace, &version, id, &ranges)?;
                    check(
                        &mut instance.workspace,
                        &pending,
                        id,
                        std::slice::from_ref(&(0..0)),
                    )?;
                }
                let seed = json!({"version":version,"document_id":id,"start":0,"end":text.len()});
                assert_eq!(
                    first
                        .workspace
                        .request(Method::ContextSelection, seed.clone())?,
                    second.workspace.request(Method::ContextSelection, seed)?
                );
            }
        }
        Ok(())
    }
}
