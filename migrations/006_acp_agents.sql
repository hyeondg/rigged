-- Preserve original run attribution without exposing model settings on new runs.
BEGIN IMMEDIATE;
CREATE TABLE legacy_run_sources AS SELECT id, provider, model FROM runs;
DROP TRIGGER run_identity_immutable;
ALTER TABLE runs RENAME COLUMN provider TO agent_id;
ALTER TABLE runs DROP COLUMN model;
CREATE TRIGGER run_identity_immutable BEFORE UPDATE ON runs
WHEN NEW.id IS NOT OLD.id OR NEW.session_id IS NOT OLD.session_id
    OR NEW.snapshot_id IS NOT OLD.snapshot_id OR NEW.prompt IS NOT OLD.prompt
    OR NEW.agent_id IS NOT OLD.agent_id
    OR NEW.request_manifest_hash IS NOT OLD.request_manifest_hash
    OR NEW.started_event_id IS NOT OLD.started_event_id
BEGIN SELECT RAISE(ABORT, 'run input is immutable'); END;
PRAGMA user_version = 2;
COMMIT;
