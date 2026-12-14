-- Local to this owner. Never exported with the workspace CRDT.
CREATE TABLE IF NOT EXISTS github_accounts (
    github_id INTEGER PRIMARY KEY CHECK (github_id > 0),
    login TEXT NOT NULL,
    grants TEXT
);
