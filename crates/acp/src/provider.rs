//! ACP v2 workspace extensions over an authenticated private owner connection.
mod evidence;
use super::*;
use tokio::io::AsyncRead;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Editor,
    Delegated,
}

struct Extension {
    group: &'static str,
    name: &'static str,
    method: Method,
}

impl Extension {
    const fn new(group: &'static str, name: &'static str, method: Method) -> Self {
        Self {
            group,
            name,
            method,
        }
    }
}

const ATTACH: Extension = Extension::new("workspace", "workspace.attach", Method::Hello);
const DELEGATED: &[Extension] = &[
    ATTACH,
    Extension::new("workspace", "document.read", Method::SourceRead),
    Extension::new("candidate", "candidate.stage", Method::CandidateStage),
];

const EDITOR: &[Extension] = &[
    ATTACH,
    Extension::new("workspace", "workspace.status", Method::WorkspaceStatus),
    Extension::new(
        "workspace",
        "workspace.subscribe",
        Method::WorkspaceSubscribe,
    ),
    Extension::new("workspace", "workspace.page", Method::WorkspacePage),
    Extension::new("workspace", "workspace.changes", Method::WorkspaceChanges),
    Extension::new("workspace", "document.read", Method::DocumentRead),
    Extension::new("workspace", "document.list", Method::DocumentList),
    Extension::new("workspace", "document.open", Method::DocumentOpen),
    Extension::new("workspace", "document.rename", Method::DocumentRename),
    Extension::new("workspace", "document.retire", Method::DocumentRetire),
    Extension::new("workspace", "document.edit", Method::DocumentEdit),
    Extension::new(
        "workspace",
        "document.edit_local",
        Method::DocumentEditLocal,
    ),
    Extension::new("workspace", "document.replace", Method::DocumentReplace),
    Extension::new("workspace", "document.undo", Method::DocumentUndo),
    Extension::new("workspace", "document.redo", Method::DocumentRedo),
    Extension::new("workspace", "document.capture", Method::SourceCapture),
    Extension::new("workspace", "source.revoke", Method::SourceRevoke),
    Extension::new("workspace", "annotation.create", Method::AnnotationCreate),
    Extension::new("workspace", "annotation.list", Method::AnnotationList),
    Extension::new("workspace", "annotation.read", Method::AnnotationRead),
    Extension::new("workspace", "annotation.resolve", Method::AnnotationResolve),
    Extension::new("workspace", "annotation.reply", Method::AnnotationReply),
    Extension::new("workspace", "annotation.rebind", Method::AnnotationRebind),
    Extension::new(
        "workspace",
        "annotation.set_status",
        Method::AnnotationSetStatus,
    ),
    Extension::new("thread", "thread.read", Method::ThreadRead),
    Extension::new("thread", "thread.list", Method::ThreadList),
    Extension::new("thread", "thread.history", Method::ThreadHistory),
    Extension::new("thread", "thread.ancestry", Method::ThreadAncestry),
    Extension::new("thread", "thread.children", Method::ThreadChildren),
    Extension::new("thread", "thread.fork", Method::ThreadFork),
    Extension::new("thread", "worktree.list", Method::WorktreeList),
    Extension::new("thread", "integration.list", Method::IntegrationList),
    Extension::new("thread", "integration.prepare", Method::IntegrationPrepare),
    Extension::new("thread", "integration.get", Method::IntegrationGet),
    Extension::new("thread", "integration.resolve", Method::IntegrationResolve),
    Extension::new("thread", "integration.verify", Method::IntegrationVerify),
    Extension::new("thread", "integration.commit", Method::IntegrationCommit),
    Extension::new("thread", "integration.reject", Method::IntegrationReject),
    Extension::new("memory", "memory.for_file", Method::MemoryForFile),
    Extension::new("memory", "memory.for_thread", Method::MemoryForThread),
    Extension::new("memory", "memory.related", Method::MemoryRelated),
    Extension::new("context", "context.selection", Method::ContextSelection),
    Extension::new("context", "context.page", Method::ContextPage),
    Extension::new("context", "context.read", Method::ContextRead),
    Extension::new("treesitter", "treesitter.status", Method::TreesitterStatus),
    Extension::new(
        "treesitter",
        "treesitter.symbols",
        Method::TreesitterSymbols,
    ),
    Extension::new(
        "treesitter",
        "treesitter.references",
        Method::TreesitterReferences,
    ),
    Extension::new(
        "treesitter",
        "treesitter.enclosing",
        Method::TreesitterEnclosing,
    ),
    Extension::new("lsp", "lsp.status", Method::LspStatus),
    Extension::new("lsp", "lsp.definition", Method::LspDefinition),
    Extension::new("lsp", "lsp.declaration", Method::LspDeclaration),
    Extension::new("lsp", "lsp.type_definition", Method::LspTypeDefinition),
    Extension::new("lsp", "lsp.implementation", Method::LspImplementation),
    Extension::new("lsp", "lsp.references", Method::LspReferences),
    Extension::new("lsp", "lsp.hover", Method::LspHover),
    Extension::new("lsp", "lsp.symbols", Method::LspSymbols),
    Extension::new("lsp", "lsp.code_lenses", Method::LspCodeLenses),
    Extension::new("candidate", "candidate.read", Method::CandidateRead),
    Extension::new("candidate", "candidate.seal", Method::CandidateSeal),
    Extension::new("candidate", "candidate.commit", Method::CandidateCommit),
    Extension::new("candidate", "candidate.reject", Method::CandidateReject),
];

