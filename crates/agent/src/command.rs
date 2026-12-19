//! External ACP agents choose their own model and own their conversation.
use crate::registry::StdioConfig;
use crate::{
    AgentEvent, AgentInput, AgentThread, CONTEXT, MODEL_EVENT, PROPOSE_EDIT, READ_FILE,
    callback_permission, record, supports, task,
};
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v2::schema::{
    self, CLIENT_METHOD_NAMES, ClientCapabilities, InitializeRequest, InitializeResponse, Meta,
    NewSessionRequest, NewSessionResponse, PromptRequest, PromptResponse,
    RequestPermissionResponse, SubagentUpdate,
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use protocol::{Actor, MAX_BUFFER_BYTES, MAX_FRAME_BYTES};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::mpsc;
use tokio_util::codec::{FramedRead, LinesCodec};

const REQUEST_PERMISSION: &str = CLIENT_METHOD_NAMES.session_request_permission;

fn client_capabilities(actor: &Actor) -> ClientCapabilities {
    let mut meta = Meta::new();
    meta.insert("teammates/access".into(), actor.access_metadata());
    meta.insert("teammates/tools".into(), json!(true));
    meta.insert("teammates/model_event".into(), json!(true));
    if supports(actor, CONTEXT) {
        meta.insert("teammates/context".into(), json!(true));
    }
    if supports(actor, PROPOSE_EDIT) {
        meta.insert("teammates/propose_edit".into(), json!(true));
    }
    if supports(actor, READ_FILE) {
        meta.insert("teammates/read_text_file".into(), json!(true));
    }
    ClientCapabilities::new().meta(meta)
}

// Session IDs are opaque and scoped to one agent process. Only the root
// session can issue tool requests or contribute text to the answer.
#[derive(Default)]
struct Subagents(HashMap<String, Actor>);

impl Subagents {
    fn update(
        &mut self,
        root: &str,
        root_actor: &Actor,
        parent: &str,
        update: &SubagentUpdate,
    ) -> Result<&Actor> {
        let source = if parent == root {
            root_actor
        } else {
            self.0.get(parent).context("unknown ACP parent session")?
        };
        let child = update.session_id.0.as_ref();
        ensure!(
            child != root && !child.is_empty() && child.len() <= 1024,
            "invalid ACP child session"
        );
        let parent_id = source.id;
        if !self.0.contains_key(child) {
            let actor = source.delegated_agent("Subagent")?;
            self.0.insert(child.to_owned(), actor);
        }
        let actor = self.0.get_mut(child).context("missing child session")?;
        ensure!(
            actor.kind
                == protocol::ActorKind::Agent {
                    parent_id: Some(parent_id)
                },
            "ACP child changed parents"
        );
        if let Some(title) = update.title.as_opt_deref() {
            actor.name = title
                .filter(|name| Actor::valid_name(name))
                .unwrap_or("Subagent")
                .to_owned();
        }
        Ok(actor)
    }
}

pub(super) struct Connection {
    _child: Child,
    subagents: Subagents,
    writer: ChildStdin,
    reader: FramedRead<ChildStdout, LinesCodec>,
    task: task::Broker,
    session: Option<schema::SessionId>,
    output: AgentThread,
    path: PathBuf,
    actor: Actor,
    events: mpsc::Sender<AgentEvent>,
}

impl Connection {
    pub(super) async fn open(
        root: PathBuf,
        config: &StdioConfig,
        input: &AgentInput,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Result<(schema::SessionId, Self)> {
        let mut command = tokio::process::Command::new(&config.executable);
        for (key, _) in std::env::vars_os() {
            if let Some(name) = key.to_str()
                && name.starts_with("TEAMMATES_")
                && (name.ends_with("_TOKEN") || name.ends_with("_SOCKET"))
            {
                command.env_remove(key);
            }
        }
        let mut child = command
            .args(&config.args)
            .current_dir(&root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("could not start ACP agent {}", input.agent_id))?;
        let writer = child.stdin.take().context("agent stdin unavailable")?;
        let reader = child.stdout.take().context("agent stdout unavailable")?;

        let path = root.join(input.snapshot.path.as_str());
        let capabilities = client_capabilities(&input.actor);
        let mut connection = Connection {
            _child: child,
            subagents: Subagents::default(),
            writer,
            task: task::Broker::new(&input.task),
            reader: FramedRead::new(reader, LinesCodec::new_with_max_length(MAX_FRAME_BYTES)),
            session: None,
            output: AgentThread::default(),
            path,
            actor: input.actor.clone(),
            events: events.clone(),
        };
        let init = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let init: InitializeResponse = connection
                .request(
                    1,
                    "initialize",
                    InitializeRequest::new(
                        ProtocolVersion::V2,
                        schema::Implementation::new("teammates", env!("CARGO_PKG_VERSION")),
                    )
                    .capabilities(capabilities),
                )
                .await?;
            ensure!(
                init.protocol_version == ProtocolVersion::V2 && init.capabilities.session.is_some(),
                "agent does not support ACP v2"
            );
            let new: NewSessionResponse = connection
                .request(2, "session/new", NewSessionRequest::new(root))
                .await?;
            Ok::<_, anyhow::Error>(new)
        });

        let new = init.await.context("ACP initialization timed out")??;
        connection.session = Some(new.session_id.clone());
        Ok((new.session_id, connection))
    }

    pub(super) async fn cancel(&mut self) -> Result<()> {
        let cancel =
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":self.session}});
        // A stalled endpoint must not retain a worker after its generation is fenced.
        if let Ok(sent) = tokio::time::timeout(std::time::Duration::from_millis(250), async {
            acp::write_frame(&mut self.writer, &cancel).await?;
            self.reader.next().await.transpose()?;
            Ok::<_, anyhow::Error>(())
        })
        .await
        {
            sent?;
        }

        Ok(())
    }

    async fn request<T: serde::de::DeserializeOwned>(
        &mut self,
        id: u32,
        method: &str,
        params: impl Serialize,
    ) -> Result<T> {
        acp::write_frame(
            &mut self.writer,
            &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )
        .await?;
        let mut response = None;
        while let Some(line) = self.reader.next().await {
            let mut frame: Value = serde_json::from_str(&line?)?;
            ensure!(frame["jsonrpc"] == "2.0", "invalid ACP message");
            if let Some(name) = frame["method"].as_str() {
                let args = &frame["params"];
                let active = self
                    .session
                    .as_ref()
                    .is_some_and(|s| Some(s.0.as_ref()) == args["sessionId"].as_str());
                if let Some(key) = frame.get("id") {
                    ensure!(
                        key.is_string() || key.is_i64() || key.is_u64(),
                        "invalid ACP request id"
                    );
                    let reply = if !active {
                        Err(anyhow::anyhow!("inactive session"))
                    } else {
                        self.callback(name, args).await
                    };
                    let result = match reply {
                        Ok(value) => json!({"jsonrpc":"2.0","id":key,"result":value}),
                        Err(error) => {
                            json!({"jsonrpc":"2.0","id":key,"error":{"code":-32602,"message":error.to_string()}})
                        }
                    };
                    acp::write_frame(&mut self.writer, &result).await?;
                } else if name == "session/update"
                    && args["update"]["sessionUpdate"] == "subagent_update"
                    && let Some(root) = self.session.as_ref().map(|id| id.0.as_ref())
                    && let Some(parent) = args["sessionId"].as_str()
                    && (active || self.subagents.0.contains_key(parent))
                {
                    let update: SubagentUpdate = serde_json::from_value(args["update"].clone())?;
                    let actor = self.subagents.update(root, &self.actor, parent, &update)?;
                    record(
                        &self.events,
                        "acp.subagent_update",
                        json!({
                            "parent_session_id":parent, "actor":actor, "update": update
                        }),
                    )
                    .await?;
                } else if active && name == "session/update" && method == "session/prompt" {
                    self.output
                        .update(serde_json::from_value(frame["params"]["update"].take())?)?;
                }
            } else {
                ensure!(
                    frame["id"] == id && response.is_none(),
                    "unexpected ACP response id"
                );
                if let Some(error) = frame.get("error") {
                    if method == "session/close" && error["code"] == -32002 {
                        return Ok(serde_json::from_value(json!({}))?);
                    }
                    bail!(
                        "ACP {method} failed: {}",
                        error["message"].as_str().unwrap_or("agent error")
                    )
                }
                let result = frame["result"].take();
                if method == "session/prompt" {
                    // A disconnect after acceptance may leave no idle notification.
                    let accepted: PromptResponse = serde_json::from_value(result.clone())?;
                    self.output
                        .accept(
                            self.session.as_ref().context("missing session")?,
                            accepted,
                            &self.events,
                        )
                        .await?;
                }
                response = Some(serde_json::from_value(result)?);
            }
            // Acceptance and completion may arrive in either order. Ignore the initial ready state.
            if (method != "session/prompt" || self.output.complete())
                && let Some(response) = response.take()
            {
                return Ok(response);
            }
        }
        bail!("agent disconnected during {method}")
    }

    pub(super) async fn prompt(&mut self, prompt: PromptRequest) -> Result<String> {
        let _: PromptResponse = self.request(3, "session/prompt", prompt).await?;
        let session = self.session.take().context("missing session")?;
        let close = self.request::<schema::CloseSessionResponse>(
            4,
            "session/close",
            json!({"sessionId":session}),
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), close)
            .await
            .context("ACP close timed out")??;

        std::mem::take(&mut self.output).finish()
    }

    async fn callback(&mut self, method: &str, params: &Value) -> Result<Value> {
        if method == REQUEST_PERMISSION {
            return Ok(json!(RequestPermissionResponse::new(
                schema::CancelledPermissionOutcome::new().into()
            )));
        }
        if method == MODEL_EVENT {
            let kind = match params["kind"].as_str() {
                Some("model.requested") => "model.requested",
                Some("model.responded") => "model.responded",
                _ => bail!("invalid model event"),
            };
            ensure!(
                params["payload"].is_object()
                    && serde_json::to_vec(&params["payload"])?.len() <= MAX_BUFFER_BYTES,
                "invalid model payload"
            );
            record(&self.events, kind, params["payload"].clone()).await?;
            return Ok(Value::Null);
        }
        if let Some(permission) = callback_permission(method) {
            ensure!(
                self.actor.grants.enabled(permission),
                "permission_denied: agent lacks permission for this tool"
            );
        }
        self.task
            .callback(&self.events, &self.path, method, params)
            .await
    }
}

