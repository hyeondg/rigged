-- Agentic Neovim: proposed independent local storage schema, version 1.
-- This is an architecture reference, not DeltaDB's schema or a working plugin.
-- 18 application tables, plus one rebuildable FTS5 virtual table.
-- Requires SQLite with FTS5. Enable foreign_keys and recursive_triggers on EVERY
-- connection. Recursive triggers ensure INSERT OR REPLACE cannot silently
-- delete an immutable record before inserting a replacement.
PRAGMA foreign_keys = ON;
PRAGMA recursive_triggers = ON;
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;
PRAGMA user_version = 1;

-- HOST CONTRACTS WHICH SQL ALONE DOES NOT IMPLEMENT
-- 1. Verify SHA-256(content) before inserting blobs. Hash canonical manifest
--    bytes; verify manifest_entries describe exactly that manifest. SQL checks
--    hash shape and byte length, not the cryptographic digest.
-- 2. Insert an event and its complete causal-parent set in one transaction.
--    Edges below prohibit cycles, but the host must prohibit adding new parents
--    to an event after its publication. local_order is arrival order only.
-- 3. Publish a complete manifest by inserting its snapshot in the same
--    transaction. Entries cannot change or be appended after publication.
-- 4. Workspace generation is a database coordination token, not Neovim's
--    changedtick. The host must execute the CAS contract documented at the end.
-- 5. File effects and SQLite commits are NOT one atomic transaction. Record
--    intent first, apply with editor/file preconditions, then record outcomes.
--    A crash can leave unknown outcomes. Each file has an independent outcome.
-- 6. State columns are projections of events. The host validates transitions,
--    event kinds, cross-record semantics, and aggregate proposal status.
-- 7. Persistent content is scoped by project. Authorization and filesystem
--    confinement still belong to the host; SQL path checks are not a sandbox.

CREATE TABLE blobs (
    hash TEXT NOT NULL PRIMARY KEY
        CHECK(length(hash) = 64 AND hash NOT GLOB '*[^0-9a-f]*'),
    media_type TEXT NOT NULL,
    byte_length INTEGER NOT NULL CHECK(byte_length >= 0),
    content BLOB NOT NULL CHECK(length(content) = byte_length)
);

CREATE TABLE actors (
    actor_id TEXT NOT NULL PRIMARY KEY,
    kind TEXT NOT NULL CHECK(kind IN ('human', 'agent', 'system', 'unknown')),
    display_name TEXT NOT NULL
);

CREATE TABLE projects (
    project_id TEXT NOT NULL PRIMARY KEY,
    display_name TEXT NOT NULL,
    -- A local project ID survives repository moves; remote URLs are metadata.
    git_remote_hint TEXT
);

CREATE TABLE workspaces (
    workspace_id TEXT NOT NULL PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(project_id),
    root_uri TEXT NOT NULL,
    generation INTEGER NOT NULL DEFAULT 0 CHECK(generation >= 0),
    current_snapshot_id TEXT,
    forked_from_snapshot_id TEXT,
    UNIQUE(project_id, workspace_id),
    FOREIGN KEY(project_id, workspace_id, current_snapshot_id)
        REFERENCES snapshots(project_id, workspace_id, snapshot_id),
    FOREIGN KEY(project_id, forked_from_snapshot_id)
        REFERENCES snapshots(project_id, snapshot_id)
);

CREATE TABLE sessions (
    session_id TEXT NOT NULL PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(project_id),
    owner_actor_id TEXT REFERENCES actors(actor_id),
    parent_session_id TEXT,
    title TEXT NOT NULL,
    UNIQUE(project_id, session_id),
    FOREIGN KEY(project_id, parent_session_id)
        REFERENCES sessions(project_id, session_id)
);

