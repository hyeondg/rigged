BEGIN IMMEDIATE;
CREATE INDEX native_event_lookup ON events(run_id, kind, sequence);
CREATE TABLE native_links (
    child_id TEXT PRIMARY KEY REFERENCES runs(id),
    parent_id TEXT NOT NULL REFERENCES runs(id),
    parent_generation TEXT NOT NULL,
    call_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('message','spawn_agent')),
    UNIQUE(parent_id, parent_generation, call_id),
    CHECK(parent_id <> child_id)
);
CREATE TRIGGER native_links_immutable BEFORE UPDATE ON native_links BEGIN
    SELECT RAISE(ABORT, 'native coordination links are immutable');
END;
CREATE TRIGGER native_links_preserved BEFORE DELETE ON native_links BEGIN
    SELECT RAISE(ABORT, 'native coordination links are immutable');
END;
CREATE VIEW reviewable_native_drafts AS
SELECT p.id, p.run_id, p.base_snapshot_id, r.agent_id FROM proposals p
JOIN runs r ON r.id=p.run_id
LEFT JOIN native_links l ON l.child_id=r.id
LEFT JOIN runs parent ON parent.id=l.parent_id
WHERE r.agent_id GLOB 'native:*' AND p.status='proposed' AND r.status='completed'
  AND p.run_generation=r.generation AND (l.child_id IS NULL OR
  (l.kind='spawn_agent' AND parent.status='completed' AND parent.generation=l.parent_generation));
PRAGMA user_version = 5;
COMMIT;
