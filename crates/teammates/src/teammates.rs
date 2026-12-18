//! Public entry points shared by the Teammates CLI and Rust consumers.
pub use acp;
pub use protocol;
pub use semantic;
pub use service;
pub use store;
pub use workspace;

use anyhow::{Context, Result};
use std::fs::OpenOptions;
use std::path::PathBuf;

pub fn lock_workspace(root: PathBuf, db: PathBuf) -> Result<(PathBuf, PathBuf, std::fs::File)> {
    let root = root.canonicalize().context("project root does not exist")?;
    anyhow::ensure!(root.is_dir(), "project root must be a directory");
    if let Some(parent) = db.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).context("cannot create state directory")?;
    }
    let db = if db.exists() {
        db.canonicalize().context("cannot resolve state file")?
    } else {
        let parent = db
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."));
        parent
            .canonicalize()?
            .join(db.file_name().context("database file name is missing")?)
    };
    let lock_path = db.with_extension("sqlite3.lock");
    let owner_lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)
        .context("cannot open workspace ownership lock")?;
    fs2::FileExt::try_lock_exclusive(&owner_lock)
        .context("another Teammates sidecar owns this state database")?;
    Ok((root, db, owner_lock))
}

pub fn lock_automation(db: &std::path::Path) -> Result<std::fs::File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(db.with_extension("automation.lock"))?;
    fs2::FileExt::try_lock_exclusive(&lock)
        .context("another ACP automation client owns this database")?;
    Ok(lock)
}