CREATE TABLE events (
    -- Only local pagination / delivery uses this counter. It is not causality.
    local_order INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id TEXT NOT NULL UNIQUE,
    project_id TEXT NOT NULL REFERENCES projects(project_id),
    workspace_id TEXT,
    session_id TEXT,
    -- NULL means unattributed. A buffer callback does not establish humanity.
    actor_id TEXT REFERENCES actors(actor_id),
    producer_id TEXT NOT NULL,
    producer_sequence INTEGER NOT NULL CHECK(producer_sequence > 0),
    kind TEXT NOT NULL,
    schema_version INTEGER NOT NULL CHECK(schema_version > 0),
    payload_hash TEXT NOT NULL REFERENCES blobs(hash),
    recorded_at TEXT NOT NULL,
    UNIQUE(project_id, event_id),
    UNIQUE(project_id, producer_id, producer_sequence),
    FOREIGN KEY(project_id, workspace_id)
        REFERENCES workspaces(project_id, workspace_id),
    FOREIGN KEY(project_id, session_id)
        REFERENCES sessions(project_id, session_id)
);

CREATE TABLE event_parents (
    project_id TEXT NOT NULL,
    event_id TEXT NOT NULL,
    parent_event_id TEXT NOT NULL,
    PRIMARY KEY(event_id, parent_event_id),
    CHECK(event_id <> parent_event_id),
    FOREIGN KEY(project_id, event_id) REFERENCES events(project_id, event_id),
    FOREIGN KEY(project_id, parent_event_id) REFERENCES events(project_id, event_id)
);
CREATE INDEX event_parents_reverse ON event_parents(parent_event_id, event_id);

CREATE TABLE file_versions (
    file_version_id TEXT NOT NULL PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(project_id),
    -- Stable logical identity is separate from a path, which can be renamed.
    logical_file_id TEXT NOT NULL,
    content_hash TEXT NOT NULL REFERENCES blobs(hash),
    observed_event_id TEXT NOT NULL,
    origin TEXT NOT NULL CHECK(origin IN
        ('filesystem_unknown', 'editor_unknown', 'instrumented_tool')),
    -- Content hashes describe this representation. Equal editor text does not
    -- imply equal disk bytes when encoding or line-ending conversion differs.
    content_representation TEXT NOT NULL CHECK(content_representation IN
        ('editor_text_lf_utf8', 'disk_bytes', 'tool_text_lf_utf8')),
    encoding TEXT NOT NULL,
    line_endings TEXT NOT NULL CHECK(line_endings IN ('lf', 'crlf', 'mixed', 'none')),
    final_newline INTEGER NOT NULL CHECK(final_newline IN (0, 1)),
    -- Include an editor-incarnation ID: buffer numbers / changedticks are local.
    -- Capture-event metadata also records fileformat/fileencoding/endofline and
    -- fixendofline when relevant; serialization to disk is a separate effect.
    editor_instance_id TEXT,
    buffer_number INTEGER,
    attachment_generation INTEGER,
    changedtick INTEGER,
    UNIQUE(project_id, file_version_id),
    UNIQUE(file_version_id, content_hash),
    CHECK((editor_instance_id IS NULL AND buffer_number IS NULL
            AND attachment_generation IS NULL AND changedtick IS NULL)
        OR (editor_instance_id IS NOT NULL AND buffer_number IS NOT NULL
            AND buffer_number >= 0 AND attachment_generation IS NOT NULL
            AND attachment_generation >= 0 AND changedtick IS NOT NULL AND changedtick >= 0)),
    CHECK(origin <> 'editor_unknown' OR editor_instance_id IS NOT NULL),
    FOREIGN KEY(project_id, observed_event_id) REFERENCES events(project_id, event_id)
);

CREATE TABLE manifests (
    manifest_id TEXT NOT NULL PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(project_id),
    -- Canonical path/content/mode mapping; semantic agreement is host-validated.
    manifest_blob_hash TEXT NOT NULL REFERENCES blobs(hash),
    UNIQUE(project_id, manifest_id)
);

CREATE TABLE manifest_entries (
    project_id TEXT NOT NULL,
    manifest_id TEXT NOT NULL,
    relative_path TEXT NOT NULL,
    file_version_id TEXT NOT NULL,
    file_mode TEXT NOT NULL CHECK(file_mode IN ('regular', 'executable', 'symlink')),
    PRIMARY KEY(manifest_id, relative_path),
    CHECK(relative_path <> '' AND relative_path NOT IN ('.', '..')
        AND substr(relative_path, 1, 1) <> '/'
        AND instr(relative_path, char(92)) = 0
        AND relative_path NOT LIKE '../%'
        AND relative_path NOT LIKE '%/../%'
        AND relative_path NOT LIKE '%/..'),
    FOREIGN KEY(project_id, manifest_id) REFERENCES manifests(project_id, manifest_id),
    FOREIGN KEY(project_id, file_version_id)
        REFERENCES file_versions(project_id, file_version_id)
);

