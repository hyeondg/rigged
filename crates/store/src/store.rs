//! Local durable storage. The caller must hold the database's external owner
//! lock before `open`, including startup reconciliation. No method performs
//! agent calls or applies file/editor changes.

mod archive;
pub use archive::Archive;
mod fork;
pub use fork::StagedFork;
pub mod github;
pub mod schedule;
pub mod task;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
use protocol::{
    BufferLease, CaptureParams, DocumentId, Event, FileFormat, MAX_BUFFER_BYTES, MAX_FRAME_BYTES,
    ProjectPath, Proposal, Run, Session, SessionId, Snapshot, SnapshotId, SnapshotSource,
    StartParams, Version,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

// Persist only values that can subsequently be returned over the JSONL channel.
// Leave room for the response envelope, request ID, and a later apply token.
const MAX_STORED_RESULT_BYTES: usize = MAX_FRAME_BYTES - 1024;

pub struct Store {
    connection: Connection,
    root: PathBuf,
}

/// Canonical LF text at a retained workspace or fork version.
pub struct WorkspaceCapture {
    pub path: ProjectPath,
    pub text: String,
    pub document_id: DocumentId,
    pub version: Version,
}

impl WorkspaceCapture {
    fn into_snapshot(self, session: SessionId) -> Result<Snapshot> {
        Snapshot::from_blob(
            Uuid::new_v4().into(),
            session,
            self.path,
            self.text,
            SnapshotSource::Workspace {
                document_id: self.document_id,
                version: self.version,
            },
        )
    }
}

impl Store {
    /// Opens a database bound to one canonical project root and reconciles
    /// unfinished work. Requires the service's external owner lock.
    pub fn open(db: &Path, root: &Path) -> Result<Self> {
        let mut store = Self::migrate(db, root)?;
        store.reconcile_startup()?;
        Ok(store)
    }

    /// Open an already enrolled workspace under the caller's exclusive automation lock.
    pub fn open_automation(db: &Path, root: &Path, workspace: &str, replica: &str) -> Result<Self> {
        let connection =
            Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        connection.busy_timeout(Duration::from_secs(3))?;
        connection.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA recursive_triggers=ON; PRAGMA synchronous=FULL;",
        )?;
        let matches: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_state WHERE workspace_id=?1
             AND (SELECT value FROM workspace_meta WHERE key='replica_id')=?2
             AND (SELECT value FROM metadata WHERE key='project_root')=?3)",
            params![workspace, replica, path_text(root)?],
            |row| row.get(0),
        )?;
        ensure!(
            matches,
            "workspace_mismatch: provider and automation database disagree"
        );
        let mut store = Self {
            connection,
            root: root.to_owned(),
        };
        store.reconcile_startup()?;
        Ok(store)
    }

    /// Initialize shared storage without taking ownership of any agent jobs.
    pub fn initialize_workspace(db: &Path, root: &Path) -> Result<()> {
        Self::migrate(db, root).map(drop)
    }

    /// Open workspace and access-control storage without starting recovery of legacy jobs.
    pub fn open_workspace(db: &Path, root: &Path) -> Result<Self> {
        Self::migrate(db, root)
    }

    fn migrate(db: &Path, root: &Path) -> Result<Self> {
        if !db.is_absolute() {
            bail!("invalid_params: database path must be absolute");
        }
        let root = fs::canonicalize(root).context("invalid_params: project root is unavailable")?;
        if !root.is_dir() {
            bail!("invalid_params: project root must be a directory");
        }
        let root_text = path_text(&root)?;
        if let Some(parent) = db.parent() {
            fs::create_dir_all(parent).context("storage: could not create database directory")?;
        }
        let mut connection = Connection::open(db).context("storage: could not open database")?;
        connection.busy_timeout(Duration::from_secs(3))?;
        // Reject incompatible workspaces before migrations make the database
        // unreadable by the binary that created it.
        let has_workspace: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='workspace_meta')",
            [],
            |row| row.get(0),
        )?;
        if has_workspace {
            let schema: String = connection.query_row(
                "SELECT value FROM workspace_meta WHERE key='schema_version'",
                [],
                |row| row.get(0),
            )?;
            ensure!(
                matches!(schema.as_str(), "5" | protocol::WORKSPACE_SCHEMA),
                "unsupported_format: incompatible workspace schema {schema}. Retain the original database and open a new one"
            );
        }
        connection.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA recursive_triggers=ON; \
             PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;",
        )?;
        let version: i64 = connection.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        match version {
            0 => {
                let existing: i64 = connection.query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
                    [],
                    |r| r.get(0),
                )?;
                if existing != 0 {
                    bail!("storage: refusing to initialize an unrecognized existing database");
                }
                connection.execute_batch(include_str!("../../../migrations/001_initial.sql"))?;
            }
            1..=7 => {}
            other => bail!("storage: unsupported database schema version {other}"),
        }
        {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let saved: Option<String> = tx
                .query_row(
                    "SELECT value FROM metadata WHERE key='project_root'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            match saved {
                Some(saved) if saved != root_text => {
                    bail!("root_mismatch: database belongs to {saved}, not {root_text}");
                }
                Some(_) => {}
                None => {
                    tx.execute(
                        "INSERT INTO metadata(key,value) VALUES ('project_root',?)",
                        [&root_text],
                    )?;
                }
            }
            tx.commit()?;
        }
        if version < 2 {
            connection.execute_batch(include_str!("../../../migrations/006_acp_agents.sql"))?;
        }
        if version < 3 {
            connection.execute_batch(include_str!("../../../migrations/009_native.sql"))?;
        }
        if version < 4 {
            connection.execute_batch(include_str!("../../../migrations/010_integration.sql"))?;
        }
        if version < 5 {
            connection.execute_batch(include_str!("../../../migrations/011_coordination.sql"))?;
        }
        if version < 6 {
            connection
                .execute_batch(include_str!("../../../migrations/012_responsibilities.sql"))?;
        }
        connection.execute_batch(include_str!("../../../migrations/005_github.sql"))?;
        connection.execute_batch(include_str!("../../../migrations/013_snapshot_sources.sql"))?;
        if version < 7 {
            connection.execute_batch(include_str!("../../../migrations/015_task_runs.sql"))?;
        }
        connection.execute_batch(include_str!("../../../migrations/016_acp_prompts.sql"))?;
        Ok(Self { connection, root })
    }

    pub fn create_session(&mut self, title: &str) -> Result<Session> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = Self::create_session_in(&tx, &self.root, title)?;
        tx.commit()?;
        Ok(result)
    }

    fn create_session_in(tx: &Transaction<'_>, root: &Path, title: &str) -> Result<Session> {
        let title = if title.trim().is_empty() {
            "New session"
        } else {
            title.trim()
        };
        validate_text(title, 512, "session title")?;
        let session = Session {
            id: Uuid::new_v4().into(),
            title: title.to_owned(),
            root: path_text(root)?,
            created_at: now(),
        };
        tx.execute(
            "INSERT INTO sessions VALUES (?,?,?,?)",
            params![
                session.id.to_string(),
                session.title,
                session.root,
                session.created_at
            ],
        )?;
        append_event(
            tx,
            &new_id(),
            &session.id,
            None,
            "session.created",
            &json!({"title": session.title}),
            &[],
        )?;
        Ok(session)
    }

    pub fn list_sessions(&self) -> Result<Vec<Session>> {
        let mut statement = self.connection.prepare(
            "SELECT id,title,root,created_at FROM sessions
             WHERE NOT EXISTS(SELECT 1 FROM runs r JOIN task_runs t ON t.run_id=r.id WHERE r.session_id=sessions.id)
             ORDER BY (SELECT MAX(sequence) FROM events WHERE session_id=sessions.id) DESC, rowid DESC",
        )?;
        let values = statement
            .query_map([], session_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(values)
    }

    pub fn acp_prompt_run(&self, session: &SessionId, key: &str) -> Result<Option<String>> {
        Ok(self
            .connection
            .query_row(
                "SELECT run_id FROM acp_prompts WHERE session_id=? AND key_hash=?",
                params![session.to_string(), key],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn get_session(&self, id: &SessionId) -> Result<Session> {
        load_session(&self.connection, id)
    }

    pub fn events(&self, session: &SessionId) -> Result<Vec<Event>> {
        load_session(&self.connection, session)?;
        let mut statement = self.connection.prepare(
            "SELECT e.sequence,e.id,e.session_id,e.run_id,e.kind,b.bytes,e.created_at \
             FROM events e JOIN blobs b ON b.hash=e.payload_hash WHERE e.session_id=? ORDER BY e.sequence",
        )?;
        let rows = statement
            .query_map([session.to_string()], event_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(decode_event).collect()
    }

    /// Complete, oldest-first replay with count and encoded-size bounds. Unlike
    /// the UI resume window, an event payload is never silently truncated.
    pub fn event_page(
        &self,
        session: &SessionId,
        after: &str,
        limit: usize,
        conversation_only: bool,
    ) -> Result<Value> {
        self.scoped_event_page(session, None, after, limit, conversation_only)
    }

    pub fn scoped_event_page(
        &self,
        session: &SessionId,
        run: Option<&str>,
        after: &str,
        limit: usize,
        conversation_only: bool,
    ) -> Result<Value> {
        load_session(&self.connection, session)?;
        let after: i64 = after
            .parse()
            .context("invalid_params: after_sequence must be an integer string")?;
        if after < 0 {
            bail!("invalid_params: after_sequence must not be negative");
        }
        let limit = limit.clamp(1, 100);
        let mut statement = self.connection.prepare(
            "SELECT e.sequence,e.id,e.session_id,e.run_id,e.kind,b.bytes,e.created_at \
             FROM events e JOIN blobs b ON b.hash=e.payload_hash WHERE e.session_id=? AND e.sequence>? AND (? IS NULL OR e.run_id=?) \
             AND (?=0 OR e.kind IN ('run.started','run.completed','tool.called','tool.result','proposal.created','run.failed','run.cancelled','run.interrupted')) \
             ORDER BY e.sequence LIMIT ?",
        )?;
        let rows = statement
            .query_map(
                params![
                    session.to_string(),
                    after,
                    run,
                    run,
                    conversation_only,
                    (limit + 1) as i64
                ],
                event_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut events = Vec::new();
        let mut bytes = 0;
        let mut done = true;
        for row in rows {
            let event = decode_event(row)?;
            let size = serde_json::to_vec(&event)?.len();
            if size > MAX_FRAME_BYTES - 4096 {
                bail!("result_too_large: a stored event exceeds the replay frame limit");
            }
            if events.len() == limit || bytes + size > MAX_FRAME_BYTES - 4096 {
                done = false;
                break;
            }
            bytes += size;
            events.push(event);
        }
        let next = events
            .last()
            .map(|e| e.sequence.clone())
            .unwrap_or_else(|| after.to_string());
        Ok(json!({"events":events,"next_sequence":next,"done":done}))
    }

    /// Validates and persists an editor capture without a workspace binding.
    pub fn capture(&mut self, input: CaptureParams) -> Result<Snapshot> {
        validate_lines(&input.lines)?;
        validate_lease(&input.lease)?;
        let snapshot = Snapshot::from_blob(
            Uuid::new_v4().into(),
            input.session_id,
            input.path,
            input.lines.join("\n"),
            SnapshotSource::Editor {
                lease: input.lease,
                endofline: input.endofline,
                fileformat: input.fileformat,
            },
        )?;
        self.persist_capture(snapshot)
    }

    /// Atomically records the document and version with its complete text.
    pub fn capture_workspace(
        &mut self,
        session: SessionId,
        capture: WorkspaceCapture,
    ) -> Result<Snapshot> {
        self.persist_capture(capture.into_snapshot(session)?)
    }

    fn persist_capture(&mut self, snapshot: Snapshot) -> Result<Snapshot> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::capture_in(&tx, &self.root, &snapshot)?;
        tx.commit()?;
        Ok(snapshot)
    }

    fn capture_in(tx: &Transaction<'_>, root: &Path, snapshot: &Snapshot) -> Result<()> {
        validate_path(root, &snapshot.path)?;
        load_session(tx, &snapshot.session_id)?;
        put_blob_with_hash(
            tx,
            snapshot.body().as_bytes(),
            snapshot.blob_hash().as_str(),
        )?;
        let event_id = new_id();
        let parents = latest_session_event(tx, &snapshot.session_id)?
            .into_iter()
            .collect::<Vec<_>>();
        append_event(
            tx,
            &event_id,
            &snapshot.session_id,
            None,
            "buffer.captured",
            &snapshot_metadata(snapshot, json!({})),
            &parents,
        )?;
        tx.execute(
            "INSERT INTO snapshots VALUES (?,?,?,?,?,?,?,?,?)",
            params![
                snapshot.id.to_string(),
                snapshot.session_id.to_string(),
                snapshot.path.as_str(),
                snapshot.blob_hash().as_str(),
                snapshot.endofline(),
                snapshot.fileformat().as_str(),
                serde_json::to_string(&snapshot.lease())?,
                event_id,
                now()
            ],
        )?;
        if let Some((id, version)) = snapshot.binding() {
            tx.execute(
                "INSERT INTO snapshot_sources VALUES (?,?,?)",
                params![snapshot.id.to_string(), id.to_string(), version.to_string()],
            )?;
        }
        Ok(())
    }

    /// Loads the original capture by snapshot ID without consulting the live buffer or disk.
    pub fn snapshot(&self, id: &SnapshotId) -> Result<Snapshot> {
        load_snapshot(&self.connection, id)
    }

    /// Starts a run after checking that the requested snapshot belongs to the session.
    /// The run and its input context are recorded in the same transaction.
    pub fn start_with_context(&mut self, input: &StartParams, context: &Value) -> Result<Run> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = Self::start_with_context_in(&tx, input, context)?;
        tx.commit()?;
        Ok(result)
    }

    fn start_with_context_in(
        tx: &Transaction<'_>,
        input: &StartParams,
        context: &Value,
    ) -> Result<Run> {
        validate_text(&input.prompt, MAX_BUFFER_BYTES, "prompt")?;
        if input.prompt.trim().is_empty() {
            bail!("invalid_params: prompt must not be empty");
        }
        ensure!(
            !input.agent_id.is_empty(),
            "invalid_params: missing agent id"
        );
        load_session(tx, &input.session_id)?;
        let snapshot = load_snapshot(tx, &input.snapshot_id)?;
        if snapshot.session_id != input.session_id {
            bail!("invalid_params: snapshot belongs to a different session");
        }
        let dedicated: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs r JOIN task_runs t ON t.run_id=r.id WHERE r.session_id=?)",
            [input.session_id.to_string()],
            |row| row.get(0),
        )?;
        ensure!(
            !dedicated,
            "permission_denied: task sessions cannot be reused for another run"
        );
        let active: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE session_id=? AND status='running')",
            [input.session_id.to_string()],
            |r| r.get(0),
        )?;
        if active {
            bail!("busy: this session already has a running agent request");
        }
        let history = load_history(tx, &input.session_id)?;
        let history_hash = put_blob(tx, &serde_json::to_vec(&history)?)?;
        let context_bytes = serde_json::to_vec(context)?;
        if context_bytes.len() > 2 * 1024 * 1024 {
            bail!("context_too_large: pinned context exceeds 2 MiB, narrow the selection");
        }
        let context_hash = put_blob(tx, &context_bytes)?;
        let manifest = snapshot_metadata(
            &snapshot,
            json!({
                "schema_version": 1,
                "prompt": input.prompt, "history_hash": history_hash,
                "agent_id": input.agent_id, "actor":context["actor"],
                "scope": "logical input before ACP dispatch",
                "context_hash":context_hash,"context_version":context["version"],"selection":context["selection"]["context"]
            }),
        );
        let manifest_hash = put_blob(tx, &serde_json::to_vec(&manifest)?)?;
        let run = Run {
            id: new_id(),
            session_id: input.session_id,
            snapshot_id: input.snapshot_id,
            prompt: input.prompt.clone(),
            agent_id: input.agent_id.clone(),
            actor: serde_json::from_value(context["actor"].clone())?,
            status: "running".to_owned(),
            generation: "0".to_owned(),
            answer: None,
        };
        let event_id = new_id();
        tx.execute(
            "INSERT INTO runs(id,session_id,snapshot_id,prompt,agent_id,status,generation,\
             request_manifest_hash,started_event_id,last_event_id,created_at) VALUES (?,?,?,?,?,'running',0,?,?,?,?)",
            params![
                run.id,
                run.session_id.to_string(),
                run.snapshot_id.to_string(),
                run.prompt,
                run.agent_id,
                manifest_hash,
                event_id,
                event_id,
                now()
            ],
        )?;
        if let Some(key) = &input.acp_prompt_key {
            ensure!(
                key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid_params: invalid ACP prompt key digest"
            );
            tx.execute(
                "INSERT INTO acp_prompts(session_id,key_hash,run_id) VALUES(?,?,?)",
                params![run.session_id.to_string(), key, run.id],
            )?;
        }
        let capture_parent: String = tx.query_row(
            "SELECT capture_event_id FROM snapshots WHERE id=?",
            [snapshot.id.to_string()],
            |r| r.get(0),
        )?;
        let mut parents = vec![capture_parent];
        let mut statement =
            tx.prepare("SELECT last_event_id FROM runs WHERE session_id=? AND status='completed'")?;
        parents.extend(
            statement
                .query_map([run.session_id.to_string()], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        );
        drop(statement);
        append_event(
            tx,
            &event_id,
            &run.session_id,
            Some(&run.id),
            "run.started",
            &json!({
                "generation": run.generation, "request_manifest_hash": manifest_hash, "context_hash":context_hash,
                "snapshot_id": snapshot.id, "prompt": input.prompt,
                "agent_id": input.agent_id, "actor":run.actor, "access":run.actor.as_ref().map(protocol::Actor::access_metadata), "history_hash": history_hash
            }),
            &parents,
        )?;
        if !context.is_null() {
            let pinned = append_event(
                tx,
                &new_id(),
                &run.session_id,
                Some(&run.id),
                "run.context_pinned",
                context,
                &[event_id],
            )?;
            tx.execute(
                "UPDATE runs SET last_event_id=? WHERE id=?",
                params![pinned.id, run.id],
            )?;
        }
        Ok(run)
    }

    pub fn run_context(&self, id: &str) -> Result<Value> {
        let (hash, bytes, manifest_hash, manifest): (String, Vec<u8>, String, Vec<u8>) = self
            .connection
            .query_row(
                "SELECT e.payload_hash,b.bytes,r.request_manifest_hash,m.bytes
             FROM events e JOIN blobs b ON b.hash=e.payload_hash
             JOIN runs r ON r.id=e.run_id JOIN blobs m ON m.hash=r.request_manifest_hash
             WHERE e.run_id=? AND e.kind='run.context_pinned'",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?
            .context("not_found: missing run context")?;
        ensure!(hash_bytes(&bytes) == hash, "storage: corrupted run context");
        ensure!(
            hash_bytes(&manifest) == manifest_hash,
            "storage: corrupted request manifest"
        );
        let manifest: Value = serde_json::from_slice(&manifest)?;
        // Older request manifests predate the pinned context digest.
        if let Some(expected) = manifest.get("context_hash") {
            ensure!(
                expected == &hash,
                "storage: run context differs from request manifest"
            );
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub fn get_run(&self, id: &str) -> Result<Run> {
        load_run(&self.connection, id)
    }

    pub fn history(&self, session: &SessionId) -> Result<Value> {
        load_session(&self.connection, session)?;
        load_history(&self.connection, session)
    }

    /// `messages` is the message history from this successful
    /// run, not the entire conversation. Failed/interrupted suffixes are omitted.
    pub fn complete_run(
        &mut self,
        id: &str,
        generation: &str,
        answer: &str,
        messages: &Value,
    ) -> Result<Run> {
        validate_messages(messages)?;
        validate_text(answer, MAX_FRAME_BYTES, "answer")?;
        let expected = parse_generation(generation)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = load_run(&tx, id)?;
        ensure_generation(&current, expected)?;
        if current.status == "completed" {
            let old: Vec<u8> = tx.query_row(
                "SELECT b.bytes FROM runs r JOIN blobs b ON b.hash=r.messages_hash WHERE r.id=?",
                [id],
                |r| r.get(0),
            )?;
            if current.answer.as_deref() == Some(answer)
                && serde_json::from_slice::<Value>(&old)? == *messages
            {
                return Ok(current);
            }
            bail!("invalid_state: a completed run cannot be replaced");
        }
        ensure_running(&current)?;
        let messages_hash = put_blob(&tx, &serde_json::to_vec(messages)?)?;
        let parent = run_last_event(&tx, id)?;
        let event_id = new_id();
        append_event(
            &tx,
            &event_id,
            &current.session_id,
            Some(id),
            "run.completed",
            &json!({
                "generation": generation, "answer": answer, "messages_hash": messages_hash
            }),
            &[parent],
        )?;
        require_cas(tx.execute(
            "UPDATE runs SET status='completed',answer=?,messages_hash=?,last_event_id=? \
             WHERE id=? AND generation=? AND status='running'",
            params![answer, messages_hash, event_id, id, expected],
        )?)?;
        let result = load_run(&tx, id)?;
        validate_result_frame(&result, "completed run")?;
        tx.commit()?;
        Ok(result)
    }

    pub fn fail_run(&mut self, id: &str, generation: &str, message: &str) -> Result<Run> {
        validate_text(message, MAX_BUFFER_BYTES, "failure detail")?;
        let expected = parse_generation(generation)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = load_run(&tx, id)?;
        ensure_generation(&current, expected)?;
        if current.status == "failed" {
            return Ok(current);
        }
        ensure_running(&current)?;
        task::cancel_dependents(&tx, id)?;
        let event_id = new_id();
        append_event(
            &tx,
            &event_id,
            &current.session_id,
            Some(id),
            "run.failed",
            &json!({
                "generation": generation, "message": message
            }),
            &[run_last_event(&tx, id)?],
        )?;
        require_cas(tx.execute(
            "UPDATE runs SET status='failed',last_event_id=? WHERE id=? AND generation=? AND status='running'",
            params![event_id, id, expected],
        )?)?;
        let result = load_run(&tx, id)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn cancel_run(&mut self, id: &str) -> Result<Run> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = Self::cancel_run_in(&tx, id)?;
        tx.commit()?;
        Ok(result)
    }

    fn cancel_run_in(tx: &Transaction<'_>, id: &str) -> Result<Run> {
        let current = load_run(tx, id)?;
        if current.status == "cancelled" {
            return Ok(current);
        }
        ensure_running(&current)?;
        let previous = parse_generation(&current.generation)?;
        let next = previous
            .checked_add(1)
            .ok_or_else(|| anyhow!("invalid_state: generation exhausted"))?;
        let event_id = new_id();
        append_event(
            tx,
            &event_id,
            &current.session_id,
            Some(id),
            "run.cancelled",
            &json!({
                "previous_generation": current.generation, "generation": next.to_string()
            }),
            &[run_last_event(tx, id)?],
        )?;
        require_cas(tx.execute(
            "UPDATE runs SET status='cancelled',generation=?,last_event_id=? \
             WHERE id=? AND generation=? AND status='running'",
            params![next, event_id, id, previous],
        )?)?;
        let result = load_run(tx, id)?;
        Ok(result)
    }

    pub fn record_tool_event(
        &mut self,
        id: &str,
        generation: &str,
        kind: &str,
        payload: &Value,
    ) -> Result<Event> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = Self::record_tool_event_in(&tx, id, generation, kind, payload)?;
        tx.commit()?;
        Ok(result)
    }

    fn record_tool_event_in(
        tx: &Transaction<'_>,
        id: &str,
        generation: &str,
        kind: &str,
        payload: &Value,
    ) -> Result<Event> {
        validate_text(kind, 128, "event kind")?;
        if kind.is_empty() {
            bail!("invalid_params: event kind must not be empty");
        }
        let expected = parse_generation(generation)?;
        let run = load_run(tx, id)?;
        ensure_generation(&run, expected)?;
        ensure_running(&run)?;
        let event = append_event(
            tx,
            &new_id(),
            &run.session_id,
            Some(id),
            kind,
            payload,
            &[run_last_event(tx, id)?],
        )?;
        require_cas(tx.execute(
            "UPDATE runs SET last_event_id=? WHERE id=? AND generation=? AND status='running'",
            params![event.id, id, expected],
        )?)?;
        Ok(event)
    }

    pub fn create_proposal(
        &mut self,
        id: &str,
        generation: &str,
        lines: Vec<String>,
        reason: &str,
    ) -> Result<Proposal> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = Self::create_proposal_in(&tx, id, generation, lines, reason)?;
        tx.commit()?;
        Ok(result)
    }

    fn create_proposal_in(
        tx: &Transaction<'_>,
        id: &str,
        generation: &str,
        lines: Vec<String>,
        reason: &str,
    ) -> Result<Proposal> {
        validate_lines(&lines)?;
        validate_text(reason, 64 * 1024, "proposal reason")?;
        let expected = parse_generation(generation)?;
        let run = load_run(tx, id)?;
        ensure_generation(&run, expected)?;
        ensure_running(&run)?;
        let proposal_id = new_id();
        let event_id = new_id();
        let replacement_hash = put_blob(tx, lines.join("\n").as_bytes())?;
        append_event(
            tx,
            &event_id,
            &run.session_id,
            Some(id),
            "proposal.created",
            &json!({
                "proposal_id": proposal_id, "base_snapshot_id": run.snapshot_id,
                "replacement_hash": replacement_hash, "reason": reason, "generation": generation
            }),
            &[run_last_event(tx, id)?],
        )?;
        tx.execute(
            "INSERT INTO proposals(id,session_id,run_id,run_generation,base_snapshot_id,\
             replacement_hash,reason,status,created_event_id,last_event_id) VALUES (?,?,?,?,?,?,?,'proposed',?,?)",
            params![
                proposal_id,
                run.session_id.to_string(),
                id,
                expected,
                run.snapshot_id.to_string(),
                replacement_hash,
                reason,
                event_id,
                event_id
            ],
        )?;
        require_cas(tx.execute(
            "UPDATE runs SET last_event_id=? WHERE id=? AND generation=? AND status='running'",
            params![event_id, id, expected],
        )?)?;
        let proposal = load_proposal(tx, &proposal_id)?;
        validate_result_frame(&proposal, "proposal")?;
        Ok(proposal)
    }

    pub fn get_proposal(&self, id: &str) -> Result<Proposal> {
        load_proposal(&self.connection, id)
    }

    pub fn proposals(&self, session: &SessionId) -> Result<Vec<Proposal>> {
        load_session(&self.connection, session)?;
        let mut statement = self
            .connection
            .prepare("SELECT id FROM proposals WHERE session_id=? ORDER BY rowid")?;
        let ids = statement
            .query_map([session.to_string()], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ids.iter()
            .map(|id| load_proposal(&self.connection, id))
            .collect()
    }

    pub fn prepare_proposal(&mut self, id: &str) -> Result<Proposal> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = prepare_proposal_in(&tx, id)?;
        tx.commit()?;
        Ok(result)
    }

    /// Admission token and recoverable canonical intent share one SQLite commit.
    /// A failed journal insert must not leave a prepared proposal behind.
    pub fn prepare_canonical_proposal(
        &mut self,
        id: &str,
        op_id: &str,
        input: &Value,
        edit: &Value,
    ) -> Result<Value> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let proposal = prepare_proposal_in(&tx, id)?;
        let intent = json!({"proposal_id":id,"apply_token":proposal.apply_token,"edit":edit});
        tx.execute(
            "INSERT INTO canonical_commits(op_id,proposal_id,fingerprint,intent) VALUES (?,?,?,?)",
            params![
                op_id,
                id,
                hash_bytes(&serde_json::to_vec(input)?),
                serde_json::to_string(&intent)?
            ],
        )?;
        tx.commit()?;
        Ok(intent)
    }

    pub fn record_proposal(
        &mut self,
        id: &str,
        token: &str,
        status: &str,
        observed_hash: Option<&str>,
        detail: Option<&str>,
    ) -> Result<Proposal> {
        if !matches!(status, "applied" | "stale" | "failed" | "unknown") {
            bail!("invalid_params: receipt status must be applied, stale, failed or unknown");
        }
        if let Some(hash) = observed_hash {
            validate_hash(hash)?;
        }
        if let Some(detail) = detail {
            validate_text(detail, 64 * 1024, "receipt detail")?;
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let proposal = load_proposal(&tx, id)?;
        if proposal.apply_token.as_deref() != Some(token) {
            bail!("receipt_mismatch: apply token does not match the prepared proposal");
        }
        let replacement_hash = hash_bytes(proposal.replacement_lines.join("\n").as_bytes());
        if status == "applied" && observed_hash != Some(replacement_hash.as_str()) {
            bail!(
                "receipt_mismatch: applied receipt must report the proposed resulting content hash"
            );
        }
        let receipt = json!({"apply_token": token, "status": status, "observed_hash": observed_hash, "detail": detail});
        let old: Option<String> =
            tx.query_row("SELECT receipt_json FROM proposals WHERE id=?", [id], |r| {
                r.get(0)
            })?;
        if let Some(old) = old {
            if serde_json::from_str::<Value>(&old)? == receipt {
                return Ok(proposal);
            }
            bail!("receipt_mismatch: this apply token already has a different durable receipt");
        }
        if !matches!(proposal.status.as_str(), "applying" | "unknown") {
            bail!("invalid_state: proposal has no pending receipt");
        }
        // A receipt can arrive after cancellation or restart: an admitted editor
        // effect may have finished. This records its report, never reapplies it.
        let event_id = new_id();
        append_event(
            &tx,
            &event_id,
            &proposal.session_id,
            Some(&proposal.run_id),
            &format!("proposal.{status}"),
            &json!({
                "proposal_id": id, "receipt": receipt,
                "interpretation": "editor-reported outcome; token deduplicates receipt, not physical effects"
            }),
            &[proposal_last_event(&tx, id)?],
        )?;
        require_cas(tx.execute(
            "UPDATE proposals SET status=?,receipt_json=?,last_event_id=? \
             WHERE id=? AND apply_token=? AND receipt_json IS NULL AND status IN ('applying','unknown')",
            params![status, serde_json::to_string(&receipt)?, event_id, id, token],
        )?)?;
        let result = load_proposal(&tx, id)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn reject_proposal(&mut self, id: &str) -> Result<Proposal> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let proposal = load_proposal(&tx, id)?;
        if proposal.status == "rejected" {
            return Ok(proposal);
        }
        if proposal.status != "proposed" {
            bail!("invalid_state: only an unprepared proposal can be rejected");
        }
        let event_id = new_id();
        append_event(
            &tx,
            &event_id,
            &proposal.session_id,
            Some(&proposal.run_id),
            "proposal.rejected",
            &json!({"proposal_id": id}),
            &[proposal_last_event(&tx, id)?],
        )?;
        require_cas(tx.execute(
            "UPDATE proposals SET status='rejected',last_event_id=? WHERE id=? AND status='proposed'",
            params![event_id, id],
        )?)?;
        let result = load_proposal(&tx, id)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Event>> {
        validate_text(query, 2048, "search query")?;
        if query.trim().is_empty() || !(1..=100).contains(&limit) {
            bail!("invalid_params: search needs nonempty text and limit between 1 and 100");
        }
        // Treat input as literal terms; user text is neither SQL nor raw FTS syntax.
        let query = query
            .split_whitespace()
            .map(|word| format!("\"{}\"", word.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" AND ");
        let mut statement = self.connection.prepare(
            "SELECT e.sequence,e.id,e.session_id,e.run_id,e.kind,b.bytes,e.created_at \
             FROM memory_fts JOIN memory_documents m ON m.id=memory_fts.rowid \
             JOIN events e ON e.id=m.event_id JOIN blobs b ON b.hash=e.payload_hash \
             WHERE memory_fts MATCH ? AND NOT EXISTS(SELECT 1 FROM runs r JOIN task_runs t ON t.run_id=r.id WHERE r.session_id=e.session_id)
             ORDER BY bm25(memory_fts),e.sequence DESC LIMIT ?",
        )?;
        let rows = statement
            .query_map(params![query, limit as i64], event_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(decode_event).collect()
    }

    fn reconcile_startup(&mut self) -> Result<()> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut statement = tx.prepare("SELECT id FROM runs WHERE status='running'")?;
        let runs = statement
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        for id in runs {
            let run = load_run(&tx, &id)?;
            let previous = parse_generation(&run.generation)?;
            let next = previous
                .checked_add(1)
                .ok_or_else(|| anyhow!("invalid_state: generation exhausted"))?;
            let event_id = new_id();
            append_event(
                &tx,
                &event_id,
                &run.session_id,
                Some(&id),
                "run.interrupted",
                &json!({
                    "generation": next.to_string(), "message": "Previous service exited before run completion; no automatic replay"
                }),
                &[run_last_event(&tx, &id)?],
            )?;
            tx.execute(
                "UPDATE runs SET status='interrupted',generation=?,last_event_id=? WHERE id=? AND status='running'",
                params![next, event_id, id],
            )?;
        }
        let mut statement = tx.prepare("SELECT id FROM proposals WHERE status='applying'")?;
        let proposals = statement
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        for id in proposals {
            let proposal = load_proposal(&tx, &id)?;
            let event_id = new_id();
            append_event(
                &tx,
                &event_id,
                &proposal.session_id,
                Some(&proposal.run_id),
                "proposal.unknown",
                &json!({
                    "proposal_id": id, "apply_token": proposal.apply_token,
                    "message": "Service restarted without an editor receipt; do not reapply"
                }),
                &[proposal_last_event(&tx, &id)?],
            )?;
            // Keep the token and leave receipt_json empty. A genuine late receipt
            // may resolve uncertainty, but prepare never rearms this proposal.
            tx.execute(
                "UPDATE proposals SET status='unknown',last_event_id=? WHERE id=? AND status='applying'",
                params![event_id, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

fn session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
    Ok(Session {
        id: SessionId::parse(row.get_ref(0)?.as_str()?, "session_id").map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, err.into())
        })?,
        title: row.get(1)?,
        root: row.get(2)?,
        created_at: row.get(3)?,
    })
}

fn load_session(db: &Connection, id: &SessionId) -> Result<Session> {
    db.query_row(
        "SELECT id,title,root,created_at FROM sessions WHERE id=?",
        [id.to_string()],
        session_row,
    )
    .optional()?
    .ok_or_else(|| anyhow!("not_found: session {id}"))
}

fn load_run(db: &Connection, id: &str) -> Result<Run> {
    let mut statement = db.prepare_cached(
        "SELECT r.id,r.session_id,r.snapshot_id,r.prompt,r.agent_id,r.status,r.generation,r.answer,
                json_extract(CAST(m.bytes AS TEXT),'$.actor'),
                CASE WHEN json_type(CAST(m.bytes AS TEXT),'$.actor.grants') IS NULL THEN
                    coalesce(json_extract(CAST(m.bytes AS TEXT),'$.access.grants'),
                        (SELECT json_extract(CAST(c.bytes AS TEXT),'$.grants') FROM blobs c
                         WHERE c.hash=json_extract(CAST(m.bytes AS TEXT),'$.context_hash')))
                END
         FROM runs r JOIN blobs m ON m.hash=r.request_manifest_hash WHERE r.id=?",
    )?;
    let mut rows = statement.query([id])?;
    let row = rows
        .next()?
        .with_context(|| format!("not_found: run {id}"))?;
    Ok(Run {
        id: row.get(0)?,
        session_id: SessionId::parse(row.get_ref(1)?.as_str()?, "session_id")?,
        snapshot_id: SnapshotId::parse(row.get_ref(2)?.as_str()?, "snapshot_id")?,
        prompt: row.get(3)?,
        agent_id: row.get(4)?,
        status: row.get(5)?,
        generation: row.get::<_, i64>(6)?.to_string(),
        answer: row.get(7)?,
        actor: match row.get_ref(8)?.as_str_or_null()? {
            None => None,
            Some(encoded) => {
                let mut actor: protocol::Actor = serde_json::from_str(encoded)?;
                // Legacy manifests contain the already-intersected grants, even for children.
                if matches!(actor.kind, protocol::ActorKind::Agent { .. })
                    && let Some(grants) = row.get_ref(9)?.as_str_or_null()?
                {
                    actor.grants = serde_json::from_str::<protocol::Grants>(grants)?.effective();
                }
                Some(actor)
            }
        },
    })
}

fn snapshot_metadata(snapshot: &Snapshot, mut metadata: Value) -> Value {
    metadata["snapshot_id"] = json!(snapshot.id);
    metadata["path"] = json!(snapshot.path);
    metadata["content_hash"] = json!(snapshot.blob_hash());
    metadata["text_hash"] = json!(snapshot.text_hash());
    metadata["endofline"] = snapshot.endofline().into();
    metadata["fileformat"] = json!(snapshot.fileformat());
    match snapshot.source() {
        SnapshotSource::Editor { lease, .. } => {
            metadata["representation"] = "neovim-lines-lf-joined".into();
            metadata["attribution"] = "editor_unknown".into();
            metadata["lease"] = json!(lease);
        }
        SnapshotSource::Workspace {
            document_id,
            version,
        } => {
            metadata["representation"] = "workspace-lf".into();
            metadata["attribution"] = "workspace".into();
            metadata["document_id"] = json!(document_id);
            metadata["version"] = json!(version);
        }
    }
    metadata
}

fn load_snapshot(db: &Connection, id: &SnapshotId) -> Result<Snapshot> {
    let mut query = db.prepare_cached("SELECT s.session_id,s.path,s.content_hash,s.endofline,s.fileformat,s.lease_json,b.bytes,w.document_id,w.version
        FROM snapshots s JOIN blobs b ON b.hash=s.content_hash
        LEFT JOIN snapshot_sources w ON w.snapshot_id=s.id WHERE s.id=?")?;
    let mut rows = query.query([id.to_string()])?;
    let row = rows
        .next()?
        .with_context(|| format!("not_found: snapshot {id}"))?;
    let session = SessionId::parse(row.get_ref(0)?.as_str()?, "session_id")?;
    let path = ProjectPath::try_from(row.get::<_, String>(1)?)?;
    let endofline = row.get::<_, bool>(3)?;
    let fileformat = match row.get_ref(4)?.as_str()? {
        "unix" => FileFormat::Unix,
        "dos" => FileFormat::Dos,
        _ => bail!("storage: invalid file format"),
    };
    // Older workspace rows stored synthetic editor leases. The binding is authoritative.
    let source = if let Some(document) = row.get_ref(7)?.as_str_or_null()? {
        ensure!(
            !endofline && fileformat == FileFormat::Unix,
            "storage: inconsistent workspace snapshot"
        );
        SnapshotSource::Workspace {
            document_id: DocumentId::parse(document, "document_id")?,
            version: Version::parse(row.get_ref(8)?.as_str()?)?,
        }
    } else {
        let lease = serde_json::from_str(row.get_ref(5)?.as_str()?)?;
        validate_lease(&lease)?;
        SnapshotSource::Editor {
            lease,
            fileformat,
            endofline,
        }
    };
    let snapshot =
        Snapshot::from_blob(*id, session, path, String::from_utf8(row.get(6)?)?, source)?;
    ensure!(
        snapshot.blob_hash().as_str() == row.get_ref(2)?.as_str()?,
        "storage: corrupted snapshot blob"
    );
    Ok(snapshot)
}

fn load_proposal(db: &Connection, id: &str) -> Result<Proposal> {
    let row = db
        .query_row(
            "SELECT p.session_id,p.run_id,p.run_generation,p.base_snapshot_id,b.bytes,p.reason,p.status,p.apply_token \
         FROM proposals p JOIN blobs b ON b.hash=p.replacement_hash WHERE p.id=?",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Vec<u8>>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<String>>(7)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| anyhow!("not_found: proposal {id}"))?;
    let lines = std::str::from_utf8(&row.4)
        .context("storage: invalid proposal UTF-8")?
        .split('\n')
        .map(str::to_owned)
        .collect();
    Ok(Proposal {
        id: id.to_owned(),
        session_id: SessionId::parse(&row.0, "session_id")?,
        run_id: row.1,
        run_generation: row.2.to_string(),
        base: load_snapshot(db, &SnapshotId::parse(&row.3, "snapshot_id")?)?,
        replacement_lines: lines,
        reason: row.5,
        status: row.6,
        apply_token: row.7,
    })
}

fn load_history(db: &Connection, session: &SessionId) -> Result<Value> {
    let mut statement = db.prepare(
        "SELECT b.bytes FROM runs r JOIN blobs b ON b.hash=r.messages_hash \
         JOIN events e ON e.id=r.started_event_id WHERE r.session_id=? AND r.status='completed' ORDER BY e.sequence",
    )?;
    let rows = statement
        .query_map([session.to_string()], |r| r.get::<_, Vec<u8>>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut history = Vec::new();
    for bytes in rows {
        let messages: Value =
            serde_json::from_slice(&bytes).context("storage: invalid structured history")?;
        validate_messages(&messages)?;
        history.extend(
            messages
                .as_array()
                .expect("validated array")
                .iter()
                .cloned(),
        );
    }
    Ok(Value::Array(history))
}

type EventRow = (i64, String, String, Option<String>, String, Vec<u8>, String);
fn event_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<EventRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
    ))
}
fn decode_event(row: EventRow) -> Result<Event> {
    Ok(Event {
        sequence: row.0.to_string(),
        id: row.1,
        session_id: SessionId::parse(&row.2, "session_id")?,
        run_id: row.3,
        kind: row.4,
        payload: serde_json::from_slice(&row.5)?,
        created_at: row.6,
    })
}

fn append_event(
    tx: &Transaction<'_>,
    id: &str,
    session: &SessionId,
    run: Option<&str>,
    kind: &str,
    payload: &Value,
    parents: &[String],
) -> Result<Event> {
    let bytes = serde_json::to_vec(payload)?;
    if bytes.len() > MAX_FRAME_BYTES {
        bail!("invalid_params: event payload exceeds the frame limit");
    }
    let hash = put_blob(tx, &bytes)?;
    let created_at = now();
    tx.execute("INSERT INTO events(id,session_id,run_id,kind,payload_hash,created_at) VALUES (?,?,?,?,?,?)", params![
        id, session.to_string(), run, kind, hash, created_at
    ])?;
    let sequence = tx.last_insert_rowid();
    for parent in parents.iter().collect::<BTreeSet<_>>() {
        tx.execute(
            "INSERT INTO event_parents VALUES (?,?,?)",
            params![session.to_string(), id, parent],
        )?;
    }
    tx.execute(
        "INSERT INTO memory_documents(event_id,body) VALUES (?,?)",
        params![id, format!("{kind} {}", String::from_utf8(bytes)?)],
    )?;
    Ok(Event {
        sequence: sequence.to_string(),
        id: id.to_owned(),
        session_id: *session,
        run_id: run.map(str::to_owned),
        kind: kind.to_owned(),
        payload: payload.clone(),
        created_at,
    })
}

fn put_blob(db: &Connection, bytes: &[u8]) -> Result<String> {
    let hash = hash_bytes(bytes);
    put_blob_with_hash(db, bytes, &hash)?;
    Ok(hash)
}

fn put_blob_with_hash(db: &Connection, bytes: &[u8], hash: &str) -> Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO blobs(hash,bytes) VALUES (?,?)",
        params![hash, bytes],
    )?;
    let existing: Vec<u8> = db.query_row("SELECT bytes FROM blobs WHERE hash=?", [&hash], |r| {
        r.get(0)
    })?;
    if existing != bytes {
        bail!("storage: content hash collision or corrupted blob");
    }
    Ok(())
}

fn run_last_event(db: &Connection, id: &str) -> Result<String> {
    Ok(
        db.query_row("SELECT last_event_id FROM runs WHERE id=?", [id], |r| {
            r.get(0)
        })?,
    )
}
fn proposal_last_event(db: &Connection, id: &str) -> Result<String> {
    Ok(db.query_row(
        "SELECT last_event_id FROM proposals WHERE id=?",
        [id],
        |r| r.get(0),
    )?)
}
fn latest_session_event(db: &Connection, id: &SessionId) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT id FROM events WHERE session_id=? ORDER BY sequence DESC LIMIT 1",
            [id.to_string()],
            |r| r.get(0),
        )
        .optional()?)
}
fn ensure_generation(run: &Run, expected: i64) -> Result<()> {
    if parse_generation(&run.generation)? != expected {
        bail!(
            "stale_generation: run {} is now generation {}",
            run.id,
            run.generation
        );
    }
    Ok(())
}
fn ensure_running(run: &Run) -> Result<()> {
    if run.status != "running" {
        bail!("invalid_state: run is {}", run.status);
    }
    Ok(())
}
fn require_cas(changed: usize) -> Result<()> {
    if changed != 1 {
        bail!("stale_generation: state changed before this operation could commit");
    }
    Ok(())
}
fn parse_generation(value: &str) -> Result<i64> {
    validate_decimal(value, "run generation")?;
    value
        .parse::<i64>()
        .map_err(|_| anyhow!("invalid_params: run generation exceeds the supported range"))
}
fn validate_decimal(value: &str, field: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 20
        || !value.bytes().all(|b| b.is_ascii_digit())
        || (value.len() > 1 && value.starts_with('0'))
        || value.parse::<u64>().is_err()
    {
        bail!("invalid_params: {field} must be a canonical unsigned decimal string");
    }
    Ok(())
}
fn validate_lease(lease: &BufferLease) -> Result<()> {
    validate_text(&lease.editor_id, 256, "editor identity")?;
    if lease.editor_id.is_empty() || lease.bufnr == 0 {
        bail!("invalid_params: editor identity and positive buffer number are required");
    }
    validate_decimal(&lease.generation, "attachment generation")?;
    validate_decimal(&lease.changedtick, "changedtick")
}
fn validate_text(value: &str, maximum: usize, field: &str) -> Result<()> {
    if value.len() > maximum || value.contains('\0') {
        bail!("invalid_params: {field} exceeds its limit or contains NUL");
    }
    Ok(())
}
fn validate_result_frame(value: &impl serde::Serialize, field: &str) -> Result<()> {
    // Raw UTF-8 limits are insufficient: JSON can expand control characters
    // sixfold, and a proposal carries both its base and replacement contents.
    if serde_json::to_vec(value)?.len() > MAX_STORED_RESULT_BYTES {
        bail!("invalid_params: serialized {field} exceeds the response frame limit");
    }
    Ok(())
}
fn validate_lines(lines: &[String]) -> Result<()> {
    if lines.is_empty() {
        bail!("invalid_params: buffer lines must be nonempty");
    }
    let mut length = lines.len() - 1;
    for line in lines {
        if line.contains('\n') || line.contains('\0') {
            bail!("invalid_params: a buffer line cannot contain LF or NUL");
        }
        length = length
            .checked_add(line.len())
            .ok_or_else(|| anyhow!("invalid_params: buffer size overflow"))?;
        if length > MAX_BUFFER_BYTES {
            bail!("invalid_params: buffer exceeds the 1 MiB limit");
        }
    }
    Ok(())
}
fn validate_hash(hash: &str) -> Result<()> {
    if hash.len() != 64
        || !hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        bail!("invalid_params: content hash must be lowercase SHA-256 hexadecimal");
    }
    Ok(())
}
fn validate_messages(value: &Value) -> Result<()> {
    let Some(messages) = value.as_array() else {
        bail!("invalid_params: completed history must be a structured message array");
    };
    if messages.iter().any(|message| !message.is_object()) {
        bail!("invalid_params: completed history contains a non-structured message");
    }
    Ok(())
}
fn validate_path(root: &Path, path: &ProjectPath) -> Result<()> {
    let value = path.as_str();
    let mut current = root.to_path_buf();
    let parts = value.split('/').collect::<Vec<_>>();
    for (index, part) in parts.iter().enumerate() {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    bail!("invalid_params: symlink paths are not supported");
                }
                if index + 1 == parts.len() && !metadata.is_file() {
                    bail!("invalid_params: capture path must name a regular file");
                }
                if index + 1 < parts.len() && !metadata.is_dir() {
                    bail!("invalid_params: capture path traverses a non-directory");
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).context("invalid_params: capture path is inaccessible");
            }
        }
    }
    Ok(())
}
fn hash_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn path_text(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("invalid_params: path is not UTF-8"))
}
fn new_id() -> String {
    Uuid::new_v4().to_string()
}
fn now() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string()
}

