mod confirmation;
mod coordinator;
mod identity;
mod lsp;
mod selection;
use protocol::{ActorKind, Method};
use selection::Preparation;
pub mod shared;
use std::collections::HashMap;
use std::path::PathBuf;

use agent::{self, AgentEvent, AgentInput, AgentOutput};
use anyhow::{Context, Result, bail, ensure};
use assignment::{Assignment, Assignments, string};
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use protocol::{
    self, CaptureParams, MAX_FRAME_BYTES, PROTOCOL_VERSION, Permission, Request, StartParams,
};
use semantic::{self, ParsedDocument, SemanticIndex, SemanticSelector};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use store::Store;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_util::codec::{FramedRead, LinesCodec};
use workspace::Workspace;

pub struct LanguageServices {
    semantics: SemanticIndex,
    languages: lsp::Manager,
}

impl LanguageServices {
    pub fn new(semantics: SemanticIndex, path: Option<&std::path::Path>) -> Result<Self> {
        Ok(Self {
            semantics,
            languages: lsp::Manager::load(path)?,
        })
    }
}

impl From<SemanticIndex> for LanguageServices {
    fn from(semantics: SemanticIndex) -> Self {
        Self {
            semantics,
            languages: lsp::Manager::default(),
        }
    }
}

enum Output {
    Single(mpsc::Sender<Value>),
    Shared(tokio::sync::broadcast::Sender<Value>),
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
    assignments: Assignments,
    semantics: SemanticIndex,
    root: PathBuf,
    tasks: HashMap<String, oneshot::Sender<()>>,
    runtime_tx: mpsc::Sender<RuntimeMessage>,
    output: Output,
}

#[derive(Deserialize)]
struct SessionRef {
    session_id: protocol::SessionId,
}
#[derive(Deserialize)]
struct RunRef {
    run_id: String,
}
#[derive(Deserialize)]
struct ProposalRef {
    proposal_id: String,
}
#[derive(Deserialize)]
struct OpenSession {
    title: Option<String>,
}
#[derive(Deserialize)]
struct Receipt {
    proposal_id: String,
    apply_token: String,
    status: String,
    observed_hash: Option<String>,
    detail: Option<String>,
}
#[derive(Deserialize)]
struct Search {
    query: String,
    limit: Option<usize>,
}

fn params<T: for<'de> Deserialize<'de>>(value: &Value) -> Result<T> {
    serde_json::from_value(value.clone()).context("invalid_params: malformed method parameters")
}

fn response(request: &Request, result: Result<Value>, languages: &lsp::Manager) -> Value {
    match result {
        Ok(mut value) => {
            if request.method == Method::Hello && value.get("thread_id").is_none() {
                languages.advertise(&mut value);
            }
            protocol::response(&request.id, value)
        }
        Err(error) => {
            let message = format!("{error:#}");
            let code = message
                .split(':')
                .next()
                .filter(|code| !code.contains(' '))
                .unwrap_or("internal_error");
            protocol::error(&request.id, code, &message)
        }
    }
}

// The WebSocket member checks the thread and reply grant before forwarding a
// reply. No other shared operation may enter the private editor dispatcher.
fn check_shared_dispatch(kind: ActorKind, method: Method) -> Result<()> {
    ensure!(
        kind == ActorKind::Human,
        "permission_denied: human access required"
    );
    ensure!(
        method == Method::AnnotationReply,
        "permission_denied: method requires the owner"
    );
    Ok(())
}

impl Service {
    async fn emit(&self, event: &str, data: impl serde::Serialize) -> Result<()> {
        let mut notification = protocol::notification(event, data);
        if matches!(event, "tool.called" | "tool.result")
            && serde_json::to_vec(&notification)?.len() > MAX_FRAME_BYTES
        {
            let field = if event == "tool.called" {
                "arguments"
            } else {
                "result"
            };
            let encoded = serde_json::to_vec(&notification["data"][field])?;
            notification["data"][field] = json!({
                "truncated": true,
                "encoded_bytes": encoded.len(),
                "sha256": format!("{:x}", Sha256::digest(&encoded)),
                "message": "Tool payload exceeds the live view limit; the full event remains in SQLite."
            });
        }
        match &self.output {
            Output::Single(tx) => tx
                .send(notification)
                .await
                .context("output connection closed"),
            Output::Shared(tx) => {
                let _ = tx.send(notification);
                Ok(())
            }
        }
    }

    async fn request(&mut self, request: &Request, page: Option<Value>) -> Result<Value> {
        self.request_as(request, page, None, None).await
    }