CREATE TABLE snapshots (
    snapshot_id TEXT NOT NULL PRIMARY KEY,
    project_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    generation INTEGER NOT NULL CHECK(generation >= 0),
    manifest_id TEXT NOT NULL,
    capture_event_id TEXT NOT NULL,
    -- Optional Git revision is context, not the snapshot's complete identity.
    git_commit_id TEXT,
    captured_at TEXT NOT NULL,
    UNIQUE(project_id, snapshot_id),
    UNIQUE(project_id, workspace_id, snapshot_id),
    UNIQUE(workspace_id, generation),
    FOREIGN KEY(project_id, workspace_id)
        REFERENCES workspaces(project_id, workspace_id),
    FOREIGN KEY(project_id, manifest_id) REFERENCES manifests(project_id, manifest_id),
    FOREIGN KEY(project_id, capture_event_id) REFERENCES events(project_id, event_id)
);

CREATE TABLE runs (
    run_id TEXT NOT NULL PRIMARY KEY,
    project_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    start_snapshot_id TEXT NOT NULL,
    status TEXT NOT NULL CHECK(status IN
        ('created', 'running', 'waiting_for_apply', 'cancel_requested',
         'completed', 'cancelled', 'failed', 'interrupted')),
    -- Increment on cancellation/supersession/resume according to host policy.
    -- Requests capture this epoch; late responses may be logged but cannot
    -- advance the active run unless their captured generation still matches.
    generation INTEGER NOT NULL DEFAULT 0 CHECK(generation >= 0),
    -- Host-owned opaque checkpoint, potentially containing native Rig messages.
    -- A checkpoint is not an in-flight Rust Future or proof a tool never ran.
    checkpoint_hash TEXT REFERENCES blobs(hash),
    checkpoint_format TEXT,
    checkpoint_version INTEGER,
    rig_version TEXT,
    provider_name TEXT NOT NULL,
    model_name TEXT NOT NULL,
    terminal_event_id TEXT,
    UNIQUE(project_id, run_id),
    CHECK((checkpoint_hash IS NULL AND checkpoint_format IS NULL
            AND checkpoint_version IS NULL AND rig_version IS NULL)
        OR (checkpoint_hash IS NOT NULL AND checkpoint_format IS NOT NULL
            AND checkpoint_version IS NOT NULL AND checkpoint_version > 0
            AND rig_version IS NOT NULL)),
    CHECK((status IN ('completed', 'cancelled', 'failed', 'interrupted')
            AND terminal_event_id IS NOT NULL)
        OR (status NOT IN ('completed', 'cancelled', 'failed', 'interrupted')
            AND terminal_event_id IS NULL)),
    FOREIGN KEY(project_id, session_id) REFERENCES sessions(project_id, session_id),
    FOREIGN KEY(project_id, workspace_id)
        REFERENCES workspaces(project_id, workspace_id),
    FOREIGN KEY(project_id, workspace_id, start_snapshot_id)
        REFERENCES snapshots(project_id, workspace_id, snapshot_id),
    FOREIGN KEY(project_id, terminal_event_id) REFERENCES events(project_id, event_id)
);