impl Access {
    fn methods(self) -> &'static [Extension] {
        match self {
            Self::Editor => EDITOR,
            Self::Delegated => DELEGATED,
        }
    }

    fn initialize(self) -> schema::InitializeResponse {
        let mut meta = schema::Meta::new();
        for group in [
            "workspace",
            "thread",
            "candidate",
            "memory",
            "context",
            "treesitter",
            "lsp",
        ] {
            let methods: Vec<_> = self
                .methods()
                .iter()
                .filter(|entry| entry.group == group)
                .map(|entry| entry.name)
                .collect();
            if !methods.is_empty() {
                meta.insert(
                    format!("teammates/{group}"),
                    json!({"version":1,"methods":methods}),
                );
            }
        }
        schema::InitializeResponse::new(
            sdk::schema::ProtocolVersion::V2,
            schema::Implementation::new("teammates-provider", env!("CARGO_PKG_VERSION")),
        )
        .capabilities(schema::AgentCapabilities::new().meta(meta))
    }
}

#[derive(Default)]
struct Enrollment {
    evidence: evidence::Evidence,
    initialized: bool,
    notifications: HashSet<String>,
    thread: Option<protocol::ThreadId>,
    workspace: Option<protocol::WorkspaceId>,
    subscribed: bool,
    child: bool,
}

fn failure(code: &str, message: &str) -> sdk::Error {
    let number = match code {
        "invalid_params" => -32602,
        "unknown_method" => -32601,
        "internal_error" => -32603,
        _ => -32000,
    };
    sdk::Error::new(number, message.to_owned()).data(json!({"code":code}))
}

impl Enrollment {
    fn initialize(&mut self, params: Value, access: Access) -> sdk::Result<Value> {
        if self.initialized {
            return Err(sdk::Error::invalid_request());
        }
        let init: schema::InitializeRequest = serde_json::from_value(params)
            .map_err(|_| failure("invalid_params", "Invalid initialization"))?;
        if init.protocol_version != sdk::schema::ProtocolVersion::V2 {
            return Err(failure("invalid_params", "ACP v2 required"));
        }
        if let Some(meta) = init.capabilities.meta {
            for group in ["workspace", "thread"] {
                let key = format!("teammates/{group}");
                let name = format!("{group}.available");
                if let Some(value) = meta.get(&key)
                    && value["version"] == 1
                    && value["notifications"]
                        .as_array()
                        .is_some_and(|items| items.iter().any(|item| item == &name))
                {
                    self.notifications.insert(name);
                }
            }
        }
        self.initialized = true;
        serde_json::to_value(access.initialize()).map_err(|_| sdk::Error::internal_error())
    }

