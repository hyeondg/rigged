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
    agent_id TEXT NOT NULL,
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

CREATE TABLE "task_commands" (
    thread_id TEXT NOT NULL,
    op_id TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    receipt TEXT NOT NULL,
    PRIMARY KEY(thread_id, op_id)
) WITHOUT ROWID;

CREATE TABLE "task_invocations" (
    run_id TEXT NOT NULL REFERENCES runs(id),
    generation TEXT NOT NULL,
    call_id TEXT NOT NULL,
    turn INTEGER NOT NULL,
    fingerprint TEXT NOT NULL,
    name TEXT NOT NULL,
    receipt_id TEXT NOT NULL UNIQUE,
    event_id TEXT NOT NULL UNIQUE REFERENCES events(id),
    successful INTEGER NOT NULL,
    PRIMARY KEY(run_id, generation, call_id)
) WITHOUT ROWID;

CREATE TABLE integration_candidates (
    id TEXT PRIMARY KEY,
    target TEXT NOT NULL,
    source TEXT NOT NULL REFERENCES thread_forks(thread_id),
    file_id TEXT NOT NULL,
    body TEXT NOT NULL CHECK(json_valid(body))
);

CREATE TABLE integration_checks (
    id TEXT PRIMARY KEY,
    candidate_id TEXT NOT NULL UNIQUE REFERENCES integration_candidates(id),
    evidence TEXT NOT NULL CHECK(json_valid(evidence))
);

CREATE TABLE integrations (
    source TEXT PRIMARY KEY REFERENCES thread_forks(thread_id),
    candidate_id TEXT NOT NULL UNIQUE REFERENCES integration_candidates(id),
    verification_id TEXT NOT NULL REFERENCES integration_checks(id),
    op_id TEXT NOT NULL UNIQUE REFERENCES workspace_receipts(op_id),
    delta_id TEXT NOT NULL UNIQUE REFERENCES thread_deltas(delta_id),
    receipt TEXT NOT NULL CHECK(json_valid(receipt))
);

CREATE TABLE "task_links" (
    child_id TEXT PRIMARY KEY REFERENCES runs(id),
    parent_id TEXT NOT NULL REFERENCES runs(id),
    parent_generation TEXT NOT NULL,
    call_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('message','spawn_agent')),
    UNIQUE(parent_id, parent_generation, call_id),
    CHECK(parent_id <> child_id)
);

CREATE TABLE responsibility_revisions (
    id TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision > 0),
    thread_id TEXT NOT NULL,
    definition TEXT NOT NULL CHECK(json_valid(definition)),
    action TEXT NOT NULL,
    changed_at INTEGER NOT NULL,
    PRIMARY KEY (id, revision)
);

CREATE TABLE responsibilities (
    id TEXT PRIMARY KEY,
    revision INTEGER NOT NULL,
    next_at INTEGER,
    after_delta INTEGER NOT NULL,
    blocked TEXT,
    FOREIGN KEY (id, revision) REFERENCES responsibility_revisions(id, revision)
);

CREATE TABLE responsibility_occurrences (
    id TEXT PRIMARY KEY,
    responsibility_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    slot TEXT NOT NULL,
    task_id TEXT NOT NULL UNIQUE,
    run_id TEXT UNIQUE REFERENCES runs(id),
    run_thread_id TEXT,
    source_frontiers TEXT NOT NULL,
    scheduled_at INTEGER NOT NULL,
    admitted_at INTEGER NOT NULL,
    delta_id TEXT,
    coalesced INTEGER NOT NULL CHECK (coalesced >= 0),
    denial TEXT,
    CHECK ((run_id IS NULL) <> (denial IS NULL)),
    UNIQUE (responsibility_id, revision, slot),
    FOREIGN KEY (responsibility_id, revision) REFERENCES responsibility_revisions(id, revision)
);

CREATE TABLE responsibility_notifications (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    occurrence_id TEXT NOT NULL REFERENCES responsibility_occurrences(id),
    status TEXT NOT NULL,
    UNIQUE (occurrence_id, status)
);