CREATE TABLE model_requests (
    request_id TEXT NOT NULL PRIMARY KEY,
    project_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    run_generation INTEGER NOT NULL CHECK(run_generation >= 0),
    turn_number INTEGER NOT NULL CHECK(turn_number > 0),
    attempt_number INTEGER NOT NULL CHECK(attempt_number > 0),
    snapshot_id TEXT NOT NULL,
    requested_event_id TEXT NOT NULL,
    provider_name TEXT NOT NULL,
    model_name TEXT NOT NULL,
    history_projection_version TEXT NOT NULL,
    -- Complete logical provider-neutral request, excluding credentials.
    -- Preserve structured tool IDs, results and provider-native continuation
    -- data, but do not claim this object equals a provider's HTTP wire format.
    request_blob_hash TEXT NOT NULL REFERENCES blobs(hash),
    -- Optional wire body if the adapter captures it before request publication.
    -- Otherwise record it in a later immutable ProviderRequestSerialized event
    -- linked to request_id. Never retrofit a speculative reconstruction as exact.
    provider_wire_hash TEXT REFERENCES blobs(hash),
    -- Manifest of WHAT THE MODEL RECEIVED: exact excerpt hashes/bytes, source
    -- versions, ranges + coordinate encoding, truncation flags, dependency
    -- hashes, retrieved memory versions, instructions and tool-schema versions.
    -- A broad workspace frontier alone cannot establish actual model exposure.
    context_manifest_hash TEXT NOT NULL REFERENCES blobs(hash),
    UNIQUE(run_id, turn_number, attempt_number),
    UNIQUE(project_id, run_id, request_id),
    FOREIGN KEY(project_id, run_id) REFERENCES runs(project_id, run_id),
    FOREIGN KEY(project_id, snapshot_id) REFERENCES snapshots(project_id, snapshot_id),
    FOREIGN KEY(project_id, requested_event_id) REFERENCES events(project_id, event_id)
);

CREATE TABLE tool_invocations (
    -- Stable host ID, persisted BEFORE executing the operation.
    invocation_id TEXT NOT NULL PRIMARY KEY,
    project_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    request_id TEXT NOT NULL,
    call_ordinal INTEGER NOT NULL CHECK(call_ordinal >= 0),
    -- Provider IDs can repeat in another request; intentionally NOT UNIQUE.
    provider_tool_call_id TEXT,
    tool_name TEXT NOT NULL,
    arguments_hash TEXT NOT NULL REFERENCES blobs(hash),
    result_hash TEXT REFERENCES blobs(hash),
    effect_kind TEXT NOT NULL CHECK(effect_kind IN
        ('read_only', 'idempotent_write', 'non_idempotent')),
    idempotency_key TEXT,
    status TEXT NOT NULL CHECK(status IN
        ('prepared', 'running', 'succeeded', 'failed', 'cancelled', 'unknown')),
    execution_attempts INTEGER NOT NULL DEFAULT 0 CHECK(execution_attempts >= 0),
    prepared_event_id TEXT NOT NULL,
    outcome_event_id TEXT,
    UNIQUE(project_id, run_id, invocation_id),
    UNIQUE(request_id, call_ordinal),
    UNIQUE(run_id, idempotency_key),
    CHECK(status <> 'succeeded' OR result_hash IS NOT NULL),
    CHECK(status NOT IN ('succeeded', 'failed', 'cancelled', 'unknown')
        OR outcome_event_id IS NOT NULL),
    FOREIGN KEY(project_id, run_id, request_id)
        REFERENCES model_requests(project_id, run_id, request_id),
    FOREIGN KEY(project_id, prepared_event_id) REFERENCES events(project_id, event_id),
    FOREIGN KEY(project_id, outcome_event_id) REFERENCES events(project_id, event_id)
);

CREATE TABLE edit_proposals (
    proposal_id TEXT NOT NULL PRIMARY KEY,
    project_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    invocation_id TEXT,
    base_snapshot_id TEXT NOT NULL,
    proposed_event_id TEXT NOT NULL,
    decision_event_id TEXT,
    outcome_event_id TEXT,
    accepted_by_actor_id TEXT REFERENCES actors(actor_id),
    status TEXT NOT NULL CHECK(status IN
        ('proposed', 'accepted', 'applying', 'applied', 'partially_applied',
         'rejected', 'failed', 'reconcile_required')),
    UNIQUE(project_id, proposal_id),
    CHECK(status NOT IN ('accepted', 'applying', 'applied', 'partially_applied')
        OR decision_event_id IS NOT NULL),
    CHECK(status NOT IN ('applied', 'partially_applied', 'rejected', 'failed',
        'reconcile_required') OR outcome_event_id IS NOT NULL),
    FOREIGN KEY(project_id, run_id) REFERENCES runs(project_id, run_id),
    FOREIGN KEY(project_id, run_id, invocation_id)
        REFERENCES tool_invocations(project_id, run_id, invocation_id),
    FOREIGN KEY(project_id, base_snapshot_id) REFERENCES snapshots(project_id, snapshot_id),
    FOREIGN KEY(project_id, proposed_event_id) REFERENCES events(project_id, event_id),
    FOREIGN KEY(project_id, decision_event_id) REFERENCES events(project_id, event_id),
    FOREIGN KEY(project_id, outcome_event_id) REFERENCES events(project_id, event_id)
);

