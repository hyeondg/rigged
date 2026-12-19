//! A session belongs to the selected Rig endpoint. A dropped connection stops
//! live work but does not erase an insertion or resubmit it on resume.
use super::*;
use std::collections::VecDeque;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use agent_client_protocol::{self as sdk, Agent, Client, UntypedMessage};
use futures_util::{
    FutureExt,
    future::{AbortHandle, Abortable, BoxFuture},
    stream::FuturesUnordered,
};
use protocol::RigSessionId;
use rig::message::Message;
use rusqlite::{Connection, OptionalExtension, params};
use sdk::v2::{ConnectionTo, Dispatch, Responder};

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
    ensure!(profile.command.is_none(), "Select a Rig agent profile");
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    fs2::FileExt::try_lock_exclusive(&lock).context("Rig session database in use")?;
    let database = Connection::open(path)?;
    let scope = format!("{name}/{}", profile.revision()?);
    serve(
        tokio::io::stdin(),
        tokio::io::stdout(),
        profile,
        database,
        scope,
    )
    .await
}

pub(super) async fn serve_embedded(
    stream: tokio::io::DuplexStream,
    profile: Profile,
) -> Result<()> {
    let (reader, writer) = tokio::io::split(stream);
    serve(
        reader,
        writer,
        profile,
        Connection::open_in_memory()?,
        "embedded".into(),
    )
    .await
}

struct Pending {
    request: PromptRequest,
    replies: Vec<Responder>,
}

#[derive(Default)]
struct Session {
    held: VecDeque<Pending>,
    active: Option<AbortHandle>,
}

enum Input {
    Request(UntypedMessage, Box<Responder>),
    Cancel(RigSessionId),
    Withdraw(schema::RequestId),
}

type Completion = Option<(RigSessionId, Result<String>)>;

struct Endpoint {
    profile: Profile,
    database: Connection,
    scope: String,
    client: ConnectionTo<Client>,
    capabilities: Option<Value>,
    sessions: HashMap<RigSessionId, Session>,
    running: FuturesUnordered<BoxFuture<'static, Completion>>,
}