    fn authorize(&self, access: Access, request: &mut UntypedMessage) -> sdk::Result<Method> {
        if !self.initialized {
            return Err(sdk::Error::invalid_request());
        }
        let method = request
            .method
            .strip_prefix("_teammates/")
            .and_then(|name| access.methods().iter().find(|entry| entry.name == name))
            .map(|entry| entry.method)
            .ok_or_else(|| failure("unknown_method", "Unpublished method"))?;
        let params = &mut request.params;
        let invalid = || failure("invalid_params", "Invalid workspace parameters");
        let object = params.as_object().ok_or_else(invalid)?;
        if method == Method::Hello {
            if self.workspace.is_some() {
                return Err(failure("invalid_state", "Already attached"));
            }
            let identity = match access {
                Access::Editor => "client_instance_id",
                Access::Delegated => "grant",
            };
            if object
                .keys()
                .any(|key| key != identity && key != "thread_id")
                || !params[identity]
                    .as_str()
                    .is_some_and(|id| protocol::validate_uuid(id, "id").is_ok())
                || params.get("thread_id").is_some_and(|id| {
                    !id.as_str()
                        .is_some_and(|id| protocol::validate_uuid(id, "id").is_ok())
                })
            {
                return Err(invalid());
            }
            if access == Access::Delegated {
                params["client_instance_id"] = json!(protocol::ClientId::random());
            }
            return Ok(method);
        }
        let workspace = self
            .workspace
            .as_ref()
            .ok_or_else(|| failure("not_attached", "Attach a workspace first"))?;
        if object.keys().any(|key| {
            key.starts_with('_')
                || matches!(
                    key.as_str(),
                    "actor"
                        | "actor_id"
                        | "author"
                        | "username"
                        | "role"
                        | "grant"
                        | "grants"
                        | "origin"
                        | "principal_id"
                        | "client_instance_id"
                        | "connection_id"
                        | "connection_generation"
                        | "checkout_epoch"
                        | "attachment_epoch"
                        | "run_id"
                        | "session_id"
                        | "sessionId"
                        | "generation"
                )
        }) {
            return Err(failure(
                "permission_denied",
                "Identity is bound by the owner",
            ));
        }
        if params
            .get("workspace_id")
            .is_some_and(|id| id != &workspace.to_string())
            || params.get("thread_id").is_some_and(|id| {
                id.as_str().is_none()
                    || id.as_str() != self.thread.map(|id| id.to_string()).as_deref()
            })
        {
            return Err(failure("thread_mismatch", "Reconnect to change checkout"));
        }
        if method.is_evidence() {
            self.evidence.authorize(method, params)?;
        }
        if method.is_integration() {
            if params.get("proposal_id").is_some() {
                return Err(failure(
                    "permission_denied",
                    "Only shared Thread heads can be integrated",
                ));
            }
            params["_threads_only"] = json!(true);
        }
        if method.is_review() {
            let allowed: &[&str] = match method {
                Method::SourceCapture => &[
                    "document_id",
                    "frontiers",
                    "agent_id",
                    "name",
                    "ttl_seconds",
                ],
                Method::SourceRead => &["document_id", "frontiers"],
                Method::SourceRevoke => &["source_id"],
                Method::CandidateStage => &["read_receipt", "text"],
                Method::CandidateRead => &["candidate_id"],
                Method::CandidateSeal | Method::CandidateReject => &["candidate_id", "digest"],
                Method::CandidateCommit => {
                    &["candidate_id", "digest", "op_id", "expected_frontiers"]
                }
                _ => return Err(invalid()),
            };
            if params.as_object().is_none_or(|object| {
                object.keys().any(|key| {
                    !matches!(key.as_str(), "thread_id" | "workspace_id")
                        && !allowed.contains(&key.as_str())
                })
            }) {
                return Err(invalid());
            }
        }
        if self.child || method.is_integration() {
            params["thread_id"] = json!(self.thread);
        }
        if method == Method::DocumentRead && !params["frontiers"].is_string() {
            return Err(invalid());
        }
        if (method.is_workspace_mutation()
            || matches!(
                method,
                Method::ThreadFork | Method::CandidateCommit | Method::IntegrationCommit
            ))
            && !params["op_id"].is_string()
        {
            return Err(invalid());
        }
        Ok(method)
    }

    fn complete(
        &mut self,
        method: Method,
        params: &Value,
        mut answer: Value,
    ) -> sdk::Result<Value> {
        if let Some(error) = answer.get("error") {
            let code = error["code"].as_str().unwrap_or("internal_error");
            let message = match code {
                "permission_denied" => "Access denied",
                "internal_error" => "Workspace operation failed",
                _ => error["message"].as_str().unwrap_or(code),
            };
            return Err(failure(code, message));
        }
        let mut result = answer["result"].take();
        if method == Method::Hello {
            self.child = result["thread_id"].is_string();
            if !self.child {
                result["thread_id"] = result["primary_thread_id"].take();
            }
            self.thread = result["thread_id"]
                .as_str()
                .and_then(|id| protocol::ThreadId::parse(id, "thread_id").ok());
            self.workspace = result["workspace_id"]
                .as_str()
                .and_then(|id| protocol::WorkspaceId::parse(id, "workspace_id").ok());
            if self.thread.is_none() || self.workspace.is_none() {
                return Err(failure("unsupported_owner", "Upgrade the workspace owner"));
            }
            if let Some(object) = result.as_object_mut() {
                object.retain(|key, _| {
                    matches!(
                        key.as_str(),
                        "workspace_id"
                            | "thread_id"
                            | "stream_id"
                            | "principal_id"
                            | "username"
                            | "connection_id"
                            | "undo"
                    )
                });
            }
        }
        if method == Method::WorkspaceChanges {
            protocol::project_workspace_changes(&mut result);
        }
        if method == Method::WorkspaceSubscribe {
            self.subscribed = true;
        }
        if method.is_evidence() {
            self.evidence.record(method, params, &mut result);
        }
        Ok(result)
    }

