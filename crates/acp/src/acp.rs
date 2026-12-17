//! ACP v1 connection to the durable Teammates owner. The SDK handles JSON-RPC,
//! while the owner serializes document mutations and reviewed commits.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;

use agent_client_protocol::{self as sdk, Agent, Client, UntypedMessage};
use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use protocol::{MAX_FRAME_BYTES, Method};
use sdk::v1::schema::{
    ContentBlock, EmbeddedResourceResource, SessionUpdate, StopReason, ToolCall, ToolCallContent,
    ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
};
use sdk::v1::{ConnectionTo, Dispatch, Responder, schema};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::codec::{FramedRead, LinesCodec};

enum Input {
    Request(UntypedMessage, Responder),
    Cancel(schema::CancelNotification),
    Read(String, sdk::Result<schema::ReadTextFileResponse>),
    Permission(String, sdk::Result<schema::RequestPermissionResponse>),
}

#[derive(Debug, Clone)]
enum Target {
    Workspace(String),
    ClientFile { path: String },
    Embedded { path: String, text: String },
}

#[derive(Debug, Clone)]
struct Binding {
    document_id: String,
    version: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Reading,
    Capturing,
    Starting,
    Running,
    Reviewing,
    Committing,
    Rejecting,
    Reviewed,
}

#[derive(Debug)]
struct Turn {
    request_id: String,
    prompt: String,
    selection: Option<protocol::RunSelection>,
    run_id: Option<String>,
    actor: Option<protocol::Actor>,
    stage: Stage,
    cancelled: bool,
    completed: bool,
    proposal: Option<Value>,
    binding: Option<Binding>,
    agent_id: Option<String>,
    open_tools: VecDeque<(String, String)>,
    next_tool: u64,
}

#[derive(Debug)]
enum Pending {
    ToolDecision(String),
    Forward(String),
    New(String),
    Load { id: String, session: String },
    ReadDocument(String),
    Capture(String),
    Start(String),
    Cancel(String),
    Commit(String),
    Reject(String),
}

impl Pending {
    fn belongs_to_turn(&self, session: &str) -> bool {
        match self {
            Self::ToolDecision(id)
            | Self::ReadDocument(id)
            | Self::Capture(id)
            | Self::Start(id)
            | Self::Cancel(id)
            | Self::Commit(id)
            | Self::Reject(id) => id == session,
            Self::Forward(_) | Self::New(_) | Self::Load { .. } => false,
        }
    }
}

#[derive(Debug)]
enum ClientRequest {
    Read {
        session: String,
        path: String,
    },
    Permission {
        session: String,
        request_id: Option<String>,
    },
}

#[derive(Default)]
struct ReplayTools {
    calls: HashMap<String, VecDeque<(String, String)>>,
    session_runs: HashMap<String, HashSet<String>>,
}

impl ReplayTools {
    fn started(&mut self, session: &str, run: &str, name: String, call: String) {
        self.session_runs
            .entry(session.to_owned())
            .or_default()
            .insert(run.to_owned());
        self.calls
            .entry(run.to_owned())
            .or_default()
            .push_back((name, call));
    }

    fn completed(&mut self, run: &str, name: &str) -> Option<String> {
        let calls = self.calls.get_mut(run)?;
        let position = calls.iter().position(|(tool, _)| tool == name)?;
        calls.remove(position).map(|(_, call)| call)
    }

    fn finish_session(&mut self, session: &str) {
        if let Some(runs) = self.session_runs.remove(session) {
            for run in runs {
                self.calls.remove(&run);
            }
        }
    }
}

struct Adapter {
    client: ConnectionTo<Client>,
    callbacks: mpsc::Sender<Input>,
    responders: HashMap<String, Vec<Responder>>,
    child: Box<dyn AsyncWrite + Unpin + Send>,
    root: PathBuf,
    agent_id: Option<String>,
    initialized: bool,
    client_can_read: bool,
    owner_selection: bool,
    connection: String,
    next_id: u64,
    sessions: HashSet<String>,
    loading: HashSet<String>,
    turns: HashMap<String, Turn>,
    pending: HashMap<String, Pending>,
    client_pending: HashMap<String, ClientRequest>,
    seen: HashMap<String, String>,
    completed_ids: HashSet<String>,
    replies: HashMap<String, sdk::Result<Value>>,
    reply_bytes: usize,
    replay_tools: ReplayTools,
    replay_counter: u64,
}

