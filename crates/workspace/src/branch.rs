use anyhow::{Context, Result, ensure};
use loro::{CommitOptions, ExportMode, LoroDoc};
use protocol::{DocumentId, Method, OperationId, RootId, Version, VersionScope, WorkspaceId};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use serde_json::{Value, json};
use store::StagedFork;
use uuid::Uuid;

use super::{
    Thread, ThreadId, ThreadSnapshot, ThreadVersion, Workspace, checked, hash, insert_record,
    integer, optional_string, read_map, stable_uuid, string,
};

#[derive(Serialize)]
pub(super) struct ForkPoint {
    thread_id: ThreadId,
    pub(super) parent: ThreadVersion,
    initial_version: Version,
    inherited_through: i64,
}

impl ForkPoint {
    fn check_initial(&self, doc: &LoroDoc, through: &loro::Frontiers) -> Result<()> {
        ensure!(
            matches!(
                doc.cmp_frontiers(self.initial_version.frontiers(), through),
                Ok(Some(std::cmp::Ordering::Equal | std::cmp::Ordering::Less))
            ),
            "thread_mismatch: missing child checkpoint"
        );
        Ok(())
    }
}

impl Thread {
    /// The routing UUID for this loaded thread. Use [`Self::default_thread_id`]
    /// to identify the primary thread even when this is a child. A routing UUID
    /// alone cannot identify a particular checkout.
    pub fn id(&self) -> ThreadId {
        self.child_id().unwrap_or_else(|| self.primary_thread_id())
    }

    /// The immutable direct parent and its checkout at fork time. The primary
    /// thread has no parent. This operation never opens the parent.
    pub fn parent(&self) -> Option<&ThreadVersion> {
        self.fork.as_ref().map(|fork| &fork.parent)
    }

    pub(super) fn child_id(&self) -> Option<ThreadId> {
        self.fork.as_ref().map(|fork| fork.thread_id)
    }

    pub(super) fn scope_for_thread(&self, id: ThreadId) -> VersionScope {
        if id == self.primary_thread_id() {
            VersionScope::primary(self.context.workspace_id)
        } else {
            VersionScope::fork(id)
        }
    }

    pub(super) fn stored_checkout(
        &self,
        thread_id: ThreadId,
        token: &str,
    ) -> Result<ThreadVersion> {
        let version = Version::parse(token)?;
        version.checked_frontiers(self.scope_for_thread(thread_id))?;
        Ok(ThreadVersion { thread_id, version })
    }

    pub(super) fn scope(&self) -> VersionScope {
        self.scope_for_workspace(self.context.workspace_id)
    }

    pub(super) fn scope_for_workspace(&self, workspace: WorkspaceId) -> VersionScope {
        self.child_id()
            .map_or_else(|| VersionScope::primary(workspace), VersionScope::fork)
    }

    pub(super) fn root_id(&self) -> RootId {
        stable_uuid("root", self.context.workspace_id.into_uuid()).into()
    }

