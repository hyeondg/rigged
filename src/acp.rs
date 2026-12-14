//! Stable ACP v1 stdio adapter over Rigged's durable owner process.
//!
//! Wire contracts were checked against agentclientprotocol/agent-client-protocol
//! commit 6cfd016aa671d049c7ae35a0354f09b68168050c, schema/v1/schema.json and
//! docs/protocol/v1/{transports,initialization,session-setup,tool-calls}.mdx.
//! This adapter intentionally does not execute external MCP servers or issue
//! unversioned client filesystem writes. Its advertised extensions expose the
//! checked canonical-document broker instead.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Component, Path, PathBuf},
    process::Stdio,
};

use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    process::Command,
};
use tokio_util::codec::{FramedRead, LinesCodec};

use crate::protocol::MAX_FRAME_BYTES;

pub const ACP_PROTOCOL_VERSION: u64 = 1;
pub const ACP_SCHEMA_REVISION: &str = "6cfd016aa671d049c7ae35a0354f09b68168050c";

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
    request_id: Value,
    prompt: String,
    run_id: Option<String>,
    stage: Stage,
    cancelled: bool,
    completed: bool,
    proposal: Option<Value>,
    binding: Option<Binding>,
    mock_replacement: Option<Value>,
    mock_delay_ms: Option<Value>,
    open_tools: VecDeque<(String, String)>,
    next_tool: u64,
}

#[derive(Debug)]
enum Pending {
    Forward(Value),
    New(Value),
    Load { id: Value, session: String },
    ReadDocument(String),
    Capture(String),
    Start(String),
    Cancel(String),
    Commit(String),
    Reject(String),
}

#[derive(Debug)]
enum ClientRequest {
    Read { session: String, path: String },
    Permission { session: String },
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

struct Adapter<W> {
    output: W,
    child: Box<dyn AsyncWrite + Unpin + Send>,
    root: PathBuf,
    provider: String,
    model: String,
    initialized: bool,
    client_can_read: bool,
    connection: String,
    next_id: u64,
    sessions: HashSet<String>,
    loading: HashSet<String>,
    turns: HashMap<String, Turn>,
    pending: HashMap<String, Pending>,
    client_pending: HashMap<String, ClientRequest>,
    seen: HashMap<String, String>,
    completed_ids: HashSet<String>,
    replies: HashMap<String, Value>,
    reply_bytes: usize,
    replay_tools: ReplayTools,
    replay_counter: u64,
}

/// Connect to a shared owner or use the legacy standalone --db option.
pub async fn serve(
    socket: Option<PathBuf>,
    db: Option<PathBuf>,
    root: PathBuf,
    provider: String,
    model: String,
    treesitter_config: Option<PathBuf>,
) -> Result<()> {
    ensure!(
        matches!(provider.as_str(), "mock" | "openai"),
        "unsupported provider"
    );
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
        write_frame(&mut write,&json!({"v":1,"method":"hello","id":"enroll","params":{"client_instance_id":format!("acp-{}",uuid::Uuid::new_v4())}})).await?;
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
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .context("cannot start Rigged owner process")?;
        let child_stdin = child.stdin.take().context("missing sidecar stdin")?;
        let child_stdout = child.stdout.take().context("missing sidecar stdout")?;
        legacy = Some(child);
        (Box::new(child_stdin), Box::new(child_stdout))
    };
    let mut adapter = Adapter {
        output: tokio::io::stdout(),
        child: child_stdin,
        root,
        provider,
        model,
        initialized: false,
        client_can_read: false,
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
    let mut input = FramedRead::new(
        tokio::io::stdin(),
        LinesCodec::new_with_max_length(MAX_FRAME_BYTES),
    );
    let mut owner = FramedRead::new(
        child_stdout,
        LinesCodec::new_with_max_length(MAX_FRAME_BYTES),
    );
    let outcome: Result<()> = async {
        loop {
            tokio::select! {
                line = input.next() => {
                    let Some(line) = line else { break; };
                    let line = line.context("invalid or oversized ACP frame")?;
                    match serde_json::from_str::<Value>(&line) {
                        Ok(message) => adapter.incoming(message).await?,
                        Err(error) => adapter.send(rpc_error(Value::Null, -32700, &error.to_string())).await?,
                    }
                }
                line = owner.next() => {
                    let Some(line) = line else {
                        bail!("Rigged owner process closed its connection");
                    };
                    let message = serde_json::from_str(&line.context("invalid sidecar frame")?)?;
                    adapter.owner_message(message).await?;
                }
                _ = tokio::signal::ctrl_c() => break,
            }
        }
        Ok(())
    }.await;
    // Closing the pipe lets the owner durably fence and abort its active runs.
    drop(adapter);
    if let Some(mut child) = legacy
        && tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
            .await
            .is_err()
    {
        let _ = child.kill().await;
    }
    outcome
}

impl<W: AsyncWrite + Unpin> Adapter<W> {
    async fn send(&mut self, message: Value) -> Result<()> {
        write_frame(&mut self.output, &message).await
    }

