//! Local, snapshot-consistent access to historical execution data.
use super::*;
use rusqlite::OpenFlags;

/// Deliberately exposes no writer, recovery hook, or underlying Store.
pub struct Archive(Store);

impl Archive {
    pub fn open(db: &Path, root: &Path) -> Result<Self> {
        let root = root.canonicalize().context("project root is unavailable")?;
        ensure!(root.is_dir(), "project root must be a directory");
        let connection = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        connection.execute_batch("PRAGMA query_only=ON; BEGIN DEFERRED;")?;
        let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        ensure!(version == 10, "unsupported archive schema {version}");
        let stored: String = connection.query_row(
            "SELECT value FROM metadata WHERE key='project_root'",
            [],
            |row| row.get(0),
        )?;
        ensure!(
            stored == path_text(&root)?,
            "archive belongs to another project root"
        );
        Ok(Self(Store { connection, root }))
    }

    pub fn sessions(&self) -> Result<Vec<Session>> {
        self.0.list_sessions()
    }

    pub fn events(&self, session: &SessionId, after: &str, limit: usize) -> Result<Value> {
        ensure!(
            (1..=100).contains(&limit),
            "event limit must be between 1 and 100"
        );
        self.0.event_page(session, after, limit, false)
    }

    pub fn context(&self, run_id: &str) -> Result<Value> {
        protocol::validate_uuid(run_id, "run_id")?;
        self.0.run_context(run_id)
    }

    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Event>> {
        self.0.search(query, limit)
    }
}
