BEGIN IMMEDIATE;
CREATE TABLE integration_candidates (
    id TEXT PRIMARY KEY,
    target TEXT NOT NULL,
    source TEXT NOT NULL REFERENCES thread_forks(thread_id),
    file_id TEXT NOT NULL,
    body TEXT NOT NULL CHECK(json_valid(body))
);
CREATE TABLE integration_checks (
    id TEXT PRIMARY KEY,
    candidate_id TEXT NOT NULL UNIQUE REFERENCES integration_candidates(id),
    evidence TEXT NOT NULL CHECK(json_valid(evidence))
);
CREATE TABLE integrations (
    source TEXT PRIMARY KEY REFERENCES thread_forks(thread_id),
    candidate_id TEXT NOT NULL UNIQUE REFERENCES integration_candidates(id),
    verification_id TEXT NOT NULL REFERENCES integration_checks(id),
    op_id TEXT NOT NULL UNIQUE REFERENCES workspace_receipts(op_id),
    delta_id TEXT NOT NULL UNIQUE REFERENCES thread_deltas(delta_id),
    receipt TEXT NOT NULL CHECK(json_valid(receipt))
);
CREATE TRIGGER integrations_immutable BEFORE UPDATE ON integrations BEGIN
    SELECT RAISE(ABORT, 'integration history is immutable');
END;
CREATE TRIGGER integrations_preserved BEFORE DELETE ON integrations BEGIN
    SELECT RAISE(ABORT, 'integration history is immutable');
END;
PRAGMA user_version = 4;
COMMIT;