    async fn reply(&mut self, id: Value, result: Value) -> Result<()> {
        self.answer(json!({"jsonrpc":"2.0", "id":id, "result":result}))
            .await
    }

    async fn error(&mut self, id: Value, code: i64, message: &str) -> Result<()> {
        self.answer(rpc_error(id, code, message)).await
    }

    async fn answer(&mut self, message: Value) -> Result<()> {
        let size = serde_json::to_vec(&message)?.len();
        if self.reply_bytes + size > 16 * 1024 * 1024 || self.replies.len() >= 1024 {
            self.replies.clear();
            self.reply_bytes = 0;
        }
        if let Some(id) = message.get("id") {
            self.completed_ids.insert(id.to_string());
            self.replies.insert(id.to_string(), message.clone());
            self.reply_bytes += size;
        }
        self.send(message).await
    }

    async fn update(&mut self, session: &str, update: Value) -> Result<()> {
        self.send(json!({"jsonrpc":"2.0","method":"session/update", "params":{"sessionId":session,"update":update}})).await
    }

    async fn text(&mut self, session: &str, kind: &str, text: &str) -> Result<()> {
        // Bound JSON expansion while preserving every character of the message.
        for chunk in text.chars().collect::<Vec<_>>().chunks(16_000) {
            let text: String = chunk.iter().collect();
            self.update(
                session,
                json!({"sessionUpdate":kind,"content":{"type":"text","text":text}}),
            )
            .await?;
        }
        Ok(())
    }

    fn fresh_id(&mut self) -> String {
        self.next_id += 1;
        format!("rigged:{}:{}", self.connection, self.next_id)
    }

    async fn request_owner(&mut self, method: &str, params: Value, pending: Pending) -> Result<()> {
        let id = self.fresh_id();
        write_frame(
            &mut self.child,
            &json!({"v":1,"id":id,"method":method,"params":params}),
        )
        .await?;
        self.pending.insert(id, pending);
        Ok(())
    }

    async fn request_client(
        &mut self,
        method: &str,
        params: Value,
        pending: ClientRequest,
    ) -> Result<()> {
        let id = self.fresh_id();
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        self.client_pending.insert(id, pending);
        Ok(())
    }

