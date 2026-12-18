#[path = "websocket.rs"]
pub mod websocket;
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

use protocol::Method;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, oneshot};
use uuid::Uuid;

use super::*;

struct Call {
    member: Option<std::sync::Arc<websocket::Member>>,
    connection: std::sync::Arc<String>,
    client: String,
    request: Request,
    reply: oneshot::Sender<Value>,
}

// A debug host can exit without running extension deactivation. The owner
// keeps its own temporary directory and watches the host's end of the pipe.
pub async fn debug_server(root: PathBuf) -> Result<()> {
    let root = root.canonicalize().context("project root does not exist")?;
    ensure!(root.is_dir(), "project root must be a directory");
    // macOS TMPDIR can exceed the Unix socket path limit.
    let directory = tempfile::Builder::new()
        .prefix("teammates-debug-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")?;
    let db = directory.path().join("state.sqlite3");
    let owner_lock = fs::File::create_new(db.with_extension("sqlite3.lock"))?;
    fs2::FileExt::try_lock_exclusive(&owner_lock)?;
    let result = listen_inner(
        directory.path().join("owner.sock"),
        Store::open(&db, &root)?,
        Workspace::open(&db, &root)?,
        Assignments::open(&db)?,
        root,
        SemanticIndex::from_config(None)?.into(),
        Mode::Development,
    )
    .await;
    drop(owner_lock);
    directory.close()?;
    result
}

async fn watch_debug_host(path: &std::path::Path) -> Result<()> {
    use std::io::{self, Write};
    writeln!(io::stdout(), "{}", path.display())?;
    // Tokio waits for its blocking stdin reader on shutdown, even after SIGTERM.
    let (finished, closed) = oneshot::channel();
    std::thread::Builder::new().spawn(move || {
        let result = io::copy(&mut io::stdin().lock(), &mut io::sink());
        if let Err(Err(error)) = finished.send(result) {
            eprintln!("debug host pipe closed during shutdown: {error}");
        }
    })?;
    closed.await??;
    Ok(())
}

enum Mode {
    Normal(Option<websocket::Endpoint>),
    Development,
}

pub async fn listen(
    path: PathBuf,
    store: Store,
    workspace: Workspace,
    assignments: Assignments,
    root: PathBuf,
    language_services: impl Into<LanguageServices>,
    remote: Option<websocket::Endpoint>,
) -> Result<()> {
    listen_inner(
        path,
        store,
        workspace,
        assignments,
        root,
        language_services.into(),
        Mode::Normal(remote),
    )
    .await
}

async fn listen_inner(
    path: PathBuf,
    store: Store,
    workspace: Workspace,
    assignments: Assignments,
    root: PathBuf,
    language_services: LanguageServices,
    mode: Mode,
) -> Result<()> {
    let (listener, uid) = bind_owner(&path).await?;
    let (events, _) = broadcast::channel(64);
    let (runtime_tx, mut runtime) = mpsc::channel(64);
    let (tx, mut calls) = mpsc::channel::<Call>(64);
    let LanguageServices {
        semantics,
        languages,
    } = language_services;
    let service = Service {
        confirmations: HashMap::new(),
        waiting_peers: HashMap::new(),
        agents: agent::Registry::load()?,
        store,
        workspace: workspace.with_local_name(identity::username(&root).await)?,
        assignments,
        root,
        semantics,
        runtime_tx,
        tasks: HashMap::new(),
        output: Output::Shared(events.clone()),
    };
    let accept = accept_connections(listener, uid, tx.clone(), events.clone());
    let network = async {
        match mode {
            Mode::Normal(Some(endpoint)) => endpoint.serve(tx.clone(), events.clone()).await,
            Mode::Normal(None) => std::future::pending().await,
            Mode::Development => watch_debug_host(&path).await,
        }
    };
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut owner = Owner {
        service,
        uid,
        languages,
        pending: FuturesUnordered::new(),
        connections: HashMap::new(),
    };
    let result = tokio::select! {
        result=accept=>result,
        result=network=>result,
        result=owner.run(&mut calls,&mut runtime)=>result,
        _=term.recv()=>Ok(()),
        _=tokio::signal::ctrl_c()=>Ok(()),
    };
    owner.service.shutdown();
    fs::remove_file(&path)?;
    result
}

