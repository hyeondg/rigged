use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use loro::{CommitOptions, ExportMode, LoroDoc};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};

use super::{
    Workspace, WorkspaceSnapshot, check_identifier, checked, hash, insert_record, integer, now, optional_string,
    read_map, require_record, string, uuid, version_frontiers, version_of,
};

pub(super) struct Branch {
    pub(super) id: String,
    pub(super) parent: Value,
    initial: String,
}

impl Workspace {
    pub(super) fn scope(&self) -> &str {
        self.branch.as_ref().map_or(&self.workspace_id, |branch| &branch.id)
    }

    pub(super) fn thread_id(&self) -> String {
        self.branch.as_ref().map_or_else(|| self.default_thread_id(), |branch| branch.id.clone())
    }

    pub(super) fn root_id(&self) -> String {
        format!("root:{}", hash(self.workspace_id.as_bytes()))
    }

    pub(super) fn stream_id(&self) -> String {
        self.branch.as_ref().map_or_else(|| self.replica_id(), |branch| format!("{}:{}", self.replica_id, branch.id))
    }

    pub(crate) fn is_child_request(&self, input: &Value) -> Result<bool> {
        if input.get("thread_id").is_none() {
            return Ok(false);
        }
        let id = string(input, "thread_id")?;
        check_identifier(id, "thread_id")?;
        Ok(self.branch.is_none() && id != self.default_thread_id())
    }

    pub(crate) fn scoped_thread(&mut self, id: &str) -> Result<&mut Self> {
        check_identifier(id, "thread_id")?;
        if id == self.default_thread_id() { Ok(self) } else { self.branch_mut(id) }
    }

    pub(crate) fn branch_mut(&mut self, id: &str) -> Result<&mut Self> {
        if !self.branches.contains_key(id) {
            let child = self.load_branch(id)?;
            self.branches.insert(id.to_owned(), child);
        }
        self.branches.get_mut(id).context("thread_mismatch: unavailable child")
    }