CREATE TABLE edit_files (
    project_id TEXT NOT NULL,
    proposal_id TEXT NOT NULL,
    relative_path TEXT NOT NULL,
    operation TEXT NOT NULL CHECK(operation IN ('create', 'modify', 'delete')),
    expected_file_version_id TEXT,
    expected_content_hash TEXT REFERENCES blobs(hash),
    resulting_content_hash TEXT REFERENCES blobs(hash),
    patch_blob_hash TEXT REFERENCES blobs(hash),
    status TEXT NOT NULL DEFAULT 'proposed' CHECK(status IN
        ('proposed', 'ready', 'applied', 'conflict', 'failed', 'unknown',
         'postcondition_observed')),
    observed_exists INTEGER CHECK(observed_exists IN (0, 1)),
    observed_content_hash TEXT REFERENCES blobs(hash),
    outcome_event_id TEXT,
    error_blob_hash TEXT REFERENCES blobs(hash),
    PRIMARY KEY(proposal_id, relative_path),
    CHECK(relative_path <> '' AND relative_path NOT IN ('.', '..')
        AND substr(relative_path, 1, 1) <> '/'
        AND instr(relative_path, char(92)) = 0
        AND relative_path NOT LIKE '../%'
        AND relative_path NOT LIKE '%/../%'
        AND relative_path NOT LIKE '%/..'),
    CHECK((operation = 'create' AND expected_file_version_id IS NULL
            AND expected_content_hash IS NULL AND resulting_content_hash IS NOT NULL)
        OR (operation = 'modify' AND expected_file_version_id IS NOT NULL
            AND expected_content_hash IS NOT NULL AND resulting_content_hash IS NOT NULL)
        OR (operation = 'delete' AND expected_file_version_id IS NOT NULL
            AND expected_content_hash IS NOT NULL AND resulting_content_hash IS NULL)),
    CHECK((observed_exists IS NULL AND observed_content_hash IS NULL)
        OR (observed_exists IS NOT NULL
            AND ((observed_exists = 0 AND observed_content_hash IS NULL)
                OR (observed_exists = 1 AND observed_content_hash IS NOT NULL)))),
    CHECK(status NOT IN ('applied', 'conflict', 'failed', 'unknown',
        'postcondition_observed') OR outcome_event_id IS NOT NULL),
    -- Matching a recovered hash proves the postcondition, not its author or
    -- exactly-once execution. Preserve that weaker state distinctly.
    CHECK(status <> 'postcondition_observed'
        OR (observed_exists IS NOT NULL
            AND ((operation = 'delete' AND observed_exists = 0)
                OR (operation <> 'delete' AND observed_exists = 1
                    AND observed_content_hash = resulting_content_hash)))),
    FOREIGN KEY(project_id, proposal_id) REFERENCES edit_proposals(project_id, proposal_id),
    FOREIGN KEY(project_id, expected_file_version_id)
        REFERENCES file_versions(project_id, file_version_id),
    FOREIGN KEY(expected_file_version_id, expected_content_hash)
        REFERENCES file_versions(file_version_id, content_hash),
    FOREIGN KEY(project_id, outcome_event_id) REFERENCES events(project_id, event_id)
);

