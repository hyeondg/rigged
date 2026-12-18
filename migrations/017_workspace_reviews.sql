CREATE TABLE IF NOT EXISTS workspace_reviews (
    source_id TEXT PRIMARY KEY,
    token_hash TEXT NOT NULL UNIQUE,
    principal TEXT NOT NULL,
    thread_id TEXT NOT NULL,
    source TEXT NOT NULL,
    expires INTEGER NOT NULL,
    connection TEXT UNIQUE,
    read_receipt TEXT,
    state TEXT NOT NULL CHECK(state IN ('issued','pending','sealed','rejected','revoked','committed')),
    candidate_id TEXT UNIQUE,
    candidate TEXT,
    digest TEXT,
    operation TEXT UNIQUE,
    fingerprint TEXT,
    receipt TEXT
);

CREATE TABLE IF NOT EXISTS rejected_integrations (
    candidate_id TEXT PRIMARY KEY REFERENCES integration_candidates(id)
);