    async fn request_as(
        &mut self,
        request: &Request,
        page: Option<Value>,
        remote_actor: Option<workspace::Actor>,
        remote_author: Option<&str>,
    ) -> Result<Value> {
        ensure!(
            request.v == PROTOCOL_VERSION,
            "unsupported_protocol: expected protocol version 1"
        );
        ensure!(
            !request.id.is_empty() && request.id.len() <= 128,
            "invalid_params: request id must contain 1..128 bytes"
        );
        if request.method == Method::Hello || request.params.get("op_id").is_some() {
            workspace::validate_ids(&request.params)?;
        }
        if let Some(actor) = &remote_actor {
            check_shared_dispatch(actor.kind, request.method)?;
        }
        if request.method == Method::PermissionRespond {
            return self.respond(&request.params).await;
        }
        if request.method.is_responsibility() {
            return self.responsibility_request(request).await;
        }
        if request.method.is_integration() {
            let thread = string(&request.params, "thread_id")?;
            let result =
                self.workspace
                    .integration(request.method, &request.params, &mut self.store)?;
            if request.method == Method::IntegrationCommit {
                if thread == self.workspace.primary().id().to_string() {
                    self.workspace_changed().await?;
                } else {
                    let cursor = self.workspace.child(thread)?.cursor()?;
                    self.emit("thread.available", cursor).await?;
                }
            }
            return Ok(result);
        }
        if matches!(
            request.method,
            Method::ActorList
                | Method::AgentStart
                | Method::AgentGet
                | Method::AgentEvents
                | Method::AgentCancel
                | Method::TaskHandoff
                | Method::TaskAccept
        ) {
            return self.task_request(request).await;
        }
        if matches!(
            request.method,
            Method::MemoryForFile | Method::MemoryForThread | Method::MemoryRelated
        ) {
            return self
                .workspace
                .memory(request.method, &request.params, &self.semantics);
        }
        if request.method.is_thread_query() {
            ensure!(
                remote_actor.is_none(),
                "permission_denied: thread metadata requires the owner"
            );
            return self
                .workspace
                .request(request.method, request.params.clone());
        }
        if self.workspace.is_child_request(&request.params)? {
            ensure!(
                remote_actor.is_none(),
                "permission_denied: child access requires the owner"
            );
            let id = string(&request.params, "thread_id")?;
            let child = self.workspace.child(id)?;
            let before = child.cursor()?;
            let name = child.local_name().to_owned();
            let result =
                child.request_child(request.method, request.params.clone(), Some(&name))?;
            let after = child.cursor()?;
            if before != after {
                self.emit("thread.available", after).await?;
            }
            return Ok(result);
        }
        self.workspace
            .primary()
            .check_thread_scope(&request.params)?;
        match request.method {
            Method::ThreadFork | Method::WorktreeList => self
                .workspace
                .request(request.method, request.params.clone()),
            Method::AgentList => Ok(self.agents.info_for(&self.workspace.primary().replica_id())),
            Method::Hello => Ok(json!({
                "acp":self.agents.info_for(&self.workspace.primary().replica_id()),
                "name": "teammates", "protocol_version": PROTOCOL_VERSION, "username": self.workspace.primary().local_name(),
                "version": env!("CARGO_PKG_VERSION"), "root": self.root,
                "capabilities": ["responsibilities","agent_coordination","thread_integration", "agent_tasks", "thread_tree","thread_history","thread_list","thread_ancestry","thread_memory","replicated_documents", "positional_annotations", "native_selection_context", "run_selection_context", "local_symbol_context", "semantic_resolution", "runtime_tree_sitter", "explicit_assignments", "reviewed_proposals", "scoped_direct_edit_grants"],
            })),
            Method::SessionOpen => {
                let p: OpenSession = params(&request.params)?;
                Ok(serde_json::to_value(self.store.create_session(
                    p.title.as_deref().unwrap_or("New session"),
                )?)?)
            }
            Method::SessionList => Ok(json!({"sessions": self.store.list_sessions()?})),
            Method::SessionResume => {
                let p: SessionRef = params(&request.params)?;
                if let Some(key) = request.params["acp_prompt_key"].as_str() {
                    return Ok(json!({"run_id": self.store.acp_prompt_run(&p.session_id, key)?}));
                }
                if request.params["metadata_only"] == true {
                    return Ok(json!({"session": self.store.get_session(&p.session_id)?}));
                }
                self.resume_view(&p.session_id)
            }
            Method::SessionEvents => self.store.event_page(
                &protocol::SessionId::parse(string(&request.params, "session_id")?, "session_id")?,
                request.params["after_sequence"].as_str().unwrap_or("0"),
                request.params["limit"].as_u64().unwrap_or(100) as usize,
                request.params["conversation_only"]
                    .as_bool()
                    .unwrap_or(false),
            ),
            Method::DocumentCapture => {
                let doc = self.workspace.primary().document(
                    string(&request.params, "document_id")?,
                    Some(string(&request.params, "version")?),
                )?;
                let snapshot = self.capture_document(
                    protocol::SessionId::parse(
                        string(&request.params, "session_id")?,
                        "session_id",
                    )?,
                    &doc,
                )?;
                Ok(
                    json!({"id":snapshot.id,"document_id":doc.id,"version":doc.version,"content_hash":doc.content_hash}),
                )
            }
            Method::BufferCapture => {
                let p: CaptureParams = params(&request.params)?;
                Ok(serde_json::to_value(self.store.capture(p)?)?)
            }
            Method::RunStart => self.start_run(params(&request.params)?, page),
            Method::RunContext => self.store.run_context(string(&request.params, "run_id")?),
            Method::RunCancel => {
                let p: RunRef = params(&request.params)?;
                ensure!(
                    !self.store.is_task_run(&p.run_id)?,
                    "permission_denied: use agent.cancel with the Thread and generation"
                );
                let run = self.store.cancel_run(&p.run_id)?;
                self.forget_confirmations(&p.run_id);
                self.tasks.remove(&p.run_id);
                self.update_task(&p.run_id, "cancelled", None)?;
                self.emit("run.cancelled", &run).await?;
                Ok(serde_json::to_value(run)?)
            }
            Method::ProposalGet => {
                let p: ProposalRef = params(&request.params)?;
                self.proposal_view(&self.store.get_proposal(&p.proposal_id)?)
            }
            Method::ProposalCommit => {
                let result = self.commit_proposal(&request.params)?;
                self.workspace_changed().await?;
                Ok(result)
            }
            Method::ProposalPrepare => {
                let p: ProposalRef = params(&request.params)?;
                let proposal = self.store.get_proposal(&p.proposal_id)?;
                ensure!(
                    !self.store.is_task_run(&proposal.run_id)?,
                    "permission_denied: task drafts require the canonical broker"
                );
                Ok(serde_json::to_value(
                    self.store.prepare_proposal(&p.proposal_id)?,
                )?)
            }
            Method::ProposalRecord => {
                let p: Receipt = params(&request.params)?;
                Ok(serde_json::to_value(self.store.record_proposal(
                    &p.proposal_id,
                    &p.apply_token,
                    &p.status,
                    p.observed_hash.as_deref(),
                    p.detail.as_deref(),
                )?)?)
            }
            Method::ProposalReject => {
                let p: ProposalRef = params(&request.params)?;
                Ok(serde_json::to_value(
                    self.store.reject_proposal(&p.proposal_id)?,
                )?)
            }
            Method::MemorySearch => {
                let p: Search = params(&request.params)?;
                let limit = p.limit.unwrap_or(20).clamp(1, 100);
                Ok(json!({"events": self.store.search(&p.query, limit)?}))
            }
            Method::PermissionGrant => {
                self.workspace
                    .primary()
                    .document(string(&request.params, "document_id")?, None)?;
                let mut args = request.params.clone();
                args["agent_id"] = json!(
                    self.selected_agent(&args, &["document_id", "ttl_seconds"])?
                        .0
                );
                self.assignments.grant(&args)
            }
            Method::PermissionRevoke => self
                .assignments
                .revoke(string(&request.params, "grant_id")?),
            Method::AnnotationAssign => {
                if let Some(saved) = self
                    .assignments
                    .previous(string(&request.params, "op_id")?, &request.params)?
                {
                    return Ok(serde_json::to_value(saved)?);
                }
                let result = self.assign(&request.params, page)?;
                if let Some(id) = result.run_id.as_deref() {
                    self.emit("run.started", self.store.get_run(id)?).await?;
                }
                self.emit("task.updated", &result).await?;
                Ok(serde_json::to_value(result)?)
            }
            Method::TaskGet => Ok(serde_json::to_value(
                self.assignments.get(string(&request.params, "task_id")?)?,
            )?),
            Method::TaskList => Ok(
                json!({"tasks":self.assignments.list()?,"replicated_assignments":self.workspace.primary().records("assignments")?}),
            ),
            Method::ContextSelection => page.context("missing prepared selection"),
            Method::ContextPage | Method::ContextRead => self
                .workspace
                .request(request.method, request.params.clone()),
            Method::SemanticStatus => Ok(self.semantics.status()),
            Method::SemanticBind => {
                let document_id = string(&request.params, "document_id")?;
                let language = match &request.params["language"] {
                    Value::String(language) => Some(language.as_str()),
                    Value::Null => None,
                    _ => bail!("invalid_params: language must be a parser name or null"),
                };
                ensure!(
                    language.is_none_or(|name| !name.is_empty() && name.len() <= 128),
                    "invalid_params: parser name must contain 1..128 bytes"
                );
                let document = self.workspace.primary().document(document_id, None)?;
                if matches!(self.output, Output::Single(_)) {
                    self.semantics.bind_document(document_id, language)?;
                }
                // A local parser selection changes an index projection only. It
                // neither rewrites replicated text nor loads executable code.
                let mut profile = serde_json::to_value(self.parse_document(&document)?)?;
                profile["binding_revision"] = format!(
                    "{:x}",
                    Sha256::digest(serde_json::to_vec(&json!([
                        document_id,
                        profile["language"],
                        profile["parser_fingerprint"],
                        profile["index_status"]
                    ]))?)
                )
                .into();
                profile["hint_accepted"] = (language == profile["language"].as_str()).into();
                Ok(profile)
            }
            Method::SemanticSymbols => {
                let filter = request.params["document_id"].as_str();
                let docs = self.parsed_documents(None)?;
                Ok(
                    json!({"documents":docs.into_iter().filter(|d|filter.is_none_or(|id|id==d.document_id)).collect::<Vec<_>>(),"scope":"registered_documents"}),
                )
            }
            method if method.is_document() || method.is_workspace() || method.is_annotation() => {
                ensure!(
                    method != Method::WorkspaceRecord,
                    "permission_denied: service records are not a public mutation method"
                );
                let mut input = request.params.clone();
                if matches!(self.output, Output::Single(_))
                    && matches!(method, Method::DocumentOpen | Method::DocumentRename)
                {
                    validate_source_path(&self.root, string(&input, "path")?)?;
                }
                if method == Method::AnnotationCreate {
                    input
                        .as_object_mut()
                        .context("invalid_params: object expected")?
                        .remove("semantic");
                    if let Some(saved) = self.workspace.primary().retry_annotation(&input)? {
                        return Ok(saved);
                    }
                    self.attach_semantic_selector(&mut input)?;
                }
                let annotation_document_filter = if method == Method::AnnotationList {
                    input["document_id"].as_str().map(str::to_owned)
                } else {
                    None
                };
                if method == Method::AnnotationList
                    && let Some(object) = input.as_object_mut()
                {
                    object.remove("document_id");
                }
                let pinned = input["version"].as_str().map(str::to_owned);
                let local = match self.output {
                    Output::Single(_) => input["author"].is_null(),
                    Output::Shared(_) => input["author"]
                        .as_str()
                        .is_some_and(|author| author.starts_with("uid:")),
                };
                let actor = remote_actor.unwrap_or_else(|| self.workspace.primary().local_actor());
                let local_name = local.then(|| actor.name.clone());
                let author = remote_author.or(local_name.as_deref());
                let mut result = if method == Method::AnnotationCreate {
                    let mut documents = if input["semantic"].is_null() {
                        Vec::new()
                    } else {
                        self.parsed_documents(None)?
                    };
                    self.workspace.primary_mut().request_with_receipt(
                        method,
                        input,
                        author,
                        actor,
                        |value| {
                            for d in &mut documents {
                                d.version = string(value, "version")?.to_owned();
                            }
                            Self::enrich_with_documents(value, &documents)
                        },
                    )?
                } else {
                    self.workspace.primary_mut().request_with_receipt(
                        method,
                        input,
                        author,
                        actor,
                        |_| Ok(()),
                    )?
                };
                if matches!(
                    method,
                    Method::AnnotationRead
                        | Method::AnnotationResolve
                        | Method::AnnotationReply
                        | Method::AnnotationRebind
                        | Method::AnnotationSetStatus
                ) {
                    self.enrich_annotation(&mut result)?;
                } else if method == Method::AnnotationList
                    && let Some(items) = result["annotations"].as_array_mut()
                {
                    let documents = self.parsed_documents(pinned.as_deref())?;
                    for item in items.iter_mut() {
                        Self::enrich_with_documents(item, &documents)?;
                    }
                    if let Some(document) = annotation_document_filter {
                        items.retain(|a| {
                            a["original"]["document_id"].as_str() == Some(document.as_str())
                                || ["resolution", "semantic_resolution"].iter().any(|key| {
                                    a[*key]["targets"].as_array().is_some_and(|targets| {
                                        targets.iter().any(|t| {
                                            t["document_id"].as_str() == Some(document.as_str())
                                        })
                                    })
                                })
                        });
                    }
                }
                if method.is_workspace_mutation() {
                    self.workspace_changed().await?;
                }
                Ok(result)
            }
            _ => bail!("unknown_method: unsupported request method"),
        }
    }

