mod confirmation;
mod coordinator;
mod provider;

use agent::{AgentEvent, AgentInput, AgentOutput};
use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use futures_util::StreamExt;
use protocol::{MAX_FRAME_BYTES, Method, Permission, Request, string};
use provider::Provider;
use serde::Deserialize;
use serde_json::{Value, json};
use service::shared::{Call, accept_connections, bind_owner, local_connection, normalize};
use service::validate_source_path;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use store::Store;
use tokio::io::AsyncWriteExt;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::codec::{FramedRead, LinesCodec};
use workspace::Workspace;

#[derive(Parser)]
#[command(version, about = "Run the trusted ACP v2 automation client")]
struct Options {
    #[arg(long)]
    db: PathBuf,
    #[arg(long)]
    root: PathBuf,
    /// Connect to an existing workspace provider. Omit for an isolated local provider.
    #[arg(long)]
    workspace_socket: Option<PathBuf>,
    /// Private editor control socket. Omit for stdio.
    #[arg(long)]
    socket: Option<PathBuf>,
}

enum RuntimeMessage {
    Expire(String),
    Notice {
        run_id: String,
        generation: String,
        event: AgentEvent,
    },
    Finished {
        run_id: String,
        generation: String,
        output: Result<AgentOutput>,
    },
}

struct Service {
    confirmations: HashMap<String, confirmation::Pending>,
    waiting_peers: HashMap<String, coordinator::Waiter>,
    agents: agent::Registry,
    store: Store,
    workspace: Workspace,
    provider: Provider,
    db: PathBuf,
    root: PathBuf,
    tasks: HashMap<String, oneshot::Sender<()>>,
    workers: HashMap<String, tokio::task::JoinHandle<()>>,
    runtime_tx: mpsc::Sender<RuntimeMessage>,
    output: broadcast::Sender<Value>,
}

fn params<T: for<'de> Deserialize<'de>>(value: &Value) -> Result<T> {
    serde_json::from_value(value.clone()).context("invalid_params: malformed method parameters")
}

impl Service {
    async fn emit(&self, event: &str, data: impl serde::Serialize) -> Result<()> {
        let notification = protocol::notification(event, data);
        ensure!(
            serde_json::to_vec(&notification)?.len() <= MAX_FRAME_BYTES,
            "notification too large"
        );
        // A headless schedule can run without any live editor.
        drop(self.output.send(notification));
        Ok(())
    }

    async fn file_memory(&mut self, thread: &str, file: &str, version: &str) -> Result<Value> {
        self.provider
            .query(
                thread,
                "_teammates/memory.for_file",
                json!({"file_id":file,"version":version}),
            )
            .await
    }

    fn launch_acp(&mut self, run: &protocol::Run, profile: agent::Profile, input: AgentInput) {
        let run_id = run.id.clone();
        let generation = run.generation.clone();
        let tx = self.runtime_tx.clone();
        let root = self.root.clone();
        let (cancel, mut cancelled) = oneshot::channel();
        let worker = tokio::spawn(async move {
            let (notice_tx, mut notices) = mpsc::channel(32);
            let (stop, stopped) = oneshot::channel();
            let future = async {
                let exchange = agent::run(root, profile, stopped, input, notice_tx);
                tokio::pin!(exchange);
                let timeout = tokio::time::sleep(std::time::Duration::from_secs(180));
                let reason = tokio::select! {
                    result = &mut exchange => return result,
                    _ = &mut cancelled => "cancelled",
                    _ = timeout => "timeout",
                };
                drop(stop);
                // Allow session/cancel to reach the endpoint before dropping its transport.
                drop(tokio::time::timeout(std::time::Duration::from_secs(1), exchange).await);
                bail!(reason)
            };
            tokio::pin!(future);
            loop {
                tokio::select! {
                    Some(event) = notices.recv() => {
                        if tx.send(RuntimeMessage::Notice { run_id: run_id.clone(), generation: generation.clone(), event }).await.is_err() { break; }
                    }
                    output = &mut future => {
                        while let Ok(event) = notices.try_recv() {
                            if tx.send(RuntimeMessage::Notice { run_id: run_id.clone(), generation: generation.clone(), event }).await.is_err() { return; }
                        }
                        drop(tx.send(RuntimeMessage::Finished { run_id, generation, output }).await);
                        break;
                    }
                }
            }
        });
        self.workers.insert(run.id.clone(), worker);
        self.tasks.insert(run.id.clone(), cancel);
    }

