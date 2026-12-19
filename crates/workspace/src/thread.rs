use std::cmp::Ordering;

use anyhow::{Context, Result, ensure};
use loro::{CommitOptions, ExportMode, LoroDoc};
use protocol::{
    DocumentId, Frontiers, Identifier, Method, OperationId, Publication, RootId, ThreadId, Version,
    WorkspaceId,
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use store::StagedFork;

use super::history::History;
use super::{
    Actor, AnnotationId, DeltaId, MutationOrigin, RunId, TaskId, ThreadView, Workspace, checked,
    crdt, hash, insert_record, maps, optional_string, string,
};
use super::{WorkspaceSession, WorkspaceStore};

/// One branch of the workspace. Only mutations on this branch enter its log.
pub struct Thread {
    origin: Identifier<Publication>,
    pub(super) workspace_id: WorkspaceId,
    parent: Option<Identifier<Publication>>,
    deltas: Vec<Delta>,
    // Zero-based offsets into the local log, excluding inherited publications.
    content_positions: Vec<usize>,
    pub(super) doc: LoroDoc,
    pub(super) undo: crdt::UndoState,
}

/// A Delta joins consecutive admitted pins. Authorship and undo can
/// instead join unpublished versions, which have no local revision or UUID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transition<T> {
    pub before: T,
    pub after: T,
}

/// An edge in one Thread. The operation record retains the author's checkouts.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delta {
    pub(super) delta_id: DeltaId,
    pub(super) method: Method,
    pub(super) actor: Option<Actor>,
    pub(super) run_id: Option<RunId>,
    pub(super) task_id: Option<TaskId>,
    pub(super) file_id: Option<DocumentId>,
    pub(super) annotation_id: Option<AnnotationId>,
    pub(super) transition: Transition<Identifier<Publication>>,
}

impl Delta {
    pub fn id(&self) -> DeltaId {
        self.delta_id
    }

    pub fn method(&self) -> Method {
        self.method
    }

    pub fn actor(&self) -> Option<&Actor> {
        self.actor.as_ref()
    }

    pub fn run_id(&self) -> Option<RunId> {
        self.run_id
    }

    pub fn task_id(&self) -> Option<TaskId> {
        self.task_id
    }

    pub fn file_id(&self) -> Option<DocumentId> {
        self.file_id
    }

    pub fn annotation_id(&self) -> Option<AnnotationId> {
        self.annotation_id
    }

    /// Starts at the previous local publication or Thread origin. The result
    /// includes the owner's operation record, even for a detached edit.
    pub fn transition(&self) -> &Transition<Identifier<Publication>> {
        &self.transition
    }
}

impl Thread {
    pub(super) fn from_document(
        workspace_id: WorkspaceId,
        id: ThreadId,
        origin: Frontiers,
        parent: Option<Identifier<Publication>>,
        doc: LoroDoc,
    ) -> Self {
        Self {
            origin: Identifier::publication(Version::new(id, origin), 0),
            workspace_id,
            parent,
            deltas: Vec::new(),
            content_positions: Vec::new(),
            doc,
            undo: Default::default(),
        }
    }

    /// The checkout before any local Delta, including the fork marker on a child.
    pub fn origin(&self) -> &Identifier<Publication> {
        &self.origin
    }

    pub fn id(&self) -> ThreadId {
        self.origin.thread_id()
    }

    /// Only the primary lacks a parent. A fork at revision zero still pins
    /// an actual publication and inherits the parent's own ancestral prefix.
    pub fn parent(&self) -> Option<&Identifier<Publication>> {
        self.parent.as_ref()
    }

    pub fn deltas(&self) -> &[Delta] {
        &self.deltas
    }

    /// During restoration the live document is already at its final checkout.
    pub fn last_publication(&self) -> &Identifier<Publication> {
        self.deltas
            .last()
            .map_or(self.origin(), |delta| &delta.transition().after)
    }

    pub(super) fn content_positions(&self) -> &[usize] {
        &self.content_positions
    }

    pub(super) fn append_publication(&mut self, delta: Delta, advances_content: bool) {
        if advances_content {
            self.content_positions.push(self.deltas.len());
        }
        self.deltas.push(delta);
    }

    pub(super) fn primary_thread_id(&self) -> ThreadId {
        self.workspace_id.primary_thread_id()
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
        self.parent.as_ref().map(|_| self.id())
    }

    pub(super) fn root_id(&self) -> RootId {
        self.workspace_id.root_id()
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
        Ok((id != self.primary.id()).then_some(id))
    }

    /// Resolves a primary or child routing ID. The first access to a child
    /// restores its Loro state, validates its lineage and caches the projections.
    /// Use [`Self::request`] with [`Method::ThreadRead`] for metadata alone.
    ///
    /// # Errors
    ///
    /// Fails if the ID is invalid or the requested branch cannot be restored.
    pub fn thread(&mut self, id: &str) -> Result<ThreadView<'_>> {
        self.thread_by_id(ThreadId::parse(id, "thread_id")?)
    }

    pub(super) fn thread_by_id(&mut self, id: ThreadId) -> Result<ThreadView<'_>> {
        if id == self.primary.id() {
            Ok(self.primary())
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
    pub fn child(&mut self, id: &str) -> Result<ThreadView<'_>> {
        self.load_child(ThreadId::parse(id, "thread_id")?)
    }

    pub(super) fn load_child(&mut self, key: ThreadId) -> Result<ThreadView<'_>> {
        let thread = match self.branches.entry(key) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let thread = self.store.load_branch(key)?;
                self.projections.snapshot(&thread)?;
                entry.insert(thread)
            }
        };
        Ok(ThreadView {
            thread,
            projections: &self.projections,
        })
    }
}

impl WorkspaceStore {
    pub(super) fn parent_of(&self, id: ThreadId) -> Result<Option<Identifier<Publication>>> {
        let primary = self.workspace_id.primary_thread_id();
        if id == primary {
            return Ok(None);
        }
        let mut statement = self.connection.prepare_cached(
            "SELECT f.parent_id,f.parent_publication_id,f.ordinal,p.ordinal, pin.revision, f.receipt
             FROM thread_forks f LEFT JOIN thread_forks p
               ON p.thread_id=f.parent_id AND p.workspace_id=f.workspace_id
             LEFT JOIN thread_publications pin ON pin.thread_id=f.parent_id AND pin.publication_id=f.parent_publication_id
             WHERE f.thread_id=? AND f.workspace_id=?",
        )?;
        let mut rows = statement.query(params![id.to_string(), self.workspace_id.to_string()])?;
        let row = rows.next()?.context("thread_mismatch: unknown Thread")?;
        let parent = ThreadId::parse(row.get_ref(0)?.as_str()?, "parent_id")?;
        let ordinal: i64 = row.get(2)?;
        let ancestor: Option<i64> = row.get(3)?;
        ensure!(
            parent == primary || ancestor.is_some_and(|n| n < ordinal),
            "storage: invalid fork ancestry"
        );
        let pin = self.publication_at(parent, u64::try_from(row.get::<_, i64>(4)?)?)?;
        let origin = self.publication_at(id, 0)?;
        let receipt: Value = serde_json::from_str(row.get_ref(5)?.as_str()?)?;
        ensure!(
            row.get_ref(1)?.as_str()? == pin.uuid.to_string()
                && receipt["parent"] == json!(pin)
                && receipt["thread_id"] == json!(id)
                && receipt["origin"] == json!(origin)
                && receipt["frontiers"] == protocol::encode_frontiers(origin.frontiers()),
            "storage: inconsistent parent publication"
        );
        Ok(Some(pin))
    }