async fn bind_owner(path: &std::path::Path) -> Result<(UnixListener, u32)> {
    let directory = path
        .parent()
        .context("socket needs a private parent directory")?;
    let metadata = fs::metadata(directory)?;
    let uid = rustix::process::geteuid().as_raw();
    ensure!(
        metadata.uid() == uid && metadata.mode() & 0o077 == 0,
        "socket directory must be owned by the server user and mode 0700"
    );
    if let Ok(m) = fs::symlink_metadata(path) {
        ensure!(
            m.file_type().is_socket() && m.uid() == uid && UnixStream::connect(path).await.is_err(),
            "endpoint in use"
        );
        fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok((listener, uid))
}

async fn accept_connections(
    listener: UnixListener,
    uid: u32,
    tx: mpsc::Sender<Call>,
    events: broadcast::Sender<Value>,
) -> Result<()> {
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(pair) => pair,
            Err(e) => return Err::<(), anyhow::Error>(e.into()),
        };
        if !stream.peer_cred().is_ok_and(|cred| cred.uid() == uid) {
            continue;
        }
        let mailbox = tx.clone();
        let subscriber = events.subscribe();
        tokio::spawn(async move {
            if let Err(error) = connection(stream, mailbox, subscriber, None).await {
                eprintln!("workspace connection closed: {error}");
            }
        });
    }
}

// No transport reads or writes run on the owner. A replacement hello is
// ordered with every mutation, including any still queued by the old socket.
type Pending = FuturesUnordered<futures_util::future::BoxFuture<'static, (Call, lsp::Completion)>>;

struct Owner {
    languages: lsp::Manager,
    pending: Pending,
    service: Service,
    uid: u32,
    connections: HashMap<String, std::sync::Weak<String>>,
}

impl Owner {
    async fn run(
        &mut self,
        calls: &mut mpsc::Receiver<Call>,
        runtime: &mut mpsc::Receiver<RuntimeMessage>,
    ) -> Result<()> {
        let mut head = self.service.workspace.primary().cursor()?;
        let mut schedule = self.service.schedule_timer()?;
        loop {
            tokio::select! {
                _ = schedule.0.tick() => self.service.poll_schedule(&mut schedule.1).await?,
                Some(message) = runtime.recv() => self.service.runtime_message(message).await?,
                Some(call) = calls.recv() => self.handle(call, &head).await?,
                Some((call, done)) = self.pending.next(), if !self.pending.is_empty() => {
                    let active = self.connections.get(&call.client).and_then(std::sync::Weak::upgrade);
                    let result = if active.as_deref() == Some(&call.connection) {
                        let page = done.finish(&mut self.service.workspace, &self.service.semantics);
                        self.service.request(&call.request,Some(page)).await
                    } else {
                        Err(anyhow::anyhow!("fenced: reconnect with hello"))
                    };
                    self.reply(call,result).await?;
                }
            }
            let next = self.service.workspace.primary().cursor()?;
            if next != head {
                head = next;
                self.service.emit("workspace.available", &head).await?;
            }
        }
    }

