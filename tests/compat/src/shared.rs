use super::*;
pub use service::shared::websocket;
use service::shared::{
    Call, Pending, accept_connections, access, bind_owner, enroll, normalize, review,
};
use std::fs;
use tokio::sync::broadcast;

pub async fn listen(
    path: PathBuf,
    store: Store,
    workspace: Workspace,
    assignments: Assignments,
    root: PathBuf,
    language_services: impl Into<LanguageServices>,
    remote: Option<websocket::Endpoint>,
) -> Result<()> {
    let (listener, uid) = bind_owner(&path).await?;
    let (events, _) = broadcast::channel(64);
    let (runtime_tx, mut runtime) = mpsc::channel(64);
    let (tx, mut calls) = mpsc::channel::<Call>(64);
    let LanguageServices {
        semantics,
        languages,
    } = language_services.into();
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
        match remote {
            Some(endpoint) => endpoint.serve(tx.clone(), events.clone()).await,
            None => std::future::pending().await,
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
                .and_then(|mut result| {
                    if req.params.get("grant").is_none() {
                        let caps = result["capabilities"]
                            .as_array_mut()
                            .context("missing owner capabilities")?;
                        caps.extend(
                            ["responsibilities", "agent_coordination", "agent_tasks"]
                                .map(Value::from),
                        );
                    }
                    if result.get("thread_id").is_none() && req.params.get("grant").is_none() {
                        result["capabilities"]
                            .as_array_mut()
                            .context("missing owner capabilities")?
                            .push("run_selection_context".into());
                        result["acp"] = self
                            .service
                            .agents
                            .info_for(&self.service.workspace.primary().replica_id());
                    }
                    Ok(result)
                })
            }
        } else if active.as_deref() != Some(&call.connection) {
            Err(anyhow::anyhow!("fenced: reconnect with hello"))
        } else if let Some(member) = &call.member {
            member.request(
                &self.service.store,
                &mut self.service.workspace,
                &self.service.semantics,
                &call.client,
                self.uid,
                req,
            )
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
                .and_then(|()| access(&self.service.store, &self.service.workspace, req))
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