    fn notify(&self, client: &ConnectionTo<Client>, frame: &Value) -> Result<()> {
        let Some(event) = frame["event"].as_str() else {
            return Ok(());
        };
        let data = &frame["data"];
        if !self.subscribed
            || !self.notifications.contains(event)
            || data["workspace_id"].as_str() != self.workspace.map(|id| id.to_string()).as_deref()
            || (self.child
                && (event != "thread.available"
                    || data["thread_id"].as_str()
                        != self.thread.map(|id| id.to_string()).as_deref()))
            || (!self.child && event != "workspace.available")
        {
            return Ok(());
        }
        let mut cursor = json!({"workspace_id":data["workspace_id"],"stream_id":data["stream_id"],"sequence":data["sequence"],"frontiers":data["frontiers"]});
        if self.child {
            cursor["thread_id"] = json!(self.thread);
        }
        client.send_notification(UntypedMessage::new(&format!("_teammates/{event}"), cursor)?)?;
        Ok(())
    }
}

pub async fn serve(
    owner: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    access: Access,
) -> Result<()> {
    serve_io(owner, access, tokio::io::stdin(), tokio::io::stdout()).await
}

pub async fn serve_io(
    owner: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    access: Access,
    reader: impl AsyncRead + Send + 'static,
    writer: impl AsyncWrite + Unpin + Send + 'static,
) -> Result<()> {
    let (sender, requests) = mpsc::channel(32);
    let (output, input) = transport(reader, writer);
    let agent = Agent.v2().name("teammates-provider").on_receive_dispatch(
        async move |message: Dispatch, _| match message {
            Dispatch::Request(request, responder) => sender
                .send((request, responder))
                .await
                .map_err(|_| sdk::Error::internal_error()),
            Dispatch::Notification(_) => Ok(()),
            Dispatch::Response(result, router) => router.route_with_result(result),
        },
        sdk::on_receive_dispatch!(),
    );
    let outcome = agent
        .connect_with(sdk::Lines::new(output, input), async move |client| {
            Ok(forward(client, owner, access, requests).await)
        })
        .await;
    match outcome {
        Ok(result) => result,
        Err(error) if sdk::is_incoming_transport_closed(&error) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

struct Pending {
    id: String,
    method: Method,
    params: Value,
    responder: Responder,
}

async fn forward(
    client: ConnectionTo<Client>,
    owner: impl AsyncRead + AsyncWrite + Unpin,
    access: Access,
    mut requests: mpsc::Receiver<(UntypedMessage, Responder)>,
) -> Result<()> {
    let (reader, mut writer) = tokio::io::split(owner);
    let mut frames = FramedRead::new(reader, LinesCodec::new_with_max_length(MAX_FRAME_BYTES));
    let mut enrollment = Enrollment::default();
    let mut pending: Option<Pending> = None;
    let mut next = 0u64;
    loop {
        tokio::select! {
            _ = client.incoming_closed() => return Ok(()),
            Some((mut request, responder)) = requests.recv(), if pending.is_none() => {
                if request.method == "initialize" {
                    responder.respond_with_result(enrollment.initialize(request.params, access))?;
                    continue;
                }
                let method = match enrollment.authorize(access, &mut request) {
                    Ok(method) => method,
                    Err(error) => {
                        responder.respond_with_error(error)?;
                        continue;
                    }
                };
                next += 1;
                let id = format!("provider-{next}");
                let frame = json!({"v":1, "method":method, "params":request.params, "id":id});
                write_frame(&mut writer, &frame).await?;
                let params = if method.is_evidence() { request.params } else { Value::Null };
                pending = Some(Pending { id, method, params, responder });
            }
            line = frames.next() => {
                let line = line.context("Workspace owner disconnected")??;
                let frame: Value = serde_json::from_str(&line)?;
                if frame.get("event").is_some() {
                    enrollment.notify(&client, &frame)?;
                    continue;
                }
                let Pending { id, method, params, responder } = pending.take().context("Unsolicited owner response")?;
                ensure!(frame["id"] == id, "Mismatched owner response");
                responder.respond_with_result(enrollment.complete(method, &params, frame))?;
            }
        }
    }
}