async fn serve(
    reader: impl AsyncRead + Send + 'static,
    writer: impl AsyncWrite + Send + Unpin + 'static,
    profile: Profile,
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
                profile,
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
                            if let Some((session, result)) = output {
                                endpoint.finish(&session, result)?;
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

fn recorded_text(content: MaybeUndefined<Vec<ContentBlock>>) -> Result<String> {
    let MaybeUndefined::Value(blocks) = content else {
        bail!("Missing recorded message body")
    };
    Ok(text(&blocks))
}

fn text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(value) => Some(value.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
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
            .is_some_and(|session| session.active.is_some())
        {
            StateUpdate::Running(schema::RunningStateUpdate::new())
        } else {
            StateUpdate::Idle(schema::IdleStateUpdate::new().stop_reason(reason))
        };
        self.update(id, SessionUpdate::StateUpdate(state))
    }

    fn messages(&self, id: &RigSessionId) -> Result<Vec<SessionUpdate>> {
        let mut query = self
            .database
            .prepare("SELECT body FROM rig_messages WHERE session=? ORDER BY rowid")?;
        query
            .query_map([id.to_string()], |row| row.get::<_, String>(0))?
            .map(|row| Ok(serde_json::from_str(&row?)?))
            .collect()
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
        self.sessions.insert(id, Session::default());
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
            let row:Option<i64>=self.database.query_row(
                "SELECT rowid FROM rig_sessions WHERE scope=?1 AND (?2 IS NULL OR cwd=?2) AND id=?3",
                params![self.scope,cwd,cursor.0.as_ref()],
                |row|row.get(0),
            ).optional()?;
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
        self.sessions.entry(id).or_default();
        if request.replay_from.is_some() {
            for update in self.messages(&id)? {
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
        self.submit(request, responder)?;
        Ok(())
    }

    fn submit(&mut self, request: PromptRequest, responder: Responder) -> Result<()> {
        let Ok(id) = RigSessionId::parse(&request.session_id.to_string(), "session_id") else {
            return Ok(responder.respond_with_error(
                schema::Error::session_not_found(request.session_id).into(),
            )?);
        };
        let Some(session) = self.sessions.get_mut(&id) else {
            return Ok(responder
                .respond_with_error(schema::Error::session_not_found(id.to_string()).into())?);
        };
        if request
            .prompt
            .iter()
            .any(|block| !matches!(block, ContentBlock::Text(_)))
            || text(&request.prompt).trim().is_empty()
        {
            return Ok(responder.respond_with_error(invalid())?);
        }
        if let Some(key) = &request.idempotency_key {
            let original: Option<String> = self
                .database
                .query_row(
                    "SELECT id FROM rig_messages WHERE session=? AND submission=?",
                    params![id.to_string(), key.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(message) = original {
                return Ok(responder.respond(serde_json::to_value(PromptResponse::new(message))?)?);
            }
            if let Some(held) = session
                .held
                .iter_mut()
                .find(|held| held.request.idempotency_key == request.idempotency_key)
            {
                if held.replies.len() >= 64 {
                    return Ok(responder.respond_with_error(sdk::Error::new(
                        -32000,
                        "Too many pending retries",
                    ))?);
                }
                held.replies.push(responder);
                return Ok(());
            }
        }
        if session.held.len() >= 64 {
            return Ok(responder.respond_with_error(sdk::Error::new(-32000, "Session queue full"))?);
        }
        session.held.push_back(Pending {
            request,
            replies: vec![responder],
        });
        self.advance(&id)
    }

    fn advance(&mut self, id: &RigSessionId) -> Result<()> {
        let session = self.sessions.get_mut(id).context("Missing session")?;
        if session.active.is_some() {
            return Ok(());
        }
        let Some(Pending { request, replies }) = session.held.pop_front() else {
            return Ok(());
        };
        let mut history = Vec::new();
        for update in self.messages(id)? {
            match update {
                SessionUpdate::UserMessage(message) => {
                    history.push(Message::user(recorded_text(message.content)?))
                }
                SessionUpdate::AgentMessage(message) => {
                    history.push(Message::assistant(recorded_text(message.content)?))
                }
                _ => {}
            }
        }
        let message = protocol::MessageId::random();
        let params = serde_json::to_value(&request)?;
        let update = SessionUpdate::UserMessage(
            schema::UserMessage::new(message.to_string()).content(request.prompt),
        );
        let encoded = serde_json::to_string(&update)?;
        self.database.execute(
            "INSERT INTO rig_messages(id,session,submission,body) VALUES(?,?,?,?)",
            params![
                message.to_string(),
                id.to_string(),
                request.idempotency_key.as_ref().map(|key| key.as_str()),
                encoded
            ],
        )?;
        let response = serde_json::to_value(PromptResponse::new(message.to_string()))?;
        for reply in replies {
            reply.respond(response.clone())?;
        }
        self.update(id, update)?;
        let (handle, registration) = AbortHandle::new_pair();
        self.sessions.get_mut(id).context("Missing session")?.active = Some(handle);
        self.state(id, None)?;
        let worker = rig_agent::Worker {
            embedded: self.scope == "embedded",
            client: self.client.clone(),
            session: *id,
        };
        let profile = self.profile.clone();
        let capabilities = self
            .capabilities
            .clone()
            .context("Missing initialization")?;
        self.running.push(
            async move {
                let result = Abortable::new(
                    worker.generate(profile, &params, &capabilities, history),
                    registration,
                )
                .await
                .ok()?;
                Some((worker.session, result))
            }
            .boxed(),
        );
        Ok(())
    }

    fn finish(&mut self, id: &RigSessionId, result: Result<String>) -> Result<()> {
        self.sessions.get_mut(id).context("Missing session")?.active = None;
        let reason = match result {
            Ok(answer) => {
                let message = protocol::MessageId::random();
                let update = SessionUpdate::AgentMessage(
                    schema::AgentMessage::new(message.to_string()).content(vec![answer.into()]),
                );
                self.database.execute(
                    "INSERT INTO rig_messages(id,session,body) VALUES(?,?,?)",
                    params![
                        message.to_string(),
                        id.to_string(),
                        serde_json::to_string(&update)?
                    ],
                )?;
                self.update(id, update)?;
                StopReason::EndTurn
            }
            Err(error) => StopReason::Error(
                schema::ErrorStopReason::new().error(schema::Error::new(-32603, error.to_string())),
            ),
        };
        self.state(id, Some(reason))?;
        self.advance(id)
    }

    fn withdraw(&mut self, id: &schema::RequestId) -> Result<()> {
        for session in self.sessions.values_mut() {
            for held in &mut session.held {
                if let Some(index) = held.replies.iter().position(|reply| reply.id() == id) {
                    held.replies
                        .remove(index)
                        .respond_with_error(sdk::Error::request_cancelled())?;
                    session.held.retain(|held| !held.replies.is_empty());
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    fn cancel(&mut self, id: &RigSessionId) -> Result<()> {
        let Some(session) = self.sessions.get_mut(id) else {
            return Ok(());
        };
        for pending in session.held.drain(..) {
            for reply in pending.replies {
                reply.respond_with_error(sdk::Error::request_cancelled())?;
            }
        }
        if let Some(handle) = session.active.take() {
            handle.abort();
            self.state(id, Some(StopReason::Cancelled))?;
        }
        Ok(())
    }
}
