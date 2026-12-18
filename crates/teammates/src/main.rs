mod access;
mod archive;
use std::path::PathBuf;
use teammates::lock_workspace;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use teammates::semantic::SemanticIndex;
use teammates::store::Store;
use teammates::workspace::Workspace;
use teammates::{acp, service};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Inspect historical sessions locally without migration or job recovery.
    Archive {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        root: PathBuf,
        #[command(subcommand)]
        action: archive::Action,
    },
    /// Start a temporary local owner, print its socket, and stop when stdin closes.
    DebugServer {
        #[arg(long)]
        root: PathBuf,
    },
    /// Manage GitHub access on a running local owner.
    Access {
        #[arg(long)]
        socket: PathBuf,
        #[command(subcommand)]
        action: access::Access,
    },
    /// Bridge editor JSONL over WebSocket with GitHub sign-in or TEAMMATES_TOKEN.
    Connect {
        #[arg(long)]
        server: String,
    },
    /// Serve a configured Rig profile directly as an ACP v2 agent.
    Rig {
        #[arg(long)]
        agent_id: String,
        /// Private session database separate from the workspace.
        #[arg(long)]
        state: PathBuf,
    },
    /// Expose workspace extensions over ACP v2 stdio. No conversation support.
    Provider {
        #[arg(
            long,
            required_unless_present = "socket",
            conflicts_with = "socket",
            requires = "root"
        )]
        db: Option<PathBuf>,
        #[arg(long, requires = "db")]
        root: Option<PathBuf>,
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Local startup configuration. Socket clients use the owner's language services.
        #[arg(long, requires = "db")]
        treesitter_config: Option<PathBuf>,
        #[arg(long, requires = "db")]
        lsp_config: Option<PathBuf>,
        /// Require a single-use source grant and expose only read and stage.
        #[arg(long)]
        delegated: bool,
    },
    /// Serve the workspace over a private Unix socket or JSONL stdio.
    Serve {
        /// Disable the administrative API and WebSocket listener.
        #[arg(long, requires = "socket", conflicts_with = "listen")]
        workspace_only: bool,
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
        Command::Archive { db, root, action } => action.run(store::Archive::open(&db, &root)?)?,
        Command::DebugServer { root } => service::shared::debug_server(root).await?,
        Command::Access { socket, action } => action.run(&socket).await?,
        Command::Connect { server } => service::shared::websocket::connect(&server).await?,
        Command::Rig { agent_id, state } => {
            use std::os::unix::process::CommandExt;
            let executable = std::env::current_exe()?.with_file_name("teammates-rig");
            let error = std::process::Command::new(executable)
                .arg("--agent-id")
                .arg(agent_id)
                .arg("--state")
                .arg(state)
                .exec();
            return Err(error)
                .context("install teammates-rig next to teammates to run a Rig agent");
        }
        Command::Provider {
            socket,
            db,
            root,
            delegated,
            treesitter_config,
            lsp_config,
        } => {
            let access = if delegated {
                acp::provider::Access::Delegated
            } else {
                acp::provider::Access::Editor
            };
            if let Some(socket) = socket {
                acp::provider::serve(tokio::net::UnixStream::connect(socket).await?, access)
                    .await?;
            } else {
                let (root, db, _lock) = lock_workspace(
                    root.context("missing root")?,
                    db.context("missing database")?,
                )?;
                Store::initialize_workspace(&db, &root)?;
                let workspace = Workspace::open(&db, &root)?;
                let services = service::LanguageServices::new(
                    SemanticIndex::from_config(treesitter_config.as_deref())?,
                    lsp_config.as_deref(),
                )?;
                let (client, owner) = tokio::io::duplex(64 * 1024);
                tokio::select! {
                    result=service::shared::workspace_owner(workspace,services,service::shared::WorkspaceTransport::Local(owner))=>result?,
                    result=acp::provider::serve(client,access)=>result?,
                }
            }
        }
        Command::Serve {
            workspace_only,
            listen,
            members,
            socket,
            db,
            root,
            treesitter_config,
            lsp_config,
        } => {
            let (root, db, owner_lock) = lock_workspace(root, db)?;
            let language_services = service::LanguageServices::new(
                SemanticIndex::from_config(treesitter_config.as_deref())?,
                lsp_config.as_deref(),
            )?;
            if workspace_only {
                Store::initialize_workspace(&db, &root)?;
                return service::shared::workspace_owner(
                    Workspace::open(&db, &root)?,
                    language_services,
                    service::shared::WorkspaceTransport::Socket(socket.context("missing socket")?),
                )
                .await;
            }
            let store = Store::open_workspace(&db, &root)?;
            let workspace = Workspace::open(&db, &root)?;
            if let Some(path) = socket {
                let remote = match listen {
                    Some(address) => Some(
                        service::shared::websocket::Endpoint::bind(address, members.as_deref())
                            .await?,
                    ),
                    None => None,
                };
                service::shared::listen(path, store, workspace, language_services, remote).await?;
            } else {
                service::serve(workspace, language_services).await?;
            }
            drop(owner_lock);
        }
    }
    Ok(())
}
