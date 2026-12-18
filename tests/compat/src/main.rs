use std::path::PathBuf;
use teammates::lock_workspace;

use anyhow::Result;
use assignment::Assignments;
use clap::{Parser, Subcommand};
use teammates::semantic::SemanticIndex;
use teammates::store::Store;
use teammates::workspace::Workspace;
use teammates_legacy::{self as service, bridge as acp};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Expose the supported Agent Client Protocol v2 session/review interface.
    Acp {
        #[arg(long, required_unless_present = "socket", conflicts_with = "socket")]
        db: Option<PathBuf>,
        #[arg(long)]
        socket: Option<PathBuf>,
        #[arg(long)]
        root: PathBuf,
        /// Registered ACP agent for this adapter's turns.
        #[arg(long)]
        agent_id: Option<String>,
        #[arg(long, conflicts_with = "socket")]
        treesitter_config: Option<PathBuf>,
        /// Trusted language server commands for selection context.
        #[arg(long, conflicts_with = "socket")]
        lsp_config: Option<PathBuf>,
    },
    /// Serve JSONL on a private Unix socket, or use legacy stdin/stdout when omitted.
    Serve {
        /// Loopback WebSocket address. Use a TLS reverse proxy for remote clients.
        #[arg(long, requires = "socket")]
        listen: Option<std::net::SocketAddr>,
        /// Optional legacy token grants. Set TEAMMATES_GITHUB_CLIENT_ID to enable GitHub sign-in.
        #[arg(long, requires = "listen")]
        members: Option<PathBuf>,
        #[arg(long)]
        socket: Option<PathBuf>,
        /// SQLite state file. Keep this outside the source repository.
        #[arg(long)]
        db: PathBuf,
        /// Root directory of the project this process owns.
        #[arg(long)]
        root: PathBuf,
        /// Local Tree-sitter parser and query manifest. Without one, annotations stay positional.
        #[arg(long)]
        treesitter_config: Option<PathBuf>,
        /// Trusted language server commands for selection context.
        #[arg(long)]
        lsp_config: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let Cli { command } = Cli::parse();
    match command {
        Command::Acp {
            socket,
            db,
            root,
            agent_id,
            treesitter_config,
            lsp_config,
        } => acp::serve(socket, db, root, agent_id, treesitter_config, lsp_config).await?,
        Command::Serve {
            listen,
            members,
            socket,
            db,
            root,
            treesitter_config,
            lsp_config,
        } => {
            let (root, db, owner_lock) = lock_workspace(root, db)?;
            let language_services = teammates::service::LanguageServices::new(
                SemanticIndex::from_config(treesitter_config.as_deref())?,
                lsp_config.as_deref(),
            )?;
            let _automation_lock = teammates::lock_automation(&db)?;
            let store = Store::open(&db, &root)?;
            let workspace = Workspace::open(&db, &root)?;
            let assignments = Assignments::open(&db)?;
            if let Some(path) = socket {
                let remote = match listen {
                    Some(address) => Some(
                        service::shared::websocket::Endpoint::bind(address, members.as_deref())
                            .await?,
                    ),
                    None => None,
                };
                service::shared::listen(
                    path,
                    store,
                    workspace,
                    assignments,
                    root,
                    language_services,
                    remote,
                )
                .await?;
            } else {
                service::serve(store, workspace, assignments, root, language_services).await?;
            }
            drop(owner_lock);
        }
    }
    Ok(())
}