    async fn incoming(&mut self, message: Value) -> Result<()> {
        if !message.is_object() || message["jsonrpc"] != "2.0" {
            return self
                .send(rpc_error(
                    Value::Null,
                    -32600,
                    "Expected a JSON-RPC 2.0 object",
                ))
                .await;
        }
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            if message.get("id").is_some()
                && (message.get("result").is_some() || message.get("error").is_some())
            {
                return self.client_response(message).await;
            }
            return self
                .send(rpc_error(Value::Null, -32600, "Invalid JSON-RPC message"))
                .await;
        };
        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
        let Some(id) = message.get("id").cloned() else {
            if self.initialized
                && method == "session/cancel"
                && let Some(session) = params["sessionId"].as_str()
            {
                self.cancel(session).await?;
            }
            return Ok(());
        };
        if !(id.is_null() || id.is_number() || id.is_string()) || id.to_string().len() > 256 {
            return self
                .send(rpc_error(Value::Null, -32600, "Invalid request id"))
                .await;
        }
        let key = id.to_string();
        let fingerprint = format!("{:x}", Sha256::digest(serde_json::to_vec(&message)?));
        if let Some(previous) = self.seen.get(&key) {
            if previous != &fingerprint {
                return self
                    .send(rpc_error(
                        id,
                        -32600,
                        "Request id belongs to different content",
                    ))
                    .await;
            }
            if let Some(reply) = self.replies.get(&key).cloned() {
                return self.send(reply).await;
            }
            if self.completed_ids.contains(&key) {
                return self
                    .send(rpc_error(
                        id,
                        -32600,
                        "Previous response expired; resume without repeating the mutation",
                    ))
                    .await;
            }
            // An identical outstanding request is already being handled.
            return Ok(());
        }
        if self.seen.len() >= 100_000 {
            return self
                .error(id, -32600, "Connection request limit reached; reconnect")
                .await;
        }
        self.seen.insert(key, fingerprint);
        if method != "initialize" && !self.initialized {
            return self
                .error(id, -32600, "Initialize the connection first")
                .await;
        }
        if !params.is_object() {
            return self.error(id, -32602, "Parameters must be an object").await;
        }
        match method {
            "initialize" => {
                if self.initialized {
                    return self
                        .error(id, -32600, "Connection is already initialized")
                        .await;
                }
                if params["protocolVersion"].as_u64().is_none_or(|v| v > 65535) {
                    return self
                        .error(
                            id,
                            -32602,
                            "protocolVersion must be an unsigned 16-bit integer",
                        )
                        .await;
                }
                self.client_can_read = params["clientCapabilities"]["fs"]["readTextFile"] == true;
                self.initialized = true;
                self.reply(id, initialize_result()).await
            }
            "session/new" | "session/load" => {
                if let Err(error) = validate_setup(&self.root, &params) {
                    return self.error(id, -32602, &error.to_string()).await;
                }
                if method == "session/new" {
                    self.request_owner(
                        "session.open",
                        json!({"title":"ACP session"}),
                        Pending::New(id),
                    )
                    .await
                } else {
                    let Some(session) = params["sessionId"].as_str().filter(|x| !x.is_empty())
                    else {
                        return self.error(id, -32602, "sessionId is required").await;
                    };
                    let session = session.to_owned();
                    if self.turns.contains_key(&session) || !self.loading.insert(session.clone()) {
                        return self.error(id, -32602, "Session is busy").await;
                    }
                    self.request_owner(
                        "session.events",
                        json!({"session_id":session,"after_sequence":"0","limit":100,"conversation_only":true}),
                        Pending::Load { id, session },
                    )
                    .await
                }
            }
            "session/prompt" => self.prompt(id, params).await,
            _ if method.starts_with("_rigged/") => {
                let native = &method["_rigged/".len()..];
                if native.is_empty() || native.contains('/') {
                    return self.error(id, -32601, "Unknown Rigged extension").await;
                }
                self.request_owner(native, params, Pending::Forward(id))
                    .await
            }
            _ => self.error(id, -32601, "Method not found").await,
        }
    }

