use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::{Semaphore, broadcast, mpsc};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::http::{StatusCode, Uri};
use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};
use tokio_tungstenite::{WebSocketStream, accept_hdr_async_with_config, connect_async_with_config};
use tokio_util::codec::{FramedRead, LinesCodec};

use super::{Call, MAX_FRAME_BYTES};

const TIMEOUT: Duration = Duration::from_secs(15);

fn config() -> WebSocketConfig {
    WebSocketConfig::default().max_frame_size(Some(MAX_FRAME_BYTES)).max_message_size(Some(MAX_FRAME_BYTES))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Member {
    #[serde(skip)]
    pub(super) name: String,
    token_sha256: String,
    #[serde(default)]
    sessions: Vec<String>,
    #[serde(default)]
    threads: Vec<String>,
    #[serde(default)]
    reply: bool,
}

impl Member {
    pub(super) async fn request(
        &self,
        service: &mut super::Service,
        client: &str,
        uid: u32,
        req: &mut super::Request,
    ) -> Result<Value> {
        ensure!(req.v == 1, "unsupported_protocol: expected protocol version 1");
        let id = req.params["id"].as_str().unwrap_or_default();
        match req.method.as_str() {
            "shared.list" => {
                let mut items = Vec::new();
                for id in &self.sessions {
                    let session = service.store.get_session(id)?;
                    items.push(json!({"id":id, "kind":"session", "title":session.title}));
                }
                for id in &self.threads {
                    let note = service.workspace.annotation(id, None)?;
                    items.push(json!({"id":id, "kind":"thread", "title":note["original"]["path"], "reply":self.reply}));
                }
                Ok(json!({"items":items}))
            }
            "shared.read" if req.params["kind"] == "session" && self.sessions.iter().any(|s| s == id) => {
                let after = req.params["after"].as_str().unwrap_or("0");
                let page = service.store.event_page(id, after, 100, true)?;
                let mut text = String::new();
                for event in page["events"].as_array().context("missing events")? {
                    let (label, key) = match event["kind"].as_str() {
                        Some("run.started") => ("Prompt", "prompt"),
                        Some("run.completed") => ("Answer", "answer"),
                        _ => continue,
                    };
                    if let Some(body) = event["payload"][key].as_str() {
                        text.push_str(&format!("{label}\n{body}\n\n"));
                    }
                }
                Ok(json!({"text":text,"done":page["done"],"next":page["next_sequence"]}))
            }
            "shared.read" if req.params["kind"] == "thread" && self.threads.iter().any(|s| s == id) => {
                let note = service.workspace.annotation(id, None)?;
                let original = &note["original"];
                let mut text = format!(
                    "{} @ {}\n\n{}\n",
                    original["path"].as_str().context("invalid shared path")?,
                    original["version"].as_str().context("invalid shared version")?,
                    original["quote"].as_str().context("invalid shared quote")?
                );
                let mut replies = note["replies"].as_array().context("missing replies")?.iter().collect::<Vec<_>>();
                replies.sort_by_key(|r| (r["created_at"].as_str(), r["reply_id"].as_str()));
                for message in std::iter::once(&note).chain(replies) {
                    text.push_str(&format!(
                        "\n{}\n{}\n",
                        message["author"].as_str().context("invalid shared author")?,
                        message["body"].as_str().context("invalid shared body")?
                    ));
                }
                Ok(json!({"text":text,"done":true}))
            }
            "shared.reply" if self.reply && self.threads.iter().any(|s| s == id) => {
                let mut reply = super::Request {
                    v: 1,
                    id: req.id.clone(),
                    method: "annotation.reply".into(),
                    params: json!({"annotation_id":id,"op_id":super::string(&req.params,"op_id")?,"body":req.params["body"].as_str().context("invalid_params: body is required")?}),
                };
                super::normalize(service, client, uid, &format!("member:{}", self.name), &mut reply)?;
                service.request(&reply, None).await?;
                Ok(json!({"posted":true}))
            }
            _ => anyhow::bail!("permission_denied: item or action not shared"),
        }
    }
}

pub struct Endpoint {
    listener: TcpListener,
    members: Arc<HashMap<String, Arc<Member>>>,
}

impl Endpoint {
    pub async fn bind(address: SocketAddr, file: Option<&Path>) -> Result<Self> {
        ensure!(address.ip().is_loopback(), "bind WebSocket to loopback behind a TLS proxy");
        let entries = if let Some(file) = file {
            let entries: HashMap<String, Member> = serde_json::from_slice(&std::fs::read(file)?)?;
            ensure!(!entries.is_empty(), "empty member list");
            entries
        } else {
            HashMap::new()
        };
        let mut members = HashMap::new();
        for (name, mut member) in entries {
            let digest = std::mem::take(&mut member.token_sha256);
            ensure!(
                !member.sessions.is_empty() || !member.threads.is_empty(),
                "specify at least one session or thread ID per member"
            );
            ensure!(
                (1..=48).contains(&name.len())
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)),
                "invalid member name"
            );
            ensure!(
                digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
                "expected SHA-256 token digest"
            );
            member.name = name;
            ensure!(members.insert(digest.to_ascii_lowercase(), Arc::new(member)).is_none(), "duplicate token digest");
        }
        Ok(Self { listener: TcpListener::bind(address).await?, members: Arc::new(members) })
    }

    pub(super) async fn serve(self, tx: mpsc::Sender<Call>, events: broadcast::Sender<Value>) -> Result<()> {
        let slots = Arc::new(Semaphore::new(128));
        loop {
            let permit = slots.clone().acquire_owned().await?;
            let (stream, _) = self.listener.accept().await?;
            let members = self.members.clone();
            let mailbox = tx.clone();
            let notifications = events.clone();
            tokio::spawn(async move {
                let _permit = permit;
                if let Ok(Ok((socket, name))) = timeout(TIMEOUT, authenticate(stream, members)).await {
                    let (local, bridge) = UnixStream::pair()?;
                    let (reader, writer) = bridge.into_split();
                    tokio::select! {
                        result = super::connection(local, mailbox, notifications.subscribe(), Some(name)) => result,
                        result = relay(socket, reader, writer) => result,
                    }
                } else {
                    Ok(())
                }
            });
        }
    }
}