    pub(super) fn load_branch(&self, id: ThreadId) -> Result<Thread> {
        let parent = self
            .parent_of(id)?
            .context("thread_mismatch: explicit child required")?;
        let (head, snapshot): (String, Vec<u8>) = self.connection.query_row(
            "SELECT frontiers,snapshot FROM thread_heads WHERE thread_id=?",
            [id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let doc = super::load_checkpoint(&snapshot, &head)?;
        self.restore(id, doc, Some(parent))
    }

    pub(super) fn restore(
        &self,
        id: ThreadId,
        doc: LoroDoc,
        parent: Option<Identifier<Publication>>,
    ) -> Result<Thread> {
        let origin = self.thread_origin(id)?;
        self.validate_lineage(id, origin.clone(), &doc)?;
        let mut thread = Thread::from_document(self.workspace_id, id, origin, parent, doc);
        self.restore_deltas(&mut thread)?;
        super::validate_stored_ids(&thread.doc)?;
        Ok(thread)
    }

    fn validate_lineage(
        &self,
        mut id: ThreadId,
        mut origin: Frontiers,
        doc: &LoroDoc,
    ) -> Result<()> {
        let mut markers = super::read_raw_map(doc, "identity")?;
        let mut through = doc.state_frontiers();
        loop {
            ensure!(
                matches!(
                    doc.cmp_frontiers(&origin, &through),
                    Ok(Some(Ordering::Equal | Ordering::Less))
                ),
                "storage: checkout precedes its Thread origin"
            );
            let Some(parent) = self.parent_of(id)? else {
                break;
            };
            let key = id.to_string();
            let marker = markers
                .remove(&key)
                .context("storage: missing fork marker")?;
            let base = parent.frontiers();
            ensure!(
                marker["thread_id"] == key && marker["parent"] == json!(parent),
                "storage: inconsistent fork marker"
            );
            ensure!(
                matches!(doc.cmp_frontiers(base, &origin), Ok(Some(Ordering::Less))),
                "storage: invalid fork checkpoint"
            );
            through = base.clone();
            id = parent.thread_id();
            origin = self.thread_origin(id)?;
        }
        ensure!(
            markers.len() == 1 && markers.contains_key("workspace"),
            "storage: unexpected fork marker"
        );
        Ok(())
    }
}

impl WorkspaceSession<'_> {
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
            self.parent().is_some(),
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
        self.request_with_receipt(method, input, author, self.store.local_actor(), |_| Ok(()))
    }
}
impl Thread {
    pub(super) fn qualified_operation_id(&self, input: &Value) -> Result<OperationId> {
        let operation = OperationId::parse(string(input, "op_id")?, "op_id")?;
        Ok(match self.child_id() {
            None => operation,
            Some(child) => OperationId::derive("branch-operation", format!("{child}/{operation}")),
        })
    }

    pub(super) fn check_lineage(&self, document: &LoroDoc) -> Result<()> {
        ensure!(
            super::read_raw_map(document, "identity")?
                == super::read_raw_map(&self.doc, "identity")?,
            "thread_mismatch: different fork ancestry"
        );
        ensure!(
            matches!(
                document.cmp_frontiers(self.origin().frontiers(), &document.state_frontiers()),
                Ok(Some(Ordering::Equal | Ordering::Less))
            ),
            "thread_mismatch: missing Thread origin"
        );
        Ok(())
    }

    /// Resolve by exact causal identity. An authored checkout may be readable
    /// yet have no corresponding vertex in the publication log.
    pub fn publication(&self, frontiers: &Frontiers) -> Result<&Identifier<Publication>> {
        if frontiers == self.origin().frontiers() {
            return Ok(self.origin());
        }
        self.deltas
            .iter()
            .rev()
            .map(|delta| &delta.transition().after)
            .find(|pin| pin.frontiers() == frontiers)
            .context("unavailable_history: expected an admitted Thread checkout")
    }

    /// External pins are claims. Neither a valid UUID nor a local ordinal
    /// establishes membership without the exact owning Thread and frontiers.
    pub fn validate_publication(&self, pin: &Identifier<Publication>) -> Result<()> {
        let admitted = match pin.revision().checked_sub(1) {
            None => self.origin(),
            Some(index) => {
                &self
                    .deltas
                    .get(usize::try_from(index)?)
                    .context("unavailable_history: unknown publication revision")?
                    .transition()
                    .after
            }
        };
        ensure!(admitted == pin, "unavailable_history: publication mismatch");
        Ok(())
    }

    pub(super) fn published_len(&self, frontiers: &Frontiers) -> Result<usize> {
        Ok(usize::try_from(self.publication(frontiers)?.revision())?)
    }

    pub(super) fn require_published(&self, frontiers: &Frontiers) -> Result<()> {
        self.published_len(frontiers).map(|_| ())
    }
}