    async fn handle(&mut self, mut call: Call, head: &Value) -> Result<()> {
        let req = &mut call.request;
        let principal = call
            .member
            .as_ref()
            .map_or_else(|| format!("uid:{}", self.uid), |member| member.principal());
        let active = self
            .connections
            .get(&call.client)
            .and_then(std::sync::Weak::upgrade);
        let result = if req.method == Method::Hello && req.v == 1 {
            self.connections.retain(|_, weak| weak.strong_count() > 0);
            self.connections.insert(
                call.client.clone(),
                std::sync::Arc::downgrade(&call.connection),
            );
            if let Some(member) = &call.member {
                let mut hello = json!({"protocol_version":1,"principal_id":principal,"capabilities":["shared_discussions"]});
                if let Some(id) = member.github_id {
                    if let Err(error) = self.service.store.github_login(id, &member.name) {
                        self.connections.remove(&call.client);
                        return self.reply(call, Err(error)).await;
                    }
                    hello["username"] = member.name.clone().into();
                }
                Ok(hello)
            } else {
                enroll(
                    &mut self.service.workspace,
                    req,
                    &call.connection,
                    &principal,
                    head,
                )
                .map(|mut result| {
                    if result.get("thread_id").is_none() && req.params.get("grant").is_none() {
                        result["acp"] = self
                            .service
                            .agents
                            .info_for(&self.service.workspace.primary().replica_id());
                    }
                    result
                })
            }
        } else if active.as_deref() != Some(&call.connection) {
            Err(anyhow::anyhow!("fenced: reconnect with hello"))
        } else if let Some(member) = &call.member {
            member
                .request(&mut self.service, &call.client, self.uid, req)
                .await
        } else if req.method.is_review()
            || (req.method.is_integration() && req.params["_threads_only"] == true)
        {
            let result = review(
                &mut self.service.workspace,
                req,
                &call.client,
                self.uid,
                &principal,
                &call.connection,
            );
            if let Ok(outcome) = &result {
                if let Some(cursor) = &outcome.child_change {
                    self.service.emit("thread.available", cursor).await?;
                } else if outcome.primary_change {
                    self.service.workspace_changed().await?;
                }
            }
            result.map(|outcome| outcome.value)
        } else if req.method.is_access() {
            self.service
                .workspace
                .primary()
                .check_thread_scope(&req.params)
                .and_then(|()| self.access(req))
        } else {
            match normalize(
                &self.service.workspace,
                &call.client,
                self.uid,
                &principal,
                req,
            )
            .and_then(|()| self.service.prepare(req, &self.languages))
            {
                Ok(Preparation::Waiting(job, page)) => {
                    self.pending
                        .push(Box::pin(async move { (call, job.run(page).await) }));
                    return Ok(());
                }
                Ok(Preparation::Ready(page)) => self.service.request(req, page).await,
                Err(error) => Err(error),
            }
        };
        self.reply(call, result).await
    }

    fn access(&self, request: &Request) -> Result<Value> {
        ensure!(
            request.v == 1,
            "unsupported_protocol: expected protocol version 1"
        );
        let store = &self.service.store;
        if request.method == Method::AccessList {
            return store.github_accounts();
        }
        let id = request.params["id"]
            .as_i64()
            .context("invalid_params: numeric GitHub ID required")?;
        match request.method {
            Method::AccessGrant => {
                let grants: store::github::Grants = params(&request.params["access"])?;
                ensure!(
                    !grants.sessions.is_empty() || !grants.threads.is_empty(),
                    "select a session or thread"
                );
                for session in &grants.sessions {
                    store.get_session(session)?;
                }
                for thread in &grants.threads {
                    self.service.workspace.primary().annotation(thread, None)?;
                }
                store.set_github_access(id, Some(grants))
            }
            Method::AccessRevoke => store.set_github_access(id, None),
            _ => bail!("method_not_found: unsupported access method"),
        }
    }

    async fn reply(&self, call: Call, mut result: Result<Value>) -> Result<()> {
        let req = &call.request;
        if req.method == Method::WorkspaceStatus
            && let Ok(status) = &mut result
        {
            status["sync"] = "automatic".into();
            status["undo_scope"] = "client-document-current-service-session".into();
        }
        let answer = if call.member.is_some() {
            response(req, result, &lsp::Manager::default())
        } else {
            response(req, result, &self.languages)
        };
        if req.method == Method::RunStart
            && let Some(run) = answer.get("result")
            && run.get("acp_retry").is_none()
        {
            self.service.emit("run.started", run).await?;
        }
        if call.reply.send(answer).is_err() {
            eprintln!("workspace client disconnected before acknowledgment");
        }
        Ok(())
    }
}

