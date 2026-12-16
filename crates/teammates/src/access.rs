use std::path::Path;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use futures_util::StreamExt;
use serde_json::{Value, json};
use teammates::protocol::MAX_FRAME_BYTES;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio_util::codec::{FramedRead, LinesCodec};

#[derive(Subcommand)]
pub enum Access {
    /// Show verified GitHub accounts and their current permissions.
    List,
    /// Replace a GitHub account's access using its numeric ID.
    Grant {
        id: i64,
        #[arg(long = "thread")]
        threads: Vec<String>,
        #[arg(long = "session")]
        sessions: Vec<String>,
        #[arg(long)]
        reply: bool,
    },
    /// Remove all access for a GitHub account by numeric ID.
    Revoke { id: i64 },
}

impl Access {
    pub async fn run(self, socket: &Path) -> Result<()> {
        let (method, params) = match self {
            Self::List => ("access.list", json!({})),
            Self::Grant {
                id,
                threads,
                sessions,
                reply,
            } => (
                "access.grant",
                json!({"id":id,"access":{"threads":threads,"sessions":sessions,"reply":reply}}),
            ),
            Self::Revoke { id } => ("access.revoke", json!({"id":id})),
        };
        let (reader, mut writer) = UnixStream::connect(socket)
            .await
            .context("connect to the running owner socket")?
            .into_split();
        let mut lines = FramedRead::new(reader, LinesCodec::new_with_max_length(MAX_FRAME_BYTES));
        let hello = json!({"client_instance_id":uuid::Uuid::new_v4().to_string()});
        for (method, params) in [("hello", hello), (method, params)] {
            let frame = json!({"v":1,"id":method,"method":method,"params":params});
            writer.write_all(format!("{frame}\n").as_bytes()).await?;
            loop {
                let line = lines.next().await.context("owner disconnected")??;
                let response: Value = serde_json::from_str(&line)?;
                if response["id"] != method {
                    continue;
                }
                if let Some(error) = response["error"]["message"].as_str() {
                    bail!("{error}");
                }
                if method != "hello" {
                    println!("{}", serde_json::to_string_pretty(&response["result"])?);
                }
                break;
            }
        }
        Ok(())
    }
}