fn prepare_proposal_in(tx: &Transaction<'_>, id: &str) -> Result<Proposal> {
    let proposal = load_proposal(tx, id)?;
    let run = load_run(tx, &proposal.run_id)?;
    ensure_generation(&run, parse_generation(&proposal.run_generation)?)?;
    if !matches!(run.status.as_str(), "running" | "completed") {
        bail!(
            "invalid_state: proposals from a {} run cannot be applied",
            run.status
        );
    }
    if proposal.status == "applying" {
        // A repeated prepare never creates a second admission token.
        return Ok(proposal);
    }
    if proposal.status != "proposed" {
        bail!(
            "invalid_state: proposal is {}; it cannot be prepared again",
            proposal.status
        );
    }
    let token = new_id();
    let event_id = new_id();
    append_event(
        tx,
        &event_id,
        &proposal.session_id,
        Some(&proposal.run_id),
        "proposal.prepared",
        &json!({
            "proposal_id": id, "apply_token": token, "generation": proposal.run_generation
        }),
        &[proposal_last_event(tx, id)?],
    )?;
    require_cas(tx.execute(
        "UPDATE proposals SET status='applying',apply_token=?,last_event_id=? WHERE id=? AND status='proposed'",
        params![token, event_id, id],
    )?)?;
    let result = load_proposal(tx, id)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Project {
        directory: PathBuf,
        root: PathBuf,
        db: PathBuf,
    }
    impl Project {
        fn new() -> Self {
            let directory = std::env::temp_dir().join(format!("teammates-store-test-{}", new_id()));
            let root = directory.join("project");
            fs::create_dir_all(root.join("src")).unwrap();
            fs::write(root.join("src/main.rs"), "original disk contents\n").unwrap();
            let db = directory.join("history.sqlite");
            Self {
                directory,
                root,
                db,
            }
        }

        fn open(&self) -> Store {
            Store::open(&self.db, &self.root).unwrap()
        }
    }
    impl Drop for Project {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }
    fn input(session: &SessionId) -> CaptureParams {
        CaptureParams {
            session_id: *session,
            path: ProjectPath::try_from("src/main.rs".to_owned()).unwrap(),
            lines: vec!["fn main() { println!(\"unsaved\"); }".to_owned()],
            endofline: true,
            fileformat: FileFormat::Unix,
            lease: BufferLease {
                editor_id: "editor-1".to_owned(),
                bufnr: 1,
                generation: "1".to_owned(),
                changedtick: "9".to_owned(),
            },
        }
    }
    fn setup(store: &mut Store) -> (Session, Snapshot) {
        let session = store.create_session("Test session").unwrap();
        let snapshot = store.capture(input(&session.id)).unwrap();
        (session, snapshot)
    }
    fn start(store: &mut Store, session: &Session, snapshot: &Snapshot, prompt: &str) -> Run {
        store
            .start_with_context(
                &StartParams {
                    acp_prompt_key: None,
                    selection: None,
                    session_id: session.id,
                    snapshot_id: snapshot.id,
                    prompt: prompt.to_owned(),
                    agent_id: "fixture".into(),
                },
                &Value::Null,
            )
            .unwrap()
    }
    fn messages() -> Value {
        json!([{"role":"user","content":"request"},{"role":"assistant","content":"answer"}])
    }
    fn proposal(store: &mut Store, run: &Run) -> Proposal {
        store
            .create_proposal(
                &run.id,
                &run.generation,
                vec!["fn main() { improved(); }".to_owned()],
                "Improve code",
            )
            .unwrap()
    }

    #[test]
    fn task_draft_and_receipt_roll_back_together_and_cancellation_fences_retries() -> Result<()> {
        use super::task::{Command, Invocation, Outcome, TaskInput};
        let project = Project::new();
        let mut store = project.open();
        let command = Command {
            thread: "thread",
            operation: "start",
            fingerprint: "one".into(),
        };
        let actor = protocol::Actor::agent("owner", "review", Some("Reviewer"));
        let document_id = DocumentId::from(Uuid::new_v4());
        let version = Version::parse(&format!("{}:AA==", Uuid::new_v4()))?;
        let context =
            json!({"file_id":document_id,"thread_id":"thread","version":version,"actor":actor});
        let (run, _) = store.start_task(
            &command,
            TaskInput {
                capture: WorkspaceCapture {
                    path: ProjectPath::try_from("src/main.rs".to_owned())?,
                    text: "original".into(),
                    document_id,
                    version,
                },
                actor_id: "review".into(),
                prompt: "review".into(),
                context: &context,
            },
        )?;
        assert_eq!(json!(store.get_run(&run.id)?.actor), json!(actor));
        assert_eq!(
            store
                .events(&run.session_id)?
                .iter()
                .find(|event| event.kind == "run.started")
                .context("missing start")?
                .payload["actor"],
            json!(actor)
        );
        let read = Invocation {
            turn: 1,
            call_id: "r".into(),
            name: "read_file".into(),
            arguments: json!({"file_id":document_id}),
        };
        let result = store.invocation_result(
            &run.id,
            "0",
            &read,
            Outcome::Read(json!({"text":"original"})),
        )?;
        let replay = store.invocation_result(&run.id, "0", &read, Outcome::Denied("changed"))?;
        assert_eq!(result, replay);
        let changed = Invocation {
            arguments: json!({"file_id":"different"}),
            ..read
        };
        assert!(
            store
                .invocation_result(&run.id, "0", &changed, Outcome::Denied("changed"))
                .is_err()
        );
        let receipt = result["receipt_id"].as_str().context("read receipt")?;
        let call = Invocation {
            turn: 2,
            call_id: "draft".into(),
            name: "propose_patch".into(),
            arguments: json!({"read_receipt":receipt,"text":"new","reason":"clarify"}),
        };
        let draft = || Outcome::Draft {
            read_receipt: receipt.into(),
            text: "new".into(),
            reason: "clarify".into(),
        };
        let count = store.events(&run.session_id)?.len();
        store.connection.execute_batch(
            "CREATE TEMP TRIGGER reject_receipt BEFORE INSERT ON task_invocations
                BEGIN SELECT RAISE(ABORT,'injected failure'); END;",
        )?;
        let error = store
            .invocation_result(&run.id, "0", &call, draft())
            .err()
            .context("expected rollback")?;
        assert!(error.to_string().contains("injected failure"));
        assert_eq!(store.events(&run.session_id)?.len(), count);
        assert!(store.proposals(&run.session_id)?.is_empty());
        store
            .connection
            .execute_batch("DROP TRIGGER reject_receipt;")?;
        let cancel = Command {
            thread: "thread",
            operation: "cancel",
            fingerprint: "two".into(),
        };
        store.cancel_task(&cancel, &run.id, "0", &context)?;
        let late = store
            .invocation_result(&run.id, "0", &call, draft())
            .err()
            .context("expected fencing")?;
        assert!(late.to_string().starts_with("stale_generation:"));
        assert!(store.proposals(&run.session_id)?.is_empty());
        assert_eq!(store.events(&run.session_id)?.len(), count + 1);
        Ok(())
    }

    #[test]
    fn legacy_run_grants_are_recovered_only_when_absent_from_the_actor() -> Result<()> {
        use protocol::{Actor, Grants, Permission};

        let project = Project::new();
        let mut store = project.open();
        let (session, snapshot) = setup(&mut store);
        let run = start(&mut store, &session, &snapshot, "legacy");
        // Substitute historical manifests in this isolated fixture.
        store
            .connection
            .execute_batch("DROP TRIGGER run_identity_immutable")?;
        let actor = Actor::agent("owner", "fixture", None);
        let legacy = json!({"kind":"agent","id":actor.id,"name":actor.name});
        let grants = json!({"allow_read_file":true});
        let context_hash = put_blob(
            &store.connection,
            &serde_json::to_vec(&json!({"grants":grants}))?,
        )?;
        for (manifest, can_read) in [
            (
                json!({"actor":legacy,"access":{"role":"agent","grants":grants}}),
                true,
            ),
            (json!({"actor":legacy,"context_hash":context_hash}), true),
            (json!({"actor":actor,"context_hash":context_hash}), false),
        ] {
            let hash = put_blob(&store.connection, &serde_json::to_vec(&manifest)?)?;
            store.connection.execute(
                "UPDATE runs SET request_manifest_hash=? WHERE id=?",
                params![hash, run.id],
            )?;
            let restored = store.get_run(&run.id)?;
            assert_eq!(
                restored.agent()?.grants.enabled(Permission::ReadFile),
                can_read
            );
            let mut wire = json!(restored);
            wire["access"] = json!({"role":"human","grants":Grants::HUMAN});
            let decoded: Run = serde_json::from_value(wire)?;
            assert_eq!(decoded.agent()?.grants, restored.agent()?.grants);
            assert!(!decoded.agent()?.grants.enabled(Permission::ProposeEdit));
        }
        Ok(())
    }

    #[test]
    fn failed_context_write_rolls_back_run_manifest_and_events() -> Result<()> {
        let project = Project::new();
        let mut store = project.open();
        let (session, snapshot) = setup(&mut store);
        let input: StartParams = serde_json::from_value(
            json!({"session_id":session.id,"snapshot_id":snapshot.id,"agent_id":"fixture","prompt":"explain"}),
        )?;
        let count = store.events(&session.id)?.len();
        store.connection.execute_batch(
            "CREATE TEMP TRIGGER reject_context BEFORE INSERT ON events
             WHEN NEW.kind='run.context_pinned'
             BEGIN SELECT RAISE(ABORT,'injected context failure'); END;",
        )?;
        let context = json!({"version":"view","selection":{"threads":[]}});
        let error = store
            .start_with_context(&input, &context)
            .expect_err("context trigger must abort");
        assert!(error.to_string().contains("injected context failure"));
        assert_eq!(store.events(&session.id)?.len(), count);
        assert_eq!(
            store
                .connection
                .query_row("SELECT COUNT(*) FROM runs", [], |row| row.get::<_, i64>(0))?,
            0
        );
        store
            .connection
            .execute_batch("DROP TRIGGER reject_context")?;
        let run = store.start_with_context(&input, &context)?;
        assert_eq!(store.run_context(&run.id)?, context);
        Ok(())
    }

    #[test]
    fn replay_rejects_a_valid_blob_from_a_different_event() -> Result<()> {
        let project = Project::new();
        let mut store = project.open();
        let (session, snapshot) = setup(&mut store);
        let input: StartParams = serde_json::from_value(
            json!({"session_id":session.id,"snapshot_id":snapshot.id,"agent_id":"fixture","prompt":"explain"}),
        )?;
        let run = store.start_with_context(&input, &json!({"version":"view"}))?;
        store
            .connection
            .execute_batch("DROP TRIGGER events_no_update")?;
        store.connection.execute(
            "UPDATE events SET payload_hash=(SELECT payload_hash FROM events WHERE run_id=?1 AND kind='run.started')
             WHERE run_id=?1 AND kind='run.context_pinned'",
            [&run.id],
        )?;
        let error = store
            .run_context(&run.id)
            .expect_err("misdirected evidence must fail");
        assert!(error.to_string().contains("differs from request manifest"));
        Ok(())
    }

    #[test]
    fn canonical_prepare_and_journal_admission_are_atomic() {
        let project = Project::new();
        let mut store = project.open();
        let _assignments = assignment::Assignments::open(&project.db).unwrap();
        let (session, snapshot) = setup(&mut store);
        let run = start(&mut store, &session, &snapshot, "change");
        let proposal = proposal(&mut store, &run);
        store.connection.execute_batch("CREATE TEMP TRIGGER deny_commit BEFORE INSERT ON canonical_commits BEGIN SELECT RAISE(ABORT,'injected journal failure'); END;").unwrap();
        let input = json!({"op_id":"commit-1","proposal_id":proposal.id});
        assert!(
            store
                .prepare_canonical_proposal(&proposal.id, "commit-1", &input, &json!({}))
                .is_err()
        );
        let unchanged = store.get_proposal(&proposal.id).unwrap();
        assert_eq!(unchanged.status, "proposed");
        assert!(unchanged.apply_token.is_none());
        assert!(
            !store
                .events(&session.id)
                .unwrap()
                .iter()
                .any(|e| e.kind == "proposal.prepared")
        );
        store
            .connection
            .execute_batch("DROP TRIGGER deny_commit;")
            .unwrap();
        let intent = store
            .prepare_canonical_proposal(&proposal.id, "commit-1", &input, &json!({}))
            .unwrap();
        assert_eq!(
            store
                .get_proposal(&proposal.id)
                .unwrap()
                .apply_token
                .as_deref(),
            intent["apply_token"].as_str()
        );
        assert_eq!(
            store
                .connection
                .query_row("SELECT count(*) FROM canonical_commits", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn acp_conversation_replay_excludes_oversized_nonconversation_manifests() {
        let project = Project::new();
        let mut store = project.open();
        let (session, snapshot) = setup(&mut store);
        let run = start(&mut store, &session, &snapshot, "explain");
        store
            .record_tool_event(
                &run.id,
                &run.generation,
                "acp.request_prepared",
                &json!({"history":"x".repeat(MAX_FRAME_BYTES-2048)}),
            )
            .unwrap();
        store
            .complete_run(&run.id, &run.generation, "answer", &messages())
            .unwrap();
        let page = store.event_page(&session.id, "0", 100, true).unwrap();
        assert_eq!(page["events"].as_array().unwrap().len(), 2);
        assert_eq!(page["events"][0]["kind"], "run.started");
        assert_eq!(page["events"][1]["kind"], "run.completed");
        assert_eq!(page["done"], true);
        assert!(store.event_page(&session.id, "0", 100, false).is_err());
    }

    #[test]
    fn captures_dirty_text_without_touching_disk_and_keeps_newline_metadata_separate() {
        let project = Project::new();
        let mut store = project.open();
        let (session, first) = setup(&mut store);
        let mut second_input = input(&session.id);
        second_input.endofline = false;
        second_input.fileformat = FileFormat::Dos;
        let second = store.capture(second_input).unwrap();
        assert_eq!(first.blob_hash(), second.blob_hash());
        assert_ne!(first.id, second.id);
        assert_ne!(first.endofline(), second.endofline());
        let loaded = store.snapshot(&second.id).unwrap();
        assert_eq!(first.text(), format!("{}\n", loaded.text()));
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(&second).unwrap()
        );

        assert_ne!(first.text_hash(), loaded.text_hash());
        let canonical = store
            .capture_workspace(
                session.id,
                WorkspaceCapture {
                    path: ProjectPath::try_from("src/main.rs".to_owned()).unwrap(),
                    document_id: Uuid::new_v4().into(),
                    version: Version::parse(&format!("{}:AA==", Uuid::new_v4())).unwrap(),
                    text: first.text().to_owned(),
                },
            )
            .unwrap();
        let restored = store.snapshot(&canonical.id).unwrap();
        assert_eq!(restored.binding(), canonical.binding());
        assert!(restored.lease().is_none());
        assert_eq!(restored.text_hash(), first.text_hash());
        let wire = json!(restored);
        assert!(wire.get("lease").is_none());
        assert_eq!(wire["lines"], json!([first.body(), ""]));
        assert_eq!(canonical.text(), first.text());
        assert_ne!(canonical.blob_hash(), first.blob_hash());
        assert_eq!(
            fs::read_to_string(project.root.join("src/main.rs")).unwrap(),
            "original disk contents\n"
        );
        assert!(
            store
                .connection
                .execute("UPDATE snapshots SET path='changed'", [])
                .is_err()
        );
        assert!(
            store
                .connection
                .execute("UPDATE events SET kind='changed'", [])
                .is_err()
        );
    }

    #[test]
    fn legacy_workspace_binding_takes_precedence_over_synthetic_lease() -> Result<()> {
        let project = Project::new();
        let mut store = project.open();
        let session = store.create_session("legacy")?;
        let mut capture = input(&session.id);
        capture.lease.editor_id = format!("workspace:{}", Uuid::new_v4());
        capture.endofline = false;
        capture.lines = vec!["한🙂".into(), String::new(), String::new()];
        let legacy = store.capture(capture)?;
        let document = DocumentId::from(Uuid::new_v4());
        let version = Version::parse(&format!("{}:AA==", Uuid::new_v4()))?;
        store.connection.execute(
            "INSERT INTO snapshot_sources VALUES (?,?,?)",
            params![
                legacy.id.to_string(),
                document.to_string(),
                version.to_string()
            ],
        )?;
        drop(store);
        let restored = project.open().snapshot(&legacy.id)?;
        assert_eq!(restored.binding(), Some((document, &version)));
        assert!(restored.lease().is_none());
        assert_eq!(restored.text(), "한🙂\n\n");
        assert_eq!(restored.blob_hash(), legacy.blob_hash());
        Ok(())
    }

    #[test]
    fn rejects_wrong_root_before_recovery() {
        let project = Project::new();
        let mut store = project.open();
        let (session, snapshot) = setup(&mut store);
        let run = start(&mut store, &session, &snapshot, "test");
        drop(store);
        let other = project.directory.join("other");
        fs::create_dir_all(&other).unwrap();
        let error = Store::open(&project.db, &other).err().unwrap().to_string();
        assert!(error.starts_with("root_mismatch:"));
        let store = project.open();
        assert_eq!(store.get_run(&run.id).unwrap().status, "interrupted");
    }

    #[test]
    fn completed_structured_history_is_scoped_and_not_duplicated() {
        let project = Project::new();
        let mut store = project.open();
        let (a, sa) = setup(&mut store);
        let (b, sb) = setup(&mut store);
        let run = start(&mut store, &a, &sa, "history marker");
        store
            .complete_run(&run.id, &run.generation, "answer", &messages())
            .unwrap();
        let count = store.events(&a.id).unwrap().len();
        store
            .complete_run(&run.id, &run.generation, "answer", &messages())
            .unwrap();
        assert_eq!(store.events(&a.id).unwrap().len(), count);
        assert_eq!(store.history(&a.id).unwrap(), messages());
        assert_eq!(store.history(&b.id).unwrap(), json!([]));
        let run = start(&mut store, &a, &sa, "will fail");
        store
            .fail_run(&run.id, &run.generation, "agent failed")
            .unwrap();
        assert_eq!(store.history(&a.id).unwrap(), messages());
        let bad = StartParams {
            acp_prompt_key: None,
            selection: None,
            session_id: a.id,
            snapshot_id: sb.id,
            prompt: "wrong snapshot".into(),
            agent_id: "fixture".into(),
        };
        assert!(
            store
                .start_with_context(&bad, &Value::Null)
                .unwrap_err()
                .to_string()
                .contains("different session")
        );
    }

    #[test]
    fn one_running_run_per_session_and_cancel_fences_late_events() {
        let project = Project::new();
        let mut store = project.open();
        let (session, snapshot) = setup(&mut store);
        let run = start(&mut store, &session, &snapshot, "first");
        let duplicate = StartParams {
            acp_prompt_key: None,
            selection: None,
            session_id: session.id,
            snapshot_id: snapshot.id,
            prompt: "second".into(),
            agent_id: "fixture".into(),
        };
        assert!(
            store
                .start_with_context(&duplicate, &Value::Null)
                .unwrap_err()
                .to_string()
                .starts_with("busy:")
        );
        let cancelled = store.cancel_run(&run.id).unwrap();
        assert_eq!(cancelled.generation, "1");
        let count = store.events(&session.id).unwrap().len();
        assert_eq!(store.cancel_run(&run.id).unwrap().generation, "1");
        assert!(
            store
                .record_tool_event(&run.id, "0", "tool.result", &json!({"late":true}))
                .unwrap_err()
                .to_string()
                .starts_with("stale_generation:")
        );
        assert!(
            store
                .complete_run(&run.id, "0", "late", &messages())
                .is_err()
        );
        assert_eq!(store.events(&session.id).unwrap().len(), count);
        assert_eq!(store.history(&session.id).unwrap(), json!([]));
        start(&mut store, &session, &snapshot, "new attempt");
    }

    #[test]
    fn receipt_token_is_idempotent_and_validates_the_reported_hash() {
        let project = Project::new();
        let mut store = project.open();
        let (session, snapshot) = setup(&mut store);
        let run = start(&mut store, &session, &snapshot, "edit");
        let p = proposal(&mut store, &run);
        store
            .complete_run(&run.id, "0", "proposal ready", &messages())
            .unwrap();
        let prepared = store.prepare_proposal(&p.id).unwrap();
        let token = prepared.apply_token.unwrap();
        assert_eq!(
            store
                .prepare_proposal(&p.id)
                .unwrap()
                .apply_token
                .as_deref(),
            Some(token.as_str())
        );
        assert!(
            store
                .record_proposal(&p.id, "wrong", "applied", None, None)
                .is_err()
        );
        assert!(
            store
                .record_proposal(&p.id, &token, "applied", Some(&hash_bytes(b"wrong")), None)
                .is_err()
        );
        assert_eq!(store.get_proposal(&p.id).unwrap().status, "applying");
        let expected = hash_bytes(p.replacement_lines.join("\n").as_bytes());
        assert_eq!(
            store
                .record_proposal(&p.id, &token, "applied", Some(&expected), None)
                .unwrap()
                .status,
            "applied"
        );
        let count = store.events(&session.id).unwrap().len();
        store
            .record_proposal(&p.id, &token, "applied", Some(&expected), None)
            .unwrap();
        assert_eq!(store.events(&session.id).unwrap().len(), count);
        assert!(
            store
                .record_proposal(&p.id, &token, "failed", None, Some("different"))
                .unwrap_err()
                .to_string()
                .starts_with("receipt_mismatch:")
        );
    }

    #[test]
    fn already_admitted_effect_can_report_after_cancellation() {
        let project = Project::new();
        let mut store = project.open();
        let (session, snapshot) = setup(&mut store);
        let run = start(&mut store, &session, &snapshot, "edit");
        let p = proposal(&mut store, &run);
        let token = store.prepare_proposal(&p.id).unwrap().apply_token.unwrap();
        store.cancel_run(&run.id).unwrap();
        let expected = hash_bytes(p.replacement_lines.join("\n").as_bytes());
        assert_eq!(
            store
                .record_proposal(&p.id, &token, "applied", Some(&expected), None)
                .unwrap()
                .status,
            "applied"
        );
        assert_eq!(store.get_run(&run.id).unwrap().status, "cancelled");
    }

    #[test]
    fn startup_interrupts_run_and_preserves_unknown_effect_without_replay() {
        let project = Project::new();
        let mut store = project.open();
        let (session, snapshot) = setup(&mut store);
        let run = start(&mut store, &session, &snapshot, "unfinished");
        let p = proposal(&mut store, &run);
        let token = store.prepare_proposal(&p.id).unwrap().apply_token.unwrap();
        drop(store);
        let mut store = project.open();
        assert_eq!(store.get_run(&run.id).unwrap().status, "interrupted");
        assert_eq!(store.history(&session.id).unwrap(), json!([]));
        let unknown = store.get_proposal(&p.id).unwrap();
        assert_eq!(unknown.status, "unknown");
        assert_eq!(unknown.apply_token.as_deref(), Some(token.as_str()));
        assert!(store.prepare_proposal(&p.id).is_err());
        let count = store.events(&session.id).unwrap().len();
        drop(store);
        let mut store = project.open();
        assert_eq!(store.events(&session.id).unwrap().len(), count);
        let expected = hash_bytes(p.replacement_lines.join("\n").as_bytes());
        assert_eq!(
            store
                .record_proposal(
                    &p.id,
                    &token,
                    "applied",
                    Some(&expected),
                    Some("late actual receipt")
                )
                .unwrap()
                .status,
            "applied"
        );
    }

    #[test]
    fn invalid_capture_inputs_cannot_enter_history() {
        let project = Project::new();
        let mut store = project.open();
        let session = store.create_session("validation").unwrap();
        for path in [
            "../outside",
            "src/../main.rs",
            "/absolute",
            "src//main.rs",
            "src\\main.rs",
            "src/./main.rs",
        ] {
            assert!(ProjectPath::try_from(path.to_owned()).is_err(), "{path}");
        }
        for lines in [
            vec![],
            vec!["embedded\nline".into()],
            vec!["null\0byte".into()],
            vec!["x".repeat(MAX_BUFFER_BYTES + 1)],
        ] {
            let mut p = input(&session.id);
            p.lines = lines;
            assert!(store.capture(p).is_err());
        }
        for generation in ["01", "-1", "1.0", "", "18446744073709551616"] {
            let mut p = input(&session.id);
            p.lease.generation = generation.into();
            assert!(store.capture(p).is_err());
        }
        assert_eq!(store.events(&session.id).unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn capture_rejects_symlinked_files_and_parent_directories() {
        use std::os::unix::fs::symlink;
        let project = Project::new();
        let mut store = project.open();
        let session = store.create_session("links").unwrap();
        symlink(
            project.root.join("src/main.rs"),
            project.root.join("link.rs"),
        )
        .unwrap();
        symlink(project.root.join("src"), project.root.join("linked")).unwrap();
        for path in ["link.rs", "linked/main.rs"] {
            let mut p = input(&session.id);
            p.path = ProjectPath::try_from(path.to_owned()).unwrap();
            assert!(store.capture(p).is_err());
        }
    }

    #[test]
    fn request_manifest_retains_exact_snapshot_and_completed_history_dependency() {
        let project = Project::new();
        let mut store = project.open();
        let (session, snapshot) = setup(&mut store);
        let first = start(&mut store, &session, &snapshot, "first");
        store
            .complete_run(&first.id, "0", "answer", &messages())
            .unwrap();
        let second = start(&mut store, &session, &snapshot, "second");
        let manifest_bytes: Vec<u8> = store
            .connection
            .query_row(
                "SELECT b.bytes FROM runs r JOIN blobs b ON b.hash=r.request_manifest_hash WHERE r.id=?",
                [&second.id],
                |r| r.get(0),
            )
            .unwrap();
        let manifest: Value = serde_json::from_slice(&manifest_bytes).unwrap();
        assert_eq!(manifest["snapshot_id"], json!(snapshot.id));
        assert_eq!(manifest["prompt"], "second");
        let history_bytes: Vec<u8> = store
            .connection
            .query_row(
                "SELECT bytes FROM blobs WHERE hash=?",
                [manifest["history_hash"].as_str().unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&history_bytes).unwrap(),
            messages()
        );
        let parent_count: i64 = store
            .connection
            .query_row(
                "SELECT count(*) FROM event_parents WHERE event_id=(SELECT started_event_id FROM runs WHERE id=?)",
                [&second.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(parent_count, 2);
    }

    #[test]
    fn search_uses_root_bound_events_and_literal_terms() {
        let project = Project::new();
        let mut store = project.open();
        let (a, sa) = setup(&mut store);
        let (b, sb) = setup(&mut store);
        let run = start(&mut store, &a, &sa, "kumquat cache");
        store.fail_run(&run.id, "0", "unavailable").unwrap();
        start(&mut store, &b, &sb, "banana parser");
        let results = store.search("kumquat", 10).unwrap();
        assert!(!results.is_empty());
        assert!(results.iter().all(|e| e.session_id == a.id));
        assert!(store.search("kumquat OR banana", 10).unwrap().is_empty());
        assert!(store.search("", 10).is_err());
        assert!(store.search("cache", 0).is_err());
    }

    #[test]
    fn failed_or_unstructured_completion_cannot_pollute_history() {
        let project = Project::new();
        let mut store = project.open();
        let (session, snapshot) = setup(&mut store);
        let run = start(&mut store, &session, &snapshot, "test");
        assert!(
            store
                .complete_run(&run.id, "0", "answer", &json!(["unstructured text"]))
                .is_err()
        );
        assert_eq!(store.get_run(&run.id).unwrap().status, "running");
        assert_eq!(store.history(&session.id).unwrap(), json!([]));
        let violations: i64 = store
            .connection
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(violations, 0);
    }

    #[test]
    fn oversized_encoded_proposal_rolls_back_all_admission_changes() {
        let project = Project::new();
        let mut store = project.open();
        let session = store.create_session("Escaped proposal").unwrap();
        let mut capture = input(&session.id);
        capture.lines = vec!["\u{1}".repeat(MAX_BUFFER_BYTES)];
        let snapshot = store.capture(capture).unwrap();
        let run = start(&mut store, &session, &snapshot, "propose a replacement");
        let events_before = store.events(&session.id).unwrap().len();
        let head_before = run_last_event(&store.connection, &run.id).unwrap();
        let blobs_before: i64 = store
            .connection
            .query_row("SELECT count(*) FROM blobs", [], |r| r.get(0))
            .unwrap();

        // Each buffer respects the raw 1 MiB limit; together their JSON-escaped
        // representation exceeds 12 MiB before the enclosing proposal metadata.
        let error = store
            .create_proposal(
                &run.id,
                "0",
                vec!["\u{2}".repeat(MAX_BUFFER_BYTES)],
                "replace control characters",
            )
            .unwrap_err();
        assert!(error.to_string().contains("serialized proposal exceeds"));
        assert!(store.proposals(&session.id).unwrap().is_empty());
        assert_eq!(store.events(&session.id).unwrap().len(), events_before);
        assert_eq!(
            run_last_event(&store.connection, &run.id).unwrap(),
            head_before
        );
        let blobs_after: i64 = store
            .connection
            .query_row("SELECT count(*) FROM blobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(blobs_after, blobs_before);
        assert_eq!(store.get_run(&run.id).unwrap().status, "running");
        assert_eq!(store.get_run(&run.id).unwrap().generation, "0");
    }

    #[test]
    fn oversized_completed_run_rolls_back_history_and_leaves_run_running() {
        let project = Project::new();
        let mut store = project.open();
        let (session, snapshot) = setup(&mut store);
        let prompt = "p".repeat(MAX_BUFFER_BYTES);
        let run = start(&mut store, &session, &snapshot, &prompt);
        let events_before = store.events(&session.id).unwrap().len();
        let head_before = run_last_event(&store.connection, &run.id).unwrap();
        let blobs_before: i64 = store
            .connection
            .query_row("SELECT count(*) FROM blobs", [], |r| r.get(0))
            .unwrap();
        // The completion event alone fits. The returned Run also includes its
        // original prompt, making the complete response too large.
        let answer = "a".repeat(MAX_FRAME_BYTES - MAX_BUFFER_BYTES / 2);
        let error = store
            .complete_run(&run.id, "0", &answer, &messages())
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("serialized completed run exceeds")
        );
        let current = store.get_run(&run.id).unwrap();
        assert_eq!(current.status, "running");
        assert_eq!(current.generation, "0");
        assert!(current.answer.is_none());
        assert_eq!(store.history(&session.id).unwrap(), json!([]));
        assert_eq!(store.events(&session.id).unwrap().len(), events_before);
        assert_eq!(
            run_last_event(&store.connection, &run.id).unwrap(),
            head_before
        );
        let blobs_after: i64 = store
            .connection
            .query_row("SELECT count(*) FROM blobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(blobs_after, blobs_before);
    }
}