fn enroll(
    workspace: &mut Workspace,
    request: &Request,
    connection: &str,
    principal: &str,
    head: &Value,
) -> Result<Value> {
    let mut result = if request.params.get("thread_id").is_some() {
        let cursor = workspace
            .child(string(&request.params, "thread_id")?)?
            .cursor()?;
        json!({"workspace_id":cursor["workspace_id"],"stream_id":cursor["stream_id"],"thread_id":cursor["thread_id"],
          "capabilities":["responsibilities","agent_coordination","thread_integration","agent_tasks","thread_tree","thread_history","thread_ancestry","thread_memory","automatic_sync","edit_local","normalized_lf_v1"]})
    } else {
        json!({"workspace_id":head["workspace_id"],"stream_id":head["stream_id"],"primary_thread_id":workspace.primary().id(),
          "capabilities":["responsibilities","agent_coordination","thread_integration","agent_tasks","thread_tree","thread_history","thread_list","thread_ancestry","thread_memory","automatic_sync","edit_local","normalized_lf_v1","native_selection_context","run_selection_context","local_symbol_context"]})
    };
    result["protocol_version"] = json!(PROTOCOL_VERSION);
    result["connection_id"] = json!(connection);
    if request.params.get("grant").is_some() {
        let thread = selected(workspace, &request.params)?;
        result["principal_id"] =
            thread.bind_source(string(&request.params, "grant")?, principal, connection)?;
        result["capabilities"] = json!([]);
    } else {
        result["principal_id"] = json!(principal);
        result["username"] = json!(workspace.primary().local_name());
        result["undo"] = json!("session_only");
    }
    Ok(result)
}

fn selected<'a>(workspace: &'a mut Workspace, params: &Value) -> Result<&'a mut workspace::Thread> {
    if params.get("thread_id").is_some() {
        workspace.thread(string(params, "thread_id")?)
    } else {
        Ok(workspace.primary_mut())
    }
}

fn review(
    workspace: &mut Workspace,
    request: &mut Request,
    client: &str,
    uid: u32,
    principal: &str,
    connection: &str,
) -> Result<domain::Outcome> {
    ensure!(
        request.v == PROTOCOL_VERSION,
        "unsupported_protocol: expected version 1"
    );
    normalize(workspace, client, uid, principal, request)?;
    let thread = selected(workspace, &request.params)?;
    let before = thread.cursor()?;
    let child = thread.parent().is_some();
    let value = if request.method.is_integration() {
        workspace.integrate_threads(request.method, &request.params)?
    } else {
        thread.review(request.method, &request.params, principal, connection)?
    };
    let after = selected(workspace, &request.params)?.cursor()?;
    Ok(domain::Outcome {
        value,
        primary_change: !child && before != after,
        child_change: (child && before != after).then_some(after),
    })
}

