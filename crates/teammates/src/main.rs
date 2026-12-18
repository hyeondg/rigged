mod access;
use std::fs::OpenOptions;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use teammates::assignment::Assignments;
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
        /// Run the private editor owner without agent processes, registry or scheduling.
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
        Command::DebugServer { root } => service::shared::debug_server(root).await?,
        Command::Access { socket, action } => action.run(&socket).await?,
        Command::Connect { server } => service::shared::websocket::connect(&server).await?,
        Command::Rig { agent_id, state } => teammates::agent::serve_rig(&agent_id, &state).await?,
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
        Command::Acp {
            socket,
            db,
            root,
            agent_id,
            treesitter_config,
            lsp_config,
        } => acp::serve(socket, db, root, agent_id, treesitter_config, lsp_config).await?,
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

fn lock_workspace(root: PathBuf, db: PathBuf) -> Result<(PathBuf, PathBuf, std::fs::File)> {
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
