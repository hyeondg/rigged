-- Fresh stores only. Old fork markers cannot be interpreted as publication pins.
CREATE TABLE thread_publications (
    thread_id TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision >= 0),
    publication_id TEXT NOT NULL UNIQUE,
    frontiers TEXT NOT NULL,
    PRIMARY KEY(thread_id, revision),
    UNIQUE(thread_id, publication_id),
    UNIQUE(thread_id, frontiers)
);

-- Keep an inconsistent edge visible so that decoding fails instead of
-- silently dropping it from a history page.
CREATE VIEW thread_transitions AS
SELECT d.thread_id, d.position, d.delta_id, d.metadata,
       c.op_id, c.method, c.branch_id, c.before_frontiers, c.after_frontiers,
       start.publication_id AS before_id, finish.publication_id AS after_id
FROM thread_deltas d
JOIN workspace_changes c ON c.sequence = d.change_sequence
LEFT JOIN thread_publications start
    ON start.thread_id = d.thread_id AND start.revision = d.position - 1
    AND start.frontiers = c.before_frontiers
LEFT JOIN thread_publications finish
    ON finish.thread_id = d.thread_id AND finish.revision = d.position
    AND finish.frontiers = c.after_frontiers;

CREATE TRIGGER thread_publications_no_update BEFORE UPDATE ON thread_publications BEGIN
    SELECT RAISE(ABORT, 'thread publications are immutable');
END;

CREATE TRIGGER thread_publications_no_delete BEFORE DELETE ON thread_publications BEGIN
    SELECT RAISE(ABORT, 'thread publications are immutable');
END;

INSERT INTO workspace_meta(key,value) VALUES ('schema_version','13');