fn normalize(
    workspace: &Workspace,
    client: &str,
    uid: u32,
    principal: &str,
    req: &mut Request,
) -> Result<()> {
    let p = &mut req.params;
    if p.is_null() {
        *p = json!({});
    }
    ensure!(p.is_object(), "invalid_params: expected object");
    let method = req.method;
    ensure!(
        !matches!(
            method,
            Method::WorkspaceImport | Method::WorkspaceExport | Method::WorkspaceRecord
        ),
        "permission_denied: use offline administration"
    );
    if method == Method::DocumentOpen {
        ensure!(
            p["text"].is_string(),
            "invalid_params: explicit seed required"
        );
    }
    if matches!(
        method,
        Method::AnnotationSetStatus | Method::DocumentRename | Method::AnnotationRebind
    ) {
        string(p, "observed_version")?;
    }
    for key in [
        "_threads_only",
        "_client",
        "_external",
        "origin",
        "author",
        "username",
        "connection_id",
        "principal_id",
        "client_instance_id",
        "connection_generation",
        "attachment_epoch",
        "checkout_epoch",
    ] {
        p.as_object_mut().unwrap().remove(key);
    }
    if let Some(expected) = p.get("workspace_id") {
        ensure!(
            *expected == workspace.primary().cursor()?["workspace_id"],
            "workspace_mismatch: wrong workspace"
        )
    }
    if let Some(op) = p.get("op_id") {
        let external = op
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .context("invalid_params: op_id")?
            .to_owned();
        protocol::OperationId::parse(&external, "op_id")?;
        let issuer = json!([uid, client, external]);
        p["op_id"] = json!(protocol::stable_uuid(
            "shared-operation",
            serde_json::to_vec(&issuer)?
        ));
        if method.is_responsibility()
            || matches!(
                method,
                Method::AgentStart
                    | Method::AgentCancel
                    | Method::TaskHandoff
                    | Method::TaskAccept
                    | Method::IntegrationCommit
            )
        {
            return Ok(());
        }
        p["_external"] = external.into();
        p["_client"] = client.into();
        p["author"] = principal.into();
        p["origin"] = format!("editor/{client}").into();
    }
    Ok(())
}

async fn connection(
    stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    tx: mpsc::Sender<Call>,
    mut events: broadcast::Receiver<Value>,
    member: Option<std::sync::Arc<websocket::Member>>,
) -> Result<()> {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut frames = FramedRead::new(reader, LinesCodec::new_with_max_length(MAX_FRAME_BYTES));
    let connection = std::sync::Arc::new(Uuid::new_v4().to_string());
    let mut session = Session {
        member,
        ..Session::default()
    };
    loop {
        let value = tokio::select! {
            event=events.recv(),if session.member.is_none() && !session.client.is_empty()=>{
                let event = event?;
                if !session.accepts(&event) {
                    continue;
                }
                event
            },
            frame=frames.next()=>{
                let Some(line)=frame else{return Ok(())};
                session.answer(&line?,&connection,&tx).await?
            }
        };
        let mut data = serde_json::to_vec(&value)?;
        ensure!(data.len() <= MAX_FRAME_BYTES, "oversized event");
        data.push(b'\n');
        tokio::time::timeout(std::time::Duration::from_secs(15), writer.write_all(&data)).await??;
    }
}

#[derive(Default)]
struct Session {
    delegated: bool,
    bound_child: Option<String>,
    subscribed_child: Option<String>,
    member: Option<std::sync::Arc<websocket::Member>>,
    client: String,
    seen: HashMap<String, String>,
    cached: HashMap<String, Value>,
    bytes: usize,
}
impl Session {
    fn accepts(&self, event: &Value) -> bool {
        if self.delegated {
            return false;
        }
        if event["event"] == "agent.progress" || event["event"] == "responsibility.progress" {
            return match &self.subscribed_child {
                Some(id) => event["data"]["thread_id"] == *id,
                None => self.bound_child.is_none() && event["data"]["default_thread"] == true,
            };
        }
        if event["event"] == "thread.available" {
            return self
                .subscribed_child
                .as_deref()
                .is_some_and(|id| event["data"]["thread_id"] == id);
        }
        self.bound_child.is_none()
            && (self.subscribed_child.is_none()
                || !matches!(
                    event["event"].as_str(),
                    Some("workspace.changed" | "workspace.available")
                ))
    }