CREATE TABLE github_accounts (
    github_id INTEGER PRIMARY KEY CHECK (github_id > 0),
    login TEXT NOT NULL,
    grants TEXT
);

CREATE TABLE snapshot_sources (
 snapshot_id TEXT PRIMARY KEY REFERENCES snapshots(id),
 document_id TEXT NOT NULL, thread_id TEXT NOT NULL, frontiers TEXT NOT NULL
);

CREATE TABLE task_runs (
    run_id TEXT PRIMARY KEY REFERENCES runs(id)
) WITHOUT ROWID;

CREATE UNIQUE INDEX one_running_run_per_session ON runs(session_id)
    WHERE status = 'running';

CREATE INDEX task_event_lookup ON events(run_id, kind, sequence);

CREATE VIEW reviewable_task_drafts AS
SELECT p.id, p.run_id, p.base_snapshot_id, r.agent_id FROM proposals p
JOIN runs r ON r.id=p.run_id
JOIN task_runs t ON t.run_id=r.id
LEFT JOIN task_links l ON l.child_id=r.id
LEFT JOIN runs parent ON parent.id=l.parent_id
WHERE p.status='proposed' AND r.status='completed'
  AND p.run_generation=r.generation AND (l.child_id IS NULL OR
  (l.kind='spawn_agent' AND parent.status='completed' AND parent.generation=l.parent_generation));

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

CREATE TRIGGER run_identity_immutable BEFORE UPDATE ON runs
WHEN NEW.id IS NOT OLD.id OR NEW.session_id IS NOT OLD.session_id
    OR NEW.snapshot_id IS NOT OLD.snapshot_id OR NEW.prompt IS NOT OLD.prompt
    OR NEW.agent_id IS NOT OLD.agent_id
    OR NEW.request_manifest_hash IS NOT OLD.request_manifest_hash
    OR NEW.started_event_id IS NOT OLD.started_event_id
BEGIN SELECT RAISE(ABORT, 'run input is immutable'); END;

CREATE TRIGGER integrations_immutable BEFORE UPDATE ON integrations BEGIN
    SELECT RAISE(ABORT, 'integration history is immutable');
END;

CREATE TRIGGER integrations_preserved BEFORE DELETE ON integrations BEGIN
    SELECT RAISE(ABORT, 'integration history is immutable');
END;

CREATE TRIGGER responsibility_revisions_no_update BEFORE UPDATE ON responsibility_revisions BEGIN
    SELECT RAISE(ABORT, 'responsibility revisions are immutable');
END;

CREATE TRIGGER responsibility_revisions_no_delete BEFORE DELETE ON responsibility_revisions BEGIN
    SELECT RAISE(ABORT, 'responsibility revisions are immutable');
END;

CREATE TRIGGER responsibility_occurrences_no_update BEFORE UPDATE ON responsibility_occurrences BEGIN
    SELECT RAISE(ABORT, 'occurrences are immutable');
END;

CREATE TRIGGER responsibility_occurrences_no_delete BEFORE DELETE ON responsibility_occurrences BEGIN
    SELECT RAISE(ABORT, 'occurrences are immutable');
END;

CREATE TRIGGER notify_occurrence AFTER INSERT ON responsibility_occurrences BEGIN
    INSERT INTO responsibility_notifications(occurrence_id, status)
    VALUES (NEW.id, CASE WHEN NEW.denial IS NULL THEN 'running' ELSE 'denied' END);
END;

CREATE TRIGGER notify_occurrence_result AFTER UPDATE OF status ON runs
WHEN OLD.status = 'running' AND NEW.status <> 'running' BEGIN
    INSERT INTO responsibility_notifications(occurrence_id, status)
    SELECT id, NEW.status FROM responsibility_occurrences WHERE run_id=NEW.id;
END;

CREATE TRIGGER task_links_immutable BEFORE UPDATE ON task_links BEGIN
    SELECT RAISE(ABORT, 'task links are immutable');
END;

CREATE TRIGGER task_links_preserved BEFORE DELETE ON task_links BEGIN
    SELECT RAISE(ABORT, 'task links are immutable');
END;

PRAGMA user_version = 10;

COMMIT;
