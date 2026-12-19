use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use coordinates::lsp::Encoding;
use futures_util::StreamExt;
use protocol::MAX_FRAME_BYTES;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;
use tokio_util::bytes::{Buf, BytesMut};
use tokio_util::codec::{Decoder, FramedRead};
use url::Url;
use workspace::Document;

use super::{Config, Snapshot};

#[derive(Debug)]
pub(super) struct ContentModified;

impl std::fmt::Display for ContentModified {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("content modified")
    }
}

struct Frames;

impl Decoder for Frames {
    type Error = anyhow::Error;
    type Item = Value;

    fn decode(&mut self, bytes: &mut BytesMut) -> Result<Option<Value>> {
        let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") else {
            ensure!(bytes.len() <= 8192, "oversized LSP header");
            return Ok(None);
        };
        ensure!(end <= 8192, "oversized LSP header");
        let mut length = None;
        for line in std::str::from_utf8(&bytes[..end])?.lines() {
            let (key, value) = line.split_once(':').context("invalid LSP header")?;
            if key.eq_ignore_ascii_case("Content-Length") {
                ensure!(length.is_none(), "duplicate length");
                length = Some(value.trim().parse::<usize>()?);
            }
        }
        let length = length.context("missing content length")?;
        ensure!(length <= MAX_FRAME_BYTES, "oversized LSP frame");
        if bytes.len() < end + 4 + length {
            return Ok(None);
        }
        bytes.advance(end + 4);
        let message: Value = serde_json::from_slice(&bytes.split_to(length))?;
        ensure!(message["jsonrpc"] == "2.0", "invalid LSP message");
        Ok(Some(message))
    }
}

pub(super) struct Mirror {
    pub document: Arc<Document>,
    pub version: i32,
}

pub(super) struct Server {
    child: Child,
    stdin: ChildStdin,
    incoming: mpsc::Receiver<Result<Value>>,
    sequence: u64,
    pub capabilities: Value,
    pub encoding: Encoding,
    pub generation: protocol::ServerGenerationId,
    pub server_version: Option<String>,
    pub mirrors: BTreeMap<String, Mirror>,
}