    fn load_branch(&self, id: &str) -> Result<Self> {
        let (parent, base, initial, head, snapshot): (String, String, String, String, Vec<u8>) = self
            .connection
            .query_row(
                "SELECT parent_id,parent_version,initial_version,version,snapshot
             FROM thread_forks JOIN thread_heads USING(thread_id) WHERE thread_id=? AND workspace_id=?",
                params![id, self.workspace_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .optional()?
            .context("thread_mismatch: unknown Thread")?;
        let doc = LoroDoc::new();
        doc.import(&snapshot)?;
        let parent = json!({"thread_id":parent,"version":base});
        let marker = require_record(&doc, "identity", id)?;
        ensure!(
            marker["parent"] == parent && marker["thread_id"] == id && version_of(id, &doc) == head,
            "storage: inconsistent child checkpoint"
        );
        let connection = Connection::open(self.connection.path().context("storage: missing database path")?)?;
        connection.busy_timeout(Duration::from_secs(3))?;
        connection.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;")?;
        let mut child = Self {
            memory: super::memory::Cache::default(),
            branch: Some(Branch { id: id.to_owned(), parent, initial }),
            branches: BTreeMap::new(),
            connection,
            root: self.root.clone(),
            workspace_id: self.workspace_id.clone(),
            replica_id: self.replica_id(),
            doc,
            snapshot: WorkspaceSnapshot::default(),
            thread_indexes: BTreeMap::new(),
            undo: BTreeMap::new(),
            ledgers: BTreeMap::new(),
        };
        child.check_lineage(&child.doc)?;
        child.snapshot = child.validate_project_at(&child.doc, &child.workspace_id, |_| true)?;
        Ok(child)
    }

    pub(super) fn with_branch(&mut self, method: &str, input: Value) -> Result<Value> {
        let child = self.branch_mut(string(&input, "thread_id")?)?;
        child.branch_request(method, input, None)
    }

    pub(crate) fn branch_request(&mut self, method: &str, mut input: Value, author: Option<&str>) -> Result<Value> {
        ensure!(self.branch.is_some(), "thread_mismatch: explicit child required");
        ensure!(
            method.starts_with("document.")
                || method.starts_with("thread.")
                || matches!(
                    method,
                    "worktree.list"
                        | "workspace.status"
                        | "workspace.subscribe"
                        | "workspace.changes"
                        | "workspace.page"
                        | "workspace.export"
                        | "workspace.import"
                        | "annotation.create"
                        | "annotation.list"
                        | "annotation.read"
                        | "annotation.resolve"
                        | "annotation.reply"
                        | "annotation.rebind"
                        | "annotation.set_status"
                ),
            "permission_denied: this operation is unavailable in child Threads"
        );
        if method == "document.open" {
            string(&input, "text")?;
        }
        if method == "annotation.create" {
            input.as_object_mut().context("invalid_params: object required")?.remove("semantic");
        }
        self.request_with_receipt(method, input, author, Some(self.local_actor()), None, |_| Ok(()))
    }

    pub(super) fn qualify_mutation(&self, input: &mut Value) -> Result<()> {
        let operation = string(input, "op_id")?;
        check_identifier(operation, "op_id")?;
        if self.branch.is_none() {
            ensure!(!operation.starts_with("branch/thread-"), "invalid_params: reserved operation namespace");
            if let Some(client) = input["_client"].as_str() {
                ensure!(!client.starts_with("branch/thread-"), "invalid_params: reserved client namespace");
            }
        }
        if let Some(branch) = &self.branch {
            input["op_id"] = format!("branch/{}/{}", branch.id, hash(operation.as_bytes())).into();
            if let Some(client) = input["_client"].as_str() {
                input["_client"] = format!("branch/{}/{client}", branch.id).into();
            }
        }
        Ok(())
    }

    pub(super) fn check_packet_scope(&self, packet: &Value, workspace: &str) -> Result<()> {
        if let Some(branch) = &self.branch {
            ensure!(
                workspace == self.workspace_id && packet["thread_id"] == branch.id,
                "thread_mismatch: foreign branch packet"
            );
        } else {
            ensure!(packet.get("thread_id").is_none(), "thread_mismatch: child packet on default Thread");
        }
        Ok(())
    }

    pub(super) fn check_lineage(&self, document: &LoroDoc) -> Result<()> {
        // Check the native markers as well as the envelope. Relabelling a sibling
        // packet must never make its unrestricted text eligible for import.
        let identities = read_map(document, "identity")?;
        if let Some(branch) = &self.branch {
            ensure!(identities == read_map(&self.doc, "identity")?, "thread_mismatch: different fork ancestry");
            let initial = version_frontiers(&branch.id, &branch.initial)?;
            ensure!(
                matches!(
                    document.cmp_frontiers(&initial, &document.state_frontiers()),
                    Ok(Some(std::cmp::Ordering::Equal | std::cmp::Ordering::Less))
                ),
                "thread_mismatch: missing child checkpoint"
            );
        } else {
            ensure!(
                identities.len() == 1 && identities.contains_key("workspace"),
                "thread_mismatch: unexpected branch ancestry"
            );
        }
        Ok(())
    }

    pub(super) fn history_bound(&self, base: &str) -> Result<i64> {
        // A detached edit can lack its operation metadata. Use only published
        // checkpoints so the inherited prefix always includes its provenance.
        let retained = base == self.version()
            || self.branch.as_ref().is_some_and(|b| b.initial == base)
            || self.connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM workspace_changes WHERE branch_id IS ? AND (after_version=? OR before_version=?))",
                params![self.branch.as_ref().map(|b| &b.id), base,base],
                |row| row.get::<_, bool>(0),
            )?;
        ensure!(retained, "unavailable_history: expected an admitted Thread version");
        // One integration can account for several imported Deltas. Select a
        // prefix by the owner's published checkpoint, never by wall-clock time.
        let parent = self.thread_id();
        let inherited: i64 = self.connection.query_row(
            "SELECT coalesce(max(e.sequence),0) FROM thread_history_entries e
             JOIN thread_deltas d USING(delta_id) JOIN workspace_changes c ON c.sequence=d.change_sequence
             WHERE e.thread_id=? AND (d.thread_id<>? OR c.sequence<=coalesce(
                (SELECT max(sequence) FROM workspace_changes WHERE branch_id IS ? AND after_version=?),0))",
            params![parent, parent, self.branch.as_ref().map(|b| &b.id), base],
            |row| row.get(0),
        )?;
        Ok(inherited)
    }

