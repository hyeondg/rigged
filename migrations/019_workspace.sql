CREATE TABLE workspace_meta (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);

CREATE TABLE workspace_state (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    workspace_id TEXT NOT NULL,
    origin TEXT NOT NULL,
    snapshot BLOB NOT NULL,
    frontiers TEXT NOT NULL
);

CREATE TABLE workspace_receipts (
    op_id TEXT PRIMARY KEY NOT NULL,
    request_hash TEXT NOT NULL,
    result_json TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE workspace_views (
    thread_id TEXT NOT NULL,
    frontiers TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY(thread_id, frontiers)
);

CREATE TABLE workspace_changes (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    op_id TEXT NOT NULL UNIQUE,
    method TEXT NOT NULL,
    before_frontiers TEXT NOT NULL,
    after_frontiers TEXT NOT NULL,
    update_bytes BLOB NOT NULL,
    created_at TEXT NOT NULL
, branch_id TEXT REFERENCES thread_forks(thread_id));

CREATE TABLE workspace_reviews (
    source_id TEXT PRIMARY KEY,
    token_hash TEXT NOT NULL UNIQUE,
    principal TEXT NOT NULL,
    thread_id TEXT NOT NULL,
    source TEXT NOT NULL,
    expires INTEGER NOT NULL,
    connection TEXT UNIQUE,
    read_receipt TEXT,
    state TEXT NOT NULL CHECK(state IN ('issued','pending','sealed','rejected','revoked','committed')),
    candidate_id TEXT UNIQUE,
    candidate TEXT,
    digest TEXT,
    operation TEXT UNIQUE,
    fingerprint TEXT,
    receipt TEXT
);

CREATE TABLE rejected_integrations (
    candidate_id TEXT PRIMARY KEY REFERENCES integration_candidates(id)
);

CREATE TABLE shared_operations (
 op_id TEXT PRIMARY KEY REFERENCES workspace_receipts(op_id),
 client TEXT NOT NULL, external_id TEXT NOT NULL, document_id TEXT, annotation_id TEXT,
 authored_frontiers TEXT, chain_sequence INTEGER, thread_id TEXT NOT NULL,
 UNIQUE(thread_id, client, external_id)
);

CREATE TABLE annotation_inputs (
 op_id TEXT PRIMARY KEY REFERENCES workspace_receipts(op_id),
 fingerprint TEXT NOT NULL
);

CREATE TABLE publications (
 sequence INTEGER PRIMARY KEY AUTOINCREMENT,
 method TEXT NOT NULL, after_frontiers TEXT NOT NULL,
 op_id TEXT, subject TEXT,
 UNIQUE(op_id)
);

CREATE TABLE thread_deltas (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    thread_id TEXT NOT NULL,
    position INTEGER NOT NULL CHECK (position > 0),
    delta_id TEXT NOT NULL UNIQUE,
    change_sequence INTEGER NOT NULL UNIQUE REFERENCES workspace_changes(sequence),
    content_changed INTEGER NOT NULL CHECK (content_changed IN (0,1)),
    metadata TEXT NOT NULL CHECK (json_valid(metadata)),
    UNIQUE(thread_id, delta_id)
);

CREATE TABLE thread_forks (
    ordinal INTEGER PRIMARY KEY AUTOINCREMENT,
    thread_id TEXT NOT NULL UNIQUE,
    workspace_id TEXT NOT NULL,
    parent_id TEXT NOT NULL,
    parent_delta_id TEXT,
    origin TEXT NOT NULL,
    op_id TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    receipt TEXT NOT NULL CHECK (json_valid(receipt)),
    FOREIGN KEY(parent_id, parent_delta_id) REFERENCES thread_deltas(thread_id, delta_id),
    UNIQUE(parent_id, op_id)
);

CREATE TABLE thread_heads (
    thread_id TEXT PRIMARY KEY REFERENCES thread_forks(thread_id),
    frontiers TEXT NOT NULL,
    snapshot BLOB NOT NULL
);

CREATE TABLE thread_updates (
    thread_id TEXT NOT NULL REFERENCES thread_forks(thread_id),
    sequence INTEGER NOT NULL,
    op_id TEXT UNIQUE NOT NULL REFERENCES workspace_changes(op_id),
    PRIMARY KEY (thread_id, sequence)
);

CREATE TABLE thread_metadata (
    revision INTEGER PRIMARY KEY,
    branch_id TEXT UNIQUE REFERENCES thread_forks(thread_id),
    kind TEXT NOT NULL CHECK (kind IN ('primary','fork','subagent','scheduled')),
    frontiers TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX shared_document_chain ON shared_operations(thread_id,client,document_id,chain_sequence);

CREATE UNIQUE INDEX thread_history ON thread_deltas(thread_id, position);

CREATE INDEX thread_children ON thread_forks(parent_id, ordinal);

CREATE UNIQUE INDEX thread_change_frontiers ON workspace_changes(branch_id, after_frontiers) WHERE branch_id IS NOT NULL;
CREATE UNIQUE INDEX primary_change_frontiers ON workspace_changes(after_frontiers) WHERE branch_id IS NULL;

CREATE UNIQUE INDEX thread_metadata_primary ON thread_metadata((1)) WHERE branch_id IS NULL;

CREATE INDEX threads_list_metadata ON thread_metadata(
    updated_at DESC, revision DESC, created_at, branch_id, kind, frontiers
);

CREATE INDEX monitored_file_deltas
             ON thread_deltas(thread_id, json_extract(metadata,'$.file_id'), sequence);

CREATE TRIGGER workspace_changes_no_update
BEFORE UPDATE ON workspace_changes BEGIN
    SELECT RAISE(ABORT, 'workspace changes are immutable');
END;

CREATE TRIGGER workspace_changes_no_delete
BEFORE DELETE ON workspace_changes BEGIN
    SELECT RAISE(ABORT, 'workspace changes are immutable');
END;

CREATE TRIGGER workspace_receipts_no_update
BEFORE UPDATE ON workspace_receipts BEGIN
    SELECT RAISE(ABORT, 'workspace receipts are immutable');
END;

CREATE TRIGGER workspace_receipts_no_delete
BEFORE DELETE ON workspace_receipts BEGIN
    SELECT RAISE(ABORT, 'workspace receipts are immutable');
END;

CREATE TRIGGER publish_session AFTER INSERT ON events
BEGIN
 INSERT INTO publications(method,after_frontiers,subject)
 SELECT 'session.' || NEW.kind,frontiers,NEW.session_id FROM workspace_state;
END;

CREATE TRIGGER thread_deltas_no_update BEFORE UPDATE ON thread_deltas BEGIN
    SELECT RAISE(ABORT, 'thread deltas are immutable');
END;

CREATE TRIGGER thread_deltas_no_delete BEFORE DELETE ON thread_deltas BEGIN
    SELECT RAISE(ABORT, 'thread deltas are immutable');
END;

CREATE TRIGGER thread_forks_no_update BEFORE UPDATE ON thread_forks BEGIN
    SELECT RAISE(ABORT, 'thread ancestry is immutable');
END;

CREATE TRIGGER thread_forks_no_delete BEFORE DELETE ON thread_forks BEGIN
    SELECT RAISE(ABORT, 'thread ancestry is immutable');
END;

CREATE TRIGGER publish_workspace AFTER INSERT ON workspace_changes
WHEN NEW.branch_id IS NULL BEGIN
    INSERT INTO publications(method,after_frontiers,op_id)
    VALUES(NEW.method,NEW.after_frontiers,NEW.op_id);
END;

CREATE TRIGGER publish_branch AFTER INSERT ON workspace_changes
WHEN NEW.branch_id IS NOT NULL BEGIN
    INSERT INTO thread_updates(thread_id,sequence,op_id)
    SELECT NEW.branch_id, coalesce(max(sequence),0)+1, NEW.op_id
    FROM thread_updates WHERE thread_id=NEW.branch_id;
END;

CREATE TRIGGER update_thread_metadata AFTER INSERT ON workspace_changes BEGIN
    UPDATE thread_metadata
    SET revision=(SELECT max(revision)+1 FROM thread_metadata),
        updated_at=NEW.created_at, frontiers=NEW.after_frontiers
    WHERE branch_id IS NEW.branch_id;
    SELECT CASE WHEN changes()<>1 THEN RAISE(ABORT,'missing thread metadata') END;
END;

INSERT INTO workspace_meta(key,value) VALUES ('schema_version','11');
