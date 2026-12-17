-- NULL matches workspace_changes.branch_id on the primary thread, even when an
-- empty replica adopts a different workspace and hence a different primary UUID.
CREATE TABLE thread_metadata (
    revision INTEGER PRIMARY KEY,
    branch_id TEXT UNIQUE REFERENCES thread_forks(thread_id),
    parent_id TEXT,
    kind TEXT NOT NULL CHECK (kind IN ('primary','fork','subagent','scheduled')),
    version TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    inherited_through INTEGER NOT NULL DEFAULT 0 CHECK (inherited_through >= 0)
);
CREATE UNIQUE INDEX thread_metadata_primary ON thread_metadata((1)) WHERE branch_id IS NULL;
CREATE INDEX threads_list_metadata ON thread_metadata(
    updated_at DESC, revision DESC, created_at, branch_id, parent_id, kind, version, inherited_through
);

-- Older databases have no primary creation timestamp. Use the first known
-- activity, including a fork of an otherwise empty primary.
WITH first_activity AS (
    SELECT coalesce(min(stamp), CAST(unixepoch('subsec') * 1000 AS INTEGER)) AS stamp
    FROM (
        SELECT CAST(created_at AS INTEGER) AS stamp FROM workspace_changes WHERE branch_id IS NULL
        UNION ALL
        SELECT CAST(v.created_at AS INTEGER) FROM thread_forks f
        JOIN workspace_views v ON v.version=f.initial_version
    )
)
INSERT INTO thread_metadata(kind,version,created_at,updated_at)
SELECT 'primary', version, stamp, coalesce(
    (SELECT created_at FROM workspace_changes WHERE branch_id IS NULL ORDER BY sequence DESC LIMIT 1), stamp)
FROM workspace_state CROSS JOIN first_activity;

INSERT INTO thread_metadata(branch_id,parent_id,kind,version,created_at,updated_at,inherited_through)
SELECT f.thread_id, f.parent_id,
    CASE WHEN f.op_id GLOB 'native-fork:*' THEN 'subagent'
         WHEN f.op_id GLOB 'scheduled:*' THEN 'scheduled' ELSE 'fork' END,
    h.version, v.created_at,
    coalesce((SELECT created_at FROM workspace_changes WHERE branch_id=f.thread_id
              ORDER BY sequence DESC LIMIT 1), v.created_at),
    (SELECT coalesce(max(e.sequence),0) FROM thread_history_entries e
     JOIN thread_deltas d USING(delta_id) WHERE e.thread_id=f.thread_id AND d.thread_id<>f.thread_id)
FROM thread_forks f JOIN thread_heads h USING(thread_id)
JOIN workspace_views v ON v.version=f.initial_version ORDER BY f.ordinal;

-- The owner commits a change and its list position together. Revision also
-- orders publications within a millisecond and fences stale pagination.
CREATE TRIGGER update_thread_metadata AFTER INSERT ON workspace_changes BEGIN
    UPDATE thread_metadata
    SET revision=(SELECT max(revision)+1 FROM thread_metadata),
        updated_at=NEW.created_at, version=NEW.after_version
    WHERE branch_id IS NEW.branch_id;
    SELECT CASE WHEN changes()<>1 THEN RAISE(ABORT,'missing thread metadata') END;
END;
UPDATE workspace_meta SET value='6' WHERE key='schema_version';
