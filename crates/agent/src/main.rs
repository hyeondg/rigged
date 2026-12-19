use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;

#[derive(Parser)]
#[command(version, about = "Run a Rig profile as a standalone ACP v2 endpoint")]
struct Options {
    #[arg(long)]
    agent_id: String,
    /// Private transcript database, separate from the workspace.
    #[arg(long)]
    state: PathBuf,
}

#[tokio::main]
async fn main() -> Result<()> {
    let options = Options::parse();
    agent::serve_stdio(&options.agent_id, &options.state).await
}
