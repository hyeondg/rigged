#[path = "github.rs"]
mod github;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use protocol::Method;
use serde_json::{Value, json};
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
    WebSocketConfig::default()
        .max_frame_size(Some(MAX_FRAME_BYTES))
        .max_message_size(Some(MAX_FRAME_BYTES))
}

pub struct Member {
    pub name: String,
    pub github_id: i64,
}

impl Member {
    pub fn principal(&self) -> String {
        format!("github:{}", self.github_id)
    }

    pub fn request(
        &self,
        store: &store::Store,
        workspace: &mut workspace::Workspace,
        semantics: &semantic::SemanticIndex,
        client: &protocol::ClientId,
        uid: u32,
        req: &mut super::Request,
    ) -> Result<Value> {
        ensure!(
            req.v == 1,
            "unsupported_protocol: expected protocol version 1"
        );
        let access = store.github_access(self.github_id)?;
        let id = req.params["id"].as_str().unwrap_or_default();
        match req.method {
            Method::SharedList => {
                let mut items = Vec::new();
                for id in &access.sessions {
                    let session = store.get_session(id)?;
                    items.push(json!({"id":id, "kind":"session", "title":session.title}));
                }
                for id in &access.threads {
                    let note = workspace.primary().annotation(id, None)?;
                    items.push(
                        json!({"id":id, "kind":"thread", "title":note["original"]["path"], "reply":access.reply}),
                    );
                }
                Ok(json!({"items":items}))
            }
            Method::SharedRead if req.params["kind"] == "session" => {
                let session = protocol::SessionId::parse(id, "session_id")
                    .ok()
                    .filter(|session| access.sessions.contains(session))
                    .context("permission_denied: item or action not shared")?;
                let after = req.params["after"].as_str().unwrap_or("0");
                let page = store.event_page(&session, after, 100, true)?;
                let mut text = String::new();
                let mut author_lines = Vec::new();
                let mut line = 0;
                for event in page["events"].as_array().context("missing events")? {
                    let (label, key) = match event["kind"].as_str() {
                        Some("run.started") => ("Prompt", "prompt"),
                        Some("run.completed") => ("Answer", "answer"),
                        _ => continue,
                    };
                    if let Some(body) = event["payload"][key].as_str() {
                        if key == "prompt" {
                            author_lines.push(line);
                        }
                        let entry = format!("{label}\n{body}\n\n");
                        line += entry.matches('\n').count();
                        text.push_str(&entry);
                    }
                }
                Ok(
                    json!({"text":text,"author_lines":author_lines,"done":page["done"],"next":page["next_sequence"]}),
                )
            }
            Method::SharedRead
                if req.params["kind"] == "thread" && access.threads.iter().any(|s| s == id) =>
            {
                let note = workspace.primary().annotation(id, None)?;
                let original = &note["original"];
                let mut text = format!(
                    "{} @ {}\n\n{}\n",
                    original["path"].as_str().context("invalid shared path")?,
                    original["frontiers"]
                        .as_str()
                        .context("invalid shared frontiers")?,
                    original["quote"].as_str().context("invalid shared quote")?
                );
                let mut replies = note["replies"]
                    .as_array()
                    .context("missing replies")?
                    .iter()
                    .collect::<Vec<_>>();
                replies.sort_by_key(|r| (r["created_at"].as_str(), r["reply_id"].as_str()));
                let mut author_lines = Vec::new();
                let mut line = text.matches('\n').count();
                for message in std::iter::once(&note).chain(replies) {
                    author_lines.push(line + 1);
                    let entry = format!(
                        "\n{}\n{}\n",
                        message["author"]
                            .as_str()
                            .context("invalid shared author")?,
                        message["body"].as_str().context("invalid shared body")?
                    );
                    line += entry.matches('\n').count();
                    text.push_str(&entry);
                }
                Ok(json!({"text":text,"author_lines":author_lines,"done":true}))
            }
            Method::SharedReply if access.reply && access.threads.iter().any(|s| s == id) => {
                let mut reply = super::Request {
                    v: 1,
                    id: req.id.clone(),
                    method: Method::AnnotationReply,
                    params: json!({"annotation_id":id,"op_id":super::string(&req.params,"op_id")?,"body":req.params["body"].as_str().context("invalid_params: body is required")?}),
                };
                let principal = self.principal();
                super::normalize(workspace, client, uid, &principal, &mut reply)?;
                let author = Some(format!("github:{}", self.name));
                let actor = workspace.store().human_actor(&principal, &self.name);
                super::Domain {
                    workspace,
                    semantics,
                    local_root: None,
                }
                .request(&reply, Some(actor), author.as_deref())?;
                Ok(json!({"posted":true}))
            }
            _ => anyhow::bail!("permission_denied: item or action not shared"),
        }
    }
}

