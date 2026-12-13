-- Independent replicated-workspace schema. The legacy user_version stays 1.
-- Loro snapshots include complete history: annotation cursors and pinned views
-- must not be invalidated by state-only exports or history compaction.
CREATE TABLE IF NOT EXISTS workspace_meta (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS workspace_state (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    workspace_id TEXT NOT NULL,
    snapshot BLOB NOT NULL,
    version TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS workspace_receipts (
    op_id TEXT PRIMARY KEY NOT NULL,
    request_hash TEXT NOT NULL,
    result_json TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS workspace_views (
    version TEXT PRIMARY KEY NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS workspace_changes (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    op_id TEXT NOT NULL UNIQUE,
    method TEXT NOT NULL,
    before_version TEXT NOT NULL,
    after_version TEXT NOT NULL,
    update_bytes BLOB NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS workspace_changes_no_update
BEFORE UPDATE ON workspace_changes BEGIN
    SELECT RAISE(ABORT, 'workspace changes are immutable');
END;
CREATE TRIGGER IF NOT EXISTS workspace_changes_no_delete
BEFORE DELETE ON workspace_changes BEGIN
    SELECT RAISE(ABORT, 'workspace changes are immutable');
END;
CREATE TRIGGER IF NOT EXISTS workspace_receipts_no_update
BEFORE UPDATE ON workspace_receipts BEGIN
    SELECT RAISE(ABORT, 'workspace receipts are immutable');
END;
CREATE TRIGGER IF NOT EXISTS workspace_receipts_no_delete
BEFORE DELETE ON workspace_receipts BEGIN
    SELECT RAISE(ABORT, 'workspace receipts are immutable');
END;
INSERT OR IGNORE INTO workspace_meta(key,value) VALUES ('schema_version','1');