CREATE TABLE memory_documents (
    -- Rebuildable derived data; original events, blobs, snapshots remain primary.
    memory_id TEXT NOT NULL PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(project_id),
    source_event_id TEXT NOT NULL,
    source_snapshot_id TEXT,
    chunk_number INTEGER NOT NULL CHECK(chunk_number >= 0),
    chunker_version TEXT NOT NULL,
    body_hash TEXT NOT NULL REFERENCES blobs(hash),
    body TEXT NOT NULL,
    -- May contain several event IDs, source versions/ranges and derivation data.
    provenance_hash TEXT NOT NULL REFERENCES blobs(hash),
    status TEXT NOT NULL CHECK(status IN ('active', 'superseded', 'invalid')),
    embedding_hash TEXT REFERENCES blobs(hash),
    embedding_model TEXT,
    embedding_dimensions INTEGER,
    UNIQUE(project_id, source_event_id, chunk_number, chunker_version),
    CHECK((embedding_hash IS NULL AND embedding_model IS NULL AND embedding_dimensions IS NULL)
        OR (embedding_hash IS NOT NULL AND embedding_model IS NOT NULL
            AND embedding_dimensions IS NOT NULL AND embedding_dimensions > 0)),
    FOREIGN KEY(project_id, source_event_id) REFERENCES events(project_id, event_id),
    FOREIGN KEY(project_id, source_snapshot_id) REFERENCES snapshots(project_id, snapshot_id)
);

CREATE TABLE delta_outbox (
    outbox_id INTEGER PRIMARY KEY,
    project_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    source_event_id TEXT NOT NULL,
    delta_thread_reference TEXT NOT NULL,
    source TEXT NOT NULL,
    external_id TEXT NOT NULL,
    sequence INTEGER NOT NULL CHECK(sequence > 0),
    turn_sequence INTEGER CHECK(turn_sequence > 0 AND turn_sequence <= sequence),
    record_hash TEXT NOT NULL REFERENCES blobs(hash),
    state TEXT NOT NULL DEFAULT 'pending'
        CHECK(state IN ('pending', 'recorded', 'duplicate', 'fenced')),
    receipt_hash TEXT REFERENCES blobs(hash),
    acknowledgement_scope TEXT CHECK(acknowledgement_scope IN ('local', 'server')),
    attempts INTEGER NOT NULL DEFAULT 0 CHECK(attempts >= 0),
    last_error_hash TEXT REFERENCES blobs(hash),
    UNIQUE(source, external_id, sequence),
    CHECK(state = 'pending' OR receipt_hash IS NOT NULL),
    CHECK(state NOT IN ('recorded', 'duplicate') OR acknowledgement_scope IS NOT NULL),
    FOREIGN KEY(project_id, session_id) REFERENCES sessions(project_id, session_id),
    FOREIGN KEY(project_id, source_event_id) REFERENCES events(project_id, event_id)
);

-- Append-only history. Tables referenced by history cannot be rewritten.
CREATE TRIGGER blobs_no_update BEFORE UPDATE ON blobs
BEGIN SELECT RAISE(ABORT, 'blob content is immutable'); END;
CREATE TRIGGER blobs_no_delete BEFORE DELETE ON blobs
BEGIN SELECT RAISE(ABORT, 'blob content is immutable; GC is outside this schema'); END;
CREATE TRIGGER events_no_update BEFORE UPDATE ON events
BEGIN SELECT RAISE(ABORT, 'events are append-only'); END;
CREATE TRIGGER events_no_delete BEFORE DELETE ON events
BEGIN SELECT RAISE(ABORT, 'events are append-only'); END;
CREATE TRIGGER parents_no_update BEFORE UPDATE ON event_parents
BEGIN SELECT RAISE(ABORT, 'causal edges are immutable'); END;
CREATE TRIGGER parents_no_delete BEFORE DELETE ON event_parents
BEGIN SELECT RAISE(ABORT, 'causal edges are immutable'); END;
CREATE TRIGGER parents_no_cycles BEFORE INSERT ON event_parents
WHEN EXISTS (
    WITH RECURSIVE ancestors(event_id) AS (
        SELECT NEW.parent_event_id
        UNION
        SELECT p.parent_event_id
        FROM event_parents AS p JOIN ancestors AS a ON p.event_id = a.event_id
        WHERE p.project_id = NEW.project_id
    )
    SELECT 1 FROM ancestors WHERE event_id = NEW.event_id
)
BEGIN SELECT RAISE(ABORT, 'causal cycle'); END;