#[cfg(test)]
mod tests {
    use protocol::Grants;

    use super::*;

    #[test]
    fn child_sessions_preserve_identity_and_parentage() -> Result<()> {
        let mut children = Subagents::default();
        let root = &Actor::agent("owner", "fixture", None);
        let child = SubagentUpdate::new("child").title("Reviewer");
        let id = children.update("root", root, "root", &child)?.id;
        let updated = children.update("root", root, "root", &SubagentUpdate::new("child"))?;
        assert_eq!(updated.id, id);
        assert_eq!(updated.name, "Reviewer");
        let nested = children.update("root", root, "child", &SubagentUpdate::new("nested"))?;
        assert_eq!(
            nested.kind,
            protocol::ActorKind::Agent {
                parent_id: Some(id)
            }
        );
        assert!(children.update("root", root, "nested", &child).is_err());
        assert!(
            children
                .update("root", root, "child", &SubagentUpdate::new("root"))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn capabilities_match_effective_agent_access() -> Result<()> {
        for flags in 0..8 {
            let grants = Grants {
                allow_read_file: flags & 1 != 0,
                allow_read_context: flags & 2 != 0,
                allow_drafts: flags & 4 != 0,
                ..Grants::default()
            };
            let actor = &Actor::agent("owner", "fixture", None).with_grants(grants.clone());
            let capabilities = client_capabilities(actor);
            let meta = capabilities.meta.context("missing access metadata")?;
            assert!(!supports(actor, REQUEST_PERMISSION));
            assert_eq!(
                meta.contains_key("teammates/read_text_file"),
                grants.allow_read_file
            );
            assert_eq!(
                meta.contains_key("teammates/propose_edit"),
                grants.allow_read_file && grants.allow_drafts
            );
            assert_eq!(
                meta.get("teammates/context"),
                grants.allow_read_context.then_some(&Value::Bool(true))
            );
            assert_eq!(
                meta["teammates/access"],
                json!({
                    "role":"agent",
                    "grants":{
                        "allow_read_file":grants.allow_read_file,
                        "allow_read_context":grants.allow_read_context,
                        "allow_drafts":meta.contains_key("teammates/propose_edit"),
                    }
                })
            );
        }
        Ok(())
    }
}
