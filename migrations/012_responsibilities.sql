BEGIN IMMEDIATE;

CREATE TABLE responsibility_revisions (
    id TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision > 0),
    thread_id TEXT NOT NULL,
    definition TEXT NOT NULL CHECK(json_valid(definition)),
    action TEXT NOT NULL,
    changed_at INTEGER NOT NULL,
    PRIMARY KEY (id, revision)
);
CREATE TRIGGER responsibility_revisions_no_update BEFORE UPDATE ON responsibility_revisions BEGIN
    SELECT RAISE(ABORT, 'responsibility revisions are immutable');
END;
CREATE TRIGGER responsibility_revisions_no_delete BEFORE DELETE ON responsibility_revisions BEGIN
    SELECT RAISE(ABORT, 'responsibility revisions are immutable');
END;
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
    source_version TEXT NOT NULL,
    scheduled_at INTEGER NOT NULL,
    admitted_at INTEGER NOT NULL,
    delta_id TEXT,
    coalesced INTEGER NOT NULL CHECK (coalesced >= 0),
    denial TEXT,
    CHECK ((run_id IS NULL) <> (denial IS NULL)),
    UNIQUE (responsibility_id, revision, slot),
    FOREIGN KEY (responsibility_id, revision) REFERENCES responsibility_revisions(id, revision)
);
CREATE TRIGGER responsibility_occurrences_no_update BEFORE UPDATE ON responsibility_occurrences BEGIN
    SELECT RAISE(ABORT, 'occurrences are immutable');
END;
CREATE TRIGGER responsibility_occurrences_no_delete BEFORE DELETE ON responsibility_occurrences BEGIN
    SELECT RAISE(ABORT, 'occurrences are immutable');
END;

CREATE TABLE responsibility_notifications (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    occurrence_id TEXT NOT NULL REFERENCES responsibility_occurrences(id),
    status TEXT NOT NULL,
    UNIQUE (occurrence_id, status)
);
CREATE TRIGGER notify_occurrence AFTER INSERT ON responsibility_occurrences BEGIN
    INSERT INTO responsibility_notifications(occurrence_id, status)
    VALUES (NEW.id, CASE WHEN NEW.denial IS NULL THEN 'running' ELSE 'denied' END);
END;
CREATE TRIGGER notify_occurrence_result AFTER UPDATE OF status ON runs
WHEN OLD.status = 'running' AND NEW.status <> 'running' BEGIN
    INSERT INTO responsibility_notifications(occurrence_id, status)
    SELECT id, NEW.status FROM responsibility_occurrences WHERE run_id=NEW.id;
END;
PRAGMA user_version = 6;
COMMIT;