impl Server {
    pub fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    pub async fn start(config: &Config, root: &Path) -> Result<Self> {
        let mut child = Command::new(&config.command)
            .args(&config.args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let stdin = child.stdin.take().context("missing LSP stdin")?;
        let stdout = child.stdout.take().context("missing LSP stdout")?;
        let (tx, incoming) = mpsc::channel(8);
        // Drain diagnostics even while idle so a full stdout pipe cannot stall didChange.
        tokio::spawn(async move {
            let mut stream = FramedRead::new(stdout, Frames);
            while let Some(frame) = stream.next().await {
                if frame
                    .as_ref()
                    .is_ok_and(|message| message.get("id").is_none())
                {
                    continue;
                }
                if tx.send(frame).await.is_err() {
                    break;
                }
            }
        });
        let mut server = Self {
            child,
            stdin,
            incoming,
            sequence: 0,
            capabilities: Value::Null,
            encoding: Encoding::Utf16,
            server_version: None,
            generation: protocol::ServerGenerationId::random(),
            mirrors: BTreeMap::new(),
        };
        let root_uri =
            Url::from_directory_path(root).map_err(|_| anyhow::anyhow!("invalid root URI"))?;
        let init = server
            .request(
                "initialize",
                json!({
                    "processId":std::process::id(),"rootUri":root_uri.as_str(),
                    "clientInfo":{"name":"teammates","version":env!("CARGO_PKG_VERSION")},
                    "capabilities":{
                        "general":{"positionEncodings":["utf-8","utf-16","utf-32"]},
                        "textDocument":{
                            "definition":{"linkSupport":true},"declaration":{"linkSupport":true},
                            "typeDefinition":{"linkSupport":true},"implementation":{"linkSupport":true},
                            "hover":{"contentFormat":["plaintext","markdown"]},
                            "documentSymbol":{"hierarchicalDocumentSymbolSupport":true}
                        }
                    }
                }),
            )
            .await?
            .context("server rejected initialization")?;
        server.server_version = init["serverInfo"]["version"]
            .as_str()
            .map(|value| value.chars().take(128).collect());
        server.capabilities = init["capabilities"].clone();
        server.encoding = Encoding::parse(&server.capabilities["positionEncoding"])?;
        server.notify("initialized", json!({})).await?;
        Ok(server)
    }

    async fn write(&mut self, value: Value) -> Result<()> {
        let body = serde_json::to_vec(&value)?;
        ensure!(body.len() <= MAX_FRAME_BYTES, "oversized LSP request");
        self.stdin
            .write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
            .await?;
        self.stdin.write_all(&body).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.write(json!({"jsonrpc":"2.0","method":method,"params":params}))
            .await
    }

    pub fn supports(&self, capability: &str) -> bool {
        let value = &self.capabilities[capability];
        value == true || value.is_object()
    }

    // None represents a provider error. JSON null is a successful empty lookup.
    pub async fn request(&mut self, method: &str, params: Value) -> Result<Option<Value>> {
        self.sequence += 1;
        self.write(json!({"jsonrpc":"2.0","id":self.sequence,"method":method,"params":params}))
            .await?;
        loop {
            let message = self.incoming.recv().await.context("LSP closed stdout")??;
            if let Some(method) = message["method"].as_str() {
                let id = &message["id"];
                let response = match method {
                    "workspace/configuration" => {
                        let count = message["params"]["items"].as_array().map_or(0, Vec::len);
                        ensure!(count <= 256, "oversized configuration request");
                        json!({"jsonrpc":"2.0","id":id,"result":vec![Value::Null;count]})
                    }
                    "workspace/codeLens/refresh" | "window/workDoneProgress/create" => {
                        json!({"jsonrpc":"2.0","id":id,"result":null})
                    }
                    _ => {
                        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Unsupported client request"}})
                    }
                };
                self.write(response).await?;
                continue;
            }
            ensure!(message["id"] == self.sequence, "unexpected LSP response ID");
            if message["error"]["code"] == -32801 {
                bail!(ContentModified);
            }
            if message.get("error").is_some() {
                return Ok(None);
            }
            return Ok(Some(
                message.get("result").context("missing LSP result")?.clone(),
            ));
        }
    }

    pub async fn sync(&mut self, config: &Config, snapshot: &Snapshot) -> Result<()> {
        let sync = &self.capabilities["textDocumentSync"];
        let mode = sync.as_u64().or_else(|| sync["change"].as_u64());
        ensure!(
            matches!(mode, Some(1 | 2)) && (!sync.is_object() || sync["openClose"] == true),
            "server cannot mirror documents"
        );
        let closed: Vec<_> = self
            .mirrors
            .iter()
            .filter(|(uri, old)| {
                snapshot
                    .documents
                    .get(*uri)
                    .is_none_or(|new| new.id != old.document.id)
            })
            .map(|(uri, _)| uri.clone())
            .collect();
        for uri in closed {
            self.notify("textDocument/didClose", json!({"textDocument":{"uri":uri}}))
                .await?;
            self.mirrors.remove(&uri);
        }
        for (uri, doc) in &snapshot.documents {
            let version = if let Some(old) = self.mirrors.get_mut(uri) {
                if old.document.content_hash == doc.content_hash {
                    Arc::clone_from(&mut old.document, doc);
                    continue;
                }
                let version = old
                    .version
                    .checked_add(1)
                    .context("LSP version exhausted")?;
                let mut change = json!({"text":doc.text()});
                if mode == Some(2) {
                    change["range"] = self.encoding.full_range(old.document.snapshot())?;
                }
                self.notify(
                    "textDocument/didChange",
                    json!({"textDocument":{"uri":uri,"version":version},"contentChanges":[change]}),
                )
                .await?;
                version
            } else {
                self.notify(
                    "textDocument/didOpen",
                    json!({"textDocument":{"uri":uri,"languageId":config.language_id,"version":1,"text":doc.text()}}),
                )
                .await?;
                1
            };
            self.mirrors.insert(
                uri.clone(),
                Mirror {
                    document: Arc::clone(doc),
                    version,
                },
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fragmented_frames_reject_ambiguous_and_oversized_lengths() -> Result<()> {
        let mut frames = Frames;
        let mut bytes = BytesMut::from("Content-Length: 24\r\n\r\n{\"jsonrpc\":\"2.0\",");
        assert!(frames.decode(&mut bytes)?.is_none());
        bytes.extend_from_slice(b"\"id\":1}");
        assert_eq!(
            frames.decode(&mut bytes)?.context("missing frame")?["id"],
            1
        );
        for header in [
            "Content-Length: 999999999",
            "Content-Length: 1\r\nContent-Length: 1",
            "x: 1",
        ] {
            let mut input = BytesMut::from(format!("{header}\r\n\r\n").as_bytes());
            assert!(frames.decode(&mut input).is_err());
        }
        Ok(())
    }
}