    async fn prompt(&mut self, id: Value, params: Value) -> Result<()> {
        let Some(session) = params["sessionId"].as_str() else {
            return self.error(id, -32602, "sessionId is required").await;
        };
        let session = session.to_owned();
        if !self.sessions.contains(&session) {
            return self
                .error(id, -32002, "Session is not active; create or load it first")
                .await;
        }
        if self.turns.contains_key(&session) || self.loading.contains(&session) {
            return self
                .error(id, -32602, "Session already has an active turn")
                .await;
        }
        let (prompt, target) = match parse_prompt(&self.root, &params) {
            Ok(parsed) => parsed,
            Err(error) => return self.error(id, -32602, &error.to_string()).await,
        };
        if matches!(target, Target::ClientFile { .. }) && !self.client_can_read {
            return self.error(id, -32602, "Reading a resource link requires client fs.readTextFile; embed its text or attach a Rigged document").await;
        }
        if self.turns.len() >= 64 {
            return self.error(id, -32602, "Too many active turns").await;
        }
        let meta = &params["_meta"]["rigged"];
        if self.provider != "mock"
            && (meta.get("mock_replacement_lines").is_some() || meta.get("mock_delay_ms").is_some())
        {
            return self
                .error(id, -32602, "Mock options require --provider mock")
                .await;
        }
        self.turns.insert(
            session.clone(),
            Turn {
                request_id: id,
                prompt,
                run_id: None,
                stage: Stage::Reading,
                cancelled: false,
                completed: false,
                proposal: None,
                binding: None,
                mock_replacement: meta.get("mock_replacement_lines").cloned(),
                mock_delay_ms: meta.get("mock_delay_ms").cloned(),
                open_tools: VecDeque::new(),
                next_tool: 0,
            },
        );
        match target {
            Target::Workspace(document_id) => {
                self.request_owner(
                    "document.read",
                    json!({"document_id":document_id}),
                    Pending::ReadDocument(session),
                )
                .await
            }
            Target::ClientFile { path } => {
                self.request_client(
                    "fs/read_text_file",
                    json!({"sessionId":session,"path":self.root.join(&path)}),
                    ClientRequest::Read { session, path },
                )
                .await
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
                    "document.capture",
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
        self.request_owner("buffer.capture", json!({
            "session_id":session,"path":path,"lines":lines,"endofline":endofline,"fileformat":fileformat,
            "lease":{"editor_id":format!("acp:{}",self.connection),"bufnr":1,"generation":self.next_id.to_string(),"changedtick":"0"}
        }), Pending::Capture(session.to_owned())).await
    }

    async fn owner_message(&mut self, message: Value) -> Result<()> {
        if let Some(id) = message["id"].as_str() {
            let Some(pending) = self.pending.remove(id) else {
                return Ok(());
            };
            if let Some(error) = message.get("error") {
                let text = error["message"].as_str().unwrap_or("Rigged request failed");
                let code = native_error_code(error["code"].as_str().unwrap_or("internal_error"));
                return match pending {
                    Pending::Forward(id) | Pending::New(id) => self.error(id, code, text).await,
                    Pending::Load { id, session } => {
                        self.loading.remove(&session);
                        self.replay_tools.finish_session(&session);
                        self.error(id, code, text).await
                    }
                    Pending::Cancel(session)
                        if self.turns.get(&session).is_some_and(|t| t.cancelled) =>
                    {
                        self.finish(&session, "cancelled").await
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
            Pending::Forward(id) => self.reply(id, result).await,
            Pending::New(id) => {
                let session = result["id"]
                    .as_str()
                    .context("owner returned no session id")?
                    .to_owned();
                self.sessions.insert(session.clone());
                self.reply(id, json!({"sessionId":session})).await
            }
            Pending::Load { id, session } => {
                let events = result["events"]
                    .as_array()
                    .context("owner returned no history")?;
                for event in events {
                    self.replay(&session, event).await?;
                }
                if result["done"] == true {
                    self.loading.remove(&session);
                    self.replay_tools.finish_session(&session);
                    self.sessions.insert(session);
                    self.reply(id, json!({})).await
                } else {
                    let cursor = result["next_sequence"]
                        .as_str()
                        .context("history cursor missing")?;
                    ensure!(!events.is_empty(), "history page made no progress");
                    self.request_owner(
                        "session.events",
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
                self.turns.get_mut(&session).unwrap().binding = Some(Binding {
                    document_id,
                    version: result["version"].clone(),
                });
                self.capture(&session, &path, text, true).await
            }
            Pending::Capture(session) => {
                if self.cancelled_or_missing(&session).await? {
                    return Ok(());
                }
                let turn = self.turns.get_mut(&session).unwrap();
                turn.stage = Stage::Starting;
                let mut args = json!({"session_id":session,"snapshot_id":result["id"],"prompt":turn.prompt,"provider":self.provider,"model":self.model});
                if let Some(value) = &turn.mock_replacement {
                    args["mock_replacement_lines"] = value.clone();
                }
                if let Some(value) = &turn.mock_delay_ms {
                    args["mock_delay_ms"] = value.clone();
                }
                self.request_owner("run.start", args, Pending::Start(session))
                    .await
            }
            Pending::Start(session) => {
                let Some(turn) = self.turns.get_mut(&session) else {
                    return Ok(());
                };
                let run = result["id"].as_str().context("run id missing")?.to_owned();
                turn.run_id = Some(run.clone());
                turn.stage = Stage::Running;
                if turn.cancelled {
                    self.request_owner(
                        "run.cancel",
                        json!({"run_id":run}),
                        Pending::Cancel(session),
                    )
                    .await?;
                }
                Ok(())
            }
            Pending::Cancel(session) => self.finish(&session, "cancelled").await,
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
                self.update(&session,json!({"sessionUpdate":"tool_call_update","toolCallId":tool,"status":"completed","rawOutput":bounded_value(&result),"content":[text_content("Applied to the canonical shared document. Editor and filesystem projection are separate operations.")]})).await?;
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
                self.update(&session,json!({"sessionUpdate":"tool_call_update","toolCallId":tool,"status":"failed","content":[text_content("Proposal rejected; no edit was applied.")]})).await?;
                self.maybe_finish(&session).await
            }
        }
    }

    async fn notice(&mut self, event: &str, data: &Value) -> Result<()> {
        let session = data["session_id"].as_str().unwrap_or("").to_owned();
        if !self.turns.contains_key(&session) {
            if event != "run.started" {
                self.send(json!({"jsonrpc":"2.0","method":"_rigged/event","params":{"event":event,"data":data}})).await?;
            }
            return Ok(());
        }
        let turn = self.turns.get(&session).unwrap();
        let event_run = data["run_id"].as_str().or_else(|| data["id"].as_str());
        if event_run.is_some() && turn.run_id.as_deref() != event_run {
            return Ok(());
        }
        match event {
            "tool.called" => {
                let turn = self.turns.get_mut(&session).unwrap();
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
                self.update(&session,json!({"sessionUpdate":"tool_call","toolCallId":call,"title":name,"kind":if name=="read_buffer" {"read"} else {"other"},"status":"in_progress","rawInput":bounded_value(&data["arguments"])})).await
            }
            "tool.result" => {
                let name = data["name"].as_str().unwrap_or("tool");
                let turn = self.turns.get_mut(&session).unwrap();
                let position = turn.open_tools.iter().position(|(n, _)| n == name);
                if let Some(position) = position {
                    let (_, call) = turn.open_tools.remove(position).unwrap();
                    self.update(&session,json!({"sessionUpdate":"tool_call_update","toolCallId":call,"status":"completed","rawOutput":bounded_value(&data["result"])})).await?;
                }
                Ok(())
            }
            "run.proposal" => self.review(&session, data.clone()).await,
            "run.completed" => {
                self.turns.get_mut(&session).unwrap().completed = true;
                if let Some(answer) = data["answer"].as_str() {
                    self.text(&session, "agent_message_chunk", answer).await?;
                }
                self.maybe_finish(&session).await
            }
            "run.cancelled" => self.finish(&session, "cancelled").await,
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
            "Review draft; application requires a Rigged document"
        };
        let update = json!({
            "sessionUpdate":"tool_call","toolCallId":tool,"title":title,"kind":"edit","status":"pending",
            "content":[proposal_diff(&self.root,&proposal)?],
            "_meta":{"rigged":{"proposal_id":proposal["id"],"canonical_document":canonical,"application":"_rigged/proposal.commit"}}
        });
        self.update(session, update).await?;
        if cancelled {
            return self
                .request_owner(
                    "proposal.reject",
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
        self.request_client("session/request_permission",json!({
            "sessionId":session,
            "toolCall":{"toolCallId":tool,"title":title,"kind":"edit","status":"pending","content":[proposal_diff(&self.root,&proposal)?]},
            "options":[{"optionId":"allow-once","name":name,"kind":"allow_once"},{"optionId":"reject-once","name":"Reject proposal","kind":"reject_once"}]
        }),ClientRequest::Permission { session:session.to_owned() }).await
    }

    async fn client_response(&mut self, message: Value) -> Result<()> {
        let Some(id) = message["id"].as_str() else {
            return Ok(());
        };
        let Some(pending) = self.client_pending.remove(id) else {
            return Ok(());
        };
        match pending {
            ClientRequest::Read { session, path } => {
                if self.cancelled_or_missing(&session).await? {
                    return Ok(());
                }
                let Some(content) = message["result"]["content"].as_str() else {
                    return self
                        .turn_error(
                            &session,
                            -32603,
                            "Client could not provide the requested file content",
                        )
                        .await;
                };
                self.capture(&session, &path, content, false).await
            }
            ClientRequest::Permission { session } => {
                if !self.turns.contains_key(&session) {
                    return Ok(());
                }
                let outcome = &message["result"]["outcome"];
                if outcome["outcome"] == "cancelled" {
                    return self.cancel(&session).await;
                }
                let turn = self.turns.get_mut(&session).unwrap();
                let proposal = turn
                    .proposal
                    .as_ref()
                    .context("permission has no proposal")?
                    .clone();
                let allowed = !turn.cancelled
                    && outcome["outcome"] == "selected"
                    && outcome["optionId"] == "allow-once";
                if allowed {
                    if let Some(binding) = turn.binding.clone() {
                        turn.stage = Stage::Committing;
                        self.request_owner("proposal.commit",json!({
                            "proposal_id":proposal["id"],"document_id":binding.document_id,"expected_version":binding.version,
                            "op_id":format!("acp-commit-{}",proposal["id"].as_str().unwrap_or(""))
                        }),Pending::Commit(session)).await
                    } else {
                        turn.stage = Stage::Reviewed;
                        self.update(&session,json!({"sessionUpdate":"tool_call_update","toolCallId":review_tool_id(&proposal),"status":"completed","rawOutput":{"proposal_id":proposal["id"],"applied":false,"status":"awaiting_explicit_document_attach"},"content":[text_content("Draft retained. No file was written. Attach the matching canonical document and invoke _rigged/proposal.commit to apply it with version checks.")]})).await?;
                        self.maybe_finish(&session).await
                    }
                } else {
                    turn.stage = Stage::Rejecting;
                    self.request_owner(
                        "proposal.reject",
                        json!({"proposal_id":proposal["id"]}),
                        Pending::Reject(session),
                    )
                    .await
                }
            }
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
            ClientRequest::Read { session: s, .. } | ClientRequest::Permission { session: s } => {
                s != session
            }
        });
        match turn.stage {
            Stage::Committing | Stage::Rejecting | Stage::Starting | Stage::Capturing => Ok(()),
            Stage::Reviewing => {
                turn.stage = Stage::Rejecting;
                let proposal = turn.proposal.as_ref().context("missing proposal")?["id"].clone();
                self.request_owner(
                    "proposal.reject",
                    json!({"proposal_id":proposal}),
                    Pending::Reject(session.to_owned()),
                )
                .await
            }
            Stage::Running => {
                let run = turn.run_id.clone().context("missing running id")?;
                self.request_owner(
                    "run.cancel",
                    json!({"run_id":run}),
                    Pending::Cancel(session.to_owned()),
                )
                .await
            }
            Stage::Reading | Stage::Reviewed => self.finish(session, "cancelled").await,
        }
    }

    async fn cancelled_or_missing(&mut self, session: &str) -> Result<bool> {
        let Some(turn) = self.turns.get(session) else {
            return Ok(true);
        };
        if turn.cancelled {
            self.finish(session, "cancelled").await?;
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
                "cancelled"
            } else {
                "end_turn"
            };
            self.finish(session, reason).await?;
        }
        Ok(())
    }

    async fn finish(&mut self, session: &str, reason: &str) -> Result<()> {
        let Some(turn) = self.turns.remove(session) else {
            return Ok(());
        };
        self.client_pending.retain(|_, p| match p {
            ClientRequest::Read { session: s, .. } | ClientRequest::Permission { session: s } => {
                s != session
            }
        });
        for (_, call) in turn.open_tools {
            self.update(session,json!({"sessionUpdate":"tool_call_update","toolCallId":call,"status":"failed","content":[text_content("Turn ended before the tool completed.")]})).await?;
        }
        self.reply(turn.request_id, json!({"stopReason":reason}))
            .await
    }

    async fn turn_error(&mut self, session: &str, code: i64, message: &str) -> Result<()> {
        if self.turns.get(session).is_some_and(|t| t.cancelled) {
            return self.finish(session, "cancelled").await;
        }
        if let Some(turn) = self.turns.remove(session) {
            self.client_pending.retain(|_, p| match p {
                ClientRequest::Read { session: s, .. }
                | ClientRequest::Permission { session: s } => s != session,
            });
            if let Some(proposal) = &turn.proposal {
                self.update(session,json!({"sessionUpdate":"tool_call_update","toolCallId":review_tool_id(proposal),"status":"failed","content":[text_content(message)]})).await?;
            }
            self.error(turn.request_id, code, message).await?;
        }
        Ok(())
    }

    async fn replay(&mut self, session: &str, event: &Value) -> Result<()> {
        let payload = &event["payload"];
        let run = event["run_id"].as_str().unwrap_or("").to_owned();
        match event["kind"].as_str().unwrap_or("") {
            "run.started" => self.text(session,"user_message_chunk",payload["prompt"].as_str().unwrap_or("")).await,
            "run.completed" => self.text(session,"agent_message_chunk",payload["answer"].as_str().unwrap_or("")).await,
            "run.failed" | "run.interrupted" | "run.cancelled" => self.text(session,"agent_message_chunk",payload["message"].as_str().unwrap_or("The prior run was cancelled or interrupted.")).await,
            "tool.called" => {
                self.replay_counter += 1;
                let call = format!("replay:{run}:{}",self.replay_counter);
                let name = payload["name"].as_str().unwrap_or("tool").to_owned();
                self.replay_tools.started(session,&run,name.clone(),call.clone());
                self.update(session,json!({"sessionUpdate":"tool_call","toolCallId":call,"title":name,"status":"in_progress","kind":if name=="read_buffer" {"read"} else {"other"},"rawInput":bounded_value(&payload["arguments"])})).await
            }
            "tool.result" => {
                if let Some(call) = self.replay_tools.completed(&run,payload["name"].as_str().unwrap_or(""))
                {
                    self.update(session,json!({"sessionUpdate":"tool_call_update","toolCallId":call,"status":"completed","rawOutput":bounded_value(&payload["result"])})).await?;
                }
                Ok(())
            }
            "proposal.created" => self.update(session,json!({"sessionUpdate":"tool_call","toolCallId":format!("proposal:{}",payload["proposal_id"].as_str().unwrap_or("")),"title":"Stored review proposal","kind":"edit","status":"completed","rawOutput":payload,"content":[text_content("Stored proposal; inspect current status through _rigged/proposal.get. Replay never requests permission or applies edits.")]})).await,
            _ => Ok(()),
        }
    }
}

fn initialize_result() -> Value {
    json!({
        "protocolVersion":ACP_PROTOCOL_VERSION,
        "agentInfo":{"name":"rigged","title":"Rigged","version":env!("CARGO_PKG_VERSION")},
        "agentCapabilities":{
            "loadSession":true,
            "promptCapabilities":{"image":false,"audio":false,"embeddedContext":true},
            "mcpCapabilities":{"http":false,"sse":false},
            "_meta":{"rigged/workspace":true,"rigged/review":{"canonicalApply":"_rigged/proposal.commit","clientFilesystemWrites":false},"rigged/externalMcp":false,"rigged/schemaRevision":ACP_SCHEMA_REVISION}
        },
        "authMethods":[]
    })
}

fn validate_setup(root: &Path, params: &Value) -> Result<()> {
    let cwd = Path::new(params["cwd"].as_str().context("cwd is required")?);
    ensure!(
        cwd.is_absolute() && cwd.canonicalize()? == root,
        "cwd must match the configured absolute project root"
    );
    ensure!(
        params["mcpServers"].as_array().is_some_and(Vec::is_empty),
        "This adapter supports mcpServers: [] only; external MCP tools are not enabled"
    );
    ensure!(
        params
            .get("additionalDirectories")
            .is_none_or(|v| v.is_null() || v.as_array().is_some_and(Vec::is_empty)),
        "Additional directories are not supported"
    );
    ensure!(
        params.get("systemPrompt").is_none_or(Value::is_null),
        "Client system prompts are not supported"
    );
    Ok(())
}

fn parse_prompt(root: &Path, params: &Value) -> Result<(String, Target)> {
    let blocks = params["prompt"]
        .as_array()
        .context("prompt must be a content-block array")?;
    let mut texts = Vec::new();
    let mut targets = Vec::new();
    for block in blocks {
        match block["type"].as_str().unwrap_or("") {
            "text" => texts.push(
                block["text"]
                    .as_str()
                    .context("text block requires text")?
                    .to_owned(),
            ),
            "resource_link" => targets.push(Target::ClientFile {
                path: uri_path(root, block["uri"].as_str().context("resource URI missing")?)?,
            }),
            "resource" => targets.push(Target::Embedded {
                path: uri_path(
                    root,
                    block["resource"]["uri"]
                        .as_str()
                        .context("resource URI missing")?,
                )?,
                text: block["resource"]["text"]
                    .as_str()
                    .context("Only embedded text resources are supported")?
                    .to_owned(),
            }),
            _ => bail!("Unsupported prompt content type"),
        }
    }
    let meta = &params["_meta"]["rigged"];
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
        "Attach exactly one text document, or provide _meta.rigged.document_id/path"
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

fn proposal_diff(root: &Path, proposal: &Value) -> Result<Value> {
    let base = &proposal["base"];
    let relative = relative_path(
        root,
        base["path"].as_str().context("proposal path missing")?,
    )?;
    Ok(
        json!({"type":"diff","path":root.join(relative),"oldText":snapshot_text(base,&base["lines"])?,"newText":snapshot_text(base,&proposal["replacement_lines"])?}),
    )
}

fn review_tool_id(proposal: &Value) -> String {
    format!("proposal:{}", proposal["id"].as_str().unwrap_or("unknown"))
}

fn text_content(text: &str) -> Value {
    json!({"type":"content","content":{"type":"text","text":text}})
}

fn bounded_value(value: &Value) -> Value {
    let encoded = serde_json::to_vec(value).unwrap_or_default();
    if encoded.len() > 256 * 1024 {
        json!({"truncated":true,"encodedBytes":encoded.len(),"sha256":format!("{:x}",Sha256::digest(encoded)),"detail":"The complete tool event is retained by Rigged."})
    } else {
        value.clone()
    }
}

fn native_error_code(code: &str) -> i64 {
    match code {
        "unknown_method" => -32601,
        "not_found" => -32002,
        "provider_configuration" => -32000,
        "invalid_params" | "busy" | "stale_version" | "stale_generation" | "invalid_state" => {
            -32602
        }
        _ => -32603,
    }
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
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
        let response = initialize_result();
        assert_eq!(response["protocolVersion"], 1);
        assert_eq!(response["agentCapabilities"]["loadSession"], true);
        assert_eq!(
            response["agentCapabilities"]["promptCapabilities"]["image"],
            false
        );
        assert_eq!(
            response["agentCapabilities"]["_meta"]["rigged/review"]["clientFilesystemWrites"],
            false
        );
        assert!(response.get("v").is_none());
        assert_eq!(ACP_SCHEMA_REVISION.len(), 40);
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
        let valid = json!({"prompt":[{"type":"text","text":"Change this"}],"_meta":{"rigged":{"document_id":"doc"}}});
        assert!(matches!(
            parse_prompt(root, &valid).unwrap().1,
            Target::Workspace(_)
        ));
        assert!(
            parse_prompt(
                root,
                &json!({"prompt":[{"type":"text","text":"Change this"}]})
            )
            .is_err()
        );
        let mut ambiguous = valid;
        ambiguous["_meta"]["rigged"]["path"] = json!("src.rs");
        assert!(parse_prompt(root, &ambiguous).is_err());
    }

    #[test]
    fn diff_content_matches_the_standard_schema_fields() {
        let proposal = json!({"id":"p","base":{"path":"a.rs","lines":["old"],"endofline":true,"fileformat":"unix"},"replacement_lines":["new"]});
        let diff = proposal_diff(Path::new("/project"), &proposal).unwrap();
        assert_eq!(
            diff,
            json!({"type":"diff","path":"/project/a.rs","oldText":"old\n","newText":"new\n"})
        );
        assert_eq!(review_tool_id(&proposal), "proposal:p");
    }
}