/// Connect to a shared owner or use the legacy standalone --db option.
pub async fn serve(
    socket: Option<PathBuf>,
    db: Option<PathBuf>,
    root: PathBuf,
    agent_id: Option<String>,
    treesitter_config: Option<PathBuf>,
    lsp_config: Option<PathBuf>,
) -> Result<()> {
    let root = root
        .canonicalize()
        .context("cannot resolve ACP project root")?;
    ensure!(root.is_dir(), "ACP project root must be a directory");
    let mut legacy = None;
    let (child_stdin, child_stdout): (
        Box<dyn AsyncWrite + Unpin + Send>,
        Box<dyn tokio::io::AsyncRead + Unpin + Send>,
    ) = if let Some(socket) = socket {
        let (read, mut write) = tokio::net::UnixStream::connect(socket).await?.into_split();
        write_frame(
            &mut write,
            &json!({"v":1,"method":Method::Hello,"id":"enroll","params":{"client_instance_id":uuid::Uuid::new_v4()}}),
        )
        .await?;
        (Box::new(write), Box::new(read))
    } else {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg("serve")
            .arg("--db")
            .arg(db.context("missing database")?)
            .arg("--root")
            .arg(&root);
        if let Some(path) = treesitter_config {
            command.arg("--treesitter-config").arg(path);
        }
        if let Some(path) = lsp_config {
            command.arg("--lsp-config").arg(path);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .context("cannot start Teammates owner process")?;
        let child_stdin = child.stdin.take().context("missing sidecar stdin")?;
        let child_stdout = child.stdout.take().context("missing sidecar stdout")?;
        legacy = Some(child);
        (Box::new(child_stdin), Box::new(child_stdout))
    };
    let owner_selection = legacy.is_some();
    let (callbacks, mut inbox) = mpsc::channel(64);
    let incoming = callbacks.clone();
    let input = FramedRead::new(
        tokio::io::stdin(),
        LinesCodec::new_with_max_length(MAX_FRAME_BYTES),
    )
    .map(|line| line.map_err(std::io::Error::other));
    let output =
        futures_util::sink::unfold(tokio::io::stdout(), async |mut writer, line: String| {
            if line.len() > MAX_FRAME_BYTES {
                return Err(std::io::Error::other("ACP frame exceeds the size limit"));
            }
            writer.write_all(line.as_bytes()).await?;
            writer.write_all(b"\n").await?;
            writer.flush().await?;
            Ok(writer)
        });
    let agent = Agent.v1().name("teammates").on_receive_dispatch(
        async move |message: Dispatch, _| {
            // Never wait for a turn in the dispatch loop. The client can cancel it
            // or answer a permission request while the owner is still running.
            let input = match message {
                Dispatch::Request(request, responder) => Input::Request(request, responder),
                Dispatch::Notification(notification) if notification.method == "session/cancel" => {
                    let Ok(cancel) = serde_json::from_value(notification.params) else {
                        return Ok(());
                    };
                    Input::Cancel(cancel)
                }
                Dispatch::Notification(_) => return Ok(()),
                Dispatch::Response(result, router) => return router.route_with_result(result),
            };
            incoming
                .send(input)
                .await
                .map_err(|_| sdk::Error::internal_error())
        },
        sdk::on_receive_dispatch!(),
    );
    let outcome = agent
        .connect_with(sdk::Lines::new(output, input), async move |client| {
            let mut adapter = Adapter {
                client,
                callbacks,
                responders: HashMap::new(),
                child: child_stdin,
                root,
                agent_id,
                initialized: false,
                client_can_read: false,
                owner_selection,
                connection: uuid::Uuid::new_v4().to_string(),
                next_id: 0,
                sessions: HashSet::new(),
                loading: HashSet::new(),
                turns: HashMap::new(),
                pending: HashMap::new(),
                client_pending: HashMap::new(),
                seen: HashMap::new(),
                completed_ids: HashSet::new(),
                replies: HashMap::new(),
                reply_bytes: 0,
                replay_tools: ReplayTools::default(),
                replay_counter: 0,
            };
            let mut owner = FramedRead::new(child_stdout, LinesCodec::new_with_max_length(MAX_FRAME_BYTES));
            let result: Result<()> = async {
                loop {
                    tokio::select! {
                        Some(input) = inbox.recv() => adapter.incoming(input).await?,
                        line = owner.next() => {
                            let line = line.context("Teammates owner process closed its connection")??;
                            adapter.owner_message(serde_json::from_str(&line)?).await?;
                        }
                        _ = adapter.client.incoming_closed() => break,
                        _ = tokio::signal::ctrl_c() => break,
                    }
                }
                Ok(())
            }
            .await;
            Ok(result)
        })
        .await;
    // Closing the pipe lets the owner durably fence and abort its active runs.
    if let Some(mut child) = legacy
        && tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
            .await
            .is_err()
    {
        child
            .kill()
            .await
            .context("cannot stop the standalone owner")?;
    }
    match outcome {
        Ok(result) => result,
        Err(e) if sdk::is_incoming_transport_closed(&e) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

impl Adapter {
    fn reply(&mut self, id: String, result: Value) -> Result<()> {
        self.answer(id, Ok(result))
    }

    fn error(&mut self, id: String, code: i32, message: &str) -> Result<()> {
        self.answer(id, Err(sdk::Error::new(code, message)))
    }

    fn answer(&mut self, id: String, result: sdk::Result<Value>) -> Result<()> {
        let size = serde_json::to_vec(&result)?.len();
        if self.reply_bytes + size > 16 * 1024 * 1024 || self.replies.len() >= 1024 {
            self.replies.clear();
            self.reply_bytes = 0;
        }
        self.completed_ids.insert(id.clone());
        self.reply_bytes += size;
        self.replies.insert(id.clone(), result.clone());
        for responder in self
            .responders
            .remove(&id)
            .context("missing ACP responder")?
        {
            responder.respond_with_result(result.clone())?;
        }
        Ok(())
    }

    fn update(&self, session: &str, update: SessionUpdate) -> Result<()> {
        self.client
            .send_notification(schema::SessionNotification::new(session.to_owned(), update))?;
        Ok(())
    }

    fn text(
        &self,
        session: &str,
        kind: fn(schema::ContentChunk) -> SessionUpdate,
        text: &str,
    ) -> Result<()> {
        // Bound JSON expansion while preserving every character of the message.
        for chunk in text.chars().collect::<Vec<_>>().chunks(16_000) {
            let text: String = chunk.iter().collect();
            self.update(
                session,
                kind(schema::ContentChunk::new(ContentBlock::Text(
                    schema::TextContent::new(text),
                ))),
            )?;
        }
        Ok(())
    }

    fn tool_started(&self, session: &str, call: String, name: String, input: &Value) -> Result<()> {
        let kind = if name == "read_buffer" {
            ToolKind::Read
        } else {
            ToolKind::Other
        };
        self.update(
            session,
            SessionUpdate::ToolCall(
                ToolCall::new(call, name)
                    .kind(kind)
                    .status(ToolCallStatus::InProgress)
                    .raw_input(bounded_value(input)),
            ),
        )
    }

    fn tool_finished(
        &self,
        session: &str,
        call: String,
        status: ToolCallStatus,
        output: Option<Value>,
        message: Option<&str>,
    ) -> Result<()> {
        let mut fields = ToolCallUpdateFields::new()
            .status(status)
            .raw_output(output);
        if let Some(text) = message {
            fields = fields.content(vec![text_content(text)]);
        }
        self.update(
            session,
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(call, fields)),
        )
    }

    fn fresh_id(&mut self) -> String {
        self.next_id += 1;
        format!("teammates:{}:{}", self.connection, self.next_id)
    }

    async fn request_owner(
        &mut self,
        method: Method,
        params: Value,
        pending: Pending,
    ) -> Result<()> {
        let id = self.fresh_id();
        write_frame(
            &mut self.child,
            &json!({"v":1,"id":id,"method":method,"params":params}),
        )
        .await?;
        self.pending.insert(id, pending);
        Ok(())
    }

    async fn incoming(&mut self, input: Input) -> Result<()> {
        let (request, responder) = match input {
            Input::Cancel(cancel) if self.initialized => {
                return self.cancel(&cancel.session_id.0).await;
            }
            Input::Cancel(_) => return Ok(()),
            Input::Read(id, result) => {
                let Some(ClientRequest::Read { session, path }) = self.client_pending.remove(&id)
                else {
                    return Ok(());
                };
                if self.cancelled_or_missing(&session).await? {
                    return Ok(());
                }
                let Ok(file) = result else {
                    return self
                        .turn_error(
                            &session,
                            -32603,
                            "Client could not provide the requested file content",
                        )
                        .await;
                };
                return self.capture(&session, &path, &file.content, false).await;
            }
            Input::Permission(id, result) => {
                let Some(ClientRequest::Permission {
                    session,
                    request_id,
                }) = self.client_pending.remove(&id)
                else {
                    return Ok(());
                };
                if let Some(request_id) = request_id {
                    let approved = matches!(result.map(|response| response.outcome),
                        Ok(schema::RequestPermissionOutcome::Selected(option)) if option.option_id.0.as_ref() == "allow-once");
                    return self.request_owner(Method::PermissionRespond,
                        json!({"request_id":request_id,"decision":if approved {"allow_once"} else {"deny"}}),
                        Pending::ToolDecision(session)).await;
                }
                return self.permission(session, result).await;
            }
            Input::Request(request, responder) => (request, responder),
        };
        let id = serde_json::to_string(responder.id())?;
        if id.len() > 256 {
            return Ok(responder.respond_with_error(sdk::Error::invalid_request())?);
        }
        let fingerprint = format!("{:x}", Sha256::digest(serde_json::to_vec(&request)?));
        if let Some(previous) = self.seen.get(&id) {
            if previous != &fingerprint {
                return Ok(responder.respond_with_error(sdk::Error::new(
                    -32600,
                    "Request id belongs to different content",
                ))?);
            }
            if let Some(reply) = self.replies.get(&id) {
                return Ok(responder.respond_with_result(reply.clone())?);
            }
            if self.completed_ids.contains(&id) {
                return Ok(responder
                    .respond_with_error(sdk::Error::new(-32600, "Previous response expired"))?);
            }
            let waiting = self
                .responders
                .get_mut(&id)
                .context("missing outstanding request")?;
            if waiting.len() >= 64 {
                return Ok(responder
                    .respond_with_error(sdk::Error::new(-32600, "Too many duplicate requests"))?);
            }
            waiting.push(responder);
            return Ok(());
        }
        if self.seen.len() >= 100_000 {
            return Ok(responder.respond_with_error(sdk::Error::new(
                -32600,
                "Connection request limit reached",
            ))?);
        }
        self.seen.insert(id.clone(), fingerprint);
        self.responders.insert(id.clone(), vec![responder]);
        let method = request.method.as_str();
        let params = request.params;
        if method != "initialize" && !self.initialized {
            return self.error(id, -32600, "Initialize the connection first");
        }
        if !params.is_object() {
            return self.error(id, -32602, "Parameters must be an object");
        }
        match method {
            "initialize" => {
                if self.initialized {
                    return self.error(id, -32600, "Connection is already initialized");
                }
                let Ok(initialize) = serde_json::from_value::<schema::InitializeRequest>(params)
                else {
                    return self.error(id, -32602, "Invalid initialize parameters");
                };
                self.client_can_read = initialize.client_capabilities.fs.read_text_file;
                self.initialized = true;
                self.reply(id, serde_json::to_value(initialize_result())?)
            }
            "session/new" | "session/load" => {
                let session = match session_setup(&self.root, method, params) {
                    Ok(session) => session,
                    Err(error) => return self.error(id, -32602, &error.to_string()),
                };
                if let Some(session) = session {
                    if self.turns.contains_key(&session) || !self.loading.insert(session.clone()) {
                        return self.error(id, -32602, "Session is busy");
                    }
                    self.request_owner(
                        Method::SessionEvents,
                        json!({"session_id":session,"after_sequence":"0","limit":100,"conversation_only":true}),
                        Pending::Load { id, session },
                    )
                    .await
                } else {
                    self.request_owner(
                        Method::SessionOpen,
                        json!({"title":"ACP session"}),
                        Pending::New(id),
                    )
                    .await
                }
            }
            "session/prompt" => self.prompt(id, params).await,
            _ if method.starts_with("_teammates/") => {
                let native = Method::from_wire(&method["_teammates/".len()..]);
                if native == Method::Unknown {
                    return self.error(id, -32601, "Unknown Teammates extension");
                }
                self.request_owner(native, params, Pending::Forward(id))
                    .await
            }
            _ => self.error(id, -32601, "Method not found"),
        }
    }

    async fn prompt(&mut self, id: String, params: Value) -> Result<()> {
        let params = match serde_json::from_value::<schema::PromptRequest>(params) {
            Ok(params) => params,
            Err(error) => return self.error(id, -32602, &error.to_string()),
        };
        let session = params.session_id.to_string();
        if !self.sessions.contains(&session) {
            return self.error(id, -32002, "Session is not active; create or load it first");
        }
        if self.turns.contains_key(&session) || self.loading.contains(&session) {
            return self.error(id, -32602, "Session already has an active turn");
        }
        let (prompt, target) = match parse_prompt(&self.root, &params) {
            Ok(parsed) => parsed,
            Err(error) => return self.error(id, -32602, &error.to_string()),
        };
        if matches!(target, Target::ClientFile { .. }) && !self.client_can_read {
            return self.error(
                id,
                -32602,
                "Reading a resource link requires client fs.readTextFile; embed its text or attach a Teammates document",
            );
        }
        if self.turns.len() >= 64 {
            return self.error(id, -32602, "Too many active turns");
        }
        let meta = params
            .meta
            .as_ref()
            .and_then(|m| m.get("teammates"))
            .unwrap_or(&Value::Null);
        let agent_id = match meta.get("agent_id") {
            Some(Value::String(id)) if !id.is_empty() => Some(id.clone()),
            Some(_) => return self.error(id, -32602, "Expected an ACP agent id"),
            None => self.agent_id.clone(),
        };
        let mut read = json!({});
        let selection = if let Some(value) = meta.get("selection") {
            if !self.owner_selection {
                return self.error(id, -32602, "The owner does not support selection runs");
            }
            let Target::Workspace(document) = &target else {
                return self.error(id, -32602, "A selection requires a canonical document_id");
            };
            let mut value = value.clone();
            if !value.is_object() || value.get("document_id").is_some_and(|id| id != document) {
                return self.error(id, -32602, "Selection must refer to the attached document");
            }
            value["document_id"] = json!(document);
            let Ok(selection) = serde_json::from_value::<protocol::RunSelection>(value) else {
                return self.error(id, -32602, "Selection requires version, start and end");
            };
            read["version"] = json!(selection.version);
            Some(selection)
        } else {
            None
        };
        self.turns.insert(
            session.clone(),
            Turn {
                selection,
                request_id: id,
                prompt,
                run_id: None,
                actor: None,
                stage: Stage::Reading,
                cancelled: false,
                completed: false,
                proposal: None,
                binding: None,
                agent_id,
                open_tools: VecDeque::new(),
                next_tool: 0,
            },
        );
        match target {
            Target::Workspace(document_id) => {
                read["document_id"] = document_id.into();
                self.request_owner(Method::DocumentRead, read, Pending::ReadDocument(session))
                    .await
            }
            Target::ClientFile { path } => {
                let key = self.fresh_id();
                let callback = key.clone();
                let tx = self.callbacks.clone();
                self.client
                    .prepare_request(schema::ReadTextFileRequest::new(
                        session.clone(),
                        self.root.join(&path),
                    ))
                    .on_receiving_result(async move |result| {
                        tx.send(Input::Read(callback, result))
                            .await
                            .map_err(|_| sdk::Error::internal_error())
                    })?;
                self.client_pending
                    .insert(key, ClientRequest::Read { session, path });
                Ok(())
            }
            Target::Embedded { path, text } => self.capture(&session, &path, &text, false).await,
        }
    }

    async fn capture(
        &mut self,
        session: &str,
        path: &str,
        text: &str,
        canonical: bool,
    ) -> Result<()> {
        if canonical {
            let turn = self.turns.get_mut(session).context("missing turn")?;
            turn.stage = Stage::Capturing;
            let binding = turn.binding.as_ref().context("missing document binding")?;
            let params = json!({"session_id":session,"document_id":binding.document_id,"version":binding.version});
            return self
                .request_owner(
                    Method::DocumentCapture,
                    params,
                    Pending::Capture(session.to_owned()),
                )
                .await;
        }
        let (lines, endofline, fileformat) = {
            match split_text(text) {
                Ok(parts) => parts,
                Err(error) => return self.turn_error(session, -32602, &error.to_string()).await,
            }
        };
        self.turns.get_mut(session).context("missing turn")?.stage = Stage::Capturing;
        self.request_owner(Method::BufferCapture, json!({
            "session_id":session,"path":path,"lines":lines,"endofline":endofline,"fileformat":fileformat,
            "lease":{"editor_id":format!("acp:{}",self.connection),"bufnr":1,"generation":self.next_id.to_string(),"changedtick":"0"}
        }), Pending::Capture(session.to_owned())).await
    }

    async fn owner_message(&mut self, message: Value) -> Result<()> {
        if let Some(id) = message["id"].as_str() {
            if id == "enroll" {
                self.owner_selection = message["result"]["capabilities"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item == "run_selection_context"));
                return Ok(());
            }
            let Some(pending) = self.pending.remove(id) else {
                return Ok(());
            };
            if let Some(error) = message.get("error") {
                let text = error["message"]
                    .as_str()
                    .unwrap_or("Teammates request failed");
                let code = native_error_code(error["code"].as_str().unwrap_or("internal_error"));
                return match pending {
                    // Another owner connection may already have answered or the request expired.
                    Pending::ToolDecision(_) if error["code"] == "permission_denied" => Ok(()),
                    Pending::ToolDecision(session) => self.turn_error(&session, code, text).await,
                    Pending::Forward(id) | Pending::New(id) => self.error(id, code, text),
                    Pending::Load { id, session } => {
                        self.loading.remove(&session);
                        self.replay_tools.finish_session(&session);
                        self.error(id, code, text)
                    }
                    Pending::Cancel(session)
                        if self.turns.get(&session).is_some_and(|t| t.cancelled) =>
                    {
                        self.finish(&session, StopReason::Cancelled).await
                    }
                    Pending::ReadDocument(session)
                    | Pending::Capture(session)
                    | Pending::Start(session)
                    | Pending::Cancel(session)
                    | Pending::Commit(session)
                    | Pending::Reject(session) => self.turn_error(&session, code, text).await,
                };
            }
            let result = message
                .get("result")
                .cloned()
                .context("missing owner result")?;
            return self.owner_reply(pending, result).await;
        }
        if let Some(event) = message["event"].as_str() {
            return self.notice(event, &message["data"]).await;
        }
        Ok(())
    }

    async fn owner_reply(&mut self, pending: Pending, result: Value) -> Result<()> {
        match pending {
            Pending::ToolDecision(_) => Ok(()),
            Pending::Forward(id) => self.reply(id, result),
            Pending::New(id) => {
                let session = result["id"]
                    .as_str()
                    .context("owner returned no session id")?
                    .to_owned();
                self.sessions.insert(session.clone());
                self.reply(
                    id,
                    serde_json::to_value(schema::NewSessionResponse::new(session))?,
                )
            }
            Pending::Load { id, session } => {
                let events = result["events"]
                    .as_array()
                    .context("owner returned no history")?;
                for event in events {
                    self.replay(&session, event)?;
                }
                if result["done"] == true {
                    self.loading.remove(&session);
                    self.replay_tools.finish_session(&session);
                    self.sessions.insert(session);
                    self.reply(
                        id,
                        serde_json::to_value(schema::LoadSessionResponse::new())?,
                    )
                } else {
                    let cursor = result["next_sequence"]
                        .as_str()
                        .context("history cursor missing")?;
                    ensure!(!events.is_empty(), "history page made no progress");
                    self.request_owner(
                        Method::SessionEvents,
                        json!({"session_id":session,"after_sequence":cursor,"limit":100,"conversation_only":true}),
                        Pending::Load { id, session },
                    )
                    .await
                }
            }
            Pending::ReadDocument(session) => {
                if self.cancelled_or_missing(&session).await? {
                    return Ok(());
                }
                let document_id = result["document_id"]
                    .as_str()
                    .context("document id missing")?
                    .to_owned();
                let path = relative_path(
                    &self.root,
                    result["path"].as_str().context("document path missing")?,
                )?;
                let text = result["text"].as_str().context("document text missing")?;
                self.turns
                    .get_mut(&session)
                    .context("missing active turn")?
                    .binding = Some(Binding {
                    document_id,
                    version: result["version"].clone(),
                });
                self.capture(&session, &path, text, true).await
            }
            Pending::Capture(session) => {
                if self.cancelled_or_missing(&session).await? {
                    return Ok(());
                }
                let turn = self
                    .turns
                    .get_mut(&session)
                    .context("missing active turn")?;
                turn.stage = Stage::Starting;
                let mut args =
                    json!({"session_id":session,"snapshot_id":result["id"],"prompt":turn.prompt});
                if let Some(selection) = &turn.selection {
                    args["selection"] = serde_json::to_value(selection)?;
                }
                if let Some(agent) = &turn.agent_id {
                    args["agent_id"] = json!(agent);
                }
                self.request_owner(Method::RunStart, args, Pending::Start(session))
                    .await
            }
            Pending::Start(session) => {
                let Some(turn) = self.turns.get_mut(&session) else {
                    return Ok(());
                };
                let run = result["id"].as_str().context("run id missing")?.to_owned();
                turn.actor = serde_json::from_value(result["actor"].clone())?;
                turn.run_id = Some(run.clone());
                turn.stage = Stage::Running;
                if turn.cancelled {
                    self.request_owner(
                        Method::RunCancel,
                        json!({"run_id":run}),
                        Pending::Cancel(session),
                    )
                    .await?;
                }
                Ok(())
            }
            Pending::Cancel(session) => self.finish(&session, StopReason::Cancelled).await,
            Pending::Commit(session) => {
                let Some(turn) = self.turns.get_mut(&session) else {
                    return Ok(());
                };
                turn.stage = Stage::Reviewed;
                let proposal = turn
                    .proposal
                    .as_ref()
                    .context("missing committed proposal")?;
                let tool = review_tool_id(proposal);
                self.tool_finished(
                    &session,
                    tool,
                    ToolCallStatus::Completed,
                    Some(bounded_value(&result)),
                    Some("Applied to the canonical shared document. Editor and filesystem projection are separate operations."),
                )?;
                self.maybe_finish(&session).await
            }
            Pending::Reject(session) => {
                let Some(turn) = self.turns.get_mut(&session) else {
                    return Ok(());
                };
                turn.stage = Stage::Reviewed;
                let tool = review_tool_id(
                    turn.proposal
                        .as_ref()
                        .context("missing rejected proposal")?,
                );
                self.tool_finished(
                    &session,
                    tool,
                    ToolCallStatus::Failed,
                    None,
                    Some("Proposal rejected; no edit was applied."),
                )?;
                self.maybe_finish(&session).await
            }
        }
    }

    async fn notice(&mut self, event: &str, data: &Value) -> Result<()> {
        let session = data["session_id"].as_str().unwrap_or("").to_owned();
        if !self.turns.contains_key(&session) {
            if event != "run.started" {
                self.client.send_notification(UntypedMessage::new(
                    "_teammates/event",
                    json!({"event":event,"data":data}),
                )?)?;
            }
            return Ok(());
        }
        let turn = self.turns.get(&session).context("missing active turn")?;
        let event_run = data["run_id"].as_str().or_else(|| data["id"].as_str());
        if event_run.is_some() && turn.run_id.as_deref() != event_run {
            return Ok(());
        }
        match event {
            "permission.requested" if !turn.cancelled => {
                let id = data["request_id"]
                    .as_str()
                    .context("missing permission request id")?;
                let title = format!(
                    "{} requests {} on {}",
                    data["name"], data["tool"], data["target"]
                );
                let tool = ToolCall::new(id.to_owned(), title)
                    .status(ToolCallStatus::Pending)
                    .raw_input(data.clone());
                self.ask_permission(&session, tool, "Allow once", "Deny", Some(id.to_owned()))
            }
            "tool.called" => {
                let turn = self
                    .turns
                    .get_mut(&session)
                    .context("missing active turn")?;
                if turn.cancelled {
                    return Ok(());
                }
                turn.next_tool += 1;
                let call = format!(
                    "{}:tool:{}",
                    turn.run_id.as_deref().unwrap_or("run"),
                    turn.next_tool
                );
                let name = data["name"].as_str().unwrap_or("tool").to_owned();
                turn.open_tools.push_back((name.clone(), call.clone()));
                self.tool_started(&session, call, name, &data["arguments"])
            }
            "tool.result" => {
                let name = data["name"].as_str().unwrap_or("tool");
                let turn = self
                    .turns
                    .get_mut(&session)
                    .context("missing active turn")?;
                let position = turn.open_tools.iter().position(|(n, _)| n == name);
                if let Some(position) = position {
                    let (_, call) = turn
                        .open_tools
                        .remove(position)
                        .context("missing tool call")?;
                    self.tool_finished(
                        &session,
                        call,
                        ToolCallStatus::Completed,
                        Some(bounded_value(&data["result"])),
                        None,
                    )?;
                }
                Ok(())
            }
            "run.proposal" => self.review(&session, data.clone()).await,
            "run.completed" => {
                self.turns
                    .get_mut(&session)
                    .context("missing active turn")?
                    .completed = true;
                if let Some(answer) = data["answer"].as_str() {
                    self.text(&session, SessionUpdate::AgentMessageChunk, answer)?;
                }
                self.maybe_finish(&session).await
            }
            "run.cancelled" => self.finish(&session, StopReason::Cancelled).await,
            "run.failed" => {
                self.turn_error(
                    &session,
                    -32603,
                    data["message"].as_str().unwrap_or("Agent run failed"),
                )
                .await
            }
            _ => Ok(()),
        }
    }

    async fn review(&mut self, session: &str, proposal: Value) -> Result<()> {
        let tool = review_tool_id(&proposal);
        let turn = self.turns.get_mut(session).context("missing turn")?;
        turn.stage = Stage::Reviewing;
        turn.proposal = Some(proposal.clone());
        let canonical = turn.binding.is_some();
        let cancelled = turn.cancelled;
        let title = if canonical {
            "Apply reviewed proposal to shared document"
        } else {
            "Review draft; application requires a Teammates document"
        };
        let mut meta = schema::Meta::new();
        meta.insert(
            "teammates".into(),
            json!({"proposal_id":proposal["id"],"canonical_document":canonical,
            "actor":turn.actor,"access":turn.actor.as_ref().map(protocol::Actor::access_metadata),"application":"_teammates/proposal.commit"}),
        );
        let tool = ToolCall::new(tool, title)
            .kind(ToolKind::Edit)
            .status(ToolCallStatus::Pending)
            .content(vec![proposal_diff(&self.root, &proposal)?])
            .meta(meta);
        self.update(session, SessionUpdate::ToolCall(tool.clone()))?;
        if cancelled {
            return self
                .request_owner(
                    Method::ProposalReject,
                    json!({"proposal_id":proposal["id"]}),
                    Pending::Reject(session.to_owned()),
                )
                .await;
        }
        let name = if canonical {
            "Apply once to shared document"
        } else {
            "Keep draft for explicit checked application"
        };
        self.ask_permission(session, tool, name, "Reject proposal", None)
    }

    fn ask_permission(
        &mut self,
        session: &str,
        tool: ToolCall,
        name: &str,
        reject: &str,
        request_id: Option<String>,
    ) -> Result<()> {
        let permission = schema::RequestPermissionRequest::new(
            session.to_owned(),
            tool.into(),
            vec![
                schema::PermissionOption::new(
                    "allow-once",
                    name,
                    schema::PermissionOptionKind::AllowOnce,
                ),
                schema::PermissionOption::new(
                    "reject-once",
                    reject,
                    schema::PermissionOptionKind::RejectOnce,
                ),
            ],
        );
        let key = self.fresh_id();
        let callback = key.clone();
        let tx = self.callbacks.clone();
        self.client
            .prepare_request(permission)
            .on_receiving_result(async move |result| {
                tx.send(Input::Permission(callback, result))
                    .await
                    .map_err(|_| sdk::Error::internal_error())
            })?;
        self.client_pending.insert(
            key,
            ClientRequest::Permission {
                request_id,
                session: session.to_owned(),
            },
        );
        Ok(())
    }

    async fn permission(
        &mut self,
        session: String,
        result: sdk::Result<schema::RequestPermissionResponse>,
    ) -> Result<()> {
        use schema::RequestPermissionOutcome;
        let selected = match result.map(|response| response.outcome) {
            Ok(RequestPermissionOutcome::Cancelled) => return self.cancel(&session).await,
            Ok(RequestPermissionOutcome::Selected(option)) => {
                option.option_id.0.as_ref() == "allow-once"
            }
            _ => false,
        };
        let turn = self
            .turns
            .get_mut(&session)
            .context("missing active turn")?;
        let proposal = turn
            .proposal
            .as_ref()
            .context("permission has no proposal")?
            .clone();
        let allowed = !turn.cancelled && selected;
        if allowed {
            if let Some(binding) = turn.binding.clone() {
                turn.stage = Stage::Committing;
                let commit = json!({
                    "proposal_id":proposal["id"],
                    "document_id":binding.document_id,
                    "expected_version":binding.version,
                    "op_id":protocol::stable_uuid("acp-commit",proposal["id"].as_str().context("missing proposal id")?)
                });
                self.request_owner(Method::ProposalCommit, commit, Pending::Commit(session))
                    .await
            } else {
                turn.stage = Stage::Reviewed;
                let output = json!({
                    "proposal_id":proposal["id"],
                    "applied":false,
                    "status":"awaiting_explicit_document_attach"
                });
                self.tool_finished(
                    &session,
                    review_tool_id(&proposal),
                    ToolCallStatus::Completed,
                    Some(output),
                    Some("Draft retained. No file was written. Attach the matching canonical document and invoke _teammates/proposal.commit to apply it with version checks."),
                )?;
                self.maybe_finish(&session).await
            }
        } else {
            turn.stage = Stage::Rejecting;
            self.request_owner(
                Method::ProposalReject,
                json!({"proposal_id":proposal["id"]}),
                Pending::Reject(session),
            )
            .await
        }
    }

    async fn cancel(&mut self, session: &str) -> Result<()> {
        let Some(turn) = self.turns.get_mut(session) else {
            return Ok(());
        };
        if turn.cancelled {
            return Ok(());
        }
        turn.cancelled = true;
        self.client_pending.retain(|_, p| match p {
            ClientRequest::Read { session: s, .. }
            | ClientRequest::Permission { session: s, .. } => s != session,
        });
        match turn.stage {
            Stage::Committing | Stage::Rejecting | Stage::Starting | Stage::Capturing => Ok(()),
            Stage::Reviewing => {
                turn.stage = Stage::Rejecting;
                let proposal = turn.proposal.as_ref().context("missing proposal")?["id"].clone();
                self.request_owner(
                    Method::ProposalReject,
                    json!({"proposal_id":proposal}),
                    Pending::Reject(session.to_owned()),
                )
                .await
            }
            Stage::Running => {
                let run = turn.run_id.clone().context("missing running id")?;
                self.request_owner(
                    Method::RunCancel,
                    json!({"run_id":run}),
                    Pending::Cancel(session.to_owned()),
                )
                .await
            }
            Stage::Reading | Stage::Reviewed => self.finish(session, StopReason::Cancelled).await,
        }
    }

    async fn cancelled_or_missing(&mut self, session: &str) -> Result<bool> {
        let Some(turn) = self.turns.get(session) else {
            return Ok(true);
        };
        if turn.cancelled {
            self.finish(session, StopReason::Cancelled).await?;
            return Ok(true);
        }
        Ok(false)
    }

    async fn maybe_finish(&mut self, session: &str) -> Result<()> {
        if let Some(turn) = self.turns.get(session)
            && (turn.completed || turn.cancelled)
            && (turn.proposal.is_none() || turn.stage == Stage::Reviewed)
        {
            let reason = if turn.cancelled {
                StopReason::Cancelled
            } else {
                StopReason::EndTurn
            };
            self.finish(session, reason).await?;
        }
        Ok(())
    }

    fn clear_turn_requests(&mut self, session: &str) {
        // The owner can publish run.cancelled before replying to run.cancel.
        // A late reply must never finish a subsequent turn in this session.
        self.pending
            .retain(|_, request| !request.belongs_to_turn(session));
        self.client_pending.retain(|_, request| match request {
            ClientRequest::Read { session: id, .. }
            | ClientRequest::Permission { session: id, .. } => id != session,
        });
    }

    async fn finish(&mut self, session: &str, reason: StopReason) -> Result<()> {
        let Some(turn) = self.turns.remove(session) else {
            return Ok(());
        };
        self.clear_turn_requests(session);
        for (_, call) in turn.open_tools {
            self.tool_finished(
                session,
                call,
                ToolCallStatus::Failed,
                None,
                Some("Turn ended before the tool completed."),
            )?;
        }
        let mut response = schema::PromptResponse::new(reason);
        if let Some(actor) = turn.actor {
            let mut meta = schema::Meta::new();
            meta.insert(
                "teammates".into(),
                json!({"actor":actor,"access":actor.access_metadata()}),
            );
            response = response.meta(meta);
        }
        self.reply(turn.request_id, serde_json::to_value(response)?)
    }

    async fn turn_error(&mut self, session: &str, code: i32, message: &str) -> Result<()> {
        if self.turns.get(session).is_some_and(|t| t.cancelled) {
            return self.finish(session, StopReason::Cancelled).await;
        }
        if let Some(turn) = self.turns.remove(session) {
            self.clear_turn_requests(session);
            if let Some(proposal) = &turn.proposal {
                self.tool_finished(
                    session,
                    review_tool_id(proposal),
                    ToolCallStatus::Failed,
                    None,
                    Some(message),
                )?;
            }
            self.error(turn.request_id, code, message)?;
        }
        Ok(())
    }

    fn replay(&mut self, session: &str, event: &Value) -> Result<()> {
        let payload = &event["payload"];
        let run = event["run_id"].as_str().unwrap_or("").to_owned();
        match event["kind"].as_str().unwrap_or("") {
            "run.started" => self.text(
                session,
                SessionUpdate::UserMessageChunk,
                payload["prompt"].as_str().unwrap_or(""),
            ),
            "run.completed" => self.text(
                session,
                SessionUpdate::AgentMessageChunk,
                payload["answer"].as_str().unwrap_or(""),
            ),
            "run.failed" | "run.interrupted" | "run.cancelled" => self.text(
                session,
                SessionUpdate::AgentMessageChunk,
                payload["message"]
                    .as_str()
                    .unwrap_or("The prior run was cancelled or interrupted."),
            ),
            "tool.called" => {
                self.replay_counter += 1;
                let call = format!("replay:{run}:{}", self.replay_counter);
                let name = payload["name"].as_str().unwrap_or("tool").to_owned();
                self.replay_tools
                    .started(session, &run, name.clone(), call.clone());
                self.tool_started(session, call, name, &payload["arguments"])
            }
            "tool.result" => {
                if let Some(call) = self
                    .replay_tools
                    .completed(&run, payload["name"].as_str().unwrap_or(""))
                {
                    self.tool_finished(
                        session,
                        call,
                        ToolCallStatus::Completed,
                        Some(bounded_value(&payload["result"])),
                        None,
                    )?;
                }
                Ok(())
            }
            "proposal.created" => self.update(
                session,
                SessionUpdate::ToolCall(
                    ToolCall::new(
                        format!("proposal:{}", payload["proposal_id"].as_str().unwrap_or("")),
                        "Stored review proposal",
                    )
                    .kind(ToolKind::Edit)
                    .status(ToolCallStatus::Completed)
                    .raw_output(payload.clone())
                    .content(vec![text_content(
                        "Stored proposal. Replay never requests permission or applies edits.",
                    )]),
                ),
            ),
            _ => Ok(()),
        }
    }
}

fn initialize_result() -> schema::InitializeResponse {
    let mut meta = schema::Meta::new();
    meta.insert(
        "teammates/editorAccess".into(),
        json!({"role":"human","grants":protocol::Grants::HUMAN}),
    );
    meta.insert("teammates/workspace".into(), json!(true));
    meta.insert("teammates/selectionContext".into(), json!(true));
    meta.insert(
        "teammates/review".into(),
        json!({"canonicalApply":"_teammates/proposal.commit","clientFilesystemWrites":false}),
    );
    meta.insert("teammates/externalMcp".into(), json!(false));
    schema::InitializeResponse::new(sdk::schema::ProtocolVersion::V1)
        .agent_info(
            schema::Implementation::new("teammates", env!("CARGO_PKG_VERSION"))
                .title("Teammates".to_string()),
        )
        .agent_capabilities(
            schema::AgentCapabilities::new()
                .load_session(true)
                .prompt_capabilities(schema::PromptCapabilities::new().embedded_context(true))
                .meta(meta),
        )
}

fn session_setup(root: &Path, method: &str, params: Value) -> Result<Option<String>> {
    let (cwd, mcp, additional, system_prompt, session) = if method == "session/new" {
        let request: schema::NewSessionRequest = serde_json::from_value(params)?;
        (
            request.cwd,
            request.mcp_servers,
            request.additional_directories,
            request.system_prompt,
            None,
        )
    } else {
        let request: schema::LoadSessionRequest = serde_json::from_value(params)?;
        ensure!(!request.session_id.0.is_empty(), "sessionId is required");
        (
            request.cwd,
            request.mcp_servers,
            request.additional_directories,
            request.system_prompt,
            Some(request.session_id.to_string()),
        )
    };
    ensure!(
        cwd.is_absolute() && cwd.canonicalize()? == root,
        "cwd must match the configured absolute project root"
    );
    ensure!(
        mcp.is_empty(),
        "This adapter supports mcpServers: [] only; external MCP tools are not enabled"
    );
    ensure!(
        additional.is_empty(),
        "Additional directories are not supported"
    );
    ensure!(
        system_prompt.is_none(),
        "Client system prompts are not supported"
    );
    Ok(session)
}

fn parse_prompt(root: &Path, params: &schema::PromptRequest) -> Result<(String, Target)> {
    let mut texts = Vec::new();
    let mut targets = Vec::new();
    for block in &params.prompt {
        match block {
            ContentBlock::Text(content) => texts.push(content.text.as_str()),
            ContentBlock::ResourceLink(link) => targets.push(Target::ClientFile {
                path: uri_path(root, &link.uri)?,
            }),
            ContentBlock::Resource(resource) => {
                let EmbeddedResourceResource::TextResourceContents(content) = &resource.resource
                else {
                    bail!("Only embedded text resources are supported");
                };
                targets.push(Target::Embedded {
                    path: uri_path(root, &content.uri)?,
                    text: content.text.clone(),
                });
            }
            _ => bail!("Unsupported prompt content type"),
        }
    }
    let meta = params
        .meta
        .as_ref()
        .and_then(|m| m.get("teammates"))
        .unwrap_or(&Value::Null);
    if let Some(document) = meta["document_id"].as_str() {
        targets.push(Target::Workspace(document.to_owned()));
    }
    if let Some(path) = meta["path"].as_str() {
        targets.push(Target::ClientFile {
            path: relative_path(root, path)?,
        });
    }
    ensure!(
        targets.len() == 1,
        "Attach exactly one text document, or provide _meta.teammates.document_id/path"
    );
    let prompt = texts.join("\n");
    ensure!(
        !prompt.trim().is_empty() && prompt.len() <= 256 * 1024,
        "Prompt text must contain 1..262144 bytes"
    );
    Ok((prompt, targets.remove(0)))
}

fn relative_path(root: &Path, input: &str) -> Result<String> {
    ensure!(
        !input.contains('\0') && !input.contains('\\'),
        "Invalid document path"
    );
    let path = Path::new(input);
    let relative = if path.is_absolute() {
        path.strip_prefix(root)
            .context("Document is outside the project root")?
    } else {
        path
    };
    ensure!(
        !relative.as_os_str().is_empty()
            && relative
                .components()
                .all(|c| matches!(c, Component::Normal(_))),
        "Document path must stay inside the project root"
    );
    let mut current = root.to_owned();
    for component in relative.components() {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) => ensure!(
                !metadata.file_type().is_symlink(),
                "Symlink document paths are not supported"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("Cannot inspect document path"),
        }
    }
    relative
        .to_str()
        .map(str::to_owned)
        .context("Document path is not UTF-8")
}

