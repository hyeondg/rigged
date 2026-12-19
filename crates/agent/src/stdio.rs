//! Standalone ACP v2 transport and session directory for the native agent.
//! A connection owns live work. Its database retains committed messages only.
use std::collections::HashMap;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_client_protocol::{self as sdk, Agent, Client, UntypedMessage};
use anyhow::{Context, Result, ensure};
use futures_util::{
    FutureExt, StreamExt,
    future::{Abortable, BoxFuture},
    stream::FuturesUnordered,
};
use protocol::{Grants, MessageId, RigSessionId};
use rusqlite::{Connection, OptionalExtension, params};
use sdk::schema::ProtocolVersion;
use sdk::v2::schema::{
    self, InitializeRequest, InitializeResponse, NewSessionRequest, NewSessionResponse,
    PromptRequest, SessionUpdate, StateUpdate, StopReason,
};
use sdk::v2::{ConnectionTo, Dispatch, Responder};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;

use crate::Registry;
use crate::conversation::{NativeConversation, Submission};
use crate::native_agent::NativeAgent;
use crate::registry::Backend;
use crate::tools::ToolBroker;

/// Private ACP endpoint schema. The workspace database must never contain these tables.
pub const SESSION_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS rig_sessions (
    id TEXT PRIMARY KEY,
    scope TEXT NOT NULL,
    cwd TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS rig_messages (
    id TEXT PRIMARY KEY,
    session TEXT NOT NULL REFERENCES rig_sessions(id),
    submission TEXT,
    body TEXT NOT NULL,
    UNIQUE(session, submission)
);";

pub async fn serve_stdio(id: &str, path: &Path) -> Result<()> {
    let (name, profile) = Registry::load()?.resolve(id)?;
    let scope = format!("{name}/{}", profile.revision()?);
    let grants = profile.grants();
    let Backend::Native(config) = profile.backend else {
        anyhow::bail!("teammates-rig requires a native backend");
    };
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    fs2::FileExt::try_lock_exclusive(&lock).context("Rig session database in use")?;
    let database = Connection::open(path)?;
    serve(
        tokio::io::stdin(),
        tokio::io::stdout(),
        NativeAgent::new(config),
        grants,
        database,
        scope,
    )
    .await
}

enum Input {
    Request(UntypedMessage, Box<Responder>),
    Cancel(RigSessionId),
    Withdraw(schema::RequestId),
}

struct Completion {
    session: RigSessionId,
    message: MessageId,
    result: Result<String>,
}

struct Endpoint {
    native: Arc<NativeAgent>,
    grants: Grants,
    database: Connection,
    scope: String,
    client: ConnectionTo<Client>,
    capabilities: Option<Value>,
    sessions: HashMap<RigSessionId, NativeConversation>,
    running: FuturesUnordered<BoxFuture<'static, Option<Completion>>>,
}

async fn serve(
    reader: impl AsyncRead + Send + 'static,
    writer: impl AsyncWrite + Send + Unpin + 'static,
    native: NativeAgent,
    grants: Grants,
    database: Connection,
    scope: String,
) -> Result<()> {
    let foreign: bool = database.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table'
          AND name NOT IN ('rig_sessions','rig_messages'))",
        [],
        |row| row.get(0),
    )?;
    ensure!(!foreign, "Use a separate Rig session database");
    database.pragma_update(None, "foreign_keys", true)?;
    database.execute_batch(SESSION_SCHEMA)?;
    let (sender, mut inbox) = mpsc::channel(64);
    let (output, input) = acp::transport(reader, writer);
    let agent = Agent.v2().name("teammates-rig").on_receive_dispatch(
        async move |message: Dispatch, _| {
            let input = match message {
                Dispatch::Request(request, responder) => {
                    Input::Request(request, Box::new(responder))
                }
                Dispatch::Notification(notification) if notification.method == "session/cancel" => {
                    let Ok(request) = serde_json::from_value::<schema::CancelSessionNotification>(
                        notification.params,
                    ) else {
                        return Ok(());
                    };
                    let Ok(id) = RigSessionId::parse(&request.session_id.to_string(), "session_id")
                    else {
                        return Ok(());
                    };
                    Input::Cancel(id)
                }
                Dispatch::Notification(notification)
                    if notification.method == "$/cancel_request" =>
                {
                    let Ok(request) = serde_json::from_value::<schema::CancelRequestNotification>(
                        notification.params,
                    ) else {
                        return Ok(());
                    };
                    Input::Withdraw(request.request_id)
                }
                Dispatch::Notification(_) => return Ok(()),
                Dispatch::Response(result, router) => return router.route_with_result(result),
            };
            sender
                .send(input)
                .await
                .map_err(|_| sdk::Error::internal_error())
        },
        sdk::on_receive_dispatch!(),
    );
    let outcome = agent
        .connect_with(sdk::Lines::new(output, input), async move |client| {
            let mut endpoint = Endpoint {
                native: Arc::new(native),
                grants,
                database,
                scope,
                client,
                capabilities: None,
                sessions: HashMap::new(),
                running: FuturesUnordered::new(),
            };
            let result: Result<()> = async {
                loop {
                    tokio::select! {
                        _ = endpoint.client.incoming_closed() => break,
                        Some(input) = inbox.recv() => match input {
                            Input::Request(message, responder) => endpoint.request(message, *responder)?,
                            Input::Cancel(id) => endpoint.cancel(&id)?,
                            Input::Withdraw(id) => endpoint.withdraw(&id)?,
                        },
                        Some(output) = endpoint.running.next(), if !endpoint.running.is_empty() => {
                            if let Some(completion) = output {
                                endpoint.finish(completion)?;
                            }
                        }
                    }
                }
                Ok(())
            }
            .await;
            Ok(result)
        })
        .await;
    match outcome {
        Ok(result) => result,
        Err(error) if sdk::is_incoming_transport_closed(&error) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn invalid() -> sdk::Error {
    sdk::Error::new(-32602, "Invalid or unsupported session parameters")
}

impl Endpoint {
    fn update(&self, id: &RigSessionId, update: SessionUpdate) -> Result<()> {
        self.client
            .send_notification(schema::UpdateSessionNotification::new(
                id.to_string(),
                update,
            ))?;
        Ok(())
    }

    fn state(&self, id: &RigSessionId, reason: Option<StopReason>) -> Result<()> {
        let state = if self
            .sessions
            .get(id)
            .is_some_and(NativeConversation::is_running)
        {
            StateUpdate::Running(schema::RunningStateUpdate::new())
        } else {
            StateUpdate::Idle(schema::IdleStateUpdate::new().stop_reason(reason))
        };
        self.update(id, SessionUpdate::StateUpdate(state))
    }

    fn request(&mut self, message: UntypedMessage, responder: Responder) -> Result<()> {
        if message.method != "initialize" && self.capabilities.is_none() {
            return Ok(responder.respond_with_error(sdk::Error::invalid_request())?);
        }
        let params = message.params;
        match message.method.as_str() {
            "initialize" => return self.initialize(params, responder),
            "session/new" => return self.open_session(params, responder),
            "session/list" => return self.list(params, responder),
            "session/resume" => return self.resume(params, responder),
            "session/close" => return self.close(params, responder),
            "session/prompt" => return self.prompt(params, responder),
            _ => responder.respond_with_error(sdk::Error::new(-32601, "Unsupported method"))?,
        }
        Ok(())
    }

    fn initialize(&mut self, params: Value, responder: Responder) -> Result<()> {
        let Ok(init) = serde_json::from_value::<InitializeRequest>(params) else {
            return Ok(responder.respond_with_error(invalid())?);
        };
        if init.protocol_version != ProtocolVersion::V2 || self.capabilities.is_some() {
            return Ok(responder.respond_with_error(invalid())?);
        }
        self.capabilities = Some(serde_json::to_value(init.capabilities)?);
        let response = InitializeResponse::new(
            ProtocolVersion::V2,
            schema::Implementation::new("teammates-rig", env!("CARGO_PKG_VERSION")),
        )
        .capabilities(schema::AgentCapabilities::new().session(schema::SessionCapabilities::new()));
        responder.respond(serde_json::to_value(response)?)?;
        Ok(())
    }

    fn open_session(&mut self, params: Value, responder: Responder) -> Result<()> {
        let Ok(request) = serde_json::from_value::<NewSessionRequest>(params) else {
            return Ok(responder.respond_with_error(invalid())?);
        };
        if !request.cwd.0.is_absolute()
            || request.cwd.0.as_os_str().len() > 4096
            || !request.mcp_servers.is_empty()
            || !request.additional_directories.is_empty()
            || request.system_prompt.is_some()
        {
            return Ok(responder.respond_with_error(invalid())?);
        }
        let id = RigSessionId::random();
        self.database.execute(
            "INSERT INTO rig_sessions VALUES (?,?,?)",
            params![id.to_string(), self.scope, request.cwd.0.to_string_lossy()],
        )?;
        self.sessions.insert(id, NativeConversation::new(id));
        responder.respond(serde_json::to_value(NewSessionResponse::new(
            id.to_string(),
        ))?)?;
        self.state(&id, None)?;
        Ok(())
    }

    fn list(&mut self, params: Value, responder: Responder) -> Result<()> {
        let Ok(request) = serde_json::from_value::<schema::ListSessionsRequest>(params) else {
            return Ok(responder.respond_with_error(invalid())?);
        };
        if request.cwd.as_ref().is_some_and(|cwd| !cwd.0.is_absolute()) {
            return Ok(responder.respond_with_error(invalid())?);
        }
        let cwd = request.cwd.map(|path| path.0.to_string_lossy().to_string());
        let before = if let Some(cursor) = request.cursor {
            let row: Option<i64> = self
                .database
                .query_row(
                    "SELECT rowid FROM rig_sessions
                 WHERE scope=?1 AND (?2 IS NULL OR cwd=?2) AND id=?3",
                    params![self.scope, cwd, cursor.0.as_ref()],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(row) = row else {
                return Ok(responder.respond_with_error(invalid())?);
            };
            row
        } else {
            i64::MAX
        };
        let mut query = self.database.prepare(
            "SELECT id,cwd FROM rig_sessions WHERE scope=?1 AND (?2 IS NULL OR cwd=?2)
             AND rowid<?3 ORDER BY rowid DESC LIMIT 101",
        )?;
        let mut sessions = query
            .query_map(params![self.scope, cwd, before], |row| {
                Ok(schema::SessionInfo::new(
                    row.get::<_, String>(0)?,
                    PathBuf::from(row.get::<_, String>(1)?),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let next = if sessions.len() > 100 {
            sessions.truncate(100);
            sessions
                .last()
                .map(|info| schema::SessionListCursor::new(info.session_id.to_string()))
        } else {
            None
        };
        let response = schema::ListSessionsResponse::new(sessions).next_cursor(next);
        responder.respond(serde_json::to_value(response)?)?;
        Ok(())
    }

    fn resume(&mut self, params: Value, responder: Responder) -> Result<()> {
        let Ok(request) = serde_json::from_value::<schema::ResumeSessionRequest>(params) else {
            return Ok(responder.respond_with_error(invalid())?);
        };
        if !matches!(
            request.replay_from,
            None | Some(schema::ReplayFrom::Start(_))
        ) || !request.mcp_servers.is_empty()
            || !request.additional_directories.is_empty()
            || request.system_prompt.is_some()
        {
            return Ok(responder.respond_with_error(invalid())?);
        }
        let Ok(id) = RigSessionId::parse(&request.session_id.to_string(), "session_id") else {
            return Ok(responder.respond_with_error(
                schema::Error::session_not_found(request.session_id).into(),
            )?);
        };
        let exists: bool = self.database.query_row(
            "SELECT EXISTS(SELECT 1 FROM rig_sessions WHERE id=? AND scope=? AND cwd=?)",
            params![id.to_string(), self.scope, request.cwd.0.to_string_lossy()],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(responder
                .respond_with_error(schema::Error::session_not_found(id.to_string()).into())?);
        }
        let conversation = self
            .sessions
            .entry(id)
            .or_insert_with(|| NativeConversation::new(id));
        if request.replay_from.is_some() {
            for update in conversation.messages(&self.database)? {
                self.update(&id, update)?;
            }
            self.update(
                &id,
                SessionUpdate::ReplayComplete(schema::ReplayComplete::new()),
            )?;
        }
        self.state(&id, None)?;
        responder.respond(serde_json::to_value(schema::ResumeSessionResponse::new())?)?;
        Ok(())
    }

    fn close(&mut self, params: Value, responder: Responder) -> Result<()> {
        let Ok(request) = serde_json::from_value::<schema::CloseSessionRequest>(params) else {
            return Ok(responder.respond_with_error(invalid())?);
        };
        let Ok(id) = RigSessionId::parse(&request.session_id.to_string(), "session_id") else {
            return Ok(responder.respond_with_error(
                schema::Error::session_not_found(request.session_id).into(),
            )?);
        };
        self.cancel(&id)?;
        self.sessions.remove(&id);
        responder.respond(json!({}))?;
        Ok(())
    }

    fn prompt(&mut self, params: Value, responder: Responder) -> Result<()> {
        let Ok(request) = serde_json::from_value::<PromptRequest>(params) else {
            return Ok(responder.respond_with_error(invalid())?);
        };
        let Ok(id) = RigSessionId::parse(&request.session_id.to_string(), "session_id") else {
            return Ok(responder.respond_with_error(
                schema::Error::session_not_found(request.session_id).into(),
            )?);
        };
        let Some(session) = self.sessions.get_mut(&id) else {
            return Ok(responder
                .respond_with_error(schema::Error::session_not_found(id.to_string()).into())?);
        };
        let Some(submission) = Submission::from_request(request) else {
            return Ok(responder.respond_with_error(invalid())?);
        };
        session.enqueue(&self.database, submission, responder)?;
        self.advance(id)
    }

    fn advance(&mut self, id: RigSessionId) -> Result<()> {
        let session = self.sessions.get_mut(&id).context("Missing session")?;
        let Some(turn) = session.start_next(&self.database)? else {
            return Ok(());
        };
        self.update(&id, turn.update)?;
        self.state(&id, None)?;

        let native = self.native.clone();
        let grants = self.grants.clone();
        let client = self.client.clone();
        let capabilities = self
            .capabilities
            .clone()
            .context("Missing initialization")?;
        // Poll independent sessions together. No detached task may outlive the
        // connection or execute a tool after its session has been cancelled.
        self.running.push(
            async move {
                let work = async move {
                    let broker =
                        ToolBroker::standalone(id, client, &turn.source, &capabilities, grants)?;
                    native.generate(turn.plan, turn.history, broker).await
                };
                let result = Abortable::new(work, turn.registration).await.ok()?;
                Some(Completion {
                    session: id,
                    message: turn.message,
                    result,
                })
            }
            .boxed(),
        );
        Ok(())
    }

    fn finish(&mut self, completion: Completion) -> Result<()> {
        let id = completion.session;
        let Some(session) = self.sessions.get_mut(&id) else {
            return Ok(());
        };
        if !session.finish(completion.message) {
            return Ok(());
        }
        let reason = match completion.result {
            Ok(answer) => {
                let update = session.record_answer(&self.database, answer)?;
                self.update(&id, update)?;
                StopReason::EndTurn
            }
            Err(error) => StopReason::Error(
                schema::ErrorStopReason::new().error(schema::Error::new(-32603, error.to_string())),
            ),
        };
        self.state(&id, Some(reason))?;
        self.advance(id)
    }

    fn withdraw(&mut self, id: &schema::RequestId) -> Result<()> {
        for session in self.sessions.values_mut() {
            if session.withdraw(id)? {
                break;
            }
        }
        Ok(())
    }

    fn cancel(&mut self, id: &RigSessionId) -> Result<()> {
        if let Some(session) = self.sessions.get_mut(id)
            && session.cancel()?
        {
            self.state(id, Some(StopReason::Cancelled))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader, Lines};

    async fn receive(lines: &mut Lines<impl AsyncBufRead + Unpin>) -> Result<Value> {
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await??
            .context("unexpected EOF")?;
        Ok(serde_json::from_str(&line)?)
    }

    #[tokio::test]
    async fn provider_failure_follows_insertion_and_preserves_the_receipt() -> Result<()> {
        let (server, client) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(server);
        let endpoint = tokio::spawn(serve(
            reader,
            writer,
            NativeAgent::new(crate::registry::NativeConfig {
                model: "fixture".into(),
                base_url: "https://example.invalid/v1".into(),
                api_key_env: format!(
                    "MISSING_{}",
                    MessageId::random().to_string().replace('-', "")
                ),
                instructions: "Review.".into(),
            }),
            Grants::default(),
            Connection::open_in_memory()?,
            "test".into(),
        ));
        let (reader, mut writer) = tokio::io::split(client);
        let mut lines = BufReader::new(reader).lines();
        let mut send = async |id: i32, method: &str, params: Value| {
            acp::write_frame(
                &mut writer,
                &json!({
                    "jsonrpc":"2.0","id":id,"method":method,"params":params
                }),
            )
            .await
        };

        send(
            1,
            "initialize",
            json!({
                "protocolVersion":2,"info":{"name":"editor","version":"1"},"capabilities":{}
            }),
        )
        .await?;
        assert_eq!(receive(&mut lines).await?["result"]["protocolVersion"], 2);
        send(2, "session/new", json!({"cwd":"/","mcpServers":[]})).await?;
        let session = receive(&mut lines).await?["result"]["sessionId"].clone();
        assert_eq!(
            receive(&mut lines).await?["params"]["update"]["state"],
            "idle"
        );

        let prompt = json!({
            "sessionId":session,
            "prompt":[{"type":"text","text":"hello"}],
            "idempotencyKey":"retry"
        });
        send(3, "session/prompt", prompt.clone()).await?;
        let receipt = receive(&mut lines).await?["result"].clone();
        assert!(receipt["messageId"].is_string());
        assert_eq!(
            receive(&mut lines).await?["params"]["update"]["messageId"],
            receipt["messageId"]
        );
        assert_eq!(
            receive(&mut lines).await?["params"]["update"]["state"],
            "running"
        );
        let stopped = receive(&mut lines).await?;
        let update = &stopped["params"]["update"];
        assert_eq!(update["state"], "idle");
        assert_eq!(update["stopReason"], "error");
        assert_eq!(update["error"]["message"], "missing Rig credential");

        send(4, "session/prompt", prompt).await?;
        assert_eq!(receive(&mut lines).await?["result"], receipt);
        send(5, "session/close", json!({"sessionId":session})).await?;
        assert_eq!(receive(&mut lines).await?["id"], 5);
        drop(writer);
        drop(lines);
        tokio::time::timeout(Duration::from_secs(5), endpoint).await???;
        Ok(())
    }
}