    fn start_run(&mut self, mut p: StartParams, page: Option<Value>) -> Result<Value> {
        if let Some(key) = &p.acp_prompt_key
            && let Some(run) = self.store.acp_prompt_run(&p.session_id, key)?
        {
            return Ok(json!({"acp_retry":run}));
        }
        let (id, profile) = self.agents.resolve(&p.agent_id)?;
        p.agent_id = id;
        ensure!(
            !p.prompt.trim().is_empty(),
            "invalid_params: prompt cannot be empty"
        );
        ensure!(
            p.prompt.len() <= 256 * 1024,
            "invalid_params: prompt exceeds 256 KiB"
        );
        let snapshot = self.store.snapshot(&p.snapshot_id)?;
        ensure!(
            snapshot.session_id == p.session_id,
            "invalid_params: snapshot belongs to another session"
        );
        let mut actor = profile.actor(&self.workspace.primary().replica_id(), &p.agent_id);
        actor.grants.scope_to_path(snapshot.path.as_str());
        let (history, mut workspace_context) = if actor.grants.enabled(Permission::ReadContext) {
            (
                self.store.history(&p.session_id)?,
                self.pinned_context(&snapshot, page)?,
            )
        } else {
            (
                json!([]),
                json!({"available":false, "reason":"permission_denied"}),
            )
        };
        workspace_context["actor"] = json!(actor);
        let run = self.store.start_with_context(&p, &workspace_context)?;
        let input = AgentInput {
            task: None,
            actor,
            snapshot,
            prompt: p.prompt.clone(),
            agent_id: p.agent_id,
            history,
            workspace_context,
        };
        self.launch_acp(&run, profile, input);
        Ok(serde_json::to_value(run)?)
    }

