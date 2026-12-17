-- A standalone session store may open before the workspace runs 003_shared.sql.
CREATE TABLE IF NOT EXISTS snapshot_sources (
 snapshot_id TEXT PRIMARY KEY REFERENCES snapshots(id),
 document_id TEXT NOT NULL, version TEXT NOT NULL
);