    fn workspace_capture(
        document: &workspace::DocumentView,
        fork: Option<&store::StagedFork>,
    ) -> Result<store::WorkspaceCapture> {
        // A staged child shares the parent's text but has its own initial checkpoint.
        let version = match fork {
            Some(child) => protocol::Version::parse(string(child.receipt(), "version")?)?,
            None => document.version.clone(),
        };
        Ok(store::WorkspaceCapture {
            document_id: document.id,
            version,
            path: protocol::ProjectPath::try_from(document.path_str()?.to_owned())?,
            text: document.text(),
        })
    }

    fn proposal_view(&self, proposal: &protocol::Proposal) -> Result<Value> {
        let mut value = serde_json::to_value(proposal)?;
        if self.store.is_task_run(&proposal.run_id)? {
            let context = self.store.run_context(&proposal.run_id)?;
            value["thread_id"] = context["thread_id"].clone();
            value["document_id"] = context["file_id"].clone();
            value["base_version"] = context["version"].clone();
            value["mode"] = "review".into();
        }
        Ok(value)
    }

    fn selected_agent(&self, input: &Value, fields: &[&str]) -> Result<(String, agent::Profile)> {
        // Never redirect a queued request from an older client to the owner's default agent.
        for key in input
            .as_object()
            .context("invalid_params: expected an object")?
            .keys()
        {
            ensure!(
                matches!(
                    key.as_str(),
                    "op_id"
                        | "agent_id"
                        | "workspace_id"
                        | "_external"
                        | "_client"
                        | "author"
                        | "origin"
                ) || fields.contains(&key.as_str()),
                "agent_configuration: unsupported agent option {key}"
            );
        }
        let id = match input.get("agent_id") {
            None => "",
            Some(value) => value
                .as_str()
                .filter(|id| !id.is_empty())
                .context("invalid_params: expected agent_id")?,
        };
        self.agents.resolve(id)
    }