CREATE TRIGGER file_versions_no_update BEFORE UPDATE ON file_versions
BEGIN SELECT RAISE(ABORT, 'file versions are immutable'); END;
CREATE TRIGGER file_versions_no_delete BEFORE DELETE ON file_versions
BEGIN SELECT RAISE(ABORT, 'file versions are immutable'); END;
CREATE TRIGGER manifests_no_update BEFORE UPDATE ON manifests
BEGIN SELECT RAISE(ABORT, 'manifests are immutable'); END;
CREATE TRIGGER manifests_no_delete BEFORE DELETE ON manifests
BEGIN SELECT RAISE(ABORT, 'manifests are immutable'); END;
CREATE TRIGGER entries_no_update BEFORE UPDATE ON manifest_entries
BEGIN SELECT RAISE(ABORT, 'manifest entries are immutable'); END;
CREATE TRIGGER entries_no_delete BEFORE DELETE ON manifest_entries
BEGIN SELECT RAISE(ABORT, 'manifest entries are immutable'); END;
CREATE TRIGGER entries_no_append_after_publish BEFORE INSERT ON manifest_entries
WHEN EXISTS (SELECT 1 FROM snapshots WHERE manifest_id = NEW.manifest_id)
BEGIN SELECT RAISE(ABORT, 'published manifest is sealed'); END;
CREATE TRIGGER snapshots_no_update BEFORE UPDATE ON snapshots
BEGIN SELECT RAISE(ABORT, 'snapshots are immutable'); END;
CREATE TRIGGER snapshots_no_delete BEFORE DELETE ON snapshots
BEGIN SELECT RAISE(ABORT, 'snapshots are immutable'); END;
CREATE TRIGGER model_requests_no_update BEFORE UPDATE ON model_requests
BEGIN SELECT RAISE(ABORT, 'model requests are immutable'); END;
CREATE TRIGGER model_requests_no_delete BEFORE DELETE ON model_requests
BEGIN SELECT RAISE(ABORT, 'model requests are immutable'); END;

CREATE TRIGGER workspace_current_generation BEFORE UPDATE OF current_snapshot_id, generation ON workspaces
WHEN NEW.current_snapshot_id IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM snapshots
    WHERE snapshot_id = NEW.current_snapshot_id
      AND workspace_id = NEW.workspace_id AND project_id = NEW.project_id
      AND generation = NEW.generation
)
BEGIN SELECT RAISE(ABORT, 'workspace generation must match its snapshot'); END;

-- Request identity and immutable arguments survive execution/recovery updates.
CREATE TRIGGER tool_identity_immutable BEFORE UPDATE ON tool_invocations
WHEN NEW.invocation_id IS NOT OLD.invocation_id OR NEW.project_id IS NOT OLD.project_id
    OR NEW.run_id IS NOT OLD.run_id OR NEW.request_id IS NOT OLD.request_id
    OR NEW.call_ordinal IS NOT OLD.call_ordinal
    OR NEW.provider_tool_call_id IS NOT OLD.provider_tool_call_id
    OR NEW.tool_name IS NOT OLD.tool_name OR NEW.arguments_hash IS NOT OLD.arguments_hash
    OR NEW.effect_kind IS NOT OLD.effect_kind OR NEW.idempotency_key IS NOT OLD.idempotency_key
    OR NEW.prepared_event_id IS NOT OLD.prepared_event_id
BEGIN SELECT RAISE(ABORT, 'tool invocation identity is immutable'); END;

CREATE TRIGGER edit_file_intent_immutable BEFORE UPDATE ON edit_files
WHEN NEW.project_id IS NOT OLD.project_id OR NEW.proposal_id IS NOT OLD.proposal_id
    OR NEW.relative_path IS NOT OLD.relative_path OR NEW.operation IS NOT OLD.operation
    OR NEW.expected_file_version_id IS NOT OLD.expected_file_version_id
    OR NEW.expected_content_hash IS NOT OLD.expected_content_hash
    OR NEW.resulting_content_hash IS NOT OLD.resulting_content_hash
    OR NEW.patch_blob_hash IS NOT OLD.patch_blob_hash