    pub(super) fn fork_thread(&mut self, input: &Value) -> Result<Value> {
        let mut qualified = input.clone();
        self.qualify_mutation(&mut qualified)?;
        let operation = string(&qualified, "op_id")?;
        let used: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_receipts WHERE op_id=?)",
            [operation],
            |row| row.get(0),
        )?;
        ensure!(
            !used && super::read_record(&self.doc, "operations", operation)?.is_none(),
            "idempotency_conflict: operation already used for a mutation"
        );
        let parent = self.thread_id();
        let base = string(input, "version")?;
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
            ensure!(previous == fingerprint, "idempotency_conflict: fork parameters changed");
            return Ok(serde_json::from_str(&receipt)?);
        }
        let fork = self.stage_fork(base, self.local_actor())?;
        let tx = self.connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        fork.persist(&tx, operation, &fingerprint)?;
        tx.commit()?;
        Ok(fork.receipt)
    }

    pub(crate) fn stage_fork(&self, base: &str, actor: super::Actor) -> Result<StagedFork> {
        let parent = self.thread_id();
        let frontier = version_frontiers(self.scope(), base)?;
        let inherited = self.history_bound(base)?;
        let child = self.doc.fork_at(&frontier).context("unavailable_history: invalid fork point")?;
        self.check_lineage(&child)?;
        let id = format!("thread-{}", uuid());
        let link = json!({"thread_id":parent,"version":base});
        let marker = json!({"thread_id":id,"parent":link,"actor":actor});
        insert_record(&child, "identity", &id, &marker)?;
        child.commit_with(CommitOptions::new().origin("rigged/fork"));
        let initial = version_of(&id, &child);
        let snapshot = child.export(ExportMode::Snapshot)?;
        let receipt = checked(json!({"thread_id":id,"parent":link,"workspace_id":self.workspace_id,
            "root_id":self.root_id(),"version":initial,"actor":marker["actor"]}))?;
        Ok(StagedFork { receipt, inherited, snapshot })
    }

    pub(super) fn thread_children(&self, input: &Value) -> Result<Value> {
        let parent = self.thread_id();
        let after = page_index(input, "after")?;
        let head: i64 = self.connection.query_row(
            "SELECT coalesce(max(ordinal),0) FROM thread_forks WHERE parent_id=?",
            [&parent],
            |row| row.get(0),
        )?;
        let through = if input.get("through").is_some() { page_index(input, "through")? } else { head };
        ensure!(after <= through && through <= head, "resnapshot: invalid children cursor");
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
        checked(json!({"thread_id":parent,"through":through,"next":next,"done":done,"items":children}))
    }

    pub(super) fn worktree_list(&self, input: &Value) -> Result<Value> {
        let root = self.root_id();
        if let Some(requested) = input.get("root_id") {
            ensure!(requested == &root, "root_mismatch: unknown root");
        }
        let offset = page_index(input, "offset")? as usize;
        let version = optional_string(input, "version")?;
        ensure!(offset == 0 || version.is_some(), "invalid_params: pin the Worktree version before paging");
        let doc = self.observed_version(version)?;
        let ids = read_map(&doc, "documents")?;
        ensure!(offset <= ids.len(), "invalid_params: invalid Worktree offset");
        let mut files = Vec::new();
        for id in ids.keys().skip(offset).take(page_size(input)? as usize) {
            let view = self.projected(&doc, id)?;
            files.push(json!({"file_id":id,"path":view.path,"path_candidates":view.path_candidates,
                 "content_hash":view.content_hash,"byte_length":view.text.len_bytes(),"retired":view.retired}));
        }
        let next = offset + files.len();
        checked(json!({"workspace_id":self.workspace_id,"root_id":root,"thread_id":self.thread_id(),
            "version":version_of(self.scope(),&doc),"files":files,"next":next,"done":next==ids.len()}))
    }

    pub(super) fn branch_cursor(&self, branch: &Branch) -> Result<Value> {
        let sequence: i64 = self.connection.query_row(
            "SELECT coalesce(max(sequence),0) FROM thread_updates WHERE thread_id=?",
            [&branch.id],
            |row| row.get(0),
        )?;
        Ok(json!({"thread_id":branch.id,"workspace_id":self.workspace_id,"stream_id":self.stream_id(),
            "sequence":sequence,"version":self.version()}))
    }

    pub(super) fn branch_changes(&self, branch: &Branch, after: i64, mut head: Value) -> Result<Value> {
        let mut sql=self.connection.prepare(
            "SELECT u.sequence,c.method,c.after_version,s.client,coalesce(s.external_id,c.op_id),s.document_id,s.annotation_id
             FROM thread_updates u JOIN workspace_changes c USING(op_id) LEFT JOIN shared_operations s USING(op_id)
             WHERE u.thread_id=? AND u.sequence>? ORDER BY u.sequence LIMIT 64")?;
        let prefix = format!("branch/{}/", branch.id);
        let events=sql.query_map(params![branch.id,after],|row|{
            let client:Option<String>=row.get(3)?;
            Ok(json!({"sequence":row.get::<_,i64>(0)?,"method":row.get::<_,String>(1)?,
                "version":row.get::<_,String>(2)?,"client_instance_id":client.as_deref().and_then(|s|s.strip_prefix(&prefix)),
                "op_id":row.get::<_,String>(4)?,"document_id":row.get::<_,Option<String>>(5)?,
                "annotation_id":row.get::<_,Option<String>>(6)?}))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        head["events"] = events.into();
        checked(head)
    }
}

fn page_index(input: &Value, field: &str) -> Result<i64> {
    if input.get(field).is_none() {
        return Ok(0);
    }
    Ok(i64::try_from(integer(input, field)?)?)
}

fn page_size(input: &Value) -> Result<i64> {
    if input.get("limit").is_none() {
        return Ok(64);
    }
    Ok(page_index(input, "limit")?.clamp(1, 64))
}

pub(crate) struct StagedFork {
    pub receipt: Value,
    inherited: i64,
    snapshot: Vec<u8>,
}

impl StagedFork {
    pub(crate) fn persist(&self, tx: &Transaction<'_>, operation: &str, fingerprint: &str) -> Result<()> {
        let id = string(&self.receipt, "thread_id")?;
        let parent = string(&self.receipt["parent"], "thread_id")?;
        let base = string(&self.receipt["parent"], "version")?;
        let initial = string(&self.receipt, "version")?;
        let workspace = string(&self.receipt, "workspace_id")?;
        tx.execute(
            "INSERT INTO thread_forks(thread_id,workspace_id,parent_id,parent_version,initial_version,op_id,fingerprint,receipt)
             VALUES(?,?,?,?,?,?,?,?)",
            params![id,workspace,parent,base,initial,operation,fingerprint,serde_json::to_string(&self.receipt)?])?;
        tx.execute("INSERT INTO thread_heads VALUES(?,?,?)", params![id, initial, self.snapshot])?;
        tx.execute("INSERT INTO workspace_views VALUES(?,?)", params![initial, now()])?;
        tx.execute(
            "INSERT INTO thread_history_entries SELECT ?,sequence,delta_id FROM thread_history_entries
            WHERE thread_id=? AND sequence<=? ORDER BY sequence",
            params![id, parent, self.inherited],
        )?;
        Ok(())
    }
}