    pub(super) fn stream_id(&self) -> String {
        self.stream_for(self.child_id())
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
    /// Fails if a supplied ID is not a UUID string.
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

    /// Resolves a primary or child routing UUID. The first access to a child
    /// restores its Loro state, validates its lineage and caches the projections.
    /// Use [`Self::request`] with [`Method::ThreadRead`] for metadata alone.
    ///
    /// # Errors
    ///
    /// Fails if the ID is invalid or the requested branch cannot be restored.
    pub fn scoped_thread(&mut self, id: &str) -> Result<&mut Thread> {
        self.thread_by_id(ThreadId::parse(id, "thread_id")?)
    }

    pub(super) fn thread_by_id(&mut self, id: ThreadId) -> Result<&mut Thread> {
        if id == self.primary.primary_thread_id() {
            Ok(&mut self.primary)
        } else {
            self.load_child(id)
        }
    }

    /// Resolves a child UUID and rejects the primary. Use this for child-only
    /// operations such as binding a connection or selecting an integration source.
    /// Use [`Self::scoped_thread`] when either kind is valid.
    ///
    /// # Errors
    ///
    /// Fails if the UUID is malformed or does not identify a loadable child.
    pub fn branch_mut(&mut self, id: &str) -> Result<&mut Thread> {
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
    pub(super) fn fork_point(&self, thread_id: ThreadId) -> Result<ForkPoint> {
        // Reject orphaned links and cycles even when an ancestry page stops at this edge.
        let mut statement = self.connection.prepare_cached(
            "SELECT f.parent_id,f.parent_version,f.initial_version,m.inherited_through,
                    f.ordinal,p.ordinal
             FROM thread_forks f JOIN thread_metadata m ON m.branch_id=f.thread_id
             LEFT JOIN thread_forks p ON p.thread_id=f.parent_id AND p.workspace_id=f.workspace_id
             WHERE f.thread_id=? AND f.workspace_id=?",
        )?;
        let mut rows = statement.query(params![
            thread_id.to_string(),
            self.context.workspace_id.to_string()
        ])?;
        let row = rows.next()?.context("thread_mismatch: unknown Thread")?;
        let parent = self.stored_checkout(
            ThreadId::parse(row.get_ref(0)?.as_str()?, "parent_id")?,
            row.get_ref(1)?.as_str()?,
        )?;
        let ordinal: i64 = row.get(4)?;
        let parent_ordinal: Option<i64> = row.get(5)?;
        ensure!(
            parent.thread_id == self.primary_thread_id()
                || parent_ordinal.is_some_and(|ancestor| ancestor < ordinal),
            "storage: invalid fork ancestry"
        );
        Ok(ForkPoint {
            thread_id,
            initial_version: self
                .stored_checkout(thread_id, row.get_ref(2)?.as_str()?)?
                .version,
            parent,
            inherited_through: row.get(3)?,
        })
    }

    fn load_branch(&self, key: ThreadId) -> Result<Self> {
        let fork = self.fork_point(key)?;
        let (head, snapshot): (String, Vec<u8>) = self.connection.query_row(
            "SELECT version,snapshot FROM thread_heads WHERE thread_id=?",
            [key.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let doc = LoroDoc::new();
        doc.import(&snapshot)?;
        let version = Version::current(VersionScope::fork(key), &doc);
        ensure!(
            version.to_string() == head,
            "storage: inconsistent child checkpoint"
        );
        self.validate_fork_path(&doc, &fork)?;
        let connection = super::open_connection(std::path::Path::new(
            self.connection
                .path()
                .context("storage: missing database path")?,
        ))?;
        let mut child = Self {
            fork: Some(fork),
            connection,
            context: self.context.clone(),
            snapshot: ThreadSnapshot::new(version),
            doc,
            undo: Default::default(),
        };
        super::validate_stored_ids(&child.doc)?;
        child.snapshot =
            child.validate_project_at(&child.doc, child.context.workspace_id, None, |_| true)?;
        Ok(child)
    }

    fn validate_fork_path(&self, doc: &LoroDoc, fork: &ForkPoint) -> Result<()> {
        // A restored document has no trusted in-memory peer to compare against.
        // Match every native marker to its immutable SQLite edge instead.
        let mut markers = super::read_raw_map(doc, "identity")?;
        let mut through = doc.state_frontiers();
        let mut point = fork;
        let mut ancestor;
        loop {
            let key = point.thread_id.to_string();
            let marker = markers
                .remove(&key)
                .context("storage: missing fork marker")?;
            ensure!(
                marker["thread_id"] == key && marker["parent"] == json!(point.parent),
                "storage: inconsistent fork marker"
            );
            point.check_initial(doc, &through)?;
            let initial = point.initial_version.frontiers();
            ensure!(
                matches!(
                    doc.cmp_frontiers(point.parent.version.frontiers(), initial),
                    Ok(Some(std::cmp::Ordering::Less))
                ),
                "storage: invalid fork checkpoint"
            );
            if point.parent.thread_id == self.primary_thread_id() {
                break;
            }
            through = point.parent.version.frontiers().clone();
            ancestor = self.fork_point(point.parent.thread_id)?;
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
    pub fn branch_request(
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
                    && packet["thread_id"] == fork.thread_id.to_string(),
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

    pub(super) fn history_bound(&self, version: &Version) -> Result<i64> {
        version.checked_frontiers(self.scope())?;
        let base = version.to_string();
        // A detached edit can lack its operation metadata. Use only published
        // checkpoints so the inherited prefix always includes its provenance.
        let retained = version == self.snapshot.version()
            || self.fork.as_ref().is_some_and(|fork| &fork.initial_version == version)
            || self.connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM workspace_changes WHERE branch_id IS ? AND (after_version=? OR before_version=?))",
                params![self.child_id().map(|id| id.to_string()), base,base],
                |row| row.get::<_, bool>(0),
            )?;
        ensure!(
            retained,
            "unavailable_history: expected an admitted Thread version"
        );
        // One integration can account for several imported Deltas. Select a
        // prefix by the owner's published checkpoint, never by wall-clock time.
        let parent = self.id().to_string();
        let inherited: i64 = self.connection.query_row(
            "SELECT coalesce(max(e.sequence),0) FROM thread_history_entries e
             JOIN thread_deltas d USING(delta_id) JOIN workspace_changes c ON c.sequence=d.change_sequence
             WHERE e.thread_id=? AND (d.thread_id<>? OR c.sequence<=coalesce(
                (SELECT max(sequence) FROM workspace_changes WHERE branch_id IS ? AND after_version=?),0))",
            params![parent, parent, self.child_id().map(|id| id.to_string()), base],
            |row| row.get(0),
        )?;
        Ok(inherited)
    }

    pub(super) fn fork_thread(&mut self, input: &Value) -> Result<Value> {
        let operation = self.qualified_operation_id(input)?.to_string();
        let used: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_receipts WHERE op_id=?)",
            [&operation],
            |row| row.get(0),
        )?;
        ensure!(
            !used && super::read_record(&self.doc, "operations", &operation)?.is_none(),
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
            None => self.head_version(),
            Some(_) => string(input, "version")?,
        };
        let fork = self.stage_fork(base, self.local_actor())?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        fork.persist(&tx, &operation, &fingerprint)?;
        tx.commit()?;
        Ok(fork.into_receipt())
    }

    /// Prepares a child at a published checkpoint in this thread. For an ordinary
    /// fork, use [`Workspace::request`] with [`Method::ThreadFork`] and a stable
    /// operation UUID. Staging alone provides neither persistence nor retry handling.
    /// The caller can persist the returned [`store::StagedFork`] in a transaction.
    ///
    /// # Errors
    ///
    /// Fails if the base cannot be reconstructed in this lineage or the child
    /// snapshot or receipt cannot be produced.
    pub fn stage_fork(&self, base: &str, actor: super::Actor) -> Result<StagedFork> {
        let base = Version::parse(base)?;
        let inherited = self.history_bound(&base)?;
        let child = self
            .doc
            .fork_at(base.frontiers())
            .context("unavailable_history: invalid fork point")?;
        self.check_lineage(&child)?;
        let id = ThreadId::from(Uuid::new_v4());
        let link = ThreadVersion {
            thread_id: self.id(),
            version: base,
        };
        let marker = json!({"thread_id":id,"parent":link,"actor":actor});
        insert_record(&child, "identity", &id.to_string(), &marker)?;
        child.commit_with(CommitOptions::new().origin("teammates/fork"));
        let initial = Version::current(VersionScope::fork(id), &child);
        let snapshot = child.export(ExportMode::Snapshot)?;
        let receipt = checked(
            json!({"thread_id":id,"parent":link,"workspace_id":self.context.workspace_id,
            "root_id":self.root_id(),"version":initial,"actor":marker["actor"]}),
        )?;
        Ok(StagedFork::new(receipt, inherited, snapshot))
    }

    pub(super) fn thread_children(&self, parent: ThreadId, input: &Value) -> Result<Value> {
        let parent = parent.to_string();
        let after = page_index(input, "after")?;
        let head: i64 = self.connection.query_row(
            "SELECT coalesce(max(ordinal),0) FROM thread_forks WHERE parent_id=?",
            [&parent],
            |row| row.get(0),
        )?;
        let through = if input.get("through").is_some() {
            page_index(input, "through")?
        } else {
            head
        };
        ensure!(
            after <= through && through <= head,
            "resnapshot: invalid children cursor"
        );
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

    pub(super) fn worktree_list(&self, input: &Value) -> Result<Value> {
        let root = self.root_id();
        if let Some(requested) = input.get("root_id") {
            ensure!(
                requested == &root.to_string(),
                "root_mismatch: unknown root"
            );
        }
        let offset = page_index(input, "offset")? as usize;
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
            "version":Version::current(self.scope(),&doc),"files":files,"next":next,"done":next==ids.len()}),
        )
    }

    pub(super) fn branch_cursor(&self, child: ThreadId) -> Result<Value> {
        let sequence: i64 = self.connection.query_row(
            "SELECT coalesce(max(sequence),0) FROM thread_updates WHERE thread_id=?",
            [child.to_string()],
            |row| row.get(0),
        )?;
        Ok(
            json!({"thread_id":child,"workspace_id":self.context.workspace_id,"stream_id":self.stream_id(),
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

pub(super) fn page_index(input: &Value, field: &str) -> Result<i64> {
    if input.get(field).is_none() {
        return Ok(0);
    }
    Ok(i64::try_from(integer(input, field)?)?)
}

pub(super) fn page_size(input: &Value) -> Result<i64> {
    if input.get("limit").is_none() {
        return Ok(64);
    }
    Ok(page_index(input, "limit")?.clamp(1, 64))
}

#[cfg(test)]
mod tests {
    use crate::test_support::TestWorkspace;
    use crate::*;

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
        assert!(owner.scoped_thread(primary_id)?.parent().is_none());
        assert!(owner.branch_mut(primary_id).is_err());
        let selected = owner.scoped_thread(child_id)?;
        assert_eq!(selected.id().to_string(), child_id);
        assert_eq!(selected.default_thread_id(), primary_id);
        assert_eq!(json!(selected.parent()), child["parent"]);
        assert!(selected.check_thread_scope(&root).is_err());
        assert!(
            selected
                .branch_request(Method::ThreadList, json!({}), None)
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
        let selected = owner.branch_mut(leaf_id)?;
        let damaged = selected.doc.fork();
        damaged
            .get_map(map_root("identity"))
            .delete(string(&child, "thread_id")?)?;
        damaged.commit();
        let version = Version::current(selected.scope(), &damaged);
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
            .branch_mut(leaf_id)
            .err()
            .context("accepted missing ancestor")?;
        assert!(error.to_string().contains("missing fork marker"), "{error}");
        assert!(instance.workspace.branches.is_empty());
        instance
            .workspace
            .branch_mut(string(&child, "thread_id")?)?;
        Ok(())
    }

    #[test]
    fn loaded_and_new_branches_share_updated_workspace_context() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let workspace = &mut owner.workspace;
        let head = workspace.request(Method::ThreadRead, json!({}))?;
        let first = fork(workspace, &head, "first")?;
        let first_id = string(&first, "thread_id")?;
        workspace.branch_mut(first_id)?;
        owner.workspace = owner.workspace.with_local_name("Reviewer".into())?;
        let workspace = &mut owner.workspace;
        let second = fork(workspace, &head, "second")?;
        let context = workspace.primary().context.clone();
        for id in [first_id, string(&second, "thread_id")?] {
            let child = workspace.branch_mut(id)?;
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
    fn version_scope_and_fork_ancestry_are_independent_checks() -> Result<()> {
        let mut instance = TestWorkspace::new();
        instance.create("file.txt", "base");
        let owner = &mut instance.workspace;
        let root = owner.request(Method::ThreadRead, json!({}))?;
        let child = fork(owner, &root, "child")?;
        let base = string(&root, "version")?;
        let (scope, frontiers) = base.split_once(':').context("missing scope")?;
        assert_eq!(scope, string(&root, "workspace_id")?);
        assert_ne!(scope, string(&root, "thread_id")?);

        let id = string(&child, "thread_id")?;
        let branch = owner.scoped_thread(id)?;
        assert_eq!(
            Version::parse(branch.head_version())?.scope().to_string(),
            id
        );
        // The child retains the parent's operations, but its fork marker
        // did not exist at the inherited frontier.
        let original = Version::parse(base)?;
        assert!(branch.doc.fork_at(original.frontiers()).is_ok());
        assert!(original.into_checked_frontiers(branch.scope()).is_err());
        let relabelled = format!("{id}:{frontiers}");
        assert!(
            Version::parse(&relabelled)?
                .into_checked_frontiers(branch.scope())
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
            .threads_in(id, &Version::parse(version)?, 0..6)?;
        let branch = owner.scoped_thread(child_id)?;
        let original = branch.current_version();
        branch.threads_in(id, &original, 0..6)?;
        let invalid = json!({"thread_id":child_id,"op_id":Uuid::new_v4(),
            "document_id":id,"base_version":original,"edits":[{"start":1,"end":3,"text":"x"}]});
        assert!(owner.request(Method::DocumentEdit, invalid).is_err());
        let branch = owner.scoped_thread(child_id)?;
        assert_eq!(branch.current_version(), original);
        assert!(branch.snapshot.thread_indexes.contains_key(&key));
        replace(owner, &child, &file, "updated")?;
        assert!(
            !owner
                .scoped_thread(child_id)?
                .snapshot
                .thread_indexes
                .contains_key(&key)
        );
        assert_eq!(owner.primary().head_version(), version);
        assert!(owner.primary().snapshot.thread_indexes.contains_key(&key));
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
        assert!(owner.request(Method::AnnotationAssign, child).is_err());
        Ok(())
    }
}