async fn authenticate(
    stream: TcpStream,
    members: Arc<HashMap<String, Arc<Member>>>,
) -> Result<(WebSocketStream<TcpStream>, Arc<Member>)> {
    let mut name = None;
    let socket = accept_hdr_async_with_config(
        stream,
        |request: &Request, response: Response| {
            if request.uri().path_and_query().is_some_and(|path| path.as_str() == "/rpc")
                && !request.headers().contains_key("origin")
                && let Some(token) = request
                    .headers()
                    .get("authorization")
                    .and_then(|h| h.to_str().ok())
                    .and_then(|h| h.strip_prefix("Bearer "))
                && token.len() >= 32
                && let Some(member) = members.get(&format!("{:x}", Sha256::digest(token.as_bytes())))
            {
                name = Some(member.clone());
                return Ok(response);
            }
            let mut denied = tokio_tungstenite::tungstenite::http::Response::new(None);
            *denied.status_mut() = StatusCode::UNAUTHORIZED;
            Err(denied)
        },
        Some(config()),
    )
    .await?;
    Ok((socket, name.context("missing member")?))
}

async fn relay<S, R, W>(mut socket: WebSocketStream<S>, reader: R, mut writer: W) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = FramedRead::new(reader, LinesCodec::new_with_max_length(MAX_FRAME_BYTES));
    let mut heartbeat = tokio::time::interval(Duration::from_secs(25));
    heartbeat.tick().await;
    let mut awaiting_pong = false;
    loop {
        let outgoing = tokio::select! {
            _ = heartbeat.tick() => {
                ensure!(!awaiting_pong, "WebSocket heartbeat timeout");
                awaiting_pong = true;
                Message::Ping(Default::default())
            },
            line = lines.next() => match line {
                Some(text) => Message::Text(text?.into()),
                None => return Ok(()),
            },
            message = socket.next() => {
                let Some(message) = message else {return Ok(())};
                match message? {
                    Message::Text(text) => {
                        ensure!(!text.contains(['\r','\n']), "expected one JSON line");
                        timeout(TIMEOUT, async {
                            writer.write_all(text.as_bytes()).await?;
                            writer.write_all(b"\n").await?;
                            writer.flush().await
                        }).await??;
                    },
                    Message::Close(_) => return Ok(()),
                    Message::Ping(_) => timeout(TIMEOUT, socket.flush()).await??,
                    Message::Pong(_) => awaiting_pong = false,
                    _ => anyhow::bail!("expected text frames"),
                }
                continue;
            }
        };
        timeout(TIMEOUT, socket.send(outgoing)).await??;
    }
}

pub async fn connect(server: &str) -> Result<()> {
    let base: Uri = server.parse()?;
    let authority = base.authority().context("server requires a host")?;
    ensure!(
        !authority.as_str().contains('@') && base.path() == "/" && base.query().is_none() && !server.contains('#'),
        "use a server origin without credentials, path or query"
    );
    let scheme = match base.scheme_str() {
        Some("https") => "wss",
        Some("http") if matches!(base.host(), Some("127.0.0.1" | "[::1]")) => "ws",
        _ => anyhow::bail!("use https or loopback http"),
    };
    let token = std::env::var("RIGGED_TOKEN").context("set RIGGED_TOKEN")?;
    ensure!(token.len() >= 32, "invalid RIGGED_TOKEN");
    let mut request = format!("{scheme}://{authority}/rpc").into_client_request()?;
    let mut auth = format!("Bearer {token}").parse::<tokio_tungstenite::tungstenite::http::HeaderValue>()?;
    auth.set_sensitive(true);
    request.headers_mut().insert("authorization", auth);
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        rustls::crypto::aws_lc_rs::default_provider()
            .install_default()
            .map_err(|_| anyhow::anyhow!("TLS provider unavailable"))?;
    }
    let (socket, _) = timeout(TIMEOUT, connect_async_with_config(request, Some(config()), true)).await??;
    // Tokio's blocking stdin keeps the runtime alive after a remote disconnect.
    let (mut input, reader) = std::os::unix::net::UnixStream::pair()?;
    reader.set_nonblocking(true)?;
    std::thread::spawn(move || std::io::copy(&mut std::io::stdin().lock(), &mut input));
    relay(socket, UnixStream::from_std(reader)?, tokio::io::stdout()).await
}