pub struct Endpoint {
    github: Option<Arc<github::GitHub>>,
    listener: TcpListener,
}

impl Endpoint {
    pub async fn bind(address: SocketAddr) -> Result<Self> {
        ensure!(
            address.ip().is_loopback(),
            "bind WebSocket to loopback behind a TLS proxy"
        );
        let github = std::env::var("TEAMMATES_GITHUB_CLIENT_ID")
            .ok()
            .filter(|s| !s.is_empty())
            .map(github::GitHub::new)
            .transpose()?
            .map(Arc::new);
        Ok(Self {
            listener: TcpListener::bind(address).await?,
            github,
        })
    }

    pub async fn serve(
        self,
        tx: mpsc::Sender<Call>,
        events: broadcast::Sender<Value>,
    ) -> Result<()> {
        let slots = Arc::new(Semaphore::new(128));
        loop {
            let permit = slots.clone().acquire_owned().await?;
            let (stream, _) = self.listener.accept().await?;
            let github = self.github.clone();
            let mailbox = tx.clone();
            let notifications = events.clone();
            tokio::spawn(async move {
                let _permit = permit;
                if let Ok(Ok(mut socket)) =
                    timeout(TIMEOUT, authenticate(stream, github.is_some())).await
                {
                    let member = github
                        .context("GitHub sign-in disabled")?
                        .login(&mut socket)
                        .await?;
                    let (local, bridge) = UnixStream::pair()?;
                    let (reader, writer) = bridge.into_split();
                    tokio::select! {
                        result = super::connection(local, mailbox, notifications.subscribe(), Some(member)) => result,
                        result = relay(socket, reader, writer) => result,
                        _ = tokio::time::sleep(Duration::from_secs(8*60*60)) => Ok(()),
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
    github_enabled: bool,
) -> Result<WebSocketStream<TcpStream>> {
    let socket = accept_hdr_async_with_config(
        stream,
        |request: &Request, response: Response| {
            if request
                .uri()
                .path_and_query()
                .is_some_and(|path| path.as_str() == "/rpc")
                && !request.headers().contains_key("origin")
                && github_enabled
                && request
                    .headers()
                    .get("authorization")
                    .is_some_and(|auth| auth == "Teammates-GitHub")
            {
                return Ok(response);
            }
            let mut denied = tokio_tungstenite::tungstenite::http::Response::new(None);
            *denied.status_mut() = StatusCode::UNAUTHORIZED;
            Err(denied)
        },
        Some(config()),
    )
    .await?;
    Ok(socket)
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

async fn open_server(
    server: &str,
) -> Result<WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>> {
    let base: Uri = server.parse()?;
    let authority = base.authority().context("server requires a host")?;
    ensure!(
        !authority.as_str().contains('@')
            && base.path() == "/"
            && base.query().is_none()
            && !server.contains('#'),
        "use a server origin without credentials, path or query"
    );
    let scheme = match base.scheme_str() {
        Some("https") => "wss",
        Some("http") if matches!(base.host(), Some("127.0.0.1" | "[::1]")) => "ws",
        _ => anyhow::bail!("use https or loopback http"),
    };
    let mut request = format!("{scheme}://{authority}/rpc").into_client_request()?;
    request
        .headers_mut()
        .insert("authorization", "Teammates-GitHub".parse()?);
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        rustls::crypto::aws_lc_rs::default_provider()
            .install_default()
            .map_err(|_| anyhow::anyhow!("TLS provider unavailable"))?;
    }
    let (mut socket, _) = timeout(
        TIMEOUT,
        connect_async_with_config(request, Some(config()), true),
    )
    .await??;
    timeout(
        Duration::from_secs(940),
        github::wait_for_login(&mut socket),
    )
    .await??;
    Ok(socket)
}

pub async fn connect(server: &str) -> Result<()> {
    let socket = match open_server(server).await {
        Err(error) => {
            let event = protocol::notification("auth.error", json!({}));
            tokio::io::stdout()
                .write_all(format!("{event}\n").as_bytes())
                .await?;
            return Err(error);
        }
        Ok(socket) => socket,
    };
    // Tokio's blocking stdin keeps the runtime alive after a remote disconnect.
    let (mut input, reader) = std::os::unix::net::UnixStream::pair()?;
    reader.set_nonblocking(true)?;
    std::thread::spawn(move || std::io::copy(&mut std::io::stdin().lock(), &mut input));
    relay(socket, UnixStream::from_std(reader)?, tokio::io::stdout()).await
}
