-- Teammates MVP storage. This is independent of DeltaDB.
-- The service must hold its external, canonical-path owner lock before opening
-- this database: startup reconciliation must never interrupt another live owner.
BEGIN IMMEDIATE;

CREATE TABLE metadata (
    key TEXT NOT NULL PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE blobs (
    hash TEXT NOT NULL PRIMARY KEY
        CHECK(length(hash) = 64 AND hash NOT GLOB '*[^0-9a-f]*'),
    bytes BLOB NOT NULL
);

CREATE TABLE sessions (
    id TEXT NOT NULL PRIMARY KEY,
    title TEXT NOT NULL,
    root TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE events (
    -- Display/reconnect ordering only. Causality is recorded by event_parents.
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    run_id TEXT,
    kind TEXT NOT NULL,
    payload_hash TEXT NOT NULL REFERENCES blobs(hash),
    created_at TEXT NOT NULL,
    UNIQUE(session_id, id),
    FOREIGN KEY(session_id, run_id) REFERENCES runs(session_id, id)
        DEFERRABLE INITIALLY DEFERRED
);

CREATE TABLE event_parents (
    session_id TEXT NOT NULL,
    event_id TEXT NOT NULL,
    parent_event_id TEXT NOT NULL,
    PRIMARY KEY(event_id, parent_event_id),
    CHECK(event_id <> parent_event_id),
    FOREIGN KEY(session_id, event_id) REFERENCES events(session_id, id),
    FOREIGN KEY(session_id, parent_event_id) REFERENCES events(session_id, id)
);

CREATE TABLE snapshots (
    id TEXT NOT NULL PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    path TEXT NOT NULL,
    content_hash TEXT NOT NULL REFERENCES blobs(hash),
    endofline INTEGER NOT NULL CHECK(endofline IN (0, 1)),
    fileformat TEXT NOT NULL CHECK(fileformat IN ('unix', 'dos')),
    lease_json TEXT NOT NULL,
    capture_event_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE(session_id, id),
    FOREIGN KEY(session_id, capture_event_id) REFERENCES events(session_id, id)
);

CREATE TABLE runs (
    id TEXT NOT NULL PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    snapshot_id TEXT NOT NULL,
    prompt TEXT NOT NULL,
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    status TEXT NOT NULL CHECK(status IN
        ('running', 'completed', 'failed', 'cancelled', 'interrupted')),
    generation INTEGER NOT NULL CHECK(generation >= 0),
    answer TEXT,
    -- Only completed, structured message suffixes participate in later history.
    messages_hash TEXT REFERENCES blobs(hash),
    request_manifest_hash TEXT NOT NULL REFERENCES blobs(hash),
    started_event_id TEXT NOT NULL,
    last_event_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE(session_id, id),
    CHECK(status <> 'completed' OR (answer IS NOT NULL AND messages_hash IS NOT NULL)),
    CHECK(status = 'completed' OR messages_hash IS NULL),
    FOREIGN KEY(session_id, snapshot_id) REFERENCES snapshots(session_id, id),
    FOREIGN KEY(session_id, started_event_id) REFERENCES events(session_id, id)
        DEFERRABLE INITIALLY DEFERRED,
    FOREIGN KEY(session_id, last_event_id) REFERENCES events(session_id, id)
        DEFERRABLE INITIALLY DEFERRED
);
CREATE UNIQUE INDEX one_running_run_per_session ON runs(session_id)
    WHERE status = 'running';

CREATE TABLE proposals (
    id TEXT NOT NULL PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    run_id TEXT NOT NULL,
    run_generation INTEGER NOT NULL CHECK(run_generation >= 0),
    base_snapshot_id TEXT NOT NULL,
    replacement_hash TEXT NOT NULL REFERENCES blobs(hash),
    reason TEXT NOT NULL,
    status TEXT NOT NULL CHECK(status IN
        ('proposed', 'applying', 'applied', 'stale', 'failed', 'unknown', 'rejected')),
    apply_token TEXT UNIQUE,
    -- A receipt is an immutable acknowledgment, not proof of exactly-once effects.
    receipt_json TEXT,
    created_event_id TEXT NOT NULL,
    last_event_id TEXT NOT NULL,
    UNIQUE(session_id, id),
    CHECK(status NOT IN ('applying', 'applied', 'stale', 'failed', 'unknown')
        OR apply_token IS NOT NULL),
    FOREIGN KEY(session_id, run_id) REFERENCES runs(session_id, id),
    FOREIGN KEY(session_id, base_snapshot_id) REFERENCES snapshots(session_id, id),
    FOREIGN KEY(session_id, created_event_id) REFERENCES events(session_id, id),
    FOREIGN KEY(session_id, last_event_id) REFERENCES events(session_id, id)
);

CREATE TABLE memory_documents (
    id INTEGER PRIMARY KEY,
    event_id TEXT NOT NULL UNIQUE REFERENCES events(id),
    body TEXT NOT NULL
);
CREATE VIRTUAL TABLE memory_fts USING fts5(
    body, content = 'memory_documents', content_rowid = 'id'
);
CREATE TRIGGER memory_insert AFTER INSERT ON memory_documents BEGIN
    INSERT INTO memory_fts(rowid, body) VALUES (NEW.id, NEW.body);
END;
CREATE TRIGGER memory_delete AFTER DELETE ON memory_documents BEGIN
    INSERT INTO memory_fts(memory_fts, rowid, body) VALUES ('delete', OLD.id, OLD.body);
END;
CREATE TRIGGER memory_update AFTER UPDATE ON memory_documents BEGIN
    INSERT INTO memory_fts(memory_fts, rowid, body) VALUES ('delete', OLD.id, OLD.body);
    INSERT INTO memory_fts(rowid, body) VALUES (NEW.id, NEW.body);
END;

CREATE TRIGGER root_binding_immutable BEFORE UPDATE ON metadata
WHEN OLD.key = 'project_root'
BEGIN SELECT RAISE(ABORT, 'project root binding is immutable'); END;
CREATE TRIGGER root_binding_no_delete BEFORE DELETE ON metadata
WHEN OLD.key = 'project_root'
BEGIN SELECT RAISE(ABORT, 'project root binding is immutable'); END;
CREATE TRIGGER blobs_no_update BEFORE UPDATE ON blobs
BEGIN SELECT RAISE(ABORT, 'blobs are immutable'); END;
CREATE TRIGGER blobs_no_delete BEFORE DELETE ON blobs
BEGIN SELECT RAISE(ABORT, 'blobs are immutable'); END;
CREATE TRIGGER events_no_update BEFORE UPDATE ON events
BEGIN SELECT RAISE(ABORT, 'events are immutable'); END;
CREATE TRIGGER events_no_delete BEFORE DELETE ON events
BEGIN SELECT RAISE(ABORT, 'events are immutable'); END;
CREATE TRIGGER snapshots_no_update BEFORE UPDATE ON snapshots
BEGIN SELECT RAISE(ABORT, 'snapshots are immutable'); END;
CREATE TRIGGER snapshots_no_delete BEFORE DELETE ON snapshots
BEGIN SELECT RAISE(ABORT, 'snapshots are immutable'); END;
CREATE TRIGGER parents_no_update BEFORE UPDATE ON event_parents
BEGIN SELECT RAISE(ABORT, 'event parents are immutable'); END;
CREATE TRIGGER parents_no_delete BEFORE DELETE ON event_parents
BEGIN SELECT RAISE(ABORT, 'event parents are immutable'); END;
CREATE TRIGGER parents_acyclic BEFORE INSERT ON event_parents
WHEN EXISTS (
    WITH RECURSIVE ancestors(id) AS (
        SELECT NEW.parent_event_id
        UNION
        SELECT p.parent_event_id FROM event_parents p JOIN ancestors a ON p.event_id = a.id
    ) SELECT 1 FROM ancestors WHERE id = NEW.event_id
)
BEGIN SELECT RAISE(ABORT, 'causal cycle'); END;

CREATE TRIGGER run_identity_immutable BEFORE UPDATE ON runs
WHEN NEW.id IS NOT OLD.id OR NEW.session_id IS NOT OLD.session_id
    OR NEW.snapshot_id IS NOT OLD.snapshot_id OR NEW.prompt IS NOT OLD.prompt
    OR NEW.provider IS NOT OLD.provider OR NEW.model IS NOT OLD.model
    OR NEW.request_manifest_hash IS NOT OLD.request_manifest_hash
    OR NEW.started_event_id IS NOT OLD.started_event_id
BEGIN SELECT RAISE(ABORT, 'run input is immutable'); END;

CREATE TRIGGER proposal_intent_immutable BEFORE UPDATE ON proposals
WHEN NEW.id IS NOT OLD.id OR NEW.session_id IS NOT OLD.session_id
    OR NEW.run_id IS NOT OLD.run_id OR NEW.run_generation IS NOT OLD.run_generation
    OR NEW.base_snapshot_id IS NOT OLD.base_snapshot_id
    OR NEW.replacement_hash IS NOT OLD.replacement_hash OR NEW.reason IS NOT OLD.reason
    OR NEW.created_event_id IS NOT OLD.created_event_id
BEGIN SELECT RAISE(ABORT, 'proposal intent is immutable'); END;
CREATE TRIGGER proposal_receipt_immutable BEFORE UPDATE ON proposals
WHEN OLD.receipt_json IS NOT NULL AND (
    NEW.receipt_json IS NOT OLD.receipt_json OR NEW.status IS NOT OLD.status
    OR NEW.apply_token IS NOT OLD.apply_token)
BEGIN SELECT RAISE(ABORT, 'proposal receipt is immutable'); END;

PRAGMA user_version = 1;
COMMIT;
