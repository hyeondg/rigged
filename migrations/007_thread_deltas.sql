CREATE TABLE thread_deltas (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    thread_id TEXT NOT NULL,
    delta_id TEXT NOT NULL UNIQUE,
    change_sequence INTEGER NOT NULL REFERENCES workspace_changes(sequence),
    source TEXT NOT NULL CHECK (source IN ('local', 'imported', 'legacy')),
    metadata TEXT NOT NULL CHECK (json_valid(metadata))
);
CREATE INDEX thread_history ON thread_deltas(thread_id, sequence);
CREATE TRIGGER thread_deltas_no_update BEFORE UPDATE ON thread_deltas BEGIN
    SELECT RAISE(ABORT, 'thread deltas are immutable');
END;
CREATE TRIGGER thread_deltas_no_delete BEFORE DELETE ON thread_deltas BEGIN
    SELECT RAISE(ABORT, 'thread deltas are immutable');
END;
UPDATE workspace_meta SET value='2' WHERE key='schema_version';