fn uri_path(root: &Path, uri: &str) -> Result<String> {
    let value = uri
        .strip_prefix("file://")
        .context("Only local file resource URIs are supported")?;
    let value = value
        .strip_prefix("localhost/")
        .map(|x| format!("/{x}"))
        .unwrap_or_else(|| value.to_owned());
    ensure!(
        value.starts_with('/') && !value.contains('?') && !value.contains('#'),
        "Invalid local file URI"
    );
    let mut decoded = Vec::new();
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let a = bytes.next().context("Invalid URI escape")?;
            let b = bytes.next().context("Invalid URI escape")?;
            let hex = |c: u8| (c as char).to_digit(16).context("Invalid URI escape");
            decoded.push((hex(a)? * 16 + hex(b)?) as u8);
        } else {
            decoded.push(byte);
        }
    }
    relative_path(
        root,
        &String::from_utf8(decoded).context("URI is not UTF-8")?,
    )
}

fn split_text(text: &str) -> Result<(Vec<String>, bool, &'static str)> {
    let crlf = text.contains("\r\n");
    let normalized = if crlf {
        text.replace("\r\n", "\n")
    } else {
        text.to_owned()
    };
    ensure!(
        !normalized.contains('\r'),
        "Mixed or bare-CR line endings are not supported"
    );
    if crlf {
        ensure!(
            !text.replace("\r\n", "").contains('\n'),
            "Mixed line endings are not supported"
        );
    }
    let endofline = normalized.ends_with('\n');
    let body = if endofline {
        &normalized[..normalized.len() - 1]
    } else {
        &normalized
    };
    Ok((
        body.split('\n').map(str::to_owned).collect(),
        endofline,
        if crlf { "dos" } else { "unix" },
    ))
}