impl WorkspaceSession<'_> {
    pub(super) fn fork_thread(&mut self, input: &Value) -> Result<Value> {
        let operation = self.qualified_operation_id(input)?.to_string();
        let used: bool = self.store.connection.query_row(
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
            .store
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
        let base = match input.get("frontiers") {
            None => self.current_frontiers(),
            Some(_) => protocol::decode_frontiers(string(input, "frontiers")?)?,
        };
        let pin = self.publication(&base)?;
        if let Some(claim) = input.get("publication") {
            let claimed: Identifier<Publication> = serde_json::from_value(claim.clone())
                .context("invalid_params: invalid publication pin")?;
            ensure!(&claimed == pin, "unavailable_history: publication mismatch");
        }
        let fork = self.stage_fork(pin, self.store.local_actor())?;
        let tx = self
            .store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        fork.persist(&tx, &operation, &fingerprint)?;
        tx.commit()?;
        Ok(fork.into_receipt())
    }
}
impl Thread {
    /// Prepares a child at a published checkpoint in this thread. For an ordinary
    /// fork, use [`Workspace::request`] with [`Method::ThreadFork`] and a stable
    /// operation ID. Staging alone provides neither persistence nor retry handling.
    /// The caller can persist the returned [`store::StagedFork`] in a transaction.
    ///
    /// # Errors
    ///
    /// Fails if the base cannot be reconstructed in this lineage or the child
    /// snapshot or receipt cannot be produced.
    pub fn stage_fork(&self, link: &Identifier<Publication>, actor: Actor) -> Result<StagedFork> {
        self.validate_publication(link)?;
        let base = link.frontiers();
        let child = self
            .doc
            .fork_at(base)
            .context("unavailable_history: invalid fork point")?;
        self.check_lineage(&child)?;
        let id = ThreadId::random();
        let marker = json!({"thread_id":id,"parent":link,"actor":actor});
        insert_record(&child, "identity", &id.to_string(), &marker)?;
        child.commit_with(CommitOptions::new().origin("teammates/fork"));
        let origin = child.state_frontiers();
        let snapshot = child.export(ExportMode::Snapshot)?;
        let pin = Identifier::publication(Version::new(id, origin.clone()), 0);
        let receipt = checked(
            json!({"thread_id":id,"origin":pin,"parent":link,"workspace_id":self.workspace_id,
            "root_id":self.root_id(),"frontiers":protocol::encode_frontiers(&origin),"actor":marker["actor"]}),
        )?;
        Ok(StagedFork::new(receipt, snapshot))
    }
}
impl ThreadView<'_> {
    pub(super) fn worktree_list(&self, input: &Value) -> Result<Value> {
        let root = self.root_id();
        if let Some(requested) = input.get("root_id") {
            ensure!(
                requested == &root.to_string(),
                "root_mismatch: unknown root"
            );
        }
        let offset = usize::try_from(page_index(input, "offset")?)?;
        let frontiers = optional_string(input, "frontiers")?;
        ensure!(
            offset == 0 || frontiers.is_some(),
            "invalid_params: pin the Worktree frontiers before paging"
        );
        let doc = self.observed_frontiers(frontiers)?;
        let ids = maps::DOCUMENTS.read(&doc)?;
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
            json!({"workspace_id":self.workspace_id,"root_id":root,"thread_id":self.id(),
            "frontiers":protocol::encode_frontiers(&doc.state_frontiers()),"files":files,"next":next,"done":next==ids.len()}),
        )
    }
}
impl WorkspaceSession<'_> {
    pub(super) fn branch_cursor(&self, child: ThreadId) -> Result<Value> {
        let sequence: i64 = self.store.connection.query_row(
            "SELECT coalesce(max(sequence),0) FROM thread_updates WHERE thread_id=?",
            [child.to_string()],
            |row| row.get(0),
        )?;
        Ok(
            json!({"thread_id":child,"workspace_id":self.workspace_id,"stream_id":self.store.replica_id.stream_for(Some(child)),
            "sequence":sequence,"frontiers":protocol::encode_frontiers(&self.current_frontiers())}),
        )
    }

    pub(super) fn branch_changes(
        &self,
        child: ThreadId,
        after: i64,
        mut head: Value,
    ) -> Result<Value> {
        let mut sql=self.store.connection.prepare(
            "SELECT u.sequence,c.method,c.after_frontiers,s.client,coalesce(s.external_id,c.op_id),s.document_id,s.annotation_id
             FROM thread_updates u JOIN workspace_changes c USING(op_id) LEFT JOIN shared_operations s USING(op_id)
             WHERE u.thread_id=? AND u.sequence>? ORDER BY u.sequence LIMIT 64")?;
        let events = sql
            .query_map(params![child.to_string(), after], |row| {
                let client: Option<String> = row.get(3)?;
                Ok(
                    json!({"sequence":row.get::<_,i64>(0)?,"method":row.get::<_,String>(1)?,
                "frontiers":row.get::<_,String>(2)?,"client_instance_id":client,
                "op_id":row.get::<_,String>(4)?,"document_id":row.get::<_,Option<String>>(5)?,
                "annotation_id":row.get::<_,Option<String>>(6)?}),
                )
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        head["events"] = events.into();
        checked(head)
    }
}

impl WorkspaceSession<'_> {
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
    "SELECT m.branch_id,f.parent_id,m.kind,m.frontiers,m.created_at,m.updated_at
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

impl WorkspaceSession<'_> {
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
                self.store.parent_of(id)?;
            }
            return self.thread_children(selected, input);
        }
        let token: String = self
            .store
            .connection
            .query_row(
                "SELECT frontiers FROM thread_metadata WHERE branch_id IS ?",
                [branch.map(|id| id.to_string())],
                |row| row.get(0),
            )
            .optional()?
            .context("thread_mismatch: unknown Thread")?;
        let frontiers = protocol::decode_frontiers(&token)?;
        let history = self.store.history_at(selected, &frontiers)?;
        if method == Method::ThreadAncestry {
            return self.thread_ancestry(selected, input, &history);
        }
        let tip = history.segments.last().context("storage: missing Thread")?;
        let parent = &tip.parent;
        let inherited_through = tip.offset;
        let through = history.through;
        let stream = self.store.replica_id.stream_for(branch);
        let mut response = json!({
            "thread_id": selected, "stream_id": stream, "parent": parent,
            "inherited_through": inherited_through, "through": through,
        });
        if method == Method::ThreadHistory {
            ensure!(
                string(input, "stream_id")? == stream.to_string(),
                "resnapshot: wrong history stream"
            );
            let (after, through) = page_bounds(input, through, "history")?;
            let (next, items) =
                history.page(&self.store.connection, after, through, page_size(input)?)?;
            response["through"] = through.into();
            response["next"] = next.into();
            response["done"] = (next >= through).into();
            response["items"] = items.into();
        } else {
            response["publication"] = json!(
                self.store
                    .publication_at(selected, u64::try_from(tip.length)?)?
            );
            response["workspace_id"] = json!(self.workspace_id);
            response["root_id"] = json!(self.root_id());
            response["frontiers"] = json!(protocol::encode_frontiers(&frontiers));
        }
        checked(response)
    }

    fn thread_children(&self, parent: ThreadId, input: &Value) -> Result<Value> {
        let parent = parent.to_string();
        let head: i64 = self.store.connection.query_row(
            "SELECT coalesce(max(ordinal),0) FROM thread_forks WHERE parent_id=?",
            [&parent],
            |row| row.get(0),
        )?;
        let (after, through) = page_bounds(input, head, "children")?;
        let mut statement = self.store.connection.prepare(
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
        let transaction = self.store.connection.unchecked_transaction()?;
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
            let frontiers = protocol::decode_frontiers(row.get_ref(3)?.as_str()?)?;
            items.push(json!({
                "thread_id": thread_id, "frontiers": protocol::encode_frontiers(&frontiers), "parent_id": parent_id,
                "kind": row.get_ref(2)?.as_str()?,
                "created_at": row.get::<_, i64>(4)?,
                "updated_at": row.get::<_, i64>(5)?,
            }));
        }
        let done = items.len() <= limit as usize;
        items.truncate(limit as usize);
        let next = offset + i64::try_from(items.len())?;
        checked(json!({"workspace_id":self.workspace_id,"revision":revision,
            "items":items,"next":next,"done":done}))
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
            let Some(parent) = &segment.parent else { break };
            items.push(json!({
                "thread_id": segment.thread_id,
                "parent": parent,
                "origin": self.store.publication_at(segment.thread_id,0)?,
                "inherited_through": segment.offset,
            }));
            current = parent.thread_id();
        }
        let next = (current != root).then_some(current);
        checked(
            json!({"workspace_id":self.workspace_id,"thread_id":selected,
            "primary_thread_id":root,"items":items,"next":next,"done":next.is_none()}),
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::TestWorkspace;
    use crate::*;

    #[test]
    fn empty_thread_can_be_read_without_a_store() -> Result<()> {
        let workspace = WorkspaceId::random();
        let doc = LoroDoc::new();
        insert_record(
            &doc,
            "identity",
            "workspace",
            &json!({"workspace_id":workspace,"format":FORMAT}),
        )?;
        doc.commit();
        let origin = doc.state_frontiers();
        let thread = Thread::from_document(
            workspace,
            workspace.primary_thread_id(),
            origin.clone(),
            None,
            doc,
        );
        assert_eq!(thread.snapshot()?.frontiers(), &origin);
        assert_eq!(thread.id(), workspace.primary_thread_id());
        assert_eq!(thread.origin().frontiers(), &origin);
        assert_eq!(thread.current_frontiers(), origin);
        assert!(thread.parent().is_none());
        assert!(thread.deltas().is_empty());
        assert!(thread.previous_frontiers(&origin)?.is_none());
        Ok(())
    }

    #[test]
    fn primary_and_child_keep_their_origins_across_publication_and_restart() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let primary_origin = instance.workspace.primary().origin().frontiers().clone();
        let file = instance.create("source", "base");
        let fork = instance.request(Method::ThreadFork, json!({}));
        let child_id = string(&fork, "thread_id")?;
        let child_origin = protocol::decode_frontiers(string(&fork, "frontiers")?)?;
        let parent_base = protocol::decode_frontiers(string(&file, "frontiers")?)?;
        assert_ne!(child_origin, parent_base);
        let child = instance.workspace.child(child_id)?;
        assert_eq!(child.current_frontiers(), child_origin);
        assert!(child.deltas().is_empty());

        instance.request(
            Method::DocumentOpen,
            json!({"thread_id":child_id,"path":"local","text":"only on the child"}),
        );
        instance.restart();

        for (id, origin) in [
            (instance.workspace.primary().id(), primary_origin),
            (ThreadId::parse(child_id, "thread_id")?, child_origin),
        ] {
            let thread = instance.workspace.thread(&id.to_string())?;
            assert_eq!(thread.origin().frontiers(), &origin);
            assert_eq!(thread.id(), id);
            assert_eq!(thread.published_len(&origin)?, 0);
            assert_eq!(thread.snapshot_at(&origin)?.frontiers(), &origin);
            let first = thread.deltas().first().context("missing first Delta")?;
            assert_eq!(&first.transition().before, thread.origin());
            assert_eq!(
                first.transition().after.frontiers(),
                &thread.current_frontiers()
            );
            assert_eq!(
                thread.previous_frontiers(first.transition().after.frontiers())?,
                Some(origin)
            );
        }
        Ok(())
    }

    #[test]
    fn restore_rejects_a_child_origin_from_another_thread() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let fork = instance.request(Method::ThreadFork, json!({}));
        let child_id = string(&fork, "thread_id")?;
        instance.workspace.store.connection.execute_batch(
            "DROP TRIGGER thread_forks_no_update;
             UPDATE thread_forks SET origin=(SELECT origin FROM workspace_state);",
        )?;
        instance.restart();
        let error = instance
            .workspace
            .child(child_id)
            .err()
            .context("accepted a foreign origin")?;
        assert!(
            error.to_string().contains("invalid fork checkpoint"),
            "{error}"
        );
        assert!(instance.workspace.branches.is_empty());
        Ok(())
    }

    #[test]
    fn reply_and_claim_keys_preserve_the_qualified_operation() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let file = owner.create("source", "abc");
        let note = owner.request(
            Method::AnnotationCreate,
            json!({
                "document_id":file["document_id"],"frontiers":file["frontiers"],
                "start":0,"end":1,"body":"note"
            }),
        );
        let reply = OperationId::random();
        let decision = OperationId::random();
        let mut ids = BTreeSet::new();
        for _ in 0..2 {
            let fork = owner.request(Method::ThreadFork, json!({}));
            let child = string(&fork, "thread_id")?;
            let request = json!({"thread_id":child,"op_id":reply,"annotation_id":note["annotation_id"],"body":"answer"});
            let result = owner
                .workspace
                .request(Method::AnnotationReply, request.clone())?;
            assert_eq!(
                owner.workspace.request(Method::AnnotationReply, request)?,
                result
            );
            let qualified = OperationId::derive("branch-operation", format!("{child}/{reply}"));
            assert!(ids.insert(qualified));
            assert_eq!(result["replies"][0]["reply_id"], json!(qualified));
            let resolved = owner.workspace.request(Method::AnnotationSetStatus,json!({
                "thread_id":child,"op_id":decision,"annotation_id":note["annotation_id"],"status":"resolved"
            }))?;
            let claim = &resolved["status_claims"][0];
            assert_eq!(
                claim["claim_id"],
                json!(OperationId::derive(
                    "branch-operation",
                    format!("{child}/{decision}")
                ))
            );
            assert_eq!(claim["observed_reply_ids"], json!([qualified]));
        }
        Ok(())
    }

    #[test]
    fn delta_ids_use_the_routing_thread_id() -> Result<()> {
        let workspace = WorkspaceId::parse("10000000-0000-4000-8000-000000000001", "workspace_id")?;
        let child = ThreadId::parse("20000000-0000-4000-8000-000000000002", "thread_id")?;
        let operation = OperationId::parse("815b6a67-9450-55f4-b152-99850cdf8f00", "op_id")?;
        assert_eq!(
            DeltaId::from_operation(workspace.primary_thread_id(), operation).to_string(),
            "cfa0b971-39b9-8242-9c6d-d2845ab9c4ba"
        );
        assert_eq!(
            DeltaId::from_operation(child, operation).to_string(),
            "cf82169f-7d0a-8e17-8b79-ba8fef1cf11f"
        );
        Ok(())
    }

    #[test]
    fn thread_history_tracks_authored_bases_across_client_chains_and_restarts() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("demo.rs", "ab");
        let doc = string(&file, "document_id")?;
        let first = json!({"_client":protocol::ClientId::derive("test","neovim"),"_external":protocol::OperationId::derive("test","one"),"op_id":protocol::OperationId::derive("test","nvim-1"),"document_id":doc,
            "base_frontiers":file["frontiers"],"sequence":1,"before_hash":hash(b"ab"),"after_hash":hash(b"aNb"),
            "edits":[{"start":1,"end":1,"text":"N"}]});
        let second = json!({"_client":protocol::ClientId::derive("test","vscode"),"_external":protocol::OperationId::derive("test","one"),"op_id":protocol::OperationId::derive("test","code-1"),"document_id":doc,
            "base_frontiers":file["frontiers"],"sequence":1,"before_hash":hash(b"ab"),"after_hash":hash(b"aVb"),
            "edits":[{"start":1,"end":1,"text":"V"}]});
        let third = json!({"_client":protocol::ClientId::derive("test","vscode"),"_external":protocol::OperationId::derive("test","two"),"op_id":protocol::OperationId::derive("test","code-2"),"document_id":doc,
            "previous_op":protocol::OperationId::derive("test","one"),"sequence":2,"before_hash":hash(b"aVb"),"after_hash":hash(b"aV!b"),
            "edits":[{"start":2,"end":2,"text":"!"}]});
        let nvim = instance
            .workspace
            .request(Method::DocumentEditLocal, first)?;
        let vscode = instance
            .workspace
            .request(Method::DocumentEditLocal, second)?;
        // The next offline edit must resolve its private predecessor from durable state.
        instance.restart();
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
        assert_eq!(
            items[2]["transition"]["before"]["version"]["frontiers"],
            nvim["frontiers"]
        );
        assert_eq!(
            items[2]["authored"]["before"]["frontiers"],
            file["frontiers"]
        );
        assert_eq!(
            items[2]["authored"]["after"]["frontiers"],
            vscode["authored_frontiers"]
        );
        assert_ne!(
            items[2]["authored"]["after"]["frontiers"],
            items[2]["transition"]["after"]["version"]["frontiers"]
        );
        assert_eq!(
            items[3]["authored"]["before"]["frontiers"],
            vscode["authored_frontiers"]
        );
        assert_eq!(
            items[3]["authored"]["after"]["frontiers"],
            next["authored_frontiers"]
        );
        assert_eq!(
            items[3]["transition"]["after"]["version"]["frontiers"],
            next["frontiers"]
        );
        let detached =
            protocol::decode_frontiers(string(&items[3]["authored"]["after"], "frontiers")?)?;
        assert!(instance.workspace.primary().snapshot_at(&detached).is_err());
        assert_eq!(
            instance
                .workspace
                .primary()
                .document(
                    doc,
                    Some(string(&items[3]["authored"]["after"], "frontiers")?)
                )?
                .text(),
            "aV!b"
        );
        let check_log = |thread: &Thread| -> Result<()> {
            assert_eq!(thread.content_positions(), &[0, 1, 2, 3]);
            let log = thread.deltas();
            assert_eq!(log.len(), items.len());
            let mut before = thread.origin();
            for (delta, item) in log.iter().zip(items) {
                assert_eq!(delta.id().to_string(), item["delta_id"]);
                assert_eq!(delta.transition().after.thread_id(), thread.id());
                assert_eq!(item["transition"], json!(delta.transition()));
                assert!(item.get("parent_delta_id").is_none());
                assert!(item.get("thread_id").is_none());
                thread.validate_publication(&delta.transition().after)?;
                assert_eq!(&delta.transition().before, before);
                assert_eq!(
                    protocol::encode_frontiers(before.frontiers()),
                    item["transition"]["before"]["version"]["frontiers"]
                );
                assert_eq!(
                    protocol::encode_frontiers(delta.transition().after.frontiers()),
                    item["transition"]["after"]["version"]["frontiers"]
                );
                assert_ne!(delta.transition().after.frontiers(), &detached);
                before = &delta.transition().after;
            }
            assert_eq!(
                items[0]["authored"]["before"]["frontiers"],
                protocol::encode_frontiers(thread.origin().frontiers())
            );
            assert_ne!(
                items[3]["authored"]["before"]["frontiers"],
                items[3]["transition"]["before"]["version"]["frontiers"]
            );
            assert_eq!(before.frontiers(), &thread.current_frontiers());
            Ok(())
        };
        check_log(&instance.workspace.primary())?;
        instance.restart();
        check_log(&instance.workspace.primary())?;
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
    fn publication_identity_is_stable_and_checked_before_forking() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let file = owner.create("sample", "abc");
        let root = owner.request(Method::ThreadRead, json!({}));
        let pin: Identifier<Publication> = serde_json::from_value(root["publication"].clone())?;
        assert_eq!(pin.revision(), 1);
        assert_ne!(pin.uuid.to_string(), file["delta_id"]);
        let origin = owner.workspace.primary().origin().clone();
        assert_ne!(pin.uuid, origin.uuid);
        owner.create("later", "def");
        owner.restart();
        let thread = owner.workspace.primary();
        assert_eq!(thread.publication(pin.frontiers())?, &pin);
        assert_eq!(thread.origin(), &origin);
        let mut forged = pin.clone();
        forged.uuid = origin.uuid;
        let mut wrong_revision = pin.clone();
        wrong_revision.version.revision = 2;
        let foreign =
            Identifier::publication(Version::new(ThreadId::random(), pin.frontiers().clone()), 1);
        let mut wrong_checkout = pin.clone();
        wrong_checkout.version.checkout.frontiers = origin.frontiers().clone();
        for invalid in [forged, wrong_revision, foreign, wrong_checkout] {
            assert!(
                owner
                    .workspace
                    .primary()
                    .validate_publication(&invalid)
                    .is_err()
            );
            let request = json!({"frontiers":file["frontiers"], "publication":invalid,"op_id":OperationId::random()});
            assert!(
                owner
                    .workspace
                    .request(Method::ThreadFork, request)
                    .is_err()
            );
        }
        let children = owner.request(Method::ThreadChildren, json!({}));
        assert_eq!(children["items"], json!([]));
        let child = owner.request(Method::ThreadFork, root);
        assert_eq!(child["parent"], json!(pin));
        assert_eq!(child["origin"]["version"]["revision"], 0);
        assert_ne!(child["origin"]["uuid"], child["parent"]["uuid"]);
        Ok(())
    }

    #[test]
    fn corrupt_publication_identity_fails_history_and_restore() -> Result<()> {
        let mut owner = TestWorkspace::new();
        owner.create("sample", "abc");
        let head = owner.request(Method::ThreadRead, json!({}));
        let connection = &owner.workspace.store.connection;
        let foreign =
            Identifier::publication(Version::new(ThreadId::random(), Frontiers::new()), 0).uuid;
        let damage = "UPDATE thread_publications SET publication_id=? WHERE revision=1";
        assert!(connection.execute(damage, [foreign.to_string()]).is_err());
        connection.execute_batch("DROP TRIGGER thread_publications_no_update;")?;
        assert_eq!(connection.execute(damage, [foreign.to_string()])?, 1);
        assert!(
            owner
                .workspace
                .request(Method::ThreadHistory, head)
                .is_err()
        );
        assert!(Workspace::open(&owner.db, &owner.root).is_err());
        assert!(Workspace::observe(&owner.db, &owner.root).is_err());
        Ok(())
    }

    #[test]
    fn delta_requires_a_complete_publication_transition() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let file = owner.create("demo", "text");
        let thread = owner.workspace.primary();
        let expected = Transition {
            before: thread.origin().clone(),
            after: thread.last_publication().clone(),
        };
        let mut publication = json!({
            "delta_id": file["delta_id"],
            "method": Method::DocumentOpen,
            "file_id": file["document_id"],
            "transition": expected,
        });
        let delta: Delta = serde_json::from_value(publication.clone())?;
        assert_eq!(delta.transition(), &expected);
        assert_eq!(
            publication["transition"]["after"]["version"]["frontiers"],
            file["frontiers"]
        );
        for key in ["before", "after"] {
            let mut invalid = publication.clone();
            invalid["transition"]
                .as_object_mut()
                .context("missing transition")?
                .remove(key);
            assert!(serde_json::from_value::<Delta>(invalid.clone()).is_err());
            for value in [Value::Null, json!("malformed!")] {
                invalid["transition"][key] = value;
                assert!(serde_json::from_value::<Delta>(invalid.clone()).is_err());
            }
        }
        for key in [
            "thread_id",
            "parent_delta_id",
            "base_frontiers",
            "authored_frontiers",
            "frontiers",
        ] {
            let mut invalid = publication.clone();
            invalid[key] = file["frontiers"].clone();
            assert!(serde_json::from_value::<Delta>(invalid).is_err());
        }
        publication
            .as_object_mut()
            .context("missing publication")?
            .remove("transition");
        publication["frontiers"] = file["frontiers"].clone();
        assert!(serde_json::from_value::<Delta>(publication).is_err());
        Ok(())
    }

    #[test]
    fn restore_rejects_discontinuous_or_empty_publication_transitions() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let file = owner.create("demo", "first");
        let edit = owner.edit(string(&file, "document_id")?, 0..5, "second");
        let db = &owner.workspace.store.connection;
        db.execute_batch("DROP TRIGGER workspace_changes_no_update;")?;
        let origin = protocol::encode_frontiers(owner.workspace.primary().origin().frontiers());
        for (before, reason) in [
            (origin.as_str(), "inconsistent Delta history"),
            (string(&edit, "frontiers")?, "invalid Delta frontiers"),
            ("malformed!", "invalid Delta record"),
        ] {
            assert_eq!(
                db.execute(
                    "UPDATE workspace_changes SET before_frontiers=? WHERE after_frontiers=?",
                    params![before, string(&edit, "frontiers")?],
                )?,
                1
            );
            let error = Workspace::open(&owner.db, &owner.root)
                .err()
                .context("accepted a broken publication chain")?;
            assert!(error.to_string().contains(reason), "{error:#}");
        }
        Ok(())
    }

    #[test]
    fn local_log_has_one_delta_per_operation_even_after_restart() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let input = json!({"op_id":protocol::OperationId::random(), "path":"one","text":"a"});
        let file = instance.request(Method::DocumentOpen, input.clone());
        let second = instance.request(
            Method::AnnotationCreate,
            json!({
                "document_id":file["document_id"],"frontiers":file["frontiers"],
                "start":0,"end":1,"body":"question"
            }),
        );
        for _ in 0..2 {
            assert_eq!(instance.request(Method::DocumentOpen, input.clone()), file);
            let primary = instance.workspace.primary();
            let log = primary.deltas();
            assert_eq!(log.len(), 2);
            assert_eq!(primary.content_positions(), &[0, 1]);
            let operation = require_record(&primary.doc, "operations", string(&input, "op_id")?)?;
            let stored: String = instance.workspace.store.connection.query_row(
                "SELECT metadata FROM thread_deltas WHERE delta_id=?",
                [log[0].id().to_string()],
                |row| row.get(0),
            )?;
            let record: Value = serde_json::from_str(&stored)?;
            assert_eq!(operation["delta"], record);
            assert_eq!(record["delta_id"], file["delta_id"]);
            assert_eq!(record.get("annotation_id"), Some(&Value::Null));
            assert!(record.get("discussion_id").is_none());
            assert!(record.get("metadata").is_none());
            assert!(record.get("frontiers").is_none());
            assert!(record.get("transition").is_none());
            assert_eq!(log[0].id().to_string(), file["delta_id"]);
            assert_eq!(
                protocol::encode_frontiers(log[0].transition().after.frontiers()),
                file["frontiers"]
            );
            assert_eq!(log[1].id().to_string(), second["delta_id"]);
            assert_eq!(
                protocol::encode_frontiers(log[1].transition().after.frontiers()),
                second["frontiers"]
            );
            assert_eq!(log[1].method(), Method::AnnotationCreate);
            assert_eq!(log[0].actor().map(|a| a.id), log[1].actor().map(|a| a.id));
            instance.restart();
        }
        Ok(())
    }

    #[test]
    fn history_and_memory_use_the_published_annotation_link() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let file = owner.create("demo", "text");
        let note = owner.request(
            Method::AnnotationCreate,
            json!({
                "document_id": file["document_id"], "frontiers": file["frontiers"],
                "start": 0, "end": 1, "body": "review",
            }),
        );
        let snapshot = owner.request(Method::ThreadRead, json!({}));
        let history = owner.request(Method::ThreadHistory, snapshot.clone());
        let items = history["items"].as_array().context("missing history")?;
        assert_eq!(items[0].get("annotation_id"), Some(&Value::Null));
        assert_eq!(items[1]["annotation_id"], note["annotation_id"]);
        assert!(items.iter().all(|item| item.get("discussion_id").is_none()));

        owner.restart();
        assert_eq!(
            json!(owner.workspace.primary().deltas()[1].annotation_id()),
            note["annotation_id"]
        );
        assert_eq!(owner.request(Method::ThreadHistory, snapshot), history);
        let result = owner.workspace.memory(
            Method::MemoryRelated,
            &json!({"query":note["annotation_id"]}),
            &semantic::SemanticIndex::default(),
        )?;
        let citation = &result["items"][0]["evidence"][0];
        assert_eq!(citation["delta_id"], note["delta_id"]);
        assert_eq!(citation["discussion_id"], note["annotation_id"]);

        owner.workspace.store.connection.execute_batch(
            "DROP TRIGGER thread_deltas_no_update;
             UPDATE thread_deltas SET metadata=json_remove(
                 json_set(metadata,'$.discussion_id',json_extract(metadata,'$.annotation_id')),
                 '$.annotation_id');",
        )?;
        let error = Workspace::open(&owner.db, &owner.root)
            .err()
            .context("accepted a legacy annotation link")?;
        assert!(
            error.to_string().contains("invalid Delta record"),
            "{error:#}"
        );
        Ok(())
    }

    #[test]
    fn service_deltas_keep_their_links_and_leave_the_content_head_unchanged() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let file = owner.create("demo", "text");
        let note = owner.request(
            Method::AnnotationCreate,
            json!({
                "document_id": file["document_id"], "frontiers": file["frontiers"],
                "start": 0, "end": 1, "body": "review",
            }),
        );
        let task = TaskId::random();
        let run = RunId::random();
        owner.workspace.edit_primary().put_record(
            "assignments",
            &task.to_string(),
            json!({
                "document_id": file["document_id"], "annotation_id": note["annotation_id"],
            }),
        )?;
        owner.workspace.edit_primary().put_record(
            "task_events",
            &protocol::EventId::random().to_string(),
            json!({
                "task_id": task, "run_id": run,
            }),
        )?;

        let check = |thread: &Thread| -> Result<()> {
            let [opened, annotated, assignment, event] = thread.deltas() else {
                bail!("expected four local Deltas")
            };
            assert_eq!(assignment.task_id(), Some(task));
            assert_eq!(assignment.file_id(), opened.file_id());
            assert_eq!(assignment.annotation_id(), annotated.annotation_id());
            assert_eq!(json!(assignment.file_id()), file["document_id"]);
            assert_eq!(json!(assignment.annotation_id()), note["annotation_id"]);
            assert!(assignment.actor().is_some());
            assert_eq!(assignment.run_id(), None);
            assert!(event.actor().is_none());
            assert_eq!(event.task_id(), Some(task));
            assert_eq!(event.run_id(), Some(run));
            assert_eq!(event.file_id(), None);
            assert_eq!(event.annotation_id(), None);
            assert_eq!(thread.content_positions(), &[0, 1]);
            assert_eq!(assignment.transition().before, annotated.transition().after);
            assert_eq!(event.transition().before, assignment.transition().after);
            assert_ne!(event.transition().before, event.transition().after);
            assert_eq!(
                thread.head_frontiers(),
                annotated.transition().after.frontiers()
            );
            assert_eq!(
                &thread.current_frontiers(),
                event.transition().after.frontiers()
            );
            Ok(())
        };
        check(&owner.workspace.primary())?;
        owner.restart();
        check(&owner.workspace.primary())
    }

    #[test]
    fn delta_admission_rolls_back_the_entire_mutation() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let before = instance.workspace.request(Method::ThreadRead, json!({}))?;
        let recent = instance.workspace.request(Method::ThreadList, json!({}))?;
        let input = json!({"op_id":protocol::OperationId::derive("test","test"),"path":"demo","text":"original"});
        let mut wrong = input.clone();
        wrong["thread_id"] = json!("unrelated");
        assert!(
            instance
                .workspace
                .request(Method::DocumentOpen, wrong)
                .is_err()
        );
        instance.workspace.store.connection.execute_batch(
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
        assert!(instance.workspace.primary().documents(None)?.is_empty());
        assert!(instance.workspace.primary().deltas().is_empty());
        assert!(instance.workspace.primary().content_positions().is_empty());
        let count: i64 = instance.workspace.store.connection.query_row(
            "SELECT count(*) FROM thread_publications",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(count, 1);
        instance.restart();
        assert_eq!(
            before,
            instance.workspace.request(Method::ThreadRead, json!({}))?
        );
        assert_eq!(
            instance.workspace.request(Method::ThreadList, json!({}))?,
            recent
        );
        assert_eq!(instance.workspace.cursor()?["sequence"], 0);
        let created = instance.workspace.request(Method::DocumentOpen, input)?;
        assert!(created["delta_id"].is_string());
        assert_eq!(instance.workspace.cursor()?["sequence"], 1);
        assert!(
            instance
                .workspace
                .store
                .connection
                .execute("DELETE FROM thread_deltas", [])
                .is_err()
        );
        assert!(
            instance
                .workspace
                .store
                .connection
                .execute("UPDATE thread_deltas SET position=2", [])
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn reject_noncanonical_operation_keys_and_references() -> Result<()> {
        let id = protocol::OperationId::random().to_string();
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
            json!({"document_id":id, "base_frontiers":file["frontiers"]}),
        );
        let replacement = instance.create("demo.rs", "other");
        let snapshot = instance.workspace.request(Method::ThreadRead, json!({}))?;
        let delayed = json!({"_client":protocol::ClientId::derive("test","editor"),"_external":protocol::OperationId::derive("test","first"),"op_id":protocol::OperationId::derive("test","edit-1"),"document_id":id,
            "sequence":1, "base_frontiers":file["frontiers"], "before_hash":hash(b"a"),"after_hash":hash(b"ab"),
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
            .primary()
            .document(id, Some(string(&item["authored"]["before"], "frontiers")?))?;
        assert!(!before.retired);
        assert_eq!(before.text(), "a");
        assert!(
            instance
                .workspace
                .primary()
                .document(id, Some(string(&item["authored"]["after"], "frontiers")?))?
                .retired
        );
        Ok(())
    }

    #[test]
    fn restore_requires_both_author_checkouts() -> Result<()> {
        let mut owner = TestWorkspace::new();
        owner.create("demo", "first");
        let db = &owner.workspace.store.connection;
        db.execute_batch("DROP TRIGGER thread_deltas_no_update;")?;
        let record: String =
            db.query_row("SELECT metadata FROM thread_deltas", [], |row| row.get(0))?;
        let reject = |damaged: &serde_json::Map<String, Value>| -> Result<()> {
            db.execute(
                "UPDATE thread_deltas SET metadata=?",
                [serde_json::to_string(damaged)?],
            )?;
            let error = Workspace::open(&owner.db, &owner.root)
                .err()
                .with_context(|| format!("restored invalid Delta {damaged:?}"))?;
            assert!(
                error.to_string().contains("invalid Delta record"),
                "{error:#}"
            );
            Ok(())
        };
        for field in ["before", "after"] {
            let mut fields: serde_json::Map<String, Value> = serde_json::from_str(&record)?;
            assert!(
                fields["authored"]
                    .as_object_mut()
                    .context("missing authorship")?
                    .remove(field)
                    .is_some()
            );
            reject(&fields)?;
            fields.get_mut("authored").context("authored")?[field] = Value::Null;
            reject(&fields)?;
            fields.get_mut("authored").context("authored")?[field] = "malformed!".into();
            reject(&fields)?;
        }
        Ok(())
    }

    #[test]
    fn history_and_restore_reject_relabelled_authorship() -> Result<()> {
        let mut owner = TestWorkspace::new();
        owner.create("demo", "first");
        let head = owner.request(Method::ThreadRead, json!({}));
        let db = &owner.workspace.store.connection;
        db.execute_batch("DROP TRIGGER thread_deltas_no_update;")?;
        db.execute(
            "UPDATE thread_deltas SET metadata=json_set(metadata,'$.authored.after.thread_id',?)",
            [ThreadId::random().to_string()],
        )?;
        assert!(
            owner
                .workspace
                .request(Method::ThreadHistory, head)
                .is_err()
        );
        assert!(Workspace::open(&owner.db, &owner.root).is_err());
        Ok(())
    }

    #[test]
    fn restore_rejects_a_base_after_the_authored_result() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let file = owner.create("demo", "first");
        let later = owner.edit(string(&file, "document_id")?, 0..5, "second");
        let db = &owner.workspace.store.connection;
        db.execute_batch("DROP TRIGGER thread_deltas_no_update;")?;
        db.execute(
            "UPDATE thread_deltas SET metadata=json_set(metadata,'$.authored.before.frontiers',?) WHERE position=1",
            [string(&later, "frontiers")?],
        )?;
        let error = Workspace::open(&owner.db, &owner.root)
            .err()
            .context("accepted a base from a later publication")?;
        assert!(error.to_string().contains("Delta frontiers"), "{error}");
        Ok(())
    }

    #[test]
    fn restore_rejects_a_foreign_authored_checkout() -> Result<()> {
        let mut owner = TestWorkspace::new();
        owner.create("demo", "parent");
        let child = owner.request(Method::ThreadFork, json!({}));
        let db = &owner.workspace.store.connection;
        db.execute_batch("DROP TRIGGER thread_deltas_no_update;")?;
        db.execute(
            "UPDATE thread_deltas SET metadata=json_set(metadata,'$.authored.after.frontiers',?)",
            [string(&child, "frontiers")?],
        )?;
        let error = Workspace::open(&owner.db, &owner.root)
            .err()
            .context("accepted child evidence in parent log")?;
        assert!(error.to_string().contains("Delta frontiers"), "{error}");
        Ok(())
    }

    #[test]
    fn document_pins_check_owner_even_when_frontiers_are_local() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let file = owner.create("demo", "parent");
        let mut pin = owner.read(string(&file, "document_id")?).identifier();
        let child = owner.request(Method::ThreadFork, json!({}));
        let branch = owner.workspace.child(string(&child, "thread_id")?)?;
        pin.version.frontiers = branch.current_frontiers();
        assert!(branch.document_at(&pin).is_err());
        pin.version.thread_id = branch.id();
        assert_eq!(branch.document_at(&pin)?.text(), "parent");
        Ok(())
    }

    #[test]
    fn restore_rejects_a_mismatched_delta_id() -> Result<()> {
        let mut instance = TestWorkspace::new();
        instance.create("demo", "first");
        instance.workspace.store.connection.execute_batch(
            "DROP TRIGGER thread_deltas_no_update;
             UPDATE thread_deltas SET metadata=json_set(metadata,'$.delta_id','815b6a67-9450-55f4-b152-99850cdf8f00');")?;
        let error = Workspace::open(&instance.db, &instance.root)
            .err()
            .context("accepted an invalid Delta")?;
        assert!(error.to_string().contains("inconsistent Delta history"));
        Ok(())
    }

    fn fork(owner: &mut Workspace, parent: &Value, operation: &str) -> Result<Value> {
        owner.request(
            Method::ThreadFork,
            json!({"op_id":protocol::OperationId::derive("test",operation),"thread_id":parent["thread_id"],"frontiers":parent["frontiers"]}),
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
        assert_eq!(parent.thread_id().to_string(), primary_id);
        assert_eq!(parent.revision(), 0);
        assert!(selected.deltas().is_empty());
        assert_eq!(child["parent"], root["publication"]);
        assert!(selected.check_thread_scope(&root).is_err());
        assert!(
            owner
                .select(child_id)?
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
        let frontiers = damaged.state_frontiers();
        owner.store.connection.execute(
            "UPDATE thread_heads SET snapshot=?,frontiers=? WHERE thread_id=?",
            params![
                damaged.export(ExportMode::Snapshot)?,
                protocol::encode_frontiers(&frontiers),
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
    fn loaded_and_new_branches_use_the_workspace_actor() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let workspace = &mut owner.workspace;
        let head = workspace.request(Method::ThreadRead, json!({}))?;
        let first = fork(workspace, &head, "first")?;
        let first_id = string(&first, "thread_id")?;
        workspace.child(first_id)?;
        owner.workspace = owner.workspace.with_local_name("Reviewer".into())?;
        let workspace = &mut owner.workspace;
        let second = fork(workspace, &head, "second")?;
        for id in [first_id, string(&second, "thread_id")?] {
            let receipt = workspace.request(
                Method::ThreadFork,
                json!({"op_id":protocol::OperationId::random(),"thread_id":id}),
            )?;
            assert_eq!(receipt["actor"]["name"], "Reviewer");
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
            json!({"thread_id":branch["thread_id"],"op_id":protocol::OperationId::derive("test","same-command"),
            "document_id":file["document_id"],"base_frontiers":branch["frontiers"],"text":text}),
        )
    }

    #[test]
    fn thread_id_and_fork_ancestry_are_independent_checks() -> Result<()> {
        let mut instance = TestWorkspace::new();
        instance.create("file.txt", "base");
        let owner = &mut instance.workspace;
        let root = owner.request(Method::ThreadRead, json!({}))?;
        let child = fork(owner, &root, "child")?;
        let base = string(&root, "frontiers")?;
        assert!(!base.contains(':'));
        let id = string(&child, "thread_id")?;
        let branch = owner.thread(id)?;
        assert_eq!(branch.id().to_string(), id);
        assert!(branch.at_frontiers(&format!("{id}:{base}")).is_err());
        // Loro retains the parent operations, but they predate the child's marker.
        assert!(
            branch
                .doc
                .fork_at(&protocol::decode_frontiers(base)?)
                .is_ok()
        );
        let error = branch
            .at_frontiers(base)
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
        let frontiers = string(&parent, "frontiers")?;
        owner
            .primary()
            .annotations_in(id, &protocol::decode_frontiers(frontiers)?, 0..6)?;
        let branch = owner.thread(child_id)?;
        let original = branch.current_frontiers();
        branch.annotations_in(id, &original, 0..6)?;
        let invalid = json!({"thread_id":child_id,"op_id":protocol::OperationId::random(),
            "document_id":id,"base_frontiers":protocol::encode_frontiers(&original),"edits":[{"start":1,"end":3,"text":"x"}]});
        assert!(owner.request(Method::DocumentEdit, invalid).is_err());
        let branch = owner.thread(child_id)?;
        assert_eq!(branch.current_frontiers(), original);
        assert!(
            owner
                .projections
                .index(ThreadId::parse(child_id, "thread_id")?, &original, key)
                .is_some()
        );
        replace(owner, &child, &file, "updated")?;
        let updated = owner.thread(child_id)?.current_frontiers();
        assert!(
            owner
                .projections
                .index(ThreadId::parse(child_id, "thread_id")?, &updated, key)
                .is_none()
        );
        assert_eq!(
            protocol::encode_frontiers(&owner.primary().current_frontiers()),
            frontiers
        );
        assert!(
            owner
                .projections
                .index(
                    owner.primary().id(),
                    &protocol::decode_frontiers(frontiers)?,
                    key
                )
                .is_some()
        );
        assert_eq!(owner.primary().document(id, None)?.text(), "한글");
        Ok(())
    }

    #[test]
    fn forked_views_inherit_only_the_pinned_prefix_and_survive_restart() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("a.rs", "base");
        let note = instance.request(
            Method::AnnotationCreate,
            json!({"frontiers":file["frontiers"],"document_id":file["document_id"],"start":0,"end":2,"body":"why"}),
        );
        let owner = &mut instance.workspace;
        let pinned = owner.request(Method::ThreadRead, json!({}))?;
        replace(owner, &pinned, &file, "parent")?;
        let root_cursor = owner.cursor()?;
        let left = fork(owner, &pinned, "left")?;
        let right = fork(owner, &pinned, "right")?;
        assert_ne!(left["frontiers"], right["frontiers"]);
        assert_eq!(read(owner, &left, &file)?["text"], "base");
        assert_eq!(left["root_id"], pinned["root_id"]);
        assert_eq!(left["parent"]["version"]["frontiers"], pinned["frontiers"]);
        let left_edit = replace(owner, &left, &file, "left")?;
        let right_edit = replace(owner, &right, &file, "right")?;
        assert_ne!(left_edit["delta_id"], right_edit["delta_id"]);
        let tip = owner.request(Method::ThreadRead, json!({"thread_id":left["thread_id"]}))?;
        let leaf = fork(owner, &tip, "left")?;
        replace(owner, &leaf, &file, "leaf")?;
        let reply = owner.request(
            Method::AnnotationReply,
            json!({"thread_id":left["thread_id"],"annotation_id":note["annotation_id"],"op_id":protocol::OperationId::derive("test","late"),"body":"later"}),
        )?;
        assert_eq!(reply["replies"].as_array().context("replies")?.len(), 1);
        let left_renamed = owner.request(
            Method::DocumentRename,
            json!({"thread_id":left["thread_id"],"document_id":file["document_id"],
            "observed_frontiers":reply["frontiers"],"op_id":protocol::OperationId::derive("test","rename"),"path":"b.rs"}),
        )?;
        assert_eq!(left_renamed["path"], "b.rs");
        assert_eq!(owner.cursor()?, root_cursor);
        instance.restart();
        let owner = &mut instance.workspace;
        assert_eq!(root_cursor, owner.cursor()?);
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
        for pair in items.windows(2) {
            let after = &pair[0]["transition"]["after"];
            let before = &pair[1]["transition"]["before"];
            if after["version"]["thread_id"] == before["version"]["thread_id"] {
                assert_eq!(before, after);
            } else {
                assert_eq!(before["version"]["revision"], 0);
                assert_ne!(before["uuid"], after["uuid"]);
            }
        }
        assert_eq!(
            items[2]["transition"]["after"]["version"]["thread_id"],
            left["thread_id"]
        );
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
            "op_id":protocol::OperationId::derive("test", "later-edit"),"base_frontiers":checkpoint["frontiers"],"text":"later"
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
    fn first_publication_inherits_across_empty_threads_and_page_boundaries() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("demo", "base");
        let root = instance.request(Method::ThreadRead, json!({}));
        let middle = fork(&mut instance.workspace, &root, "middle")?;
        let leaf = fork(&mut instance.workspace, &middle, "leaf")?;
        assert_eq!(leaf["parent"]["version"]["revision"], 0);
        replace(&mut instance.workspace, &middle, &file, "later")?;
        instance.create("later", "unrelated");
        let edit = replace(&mut instance.workspace, &leaf, &file, "leaf")?;
        let thread_id = string(&leaf, "thread_id")?;
        for _ in 0..2 {
            let owner = &mut instance.workspace;
            let thread = owner.child(thread_id)?;
            let [delta] = thread.deltas() else {
                bail!("expected one local Delta")
            };
            assert_eq!(delta.transition().after.thread_id(), thread.id());
            assert_eq!(json!(delta.transition().before), leaf["origin"]);
            assert_eq!(&delta.transition().before, thread.origin());
            assert_eq!(
                protocol::encode_frontiers(delta.transition().after.frontiers()),
                edit["frontiers"]
            );
            let mut cursor = owner.request(Method::ThreadRead, json!({"thread_id":thread_id}))?;
            cursor["limit"] = json!(1);
            let first = owner.request(Method::ThreadHistory, cursor.clone())?;
            let inherited = &first["items"][0];
            assert_eq!(
                inherited["transition"]["after"]["version"]["thread_id"],
                root["thread_id"]
            );
            assert_eq!(inherited["transition"]["after"], root["publication"]);
            cursor["after"] = first["next"].clone();
            let last = owner.request(Method::ThreadHistory, cursor)?;
            let local = &last["items"][0];
            assert_eq!(
                local["transition"]["after"]["version"]["thread_id"],
                thread_id
            );
            assert_eq!(local["delta_id"], edit["delta_id"]);
            assert_eq!(local["transition"]["before"], leaf["origin"]);
            assert_eq!(
                local["transition"]["before"]["version"]["frontiers"],
                leaf["frontiers"]
            );
            assert_eq!(last["done"], true);
            instance.restart();
        }
        Ok(())
    }

    #[test]
    fn integration_continues_the_destination_publication_chain() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("demo", "base");
        let root = instance.request(Method::ThreadRead, json!({}));
        let child = fork(&mut instance.workspace, &root, "child")?;
        replace(&mut instance.workspace, &child, &file, "incoming")?;
        let target = instance.create("other", "target");
        let owner = &mut instance.workspace;
        let candidate = owner.integrate_threads(
            Method::IntegrationPrepare,
            &json!({
                "thread_id":root["thread_id"],"source_thread_id":child["thread_id"],
                "file_id":file["document_id"]
            }),
        )?;
        let mut input =
            json!({"thread_id":root["thread_id"],"candidate_id":candidate["candidate_id"]});
        let proof = owner.integrate_threads(Method::IntegrationVerify, &input)?;
        input["op_id"] = json!(protocol::OperationId::random());
        input["verification_id"] = proof["verification_id"].clone();
        let receipt = owner.integrate_threads(Method::IntegrationCommit, &input)?;
        assert_eq!(
            owner.integrate_threads(Method::IntegrationCommit, &input)?,
            receipt
        );
        instance.restart();
        let thread = instance.workspace.primary();
        let delta = thread.deltas().last().context("missing integration")?;
        assert_eq!(json!(delta.id()), receipt["delta_id"]);
        assert_eq!(delta.transition().after.thread_id(), thread.id());
        assert_eq!(
            protocol::encode_frontiers(delta.transition().before.frontiers()),
            target["frontiers"]
        );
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
            json!({"thread_id":branch["thread_id"],"op_id":protocol::OperationId::derive("test","edit-1"),"_client":protocol::ClientId::derive("test","editor"),"_external":protocol::OperationId::derive("test","one"),
            "base_frontiers":branch["frontiers"],"sequence":1,"document_id":file["document_id"],"before_hash":hash(b"ab"),
            "after_hash":hash(format!("a{text}b").as_bytes()),"edits":[{"start":1,"end":1,"text":text}]})
        };
        let first_a = owner.request(Method::DocumentEditLocal, first(&a, "A"))?;
        let other = owner.request(Method::DocumentEditLocal, first(&b, "B"))?;
        let next = json!({"thread_id":a["thread_id"],"op_id":protocol::OperationId::derive("test","edit-2"),"_client":protocol::ClientId::derive("test","editor"),"_external":protocol::OperationId::derive("test","two"),"previous_op":protocol::OperationId::derive("test","one"),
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
            owner.request(Method::ThreadHistory, history)?["items"][2]["authored"]["before"]["frontiers"],
            first_a["authored_frontiers"]
        );
        let events = owner.request(
            Method::WorkspaceChanges,
            json!({"thread_id":a["thread_id"],"after":0,"stream_id":cursor["stream_id"]}),
        )?;
        assert_eq!(events["sequence"], 2);
        assert_eq!(
            events["events"][0]["client_instance_id"],
            protocol::ClientId::derive("test", "editor").to_string()
        );
        assert_eq!(
            events["events"][1]["op_id"],
            protocol::OperationId::derive("test", "two").to_string()
        );
        assert!(
            owner
                .request(
                    Method::WorkspaceChanges,
                    json!({"thread_id":b["thread_id"],"after":0,"stream_id":cursor["stream_id"]})
                )
                .is_err()
        );
        owner.request(Method::DocumentUndo,json!({"thread_id":a["thread_id"],"op_id":protocol::OperationId::derive("test","undo"),"document_id":file["document_id"],"_client":protocol::ClientId::derive("test","editor"),"_external":protocol::OperationId::derive("test","undo")}))?;
        assert_eq!(read(owner, &a, &file)?["text"], "aAb");
        assert_eq!(read(owner, &b, &file)?["text"], "aBb");
        instance.restart();
        let owner = &mut instance.workspace;
        assert_eq!(owner.request(Method::DocumentEditLocal, next)?, second);
        assert_eq!(read(owner, &base, &file)?["text"], "ab");
        assert_eq!(owner.cursor()?["sequence"], 1);
        assert_eq!(owner.request(Method::WorkspaceSubscribe, a)?["sequence"], 3);
        Ok(())
    }

    #[test]
    fn failed_forks_do_not_publish_a_partial_head_or_consume_a_receipt() -> Result<()> {
        let mut instance = TestWorkspace::new();
        instance.create("a", "abc");
        let owner = &mut instance.workspace;
        let root = owner.request(Method::ThreadRead, json!({}))?;
        owner.store.connection.execute_batch(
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
            .store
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
            json!({"op_id":protocol::OperationId::derive("test","first"),"path":"a","text":"hello"}),
        )?;
        assert!(fork(owner, &empty, "first").is_err());
        let child = fork(owner, &empty, "fork")?;
        assert!(
            owner
                .request(
                    Method::DocumentOpen,
                    json!({"op_id":protocol::OperationId::derive("test","fork"),"path":"b","text":"no"})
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
                    json!({"thread_id":child["thread_id"],"op_id":protocol::OperationId::derive("test","open"),"path":"a"})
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
            .store
            .connection
            .execute_batch("DROP TRIGGER thread_forks_no_update")?;
        workspace.store.connection.execute(
            "UPDATE thread_forks SET parent_id=thread_id, parent_publication_id=(SELECT publication_id FROM thread_publications p WHERE p.thread_id=thread_forks.thread_id AND p.revision=0) WHERE thread_id=?",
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
        let connection = &instance.workspace.store.connection;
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
        assert_eq!(head["frontiers"], local["frontiers"]);
        assert_ne!(head["frontiers"], fork["frontiers"]);
        assert_eq!(head["inherited_through"], 1);
        assert_eq!(head["through"], 2);

        let ancestry = instance.request(Method::ThreadAncestry, json!({"thread_id":id}));
        let edge = &ancestry["items"][0];
        assert_eq!(edge["thread_id"], id);
        assert_eq!(edge["origin"], fork["origin"]);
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
        assert_eq!(parent["parent"], root["publication"]);
        assert_eq!(empty["parent"]["version"]["frontiers"], third["frontiers"]);
        assert_eq!(leaf["parent"]["version"]["revision"], 0);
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
        let connection = &instance.workspace.store.connection;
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
        let restored = instance.workspace.child(string(&leaf, "thread_id")?)?;
        assert_eq!(json!(restored.parent()), empty["origin"]);
        assert_eq!(restored.deltas().len(), 1);
        assert_eq!(restored.deltas()[0].id().to_string(), fourth["delta_id"]);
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
                "base_frontiers":parent["frontiers"],"text":"fork"
            }),
        );
        let child = instance.request(Method::ThreadFork, scope.clone());
        instance.request(
            Method::DocumentReplace,
            json!({
                "thread_id":parent["thread_id"],"document_id":file["document_id"],
                "base_frontiers":edit["frontiers"],"text":"later"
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
                {"thread_id":child["thread_id"],"origin":child["origin"],
                 "parent":history["items"][1]["transition"]["after"],"inherited_through":2},
                {"thread_id":parent["thread_id"],"origin":parent["origin"],
                 "parent":root["publication"],"inherited_through":1}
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
        let fork = json!({"op_id":protocol::OperationId::derive("test","head-fork")});
        let root = instance.request(Method::ThreadRead, json!({}));
        let child = instance.request(Method::ThreadFork, fork.clone());
        assert_eq!(child["parent"]["version"]["frontiers"], root["frontiers"]);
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
        assert_eq!(refreshed["items"][0]["frontiers"], file["frontiers"]);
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
                    json!({"thread_id":protocol::ThreadId::derive("test","absent")})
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
        frontiers: &Frontiers,
        id: &str,
    ) -> Result<Vec<AnnotationSpan>> {
        let result = workspace.request(
            Method::AnnotationList,
            json!({"frontiers":protocol::encode_frontiers(frontiers)}),
        )?;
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
        frontiers: &Frontiers,
        id: &str,
        ranges: &[Range<usize>],
    ) -> Result<()> {
        let all = exhaustive(workspace, frontiers, id)?;
        let text = workspace
            .primary()
            .document(id, Some(&protocol::encode_frontiers(frontiers)))?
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
            let actual = workspace
                .primary()
                .annotations_in(id, frontiers, start..end)?;
            assert_eq!(
                actual, expected,
                "{id} {frontiers:?} {start}..{end} {text:?}"
            );
            let mut page = workspace.request(
                Method::ContextSelection,
                json!({"frontiers":protocol::encode_frontiers(frontiers),"document_id":id,"start":start,"end":end}),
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
            assert_eq!(matches, expected_matches, "{frontiers:?} {start}..{end}");
        }
        Ok(())
    }

    fn annotate(instance: &mut TestWorkspace, id: &str, range: Range<usize>) -> Result<String> {
        let note = instance.request(
            Method::AnnotationCreate,
            json!({"document_id":id,
            "frontiers":protocol::encode_frontiers(&instance.workspace.primary.current_frontiers()),"start":range.start,"end":range.end,"body":"reason"}),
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
        let before = instance.workspace.primary.current_frontiers();
        instance.request(
            Method::DocumentRename,
            json!({"document_id":id, "path":renamed}),
        );
        let second = instance.create(original, "code");
        instance.restart();
        let after = instance.workspace.primary.current_frontiers();
        assert_eq!(
            instance
                .workspace
                .primary()
                .document(id, Some(&protocol::encode_frontiers(&before)))?
                .path,
            original
        );
        assert_eq!(instance.read(id).path, renamed);
        for frontiers in [&before, &after] {
            let spans = instance
                .workspace
                .primary()
                .annotations_in(id, frontiers, 0..4)?;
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
                .primary()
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
                        let note = instance.workspace.primary().annotation(thread, None)?;
                        let Range { start, end } = history.range(&instance.read(id).text());
                        instance.request(
                            Method::AnnotationRebind,
                            json!({"document_id":id,"annotation_id":thread,"frontiers":note["frontiers"],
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
                        let undone = instance.workspace.primary.current_frontiers();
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
                let frontiers = instance.workspace.primary.current_frontiers();
                for document in ids {
                    let text = instance.read(document).text();
                    let end = text.len();
                    let caret = history.range(&text).start;
                    let ranges = [0..end, end..end, caret..caret, history.range(&text)];
                    check(&mut instance.workspace, &frontiers, document, &ranges)?;
                    if step % 12 == 0 {
                        retained.push((document, frontiers.clone(), ranges));
                    }
                }
            }
            instance.restart();
            for (id, frontiers, ranges) in retained {
                check(&mut instance.workspace, &frontiers, id, &ranges)?;
            }
        }
        Ok(())
    }
}