    async fn answer(
        &mut self,
        line: &str,
        connection: &std::sync::Arc<String>,
        tx: &mpsc::Sender<Call>,
    ) -> Result<Value> {
        let request: Request = match serde_json::from_str(line) {
            Ok(r) => r,
            Err(e) => return Ok(protocol::error("", "invalid_request", &e.to_string())),
        };
        let id = request.id.clone();
        ensure!(
            !id.is_empty() && id.len() <= 128 && self.seen.len() < 100_000,
            "request limit"
        );
        let digest = format!("{:x}", Sha256::digest(line.as_bytes()));
        let value = if let Some(old) = self.seen.get(&id) {
            if old != &digest {
                protocol::error(&id, "request_id_reused", "different content")
            } else {
                self.cached.get(&id).cloned().unwrap_or_else(|| {
                    protocol::error(&id, "response_expired", "retry with a new transport id")
                })
            }
        } else {
            if self.client.is_empty() {
                ensure!(
                    request.method == Method::Hello && request.v == 1,
                    "hello required"
                );
                let client = string(&request.params, "client_instance_id")?;
                protocol::ClientId::parse(client, "client_instance_id")?;
                self.client = match &self.member {
                    Some(member) => protocol::stable_uuid(
                        "member-client",
                        format!("{}/{client}", member.principal()),
                    )
                    .to_string(),
                    None => client.to_owned(),
                };
            } else {
                ensure!(request.method != Method::Hello, "already enrolled");
            }
            if let Some(bound) = &self.bound_child
                && (request.params["thread_id"] != *bound
                    || (request.method.is_memory() && request.params.get("threads").is_some()))
            {
                return Ok(protocol::error(
                    &id,
                    "thread_mismatch",
                    "reconnect to switch Threads",
                ));
            }
            let enroll = request.method == Method::Hello && self.member.is_none();
            if enroll {
                self.delegated = request.params.get("grant").is_some();
            } else if self.delegated
                && !matches!(request.method, Method::SourceRead | Method::CandidateStage)
            {
                return Ok(protocol::error(
                    &id,
                    "permission_denied",
                    "restricted connection",
                ));
            }
            let subscribe = request.method == Method::WorkspaceSubscribe;
            let (reply, rx) = oneshot::channel();
            tx.send(Call {
                member: self.member.clone(),
                connection: connection.clone(),
                client: self.client.clone(),
                request,
                reply,
            })
            .await
            .map_err(|_| anyhow::anyhow!("server stopped"))?;
            let mut answer = rx.await?;
            if enroll {
                if answer["result"].is_null() {
                    self.client.clear();
                }
                self.bound_child = answer["result"]["thread_id"].as_str().map(str::to_owned);
            }
            if (subscribe || enroll) && answer["result"].is_object() {
                self.subscribed_child = answer["result"]["thread_id"].as_str().map(str::to_owned);
            }
            let size = serde_json::to_vec(&answer)?.len();
            if size > MAX_FRAME_BYTES {
                answer = protocol::error(&id, "result_too_large", "use pinned pages");
            }
            if self.bytes + size > 16 * 1024 * 1024 || self.cached.len() >= 1024 {
                self.cached.clear();
                self.bytes = 0;
            }
            self.bytes += size;
            self.seen.insert(id.clone(), digest);
            // Never serve a cached read after a live grant has been revoked.
            if !self.delegated
                && !self
                    .member
                    .as_ref()
                    .is_some_and(|member| member.github_id.is_some())
            {
                self.cached.insert(id, answer.clone());
            }
            answer
        };
        Ok(value)
    }
}

fn invalidate(events: &broadcast::Sender<Value>, name: &str, cursor: impl serde::Serialize) {
    if events.receiver_count() > 0 && events.send(protocol::notification(name, cursor)).is_err() {
        eprintln!("workspace subscriber disconnected before invalidation");
    }
}

pub enum WorkspaceTransport {
    Socket(PathBuf),
    Local(tokio::io::DuplexStream),
}

