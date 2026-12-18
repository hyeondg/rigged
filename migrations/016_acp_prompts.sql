CREATE TABLE IF NOT EXISTS acp_prompts (
    session_id TEXT NOT NULL REFERENCES sessions(id),
    key_hash TEXT NOT NULL,
    run_id TEXT NOT NULL UNIQUE REFERENCES runs(id),
    PRIMARY KEY (session_id, key_hash)
);
