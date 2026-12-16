BEGIN IMMEDIATE;
CREATE TABLE native_commands (
    thread_id TEXT NOT NULL,
    op_id TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    receipt TEXT NOT NULL,
    PRIMARY KEY(thread_id, op_id)
) WITHOUT ROWID;
CREATE TABLE native_invocations (
    run_id TEXT NOT NULL REFERENCES runs(id),
    generation TEXT NOT NULL,
    call_id TEXT NOT NULL,
    turn INTEGER NOT NULL,
    fingerprint TEXT NOT NULL,
    name TEXT NOT NULL,
    receipt_id TEXT NOT NULL UNIQUE,
    event_id TEXT NOT NULL UNIQUE REFERENCES events(id),
    successful INTEGER NOT NULL,
    PRIMARY KEY(run_id, generation, call_id)
) WITHOUT ROWID;
PRAGMA user_version = 3;
COMMIT;