pub async fn workspace_owner(
    mut workspace: Workspace,
    services: LanguageServices,
    transport: WorkspaceTransport,
) -> Result<()> {
    let LanguageServices {
        semantics,
        languages,
    } = services;
    let uid = rustix::process::geteuid().as_raw();
    let (events, _) = broadcast::channel(64);
    let (tx, mut calls) = mpsc::channel::<Call>(64);
    let principal = format!("uid:{uid}");
    let mut connections = HashMap::<String, std::sync::Weak<String>>::new();
    let mut head = workspace.primary().cursor()?;
    let owner = async {
        let mut pending = Pending::new();
        loop {
            let (mut call, completion) = tokio::select! {
                Some((call, done)) = pending.next(), if !pending.is_empty() => (call, Some(done)),
                call = calls.recv() => match call {
                    Some(call) => (call,None),
                    None => break,
                }
            };
            let req = &mut call.request;
            let prepared = (|| -> Result<Preparation> {
                ensure!(
                    req.v == PROTOCOL_VERSION,
                    "unsupported_protocol: expected version 1"
                );
                if req.method == Method::Hello {
                    let mut result =
                        enroll(&mut workspace, req, &call.connection, &principal, &head)?;
                    result["capabilities"] = json!([
                        "automatic_sync",
                        "edit_local",
                        "normalized_lf_v1",
                        "thread_tree",
                        "thread_history"
                    ]);
                    connections.retain(|_, weak| weak.strong_count() > 0);
                    connections.insert(
                        call.client.clone(),
                        std::sync::Arc::downgrade(&call.connection),
                    );
                    return Ok(Preparation::Ready(Some(result)));
                }
                let active = connections
                    .get(&call.client)
                    .and_then(std::sync::Weak::upgrade);
                ensure!(
                    active.as_deref() == Some(&call.connection),
                    "fenced: reconnect with hello"
                );
                if let Some(done) = completion {
                    return Ok(Preparation::Ready(Some(
                        done.finish(&mut workspace, &semantics),
                    )));
                }
                if req.method.is_evidence() {
                    normalize(&workspace, &call.client, uid, &principal, req)?;
                    return evidence::prepare(&mut workspace, &semantics, &languages, req);
                }
                let outcome = if req.method.is_review() || req.method.is_integration() {
                    review(
                        &mut workspace,
                        req,
                        &call.client,
                        uid,
                        &principal,
                        &call.connection,
                    )?
                } else {
                    ensure!(
                        req.method.is_workspace_request(),
                        "unknown_method: workspace operation required"
                    );
                    normalize(&workspace, &call.client, uid, &principal, req)?;
                    Domain {
                        workspace: &mut workspace,
                        semantics: &semantics,
                        local_root: None,
                    }
                    .request(req, None, None)?
                };
                if let Some(cursor) = outcome.child_change {
                    invalidate(&events, "thread.available", cursor);
                }
                let mut result = outcome.value;
                if req.method == Method::WorkspaceStatus {
                    result["sync"] = "automatic".into();
                    result["undo_scope"] = "client-document-current-service-session".into();
                }
                Ok(Preparation::Ready(Some(result)))
            })();
            let result = match prepared {
                Ok(Preparation::Waiting(job, page)) => {
                    pending.push(Box::pin(async move { (call, job.run(page).await) }));
                    continue;
                }
                Ok(Preparation::Ready(value)) => value.context("missing workspace response"),
                Err(error) => Err(error),
            };
            if call.reply.send(response(req, result, &languages)).is_err() {
                // A lost acknowledgement must not suppress a durable publication.
                eprintln!("workspace client disconnected before acknowledgment");
            }
            let next = workspace.primary().cursor()?;
            if head != next {
                head = next;
                invalidate(&events, "workspace.available", &head);
            }
        }
        Ok(())
    };
    match transport {
        WorkspaceTransport::Local(stream) => {
            tokio::select! {
                result=owner=>result,
                result=connection(stream,tx,events.subscribe(),None)=>result,
            }
        }
        WorkspaceTransport::Socket(path) => {
            let (listener, uid) = bind_owner(&path).await?;
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            let result = tokio::select! {
                result=accept_connections(listener,uid,tx,events.clone())=>result,
                result=owner=>result,
                _=term.recv()=>Ok(()),
                _=tokio::signal::ctrl_c()=>Ok(()),
            };
            fs::remove_file(&path)?;
            result
        }
    }
}