fn snapshot_text(snapshot: &Value, lines: &Value) -> Result<String> {
    let lines = lines
        .as_array()
        .context("proposal lines missing")?
        .iter()
        .map(|v| v.as_str().context("invalid proposal line"))
        .collect::<Result<Vec<_>>>()?;
    let separator = if snapshot["fileformat"] == "dos" {
        "\r\n"
    } else {
        "\n"
    };
    let mut text = lines.join(separator);
    if snapshot["endofline"] == true {
        text.push_str(separator);
    }
    Ok(text)
}

fn proposal_diff(root: &Path, proposal: &Value) -> Result<ToolCallContent> {
    let base = &proposal["base"];
    let relative = relative_path(
        root,
        base["path"].as_str().context("proposal path missing")?,
    )?;
    Ok(schema::Diff::new(
        root.join(relative),
        snapshot_text(base, &proposal["replacement_lines"])?,
    )
    .old_text(snapshot_text(base, &base["lines"])?)
    .into())
}

fn review_tool_id(proposal: &Value) -> String {
    format!("proposal:{}", proposal["id"].as_str().unwrap_or("unknown"))
}

fn text_content(text: &str) -> ToolCallContent {
    ToolCallContent::Content(schema::Content::new(ContentBlock::Text(
        schema::TextContent::new(text),
    )))
}