    async fn runtime_message(&mut self, message: RuntimeMessage) -> Result<()> {
        match message {
            RuntimeMessage::Expire(id) => {
                if self.confirmations.contains_key(&id)
                    && let Err(error) = self.resolve_confirmation(&id, false).await
                {
                    self.confirmations.remove(&id);
                    eprintln!("could not expire permission request {id}: {error:#}");
                }
                return Ok(());
            }
            RuntimeMessage::Notice {
                run_id,
                generation,
                event,
            } => {
                let (kind, payload) = match event {
                    AgentEvent::Invoke { call, turn, reply } => {
                        return self.invoke(run_id, generation, call, turn, reply).await;
                    }
                    AgentEvent::Confirm {
                        permission,
                        target,
                        detail,
                        reply,
                    } => {
                        return self
                            .confirm(
                                run_id,
                                generation,
                                permission,
                                target,
                                detail,
                                confirmation::Invocation::Session(reply),
                            )
                            .await;
                    }
                    AgentEvent::Lookup { reply, .. } => {
                        let result =
                            Err(anyhow::anyhow!("permission_denied: use scoped task tools"));
                        // The receiver can disappear when the user cancels the run.
                        drop(reply.send(result));
                        return Ok(());
                    }
                    AgentEvent::ToolCalled { name, arguments } => {
                        ("tool.called", json!({"name": name, "arguments": arguments}))
                    }
                    AgentEvent::Durable {
                        kind,
                        payload,
                        acknowledgement,
                    } => {
                        let result =
                            self.store
                                .record_tool_event(&run_id, &generation, &kind, &payload);
                        match result {
                            Ok(record) => {
                                drop(acknowledgement.send(Ok(record.id.clone())));
                                if matches!(kind.as_str(), "model.requested" | "model.responded")
                                    && self.store.is_task_run(&run_id)?
                                {
                                    let context = self.store.run_context(&run_id)?;
                                    self.progress(&run_id, string(&context, "thread_id")?, &kind)
                                        .await?;
                                }
                                if matches!(kind.as_str(), "tool.result" | "acp.subagent_update") {
                                    let mut data = payload;
                                    data["run_id"] = json!(run_id);
                                    data["session_id"] = json!(record.session_id);
                                    data["receipt_id"] = json!(record.id);
                                    self.emit(&kind, data).await?;
                                }
                            }
                            Err(error) => {
                                drop(acknowledgement.send(Err(error)));
                            }
                        }
                        return Ok(());
                    }
                };
                match self
                    .store
                    .record_tool_event(&run_id, &generation, kind, &payload)
                {
                    Ok(record) => {
                        let mut data = payload;
                        data["run_id"] = json!(run_id);
                        data["session_id"] = json!(record.session_id);
                        self.emit(kind, data).await?;
                    }
                    Err(error) if is_fenced(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            RuntimeMessage::Finished {
                run_id,
                generation,
                output,
            } => {
                self.forget_confirmations(&run_id);
                self.tasks.remove(&run_id);
                self.workers.remove(&run_id);
                self.finish_task(&run_id, &generation, output).await?;
            }
        }
        Ok(())
    }
}

fn is_fenced(error: &anyhow::Error) -> bool {
    let text = error.to_string();
    text.starts_with("stale_generation:") || text.starts_with("invalid_state:")
}

impl Service {
    async fn refresh(&mut self) -> Result<()> {
        let head = self.provider.status().await?;
        ensure!(
            head["workspace_id"] == self.provider.attachment["workspace_id"]
                && head["thread_id"] == self.provider.attachment["thread_id"],
            "workspace_mismatch: provider changed identity"
        );
        if head["version"] != self.workspace.primary().current_version().to_string() {
            self.workspace = Workspace::observe(&self.db, &self.root)?;
        }
        self.workspace.clear_observed_branches()?;
        Ok(())
    }

    async fn assign(&mut self, request: &Request) -> Result<Value> {
        let input = &request.params;
        let thread = self.workspace.primary().id().to_string();
        let command = coordinator::command(request, &thread)?;
        if let Some(previous) = self.store.historical_assignment(command.operation, input)? {
            return Ok(previous);
        }
        let mut receipt = if let Some(receipt) = self.store.task_replay(&command)? {
            receipt
        } else {
            ensure!(
                input.get("mode").is_none_or(|mode| mode == "review")
                    && input.get("grant_id").is_none(),
                "permission_denied: ACP assignments require human review"
            );
            let (agent_id, _) = self.selected_agent(
                input,
                &["annotation_id", "observed_version", "mode", "thread_id"],
            )?;
            self.workspace.primary().check_thread_scope(input)?;
            let id = string(input, "annotation_id")?;
            let version = self.workspace.primary().current_version().to_string();
            let seed = json!({"annotation_id":id,"version":version});
            let annotation = self
                .provider
                .query(&thread, "_teammates/annotation.read", seed.clone())
                .await?;
            let resolution = annotation
                .get("semantic_resolution")
                .filter(|value| value.is_object())
                .unwrap_or(&annotation["resolution"]);
            ensure!(
                matches!(
                    resolution["status"].as_str(),
                    Some(
                        "present"
                            | "partial"
                            | "present_unchanged"
                            | "present_modified"
                            | "partially_deleted"
                    )
                ),
                "unresolved_target: rebind the annotation before assigning work"
            );
            let target = resolution["targets"]
                .as_array()
                .filter(|targets| targets.len() == 1)
                .and_then(|targets| targets.first())
                .context("unresolved_target: assignment requires one document")?;
            let page = self
                .provider
                .query(&thread, "_teammates/context.selection", seed)
                .await?;
            let task = json!({
                "actor_id": agent_id,
                "version": version,
                "file_id": string(target,"document_id")?,
                "prompt": string(&annotation,"body")?
            });
            self.submit_context(command, task, page, Some(id))?
        };
        receipt["id"] = receipt["task_id"].clone();
        receipt["annotation_id"] = input["annotation_id"].clone();
        receipt["mode"] = json!("review");
        Ok(receipt)
    }

    async fn selection(&mut self, request: &Request) -> Result<Value> {
        let input = &request.params;
        let thread = string(input, "thread_id")?;
        let command = coordinator::command(request, thread)?;
        if let Some(receipt) = self.store.task_replay(&command)? {
            return Ok(receipt);
        }
        let seed = &input["selection"];
        let (actor, _) =
            self.selected_agent(input, &["thread_id", "selection", "prompt", "source_hash"])?;
        let file = string(seed, "document_id")?;
        let version = string(seed, "version")?;
        let document = self
            .workspace
            .thread(thread)?
            .document(file, Some(version))?;
        ensure!(
            input
                .get("source_hash")
                .is_none_or(|hash| hash == &document.content_hash),
            "source_mismatch: selection has changed"
        );
        let page = self
            .provider
            .query(thread, "_teammates/context.selection", seed.clone())
            .await?;
        let task = json!({
            "actor_id": actor,
            "version": version,
            "file_id": file,
            "prompt": string(input,"prompt")?
        });
        self.submit_context(command, task, page, None)
    }

    async fn dispatch(&mut self, request: &Request) -> Result<Value> {
        ensure!(
            request.v == 1,
            "unsupported_protocol: expected editor control version 1"
        );
        workspace::validate_ids(&request.params)?;
        match request.method {
            Method::AnnotationAssign => self.assign(request).await,
            Method::TaskList => {
                let offset = request
                    .params
                    .get("offset")
                    .map(|value| serde_json::from_value(value.clone()))
                    .transpose()?
                    .unwrap_or(0);
                Ok(json!({"tasks":self.store.assigned_tasks(None,offset)?}))
            }
            Method::TaskGet => self
                .store
                .assigned_tasks(Some(string(&request.params, "task_id")?), 0)?
                .into_iter()
                .next()
                .context("not_found: unknown assignment"),
            Method::AgentStart if request.params.get("selection").is_some() => {
                self.selection(request).await
            }
            Method::AgentList => Ok(self.agents.info_for(&self.workspace.primary().replica_id())),
            Method::AgentStart
            | Method::AgentGet
            | Method::AgentCancel
            | Method::AgentEvents
            | Method::ActorList
            | Method::TaskHandoff
            | Method::TaskAccept => self.task_request(request).await,
            Method::PermissionRespond => self.respond(&request.params).await,
            method if method.is_responsibility() => self.responsibility_request(request).await,
            _ => bail!("unknown_method: expected an automation command"),
        }
    }

    fn enroll(&self, call: &Call) -> Result<Value> {
        let identity = &self.provider.attachment;
        let input = &call.request.params;
        ensure!(
            input.get("grant").is_none()
                && input["workspace_id"] == identity["workspace_id"]
                && input["stream_id"] == identity["stream_id"],
            "workspace_mismatch: expected the enrolled workspace and replica"
        );
        Ok(json!({
            "protocol_version":1,
            "workspace_id":identity["workspace_id"],
            "stream_id":identity["stream_id"],
            "primary_thread_id":identity["thread_id"],
            "capabilities":["acp_automation","agent_tasks","run_selection_context","responsibilities","agent_coordination"],
            "acp":self.agents.info_for(&self.workspace.primary().replica_id())
        }))
    }

    async fn handle(
        &mut self,
        mut call: Call,
        connections: &mut HashMap<String, std::sync::Weak<String>>,
        uid: u32,
        principal: &str,
    ) -> Result<()> {
        let result = if call.request.method == Method::Hello {
            let hello = self.enroll(&call);
            if hello.is_ok() {
                connections.retain(|_, weak| weak.strong_count() > 0);
                connections.insert(
                    call.client.clone(),
                    std::sync::Arc::downgrade(&call.connection),
                );
            }
            hello
        } else if connections
            .get(&call.client)
            .and_then(std::sync::Weak::upgrade)
            .as_deref()
            != Some(&call.connection)
        {
            Err(anyhow::anyhow!("fenced: reconnect to automation"))
        } else {
            self.refresh().await?;
            match normalize(
                &self.workspace,
                &call.client,
                uid,
                principal,
                &mut call.request,
            ) {
                Ok(()) => self.dispatch(&call.request).await,
                Err(error) => Err(error),
            }
        };
        let reply = service::response(&call.request, result, &service::lsp::Manager::default());
        if call.reply.send(reply).is_err() {
            eprintln!("automation client disconnected before acknowledgement");
        }
        Ok(())
    }

    async fn run(
        &mut self,
        mut calls: mpsc::Receiver<Call>,
        mut runtime: mpsc::Receiver<RuntimeMessage>,
    ) -> Result<()> {
        let uid = rustix::process::geteuid().as_raw();
        let principal = format!("uid:{uid}");
        let mut connections = HashMap::new();
        let mut schedule = self.schedule_timer()?;
        loop {
            tokio::select! {
                _=schedule.0.tick()=>{
                    self.refresh().await?;
                    self.poll_schedule(&mut schedule.1).await?;
                }
                Some(message)=runtime.recv()=>{
                    if matches!(message, RuntimeMessage::Notice{event:AgentEvent::Invoke{..},..}){
                        self.refresh().await?;
                    }
                    self.runtime_message(message).await?;
                }
                Some(call) = calls.recv() => self.handle(call,&mut connections,uid,&principal).await?,
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut options = Options::parse();
    options.root = options.root.canonicalize()?;
    options.db = options
        .db
        .canonicalize()
        .context("initialize the workspace before starting automation")?;
    let _lock = teammates::lock_automation(&options.db)?;
    if let Some(socket) = options.workspace_socket.take() {
        return run(options, provider::Endpoint::Socket(socket)).await;
    }
    let (root, db, _owner) = teammates::lock_workspace(options.root.clone(), options.db.clone())?;
    Store::initialize_workspace(&db, &root)?;
    let workspace = Workspace::open(&db, &root)?;
    let (sender, clients) = mpsc::channel(8);
    let services = teammates::semantic::SemanticIndex::from_config(None)?.into();
    let owner = service::shared::workspace_owner(
        workspace,
        services,
        service::shared::WorkspaceTransport::LocalClients(clients),
    );
    tokio::select! {
        result=owner=>result,
        result=run(options,provider::Endpoint::Local(sender))=>result,
    }
}

async fn run(options: Options, endpoint: provider::Endpoint) -> Result<()> {
    let provider = Provider::open(endpoint, None).await?;
    let workspace = Workspace::observe(&options.db, &options.root)?;
    let identity = &provider.attachment;
    ensure!(
        identity["thread_id"] == workspace.primary().id().to_string(),
        "workspace_mismatch: primary Thread differs"
    );
    let agents = agent::Registry::load()?;
    let store = Store::open_automation(
        &options.db,
        &options.root,
        string(identity, "workspace_id")?,
        string(identity, "stream_id")?,
    )?;
    let (output, _) = broadcast::channel(64);
    let (runtime_tx, runtime) = mpsc::channel(64);
    let (tx, calls) = mpsc::channel(64);
    let mut service = Service {
        confirmations: HashMap::new(),
        waiting_peers: HashMap::new(),
        tasks: HashMap::new(),
        workers: HashMap::new(),
        db: options.db,
        root: options.root,
        workspace,
        provider,
        agents,
        store,
        output: output.clone(),
        runtime_tx,
    };
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let listener = match &options.socket {
        Some(path) => Some(bind_owner(path).await?),
        None => None,
    };
    let transport = async {
        match listener {
            Some((listener, uid)) => accept_connections(listener, uid, tx, output).await,
            None => {
                local_connection(
                    tokio::io::join(tokio::io::stdin(), tokio::io::stdout()),
                    tx,
                    output.subscribe(),
                )
                .await
            }
        }
    };
    let result = tokio::select! {
        result=transport=>result,
        result=service.run(calls,runtime)=>result,
        _=term.recv()=>Ok(()),
        result=tokio::signal::ctrl_c()=>result.map_err(Into::into),
    };
    for (id, cancel) in service.tasks.drain() {
        drop(cancel);
        if let Err(error) = service.store.cancel_run(&id) {
            eprintln!("could not cancel {id}: {error:#}");
        }
    }
    for (_, worker) in service.workers.drain() {
        if let Err(error) = worker.await {
            eprintln!("ACP worker stopped: {error}");
        }
    }
    if let Some(path) = options.socket {
        std::fs::remove_file(path)?;
    }
    result
}
