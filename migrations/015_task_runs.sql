-- Older databases encoded task isolation in the provider namespace.
-- Durable membership is now independent of how an ACP endpoint connects.
BEGIN IMMEDIATE;
CREATE TABLE task_runs (
    run_id TEXT PRIMARY KEY REFERENCES runs(id)
) WITHOUT ROWID;
INSERT INTO task_runs SELECT id FROM runs WHERE agent_id GLOB 'native:*';
DROP VIEW reviewable_native_drafts;
ALTER TABLE native_commands RENAME TO task_commands;
ALTER TABLE native_invocations RENAME TO task_invocations;
ALTER TABLE native_links RENAME TO task_links;
DROP TRIGGER native_links_immutable;
DROP TRIGGER native_links_preserved;
CREATE TRIGGER task_links_immutable BEFORE UPDATE ON task_links BEGIN
    SELECT RAISE(ABORT, 'task links are immutable');
END;
CREATE TRIGGER task_links_preserved BEFORE DELETE ON task_links BEGIN
    SELECT RAISE(ABORT, 'task links are immutable');
END;
CREATE VIEW reviewable_task_drafts AS
SELECT p.id, p.run_id, p.base_snapshot_id, r.agent_id FROM proposals p
JOIN runs r ON r.id=p.run_id
JOIN task_runs t ON t.run_id=r.id
LEFT JOIN task_links l ON l.child_id=r.id
LEFT JOIN runs parent ON parent.id=l.parent_id
WHERE p.status='proposed' AND r.status='completed'
  AND p.run_generation=r.generation AND (l.child_id IS NULL OR
  (l.kind='spawn_agent' AND parent.status='completed' AND parent.generation=l.parent_generation));
PRAGMA user_version = 7;
COMMIT;