fn bounded_value(value: &Value) -> Value {
    let encoded = serde_json::to_vec(value).unwrap_or_default();
    if encoded.len() > 256 * 1024 {
        json!({"truncated":true,"encodedBytes":encoded.len(),"sha256":format!("{:x}",Sha256::digest(encoded)),"detail":"The complete tool event is retained by Teammates."})
    } else {
        value.clone()
    }
}

fn native_error_code(code: &str) -> i32 {
    match code {
        "unknown_method" => -32601,
        "not_found" => -32002,
        "unknown_agent" | "agent_configuration" => -32000,
        "invalid_params" | "busy" | "stale_version" | "stale_generation" | "invalid_state" => {
            -32602
        }
        _ => -32603,
    }
}

async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, value: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    ensure!(
        bytes.len() <= MAX_FRAME_BYTES,
        "ACP frame exceeds the size limit"
    );
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finishing_a_turn_discards_its_late_owner_replies_only() {
        let mut pending = vec![
            Pending::Cancel("first".into()),
            Pending::ReadDocument("first".into()),
            Pending::Cancel("second".into()),
            Pending::Forward("first".into()),
        ];
        pending.retain(|request| !request.belongs_to_turn("first"));
        assert!(
            matches!(pending.as_slice(), [Pending::Cancel(session), Pending::Forward(_)] if session == "second")
        );
    }

    #[test]
    fn finishing_one_replay_preserves_another_sessions_unmatched_tool() {
        let mut replay = ReplayTools::default();
        replay.started("first", "run-a", "read_buffer".into(), "call-a".into());
        replay.started("second", "run-b", "read_buffer".into(), "call-b".into());

        // A short history may finish while another session's tool result is
        // waiting on its next page. Its call ID must survive that cleanup.
        replay.finish_session("first");
        assert_eq!(replay.completed("run-a", "read_buffer"), None);
        assert_eq!(
            replay.completed("run-b", "read_buffer"),
            Some("call-b".into())
        );
        assert_eq!(replay.completed("run-b", "read_buffer"), None);
        replay.finish_session("second");
        assert!(replay.calls.is_empty());
        assert!(replay.session_runs.is_empty());
    }

    #[test]
    fn stable_initialization_advertises_only_implemented_capabilities() {
        let response = serde_json::to_value(initialize_result()).unwrap();
        assert_eq!(response["protocolVersion"], 1);
        assert_eq!(response["agentCapabilities"]["loadSession"], true);
        assert_eq!(
            response["agentCapabilities"]["promptCapabilities"]["image"],
            false
        );
        assert_eq!(
            response["agentCapabilities"]["_meta"]["teammates/review"]["clientFilesystemWrites"],
            false
        );
        assert!(response.get("v").is_none());
    }

    #[test]
    fn resource_paths_decode_without_allowing_root_escape() {
        let root = Path::new("/project");
        assert_eq!(
            uri_path(root, "file:///project/a%20b.rs").unwrap(),
            "a b.rs"
        );
        assert!(uri_path(root, "file:///project/%2e%2e/private").is_err());
        assert!(uri_path(root, "file://remote/project/a").is_err());
        assert!(uri_path(root, "https://example.com/a").is_err());
        assert!(uri_path(root, "file:///project/%00").is_err());
    }

    #[test]
    fn captures_preserve_empty_lines_and_line_endings() {
        assert_eq!(
            split_text("").unwrap(),
            (vec![String::new()], false, "unix")
        );
        assert_eq!(
            split_text("a\n\n").unwrap(),
            (vec!["a".into(), "".into()], true, "unix")
        );
        assert_eq!(
            split_text("a\r\n").unwrap(),
            (vec!["a".into()], true, "dos")
        );
        assert!(split_text("a\r\nb\n").is_err());
    }

    #[test]
    fn prompt_requires_explicit_single_document() {
        let root = Path::new("/project");
        let mut valid = schema::PromptRequest::new(
            "session",
            vec![ContentBlock::Text(schema::TextContent::new("Change this"))],
        );
        assert!(parse_prompt(root, &valid).is_err());
        valid.meta = Some(schema::Meta::from_iter([(
            "teammates".into(),
            json!({"document_id":"doc"}),
        )]));
        assert!(matches!(
            parse_prompt(root, &valid).unwrap().1,
            Target::Workspace(_)
        ));
        valid.meta = Some(schema::Meta::from_iter([(
            "teammates".into(),
            json!({"document_id":"doc","path":"src.rs"}),
        )]));
        assert!(parse_prompt(root, &valid).is_err());
    }

    #[test]
    fn diff_content_matches_the_standard_schema_fields() {
        let proposal = json!({"id":"p","base":{"path":"a.rs","lines":["old"],"endofline":true,"fileformat":"unix"},"replacement_lines":["new"]});
        let diff = proposal_diff(Path::new("/project"), &proposal).unwrap();
        assert_eq!(
            serde_json::to_value(diff).unwrap(),
            json!({"type":"diff","path":"/project/a.rs","oldText":"old\n","newText":"new\n"})
        );
        assert_eq!(review_tool_id(&proposal), "proposal:p");
    }
}
