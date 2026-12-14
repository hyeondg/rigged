CREATE TRIGGER IF NOT EXISTS publish_assignment AFTER INSERT ON task_assignments
BEGIN
 INSERT INTO publications(method,after_version,subject)
 SELECT 'task.created',version,NEW.id FROM workspace_state;
END;
CREATE TRIGGER IF NOT EXISTS publish_task AFTER UPDATE ON task_assignments
BEGIN
 INSERT INTO publications(method,after_version,subject)
 SELECT 'task.updated',version,NEW.id FROM workspace_state;
END;
CREATE TRIGGER IF NOT EXISTS publish_permission AFTER INSERT ON execution_grants
BEGIN
 INSERT INTO publications(method,after_version,subject)
 SELECT 'permission.granted',version,NEW.id FROM workspace_state;
END;
CREATE TRIGGER IF NOT EXISTS publish_revocation AFTER UPDATE ON execution_grants
WHEN NEW.revoked != OLD.revoked
BEGIN
 INSERT INTO publications(method,after_version,subject)
 SELECT 'permission.revoked',version,NEW.id FROM workspace_state;
END;
CREATE TRIGGER IF NOT EXISTS publish_prepare AFTER INSERT ON canonical_commits
BEGIN
 INSERT INTO publications(method,after_version,subject)
 SELECT 'proposal.prepared',version,NEW.proposal_id FROM workspace_state;
END;
CREATE TRIGGER IF NOT EXISTS publish_commit AFTER UPDATE ON canonical_commits
BEGIN
 INSERT INTO publications(method,after_version,subject)
 SELECT 'proposal.committed',version,NEW.proposal_id FROM workspace_state;
END;
