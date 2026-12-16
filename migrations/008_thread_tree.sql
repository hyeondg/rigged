-- Fork receipts cannot follow the mutable head. A lost reply must always
-- identify the same child at its original version.
CREATE TABLE thread_forks (
    ordinal INTEGER PRIMARY KEY AUTOINCREMENT,
    thread_id TEXT NOT NULL UNIQUE,
    workspace_id TEXT NOT NULL,
    parent_id TEXT NOT NULL,
    parent_version TEXT NOT NULL,
    initial_version TEXT NOT NULL UNIQUE,
    op_id TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    receipt TEXT NOT NULL CHECK (json_valid(receipt)),
    UNIQUE(parent_id, op_id)
);
CREATE INDEX thread_children ON thread_forks(parent_id, ordinal);
CREATE TRIGGER thread_forks_no_update BEFORE UPDATE ON thread_forks BEGIN
    SELECT RAISE(ABORT, 'thread ancestry is immutable');
END;
CREATE TRIGGER thread_forks_no_delete BEFORE DELETE ON thread_forks BEGIN
    SELECT RAISE(ABORT, 'thread ancestry is immutable');
END;
CREATE TABLE thread_heads (
    thread_id TEXT PRIMARY KEY REFERENCES thread_forks(thread_id),
    version TEXT NOT NULL,
    snapshot BLOB NOT NULL
);

-- Child publications must never move the v1 owner's receive cursor.
ALTER TABLE workspace_changes ADD COLUMN branch_id TEXT REFERENCES thread_forks(thread_id);
CREATE INDEX thread_change_versions ON workspace_changes(branch_id, after_version);
CREATE TABLE thread_updates (
    thread_id TEXT NOT NULL REFERENCES thread_forks(thread_id),
    sequence INTEGER NOT NULL,
    op_id TEXT UNIQUE NOT NULL REFERENCES workspace_changes(op_id),
    PRIMARY KEY (thread_id, sequence)
);
DROP TRIGGER publish_workspace;
CREATE TRIGGER publish_workspace AFTER INSERT ON workspace_changes
WHEN NEW.branch_id IS NULL BEGIN
    INSERT INTO publications(method,after_version,op_id)
    VALUES(NEW.method,NEW.after_version,NEW.op_id);
END;
CREATE TRIGGER publish_branch AFTER INSERT ON workspace_changes
WHEN NEW.branch_id IS NOT NULL BEGIN
    INSERT INTO thread_updates(thread_id,sequence,op_id)
    SELECT NEW.branch_id, coalesce(max(sequence),0)+1, NEW.op_id
    FROM thread_updates WHERE thread_id=NEW.branch_id;
END;

-- A fork shares identity with each inherited Delta and gets its own
-- contiguous pagination sequence. Existing default cursors remain valid.
CREATE TABLE thread_history_entries (
    thread_id TEXT NOT NULL,
    sequence INTEGER NOT NULL,
    delta_id TEXT NOT NULL REFERENCES thread_deltas(delta_id),
    PRIMARY KEY (thread_id, sequence),
    UNIQUE (thread_id, delta_id)
);
INSERT INTO thread_history_entries SELECT thread_id,sequence,delta_id FROM thread_deltas;
CREATE TRIGGER append_thread_history AFTER INSERT ON thread_deltas BEGIN
    INSERT INTO thread_history_entries(thread_id, sequence, delta_id)
    SELECT NEW.thread_id,coalesce(max(sequence),0)+1,NEW.delta_id
    FROM thread_history_entries WHERE thread_id=NEW.thread_id;
END;
CREATE TRIGGER thread_history_no_update BEFORE UPDATE ON thread_history_entries BEGIN
    SELECT RAISE(ABORT, 'thread history is immutable');
END;
CREATE TRIGGER thread_history_no_delete BEFORE DELETE ON thread_history_entries BEGIN
    SELECT RAISE(ABORT, 'thread history is immutable');
END;
UPDATE workspace_meta SET value='3' WHERE key='schema_version';
