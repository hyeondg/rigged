use std::{fs::OpenOptions, path::PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use rigged::{service, store::Store};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the versioned JSONL protocol on stdin/stdout.
    Serve {
        /// SQLite state file. Keep this outside the source repository.
        #[arg(long)]
        db: PathBuf,
        /// Root directory of the project this process owns.
        #[arg(long)]
        root: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let Cli { command } = Cli::parse();
    match command {
        Command::Serve { db, root } => {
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
                .context("another Rigged sidecar owns this state database")?;
            let store = Store::open(&db, &root)?;
            service::serve(store, root).await?;
            drop(owner_lock);
        }
    }
    Ok(())
}