BEGIN SELECT RAISE(ABORT, 'edit intent is immutable; create a new proposal'); END;

CREATE TRIGGER outbox_record_immutable BEFORE UPDATE ON delta_outbox
WHEN NEW.project_id IS NOT OLD.project_id OR NEW.session_id IS NOT OLD.session_id
    OR NEW.source_event_id IS NOT OLD.source_event_id
    OR NEW.delta_thread_reference IS NOT OLD.delta_thread_reference
    OR NEW.source IS NOT OLD.source OR NEW.external_id IS NOT OLD.external_id
    OR NEW.sequence IS NOT OLD.sequence OR NEW.turn_sequence IS NOT OLD.turn_sequence
    OR NEW.record_hash IS NOT OLD.record_hash
BEGIN SELECT RAISE(ABORT, 'outbox sequence must retain identical content'); END;

-- FTS is derived. Always join to memory_documents, filter project_id/status, and
-- validate source applicability before promoting retrieved text into context.
CREATE VIRTUAL TABLE memory_fts USING fts5(
    body, content = 'memory_documents', content_rowid = 'rowid'
);
CREATE TRIGGER memory_fts_insert AFTER INSERT ON memory_documents BEGIN
    INSERT INTO memory_fts(rowid, body) VALUES (NEW.rowid, NEW.body);
END;
CREATE TRIGGER memory_fts_delete AFTER DELETE ON memory_documents BEGIN
    INSERT INTO memory_fts(memory_fts, rowid, body) VALUES ('delete', OLD.rowid, OLD.body);
END;
CREATE TRIGGER memory_fts_update AFTER UPDATE ON memory_documents BEGIN
    INSERT INTO memory_fts(memory_fts, rowid, body) VALUES ('delete', OLD.rowid, OLD.body);
    INSERT INTO memory_fts(rowid, body) VALUES (NEW.rowid, NEW.body);
END;

-- DOCUMENTED HOST TRANSACTION: advancing a workspace head
--
-- BEGIN IMMEDIATE;
-- SELECT generation, current_snapshot_id FROM workspaces WHERE workspace_id = :w;
-- Host: abort immediately unless generation == :expected_generation.
-- Host: insert new immutable event/blob/file-version/manifest/snapshot rows,
--       choosing snapshot.generation = :expected_generation + 1.
-- UPDATE workspaces
--   SET generation = generation + 1, current_snapshot_id = :new_snapshot
--   WHERE workspace_id = :w AND generation = :expected_generation;
-- Host: require rowcount == 1; otherwise ROLLBACK all new rows and report stale.
-- COMMIT;
--
-- This pattern coordinates database writers. It does NOT freeze the filesystem
-- or editor. A Neovim mutation must compare editor incarnation, changedtick and
-- expected bytes in the same scheduled callback before changing the buffer.
-- A filesystem read/check/write cannot be made universally race-free by adding
-- this SQL transaction; use isolated workspaces or an explicitly mediated path.
-- For multiple files, record each acknowledged effect separately. A recovered
-- after-hash is postcondition_observed, never automatic proof of our authorship.
--
-- RUN FENCING CONTRACT (a separate generation from workspace state):
-- BEGIN IMMEDIATE;
-- UPDATE runs SET generation = generation + 1, status = 'cancel_requested'
--   WHERE run_id = :run AND generation = :expected_run_generation;
-- Host: require rowcount == 1, append the cancellation event, then COMMIT.
-- A model request stores the run generation observed in its creation transaction.
-- Before accepting its response or scheduling another tool, compare that stored
-- generation with the current run and validate its status in one transaction.
-- Log late data as late; do not resume work after cancellation. This fencing
-- does not undo side effects already performed by an external process.
--
-- Rebuild FTS after recreating derived memory_documents:
-- INSERT INTO memory_fts(memory_fts) VALUES ('rebuild');
-- The host must retain outbox records until acknowledged, allocate consecutive
-- sequences transactionally, honor fencing, and distinguish local/server ACKs.