    fn launch_acp(&mut self, run: &protocol::Run, profile: agent::Profile, input: AgentInput) {
        let run_id = run.id.clone();
        let generation = run.generation.clone();
        let tx = self.runtime_tx.clone();
        let root = self.root.clone();
        // Removing the sender cancels the session, including on owner shutdown.
        let (cancel, cancelled) = oneshot::channel();
        tokio::spawn(async move {
            let (notice_tx, mut notices) = mpsc::channel(32);
            let future = async {
                let pinned = input.task.is_some();
                let exchange = agent::run(root, profile, cancelled, input, notice_tx);
                if pinned {
                    tokio::time::timeout(std::time::Duration::from_secs(180), exchange)
                        .await
                        .context("timeout")?
                } else {
                    exchange.await
                }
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
        self.tasks.insert(run.id.clone(), cancel);
    }

    fn parse_document(&self, document: &workspace::DocumentView) -> Result<ParsedDocument> {
        self.semantics.extract(
            &document.id.to_string(),
            document.path_str()?,
            &document.version.to_string(),
            &document.text(),
        )
    }

    fn parsed_documents(&self, version: Option<&str>) -> Result<Vec<ParsedDocument>> {
        self.workspace
            .primary()
            .documents(version)?
            .into_iter()
            .map(|d| self.parse_document(&d))
            .collect()
    }

    fn attach_semantic_selector(&self, input: &mut Value) -> Result<()> {
        let document = self.workspace.primary().document(
            string(input, "document_id")?,
            Some(string(input, "version")?),
        )?;
        let parsed = self.parse_document(&document)?;
        let selector = semantic::selector(
            &parsed,
            string(input, "op_id")?,
            coordinates::selection(input)?,
            input["intent"].as_str().unwrap_or("fragment"),
            input["part"].as_str().unwrap_or("declaration"),
        )?;
        // Semantic evidence is extracted by this host, never trusted from
        // agent/client-supplied hashes or parser node identities.
        input["semantic"] = serde_json::to_value(selector)?;
        Ok(())
    }

    fn enrich_annotation(&self, annotation: &mut Value) -> Result<()> {
        if annotation["semantic"].is_null() {
            return Ok(());
        }
        let documents = self.parsed_documents(Some(string(annotation, "version")?))?;
        Self::enrich_with_documents(annotation, &documents)
    }

    fn enrich_with_documents(annotation: &mut Value, documents: &[ParsedDocument]) -> Result<()> {
        if annotation["semantic"].is_null() {
            return Ok(());
        }
        let selector: SemanticSelector = serde_json::from_value(annotation["semantic"].clone())
            .context("invalid_semantic_record: unsupported annotation selector")?;
        let explicit = annotation["resolution"]["claim_ids"]
            .as_array()
            .is_some_and(|v| !v.is_empty());
        if explicit {
            annotation["semantic_resolution"] = json!({"status":annotation["resolution"]["status"],
                "targets":annotation["resolution"]["targets"],"method":"explicit_binding_claim",
                "confidence":if annotation["resolution"]["status"]=="ambiguous"{"ambiguous"}else{"confirmed"},
                "symbol_id":selector.symbol_id,"semantic_equivalence_proven":false});
        } else {
            annotation["semantic_resolution"] =
                semantic::resolve(&selector, documents, &annotation["resolution"]);
        }
        Ok(())
    }

    fn capture_document(
        &mut self,
        session_id: protocol::SessionId,
        document: &workspace::DocumentView,
    ) -> Result<protocol::Snapshot> {
        self.store
            .capture_workspace(session_id, Self::workspace_capture(document, None)?)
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

    async fn workspace_changed(&mut self) -> Result<()> {
        let status = self.workspace.request(Method::WorkspaceStatus, json!({}))?;
        self.emit("workspace.changed", json!({"version":status["version"]}))
            .await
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
        if let Some(task) = self.assignments.for_run(&proposal.run_id)? {
            value["document_id"] = task.document_id.into();
            value["base_version"] = task.base_version.into();
            value["task_id"] = task.id.into();
            value["mode"] = task.mode.into();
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

    fn assign(&mut self, input: &Value, page: Option<Value>) -> Result<Assignment> {
        let op_id = string(input, "op_id")?;
        if let Some(task) = self.assignments.previous(op_id, input)? {
            return Ok(task);
        }
        let (agent_id, profile) = self.selected_agent(
            input,
            &["annotation_id", "observed_version", "mode", "grant_id"],
        )?;
        let mode = input["mode"].as_str().unwrap_or("review");
        ensure!(
            matches!(mode, "review" | "direct"),
            "invalid_params: mode must be review or direct"
        );
        let mut actor = profile.actor(&self.workspace.primary().replica_id(), &agent_id);
        ensure!(
            actor.grants.enabled(Permission::ReadContext),
            "permission_denied: annotation assignment requires context access"
        );
        ensure!(
            mode != "direct" || actor.grants.enabled(Permission::ProposeEdit),
            "permission_denied: direct assignment requires file and draft access"
        );
        let mut annotation = self
            .workspace
            .primary()
            .annotation(string(input, "annotation_id")?, None)?;
        self.enrich_annotation(&mut annotation)?;
        let resolution = if annotation["semantic_resolution"].is_object() {
            &annotation["semantic_resolution"]
        } else {
            &annotation["resolution"]
        };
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
        if mode == "direct" {
            ensure!(
                resolution["confidence"]
                    .as_str()
                    .is_none_or(|c| c == "confirmed"),
                "unresolved_target: inferred attachment needs explicit rebinding before direct edits"
            );
        }
        let targets = resolution["targets"]
            .as_array()
            .context("unresolved_target: annotation has no resolved target")?;
        ensure!(
            targets.len() == 1,
            "unresolved_target: assignment requires one unambiguous document target"
        );
        let document_id = string(&targets[0], "document_id")?;
        let document = self.workspace.primary().document(document_id, None)?;
        ensure!(
            !document.retired && document.path_candidates.len() == 1,
            "unresolved_target: retired or ambiguous document"
        );
        actor.grants.scope_to_path(document.path_str()?);
        ensure!(
            actor.grants.allow_read_context && (mode != "direct" || actor.grants.allow_drafts),
            "permission_denied: assignment denied at this path"
        );
        let page = match page {
            Some(page) => {
                ensure!(
                    page["version"] == document.version.to_string(),
                    "unresolved_target: workspace changed during assignment, review the thread and retry"
                );
                page
            }
            None => self.thread_page(input)?,
        };
        let grant_id = input["grant_id"].as_str().map(str::to_owned);
        if mode == "direct" {
            self.assignments.authorize(
                grant_id
                    .as_deref()
                    .context("permission_denied: direct mode needs grant_id")?,
                document_id,
                &agent_id,
            )?;
        }
        let instruction = annotation["body"]
            .as_str()
            .context("invalid_annotation: missing body")?
            .to_owned();
        let mut task = Assignment {
            id: uuid::Uuid::new_v4().to_string(),
            op_id: op_id.into(),
            annotation_id: string(input, "annotation_id")?.into(),
            assignee: Some(actor),
            agent_id,
            executor_replica: self.workspace.primary().replica_id(),
            document_id: document_id.to_owned(),
            base_version: document.version.to_string(),
            instruction: instruction.clone(),
            mode: mode.into(),
            grant_id,
            status: "starting".into(),
            run_id: None,
            detail: None,
        };
        self.assignments.insert(&task, input)?;
        self.workspace.primary_mut().put_record(
            "assignments",
            &task.id,
            serde_json::to_value(&task)?,
        )?;
        let outcome = (|| -> Result<Value> {
            let session = self
                .store
                .create_session(&format!("Assignment {}", &task.id[..8]))?;
            let snapshot = self.capture_document(session.id, &document)?;
            let prompt = format!(
                "Explicit assignment from a positional discussion.\nInstruction:\n{instruction}\n\nOriginal code evidence:\n{}\n\nCurrent attachment evidence:\n{}\n\nUse the supplied thread and replies as context. If an edit is needed, propose it for the captured document.",
                annotation["original"]["quote"].as_str().unwrap_or(""),
                resolution
            );
            let p: StartParams = params(
                &json!({"session_id":session.id,"snapshot_id":snapshot.id,"prompt":prompt,
                "agent_id":task.agent_id}),
            )?;
            self.start_run(p, Some(page))
        })();
        match outcome {
            Ok(run) => {
                task.run_id = run["id"].as_str().map(str::to_owned);
                task.status = "running".into();
            }
            Err(error) => {
                task.status = "failed".into();
                task.detail = Some(format!("{error:#}"));
                self.assignments.save(&task)?;
                return Err(error);
            }
        }
        self.assignments.save(&task)?;
        Ok(task)
    }

    fn update_task(
        &mut self,
        run_id: &str,
        status: &str,
        detail: Option<String>,
    ) -> Result<Option<Assignment>> {
        let Some(mut task) = self.assignments.for_run(run_id)? else {
            return Ok(None);
        };
        if task.status == status && task.detail == detail {
            return Ok(Some(task));
        }
        task.status = status.into();
        task.detail = detail;
        let event_id = protocol::stable_uuid(
            "task-event",
            serde_json::to_vec(
                &json!({"task_id":task.id,"run_id":run_id,"status":status,"detail":task.detail}),
            )?,
        )
        .to_string();
        self.workspace.primary_mut().put_record("task_events",&event_id,json!({"id":event_id,"task_id":task.id,"run_id":run_id,"executor_replica":task.executor_replica,"status":status,"detail":task.detail}))?;
        self.assignments.save(&task)?;
        Ok(Some(task))
    }

    fn commit_proposal(&mut self, input: &Value) -> Result<Value> {
        let op_id = string(input, "op_id")?;
        let proposal_id = string(input, "proposal_id")?;
        let document_id = string(input, "document_id")?;
        let expected_version = string(input, "expected_version")?;
        let intent = if let Some((intent, result)) =
            self.assignments.commit_journal(op_id, input)?
        {
            if let Some(result) = result {
                return Ok(result);
            }
            intent
        } else {
            let proposal = self.store.get_proposal(proposal_id)?;
            ensure!(
                proposal.status == "proposed",
                "invalid_state: only an unprepared proposal can enter the canonical broker"
            );
            ensure!(
                proposal.base.fileformat() == protocol::FileFormat::Unix,
                "unsupported_representation: canonical broker requires a Unix/canonical snapshot; recapture the shared document"
            );
            let current = self.workspace.primary().document(document_id, None)?;
            let run = self.store.get_run(&proposal.run_id)?;
            if self.store.is_task_run(&run.id)? {
                let context = self.store.run_context(&run.id)?;
                ensure!(
                    run.status == "completed" && run.generation == proposal.run_generation,
                    "stale_generation: only a completed task run can be approved"
                );
                ensure!(
                    context["thread_id"] == self.workspace.primary().id().to_string()
                        && context["file_id"] == document_id
                        && context["version"] == expected_version,
                    "permission_denied: draft belongs to a different file, Thread or version"
                );
                ensure!(
                    !current.retired && current.path_candidates.len() == 1,
                    "stale_version: file unavailable"
                );
            }
            if let Some((bound_id, version)) = proposal.base.binding() {
                ensure!(
                    bound_id.to_string() == document_id && version.to_string() == expected_version,
                    "source_mismatch: proposal belongs to a different document or version"
                );
            }
            let base = self
                .workspace
                .primary()
                .document(document_id, Some(expected_version))?;
            self.workspace
                .primary()
                .validate_text_base(document_id, expected_version)?;
            let preimage = proposal.base.text();
            ensure!(
                coordinates::matches_text(base.rope(), preimage)
                    && coordinates::matches_text(current.rope(), preimage)
                    && current.path_str()? == proposal.base.path.as_str(),
                "stale_version: proposal preimage no longer matches the shared document"
            );
            let edit = json!({"op_id":protocol::stable_uuid("proposal",proposal_id),"document_id":document_id,"base_version":expected_version,
                    "text":proposal.replacement_text(),"origin":"agent"});
            self.store
                .prepare_canonical_proposal(proposal_id, op_id, input, &edit)?
        };
        let proposal = self.store.get_proposal(proposal_id)?;
        let run = self.store.get_run(&proposal.run_id)?;
        ensure!(
            matches!(run.status.as_str(), "running" | "completed")
                && run.generation == proposal.run_generation,
            "stale_generation: run authority has been revoked"
        );
        // Older task runs pinned the actor only in their context.
        let context = (run.actor.is_none() && self.store.is_task_run(&run.id)?)
            .then(|| self.store.run_context(&run.id))
            .transpose()?;
        let name = run
            .actor
            .as_ref()
            .map(|actor| actor.name.as_str())
            .or_else(|| context.as_ref()?.get("actor")?.get("name")?.as_str());
        let document =
            self.workspace
                .primary_mut()
                .apply_agent_edit(intent["edit"].clone(), &run, name)?;
        let result_hash = format!(
            "{:x}",
            Sha256::digest(proposal.replacement_lines.join("\n").as_bytes())
        );
        let recorded = self.store.record_proposal(
            proposal_id,
            string(&intent, "apply_token")?,
            "applied",
            Some(&result_hash),
            Some("Canonical CRDT mutation committed with a durable operation receipt; disk unchanged"),
        )?;
        let result = json!({"proposal":self.proposal_view(&recorded)?,"document":document});
        self.update_task(&proposal.run_id, "applied", None)?;
        self.assignments.finish_commit(op_id, &result)?;
        Ok(result)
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
                    AgentEvent::Lookup { query, reply } => {
                        let result = self.lookup(&run_id, &generation, query);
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
                if self.store.is_task_run(&run_id)? {
                    return self.finish_task(&run_id, &generation, output).await;
                }
                match output {
                    Ok(output) => {
                        let proposal = match output.proposal {
                            Some(draft) => match self.store.create_proposal(
                                &run_id,
                                &generation,
                                draft.replacement_lines,
                                &draft.reason,
                            ) {
                                Ok(proposal) => Some(proposal),
                                Err(error) if is_fenced(&error) => return Ok(()),
                                Err(error) => {
                                    self.fail(&run_id, &generation, &format!("{error:#}"))
                                        .await?;
                                    return Ok(());
                                }
                            },
                            None => None,
                        };
                        match self.store.complete_run(
                            &run_id,
                            &generation,
                            &output.answer,
                            &output.messages,
                        ) {
                            Ok(run) => {
                                if let Some(proposal) = proposal {
                                    self.update_task(&run_id, "awaiting_review", None)?;
                                    if let Some(task) = self.assignments.for_run(&run_id)?
                                        && task.mode == "direct"
                                    {
                                        let result = (|| -> Result<Value> {
                                            self.assignments.authorize(
                                                task.grant_id.as_deref().context(
                                                    "permission_denied: direct grant is missing",
                                                )?,
                                                &task.document_id,
                                                &task.agent_id,
                                            )?;
                                            self.commit_proposal(&json!({"proposal_id":proposal.id,"document_id":task.document_id,"expected_version":task.base_version,"op_id":protocol::stable_uuid("direct",&proposal.id)}))
                                        })();
                                        match result {
                                            Ok(_) => {
                                                self.workspace_changed().await?;
                                            }
                                            Err(error) => {
                                                self.update_task(
                                                    &run_id,
                                                    "awaiting_review",
                                                    Some(format!(
                                                        "Direct application deferred: {error:#}"
                                                    )),
                                                )?;
                                            }
                                        }
                                    }
                                    self.emit(
                                        "run.proposal",
                                        self.proposal_view(
                                            &self.store.get_proposal(&proposal.id)?,
                                        )?,
                                    )
                                    .await?;
                                } else {
                                    self.update_task(&run_id, "completed", None)?;
                                }
                                if let Some(task) = self.assignments.for_run(&run_id)? {
                                    self.emit("task.updated", task).await?;
                                }
                                self.emit("run.completed", run).await?;
                            }
                            Err(error) if is_fenced(&error) => {}
                            Err(error) => {
                                self.fail(&run_id, &generation, &format!("{error:#}"))
                                    .await?;
                            }
                        }
                    }
                    Err(error) => {
                        self.fail(&run_id, &generation, &format!("{error:#}"))
                            .await?
                    }
                }
            }
        }
        Ok(())
    }

    async fn fail(&mut self, id: &str, generation: &str, message: &str) -> Result<()> {
        // Agent errors may include response bodies. Keep failure records and
        // their notifications bounded even when those bodies are very large.
        let mut detail = message.chars().take(64 * 1024).collect::<String>();
        if detail.len() < message.len() {
            detail.push_str(" [truncated]");
        }
        let detail = detail.replace('\0', "\\0");
        match self.store.fail_run(id, generation, &detail) {
            Ok(run) => {
                self.update_task(id, "failed", Some(detail.clone()))?;
                self.emit(
                    "run.failed",
                    json!({"run_id": id, "session_id": run.session_id, "message": detail}),
                )
                .await
            }
            Err(error) if is_fenced(&error) => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn shutdown(&mut self) {
        for (id, task) in self.tasks.drain().collect::<Vec<_>>() {
            drop(task);
            if self.store.cancel_run(&id).is_ok() {
                let _ = self.update_task(&id, "cancelled", None);
            }
        }
    }

    fn resume_view(&self, session_id: &protocol::SessionId) -> Result<Value> {
        let session = self.store.get_session(session_id)?;
        let events = self.store.events(session_id)?;
        let proposals = self.store.proposals(session_id)?;
        let total_events = events.len();
        let total_proposals = proposals.len();
        let mut remaining = 6 * 1024 * 1024usize;
        let mut selected_proposals = Vec::new();
        for proposal in proposals.into_iter().rev().take(16) {
            let proposal = self.proposal_view(&proposal)?;
            let size = serde_json::to_vec(&proposal)?.len();
            if size > remaining {
                break;
            }
            remaining -= size;
            selected_proposals.push(proposal);
        }
        selected_proposals.reverse();
        remaining = remaining.min(2 * 1024 * 1024);
        let mut selected_events = Vec::new();
        let mut payloads_truncated = false;
        for mut event in events.into_iter().rev().take(200) {
            let payload = serde_json::to_string(&event.payload)?;
            if payload.len() > 64 * 1024 {
                event.payload = json!({
                    "truncated": true,
                    "summary": payload.chars().take(16_000).collect::<String>(),
                    "note": "Full event remains in the local history database.",
                });
                payloads_truncated = true;
            }
            let size = serde_json::to_vec(&event)?.len();
            if size > remaining {
                break;
            }
            remaining -= size;
            selected_events.push(event);
        }
        selected_events.reverse();
        Ok(json!({
            "session": session,
            "events_truncated": payloads_truncated || selected_events.len() < total_events,
            "proposals_truncated": selected_proposals.len() < total_proposals,
            "events": selected_events,
            "proposals": selected_proposals,
        }))
    }
}

fn is_fenced(error: &anyhow::Error) -> bool {
    let text = error.to_string();
    text.starts_with("stale_generation:") || text.starts_with("invalid_state:")
}

/// Shared text uses LF coordinates. Legacy captures represent their final LF
/// separately; a joined-lines hash alone cannot establish canonical equality.
fn validate_source_path(root: &std::path::Path, relative: &str) -> Result<()> {
    use std::path::Component;
    let path = std::path::Path::new(relative);
    ensure!(
        !relative.is_empty() && !relative.contains('\\') && !path.is_absolute(),
        "invalid_params: buffer path must be relative to the project root"
    );
    let mut current = root.to_path_buf();
    for component in path.components() {
        let Component::Normal(part) = component else {
            bail!("invalid_params: path traversal is not supported");
        };
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) => {
                ensure!(
                    !metadata.file_type().is_symlink(),
                    "invalid_params: symlink paths are not supported"
                )
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("cannot inspect buffer path"),
        }
    }
    if let Ok(metadata) = std::fs::metadata(&current) {
        ensure!(
            metadata.is_file(),
            "invalid_params: only regular files are supported"
        );
    }
    Ok(())
}

/// A bounded, single-owner protocol loop. The store never crosses an await into
/// an agent call, and delayed results are checked against durable generations.
pub async fn serve(
    store: Store,
    workspace: Workspace,
    assignments: Assignments,
    root: PathBuf,
    language_services: impl Into<LanguageServices>,
) -> Result<()> {
    let LanguageServices {
        semantics,
        languages,
    } = language_services.into();
    let (output_tx, mut output_rx) = mpsc::channel::<Value>(64);
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(value) = output_rx.recv().await {
            let mut bytes = serde_json::to_vec(&value)?;
            ensure!(
                bytes.len() <= MAX_FRAME_BYTES,
                "outgoing protocol frame is too large"
            );
            bytes.push(b'\n');
            stdout.write_all(&bytes).await?;
            stdout.flush().await?;
        }
        Ok::<(), anyhow::Error>(())
    });
    let (runtime_tx, mut runtime_rx) = mpsc::channel(64);
    let mut service = Service {
        confirmations: HashMap::new(),
        waiting_peers: HashMap::new(),
        agents: agent::Registry::load()?,
        store,
        workspace: workspace.with_local_name(identity::username(&root).await)?,
        assignments,
        semantics,
        root,
        tasks: HashMap::new(),
        runtime_tx,
        output: Output::Single(output_tx.clone()),
    };
    let mut input = FramedRead::new(
        tokio::io::stdin(),
        LinesCodec::new_with_max_length(MAX_FRAME_BYTES),
    );
    // Connection-local response cache. Once an answer is evicted, its ID stays
    // seen and cannot execute again. Clients resume explicitly after reconnect.
    let mut seen: HashMap<String, String> = HashMap::new();
    let mut cached: HashMap<String, Value> = HashMap::new();
    let mut cache_bytes = 0usize;
    let pending = FuturesUnordered::new();
    tokio::pin!(pending);
    let mut waiting = HashMap::<String, usize>::new();
    let mut schedule = service.schedule_timer()?;
    let mut eof = false;
    let loop_result: Result<()> = async {
        while !eof || !pending.is_empty() {
            let (id, answer, started, repeats) = tokio::select! {
                _ = schedule.0.tick(), if !eof => {
                    service.poll_schedule(&mut schedule.1).await?;
                    continue;
                }
                frame = input.next(), if !eof => {
                    let Some(frame) = frame else {
                        eof = true;
                        continue;
                    };
                    let frame = frame.context("invalid or oversized input frame")?;
                    let request: Request = match serde_json::from_str(&frame) {
                        Ok(request) => request,
                        Err(error) => {
                            output_tx.send(protocol::error("", "invalid_request", &error.to_string())).await?;
                            continue;
                        }
                    };
                    if request.id.is_empty() || request.id.len() > 128 {
                        output_tx.send(protocol::error("", "invalid_request", "request id must contain 1..128 bytes")).await?;
                        continue;
                    }
                    let fingerprint = format!("{:x}", Sha256::digest(frame.as_bytes()));
                    if let Some(previous) = seen.get(&request.id) {
                        let answer = if previous != &fingerprint {
                            protocol::error(&request.id, "request_id_reused", "request id already belongs to different content")
                        } else if let Some(count) = waiting.get_mut(&request.id) {
                            ensure!(*count < 64, "too many repeated pending requests");
                            *count += 1;
                            continue;
                        } else {
                            cached.get(&request.id).cloned().unwrap_or_else(|| protocol::error(&request.id, "response_expired", "request was already handled; resume session without repeating the mutation"))
                        };
                        output_tx.send(answer).await?;
                        continue;
                    }
                    ensure!(seen.len() < 100_000, "connection request limit reached; reconnect and resume");
                    seen.insert(request.id.clone(), fingerprint);
                    let result = match service.prepare(&request, &languages) {
                        Ok(Preparation::Waiting(job, page)) => {
                            waiting.insert(request.id.clone(), 1);
                            pending.push(async move { (request, job.run(page).await) });
                            continue;
                        }
                        Ok(Preparation::Ready(page)) => service.request(&request, page).await,
                        Err(error) => Err(error),
                    };
                    let answer = response(&request, result, &languages);
                    (request.id, answer, request.method == Method::RunStart, 1)
                }
                Some((request, done)) = pending.next(), if !pending.is_empty() => {
                    let page = done.finish(&mut service);
                    let result = service.request(&request, Some(page)).await;
                    let answer = response(&request, result, &languages);
                    let repeats = waiting.remove(&request.id).context("missing context request")?;
                    (request.id, answer, request.method == Method::RunStart, repeats)
                }
                Some(message) = runtime_rx.recv() => {
                    service.runtime_message(message).await?;
                    continue;
                },
                _ = tokio::signal::ctrl_c() => break,
            };
            let size = serde_json::to_vec(&answer)?.len();
            let answer = if size > MAX_FRAME_BYTES {
                protocol::error(&id, "result_too_large", "result exceeds the protocol frame limit")
            } else {
                answer
            };
            if cache_bytes + size > 16 * 1024 * 1024 || cached.len() >= 1024 {
                cached.clear();
                cache_bytes = 0;
            }
            cache_bytes += size;
            cached.insert(id, answer.clone());
            for _ in 0..repeats {
                output_tx.send(answer.clone()).await?;
            }
            if started && let Some(run) = answer.get("result") && run.get("acp_retry").is_none() {
                output_tx.send(protocol::notification("run.started", run)).await?;
            }
        }
        Ok(())
    }.await;
    service.shutdown();
    drop(service);
    drop(output_tx);
    writer.await.context("output task failed")??;
    loop_result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_dispatch_only_accepts_human_replies() -> Result<()> {
        check_shared_dispatch(ActorKind::Human, Method::AnnotationReply)?;
        assert!(check_shared_dispatch(ActorKind::Human, Method::AgentStart).is_err());
        assert!(check_shared_dispatch(ActorKind::Human, Method::ThreadList).is_err());
        assert!(check_shared_dispatch(ActorKind::Human, Method::ThreadAncestry).is_err());
        assert!(check_shared_dispatch(ActorKind::Human, Method::AnnotationCreate).is_err());
        let agent =
            protocol::Actor::agent("owner", "writer", None).with_grants(protocol::Grants::HUMAN);
        assert!(check_shared_dispatch(agent.kind, Method::AnnotationReply).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn late_agent_failure_cannot_change_a_cancelled_assignment() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("state.sqlite3");
        let store = Store::open(&db, root.path()).unwrap();
        let workspace = Workspace::open(&db, root.path()).unwrap();
        let assignments = Assignments::open(&db).unwrap();
        let (output, _output_rx) = mpsc::channel(16);
        let (runtime_tx, _runtime_rx) = mpsc::channel(16);
        let mut service = Service {
            confirmations: HashMap::new(),
            waiting_peers: Default::default(),
            agents: agent::Registry::fixture(),
            store,
            workspace,
            assignments,
            semantics: SemanticIndex::default(),
            root: root.path().to_owned(),
            tasks: HashMap::new(),
            runtime_tx,
            output: Output::Single(output),
        };
        let document = service
            .workspace
            .request(
                Method::DocumentOpen,
                json!({"op_id":protocol::stable_uuid("test","open"),"path":"main.rs","text":"fn main() {}"}),
            )
            .unwrap();
        let annotation=service.workspace.request(Method::AnnotationCreate,json!({"op_id":protocol::stable_uuid("test","comment"),"document_id":document["document_id"],"version":document["version"],"start":0,"end":12,"body":"do work","author":"human"})).unwrap();
        let task = service
            .assign(
                &json!({"op_id":protocol::stable_uuid("test","assignment"),"annotation_id":annotation["annotation_id"],"agent_id":"teammates"}),
                None,
            )
            .unwrap();
        let run_id = task.run_id.as_deref().unwrap();
        let generation = service.store.get_run(run_id).unwrap().generation;
        service.store.cancel_run(run_id).unwrap();
        service.update_task(run_id, "cancelled", None).unwrap();
        service
            .fail(run_id, &generation, "late agent error")
            .await
            .unwrap();
        assert_eq!(
            service.assignments.get(&task.id).unwrap().status,
            "cancelled"
        );
        assert!(
            !service
                .workspace
                .primary()
                .records("task_events")
                .unwrap()
                .iter()
                .any(|e| e["status"] == "failed")
        );
        service.shutdown();
    }

    #[tokio::test]
    async fn oversized_tool_notifications_preserve_identity_and_bound_the_live_view() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(&root.path().join("state.sqlite3"), root.path()).unwrap();
        let (output, mut output_rx) = mpsc::channel(1);
        let (runtime_tx, _) = mpsc::channel(1);
        let service = Service {
            confirmations: HashMap::new(),
            waiting_peers: Default::default(),
            agents: agent::Registry::fixture(),
            store,
            workspace: Workspace::open(&root.path().join("state.sqlite3"), root.path()).unwrap(),
            assignments: Assignments::open(&root.path().join("state.sqlite3")).unwrap(),
            semantics: SemanticIndex::default(),
            root: root.path().to_owned(),
            tasks: HashMap::new(),
            runtime_tx,
            output: Output::Single(output),
        };
        for (event, field) in [("tool.called", "arguments"), ("tool.result", "result")] {
            let mut data = json!({"run_id": "run", "session_id": "session", "name": "read_buffer"});
            data[field] = json!({"text": "\u{1}".repeat(MAX_FRAME_BYTES / 6)});
            service.emit(event, data).await.unwrap();
            let notification = output_rx.recv().await.unwrap();
            assert!(serde_json::to_vec(&notification).unwrap().len() < MAX_FRAME_BYTES);
            assert_eq!(notification["event"], event);
            assert_eq!(notification["data"]["run_id"], "run");
            assert_eq!(notification["data"]["session_id"], "session");
            assert_eq!(notification["data"][field]["truncated"], true);
            assert!(
                notification["data"][field]["encoded_bytes"]
                    .as_u64()
                    .unwrap()
                    >= MAX_FRAME_BYTES as u64
            );
        }
    }

    #[test]
    fn paths_cannot_escape_root() {
        let root = tempfile::tempdir().unwrap();
        assert!(validate_source_path(root.path(), "../secret").is_err());
        assert!(validate_source_path(root.path(), "/tmp/secret").is_err());
        assert!(validate_source_path(root.path(), "src/new.rs").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_components_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/tmp", root.path().join("outside")).unwrap();
        assert!(validate_source_path(root.path(), "outside/file.rs").is_err());
    }
}
