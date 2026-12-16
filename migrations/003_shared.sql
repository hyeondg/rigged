-- Additional publication metadata, committed with the existing change row.
CREATE TABLE IF NOT EXISTS shared_operations (
 op_id TEXT PRIMARY KEY REFERENCES workspace_receipts(op_id),
 client TEXT NOT NULL, external_id TEXT NOT NULL, document_id TEXT, annotation_id TEXT,
 authored_version TEXT, chain_sequence INTEGER, thread_id TEXT NOT NULL,
 UNIQUE(thread_id, client, external_id)
);
CREATE INDEX IF NOT EXISTS shared_document_chain ON shared_operations(thread_id,client,document_id,chain_sequence);
CREATE TABLE IF NOT EXISTS annotation_inputs (
 op_id TEXT PRIMARY KEY REFERENCES workspace_receipts(op_id),
 fingerprint TEXT NOT NULL
);

-- Triggers execute in the domain writer's transaction, even when that
-- writer uses a different SQLite connection from the workspace actor.
CREATE TABLE IF NOT EXISTS publications (
 sequence INTEGER PRIMARY KEY AUTOINCREMENT,
 method TEXT NOT NULL, after_version TEXT NOT NULL,
 op_id TEXT, subject TEXT,
 UNIQUE(op_id)
);
INSERT INTO publications(method,after_version,op_id)
 SELECT method,after_version,op_id FROM workspace_changes c
 WHERE NOT EXISTS (SELECT 1 FROM publications p WHERE p.op_id=c.op_id)
 ORDER BY sequence;
CREATE TRIGGER IF NOT EXISTS publish_workspace AFTER INSERT ON workspace_changes
BEGIN
 INSERT INTO publications(method,after_version,op_id)
 VALUES(NEW.method,NEW.after_version,NEW.op_id);
END;
CREATE TRIGGER IF NOT EXISTS publish_session AFTER INSERT ON events
BEGIN
 INSERT INTO publications(method,after_version,subject)
 SELECT 'session.' || NEW.kind,version,NEW.session_id FROM workspace_state;
END;
CREATE TABLE IF NOT EXISTS snapshot_sources (
 snapshot_id TEXT PRIMARY KEY REFERENCES snapshots(id),
 document_id TEXT NOT NULL, version TEXT NOT NULL
);
