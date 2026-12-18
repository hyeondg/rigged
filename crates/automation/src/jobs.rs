use super::*;
use agent_client_protocol::{self as sdk, Agent, Client, UntypedMessage};
use sdk::v2::{ConnectionTo, Dispatch, Responder, schema};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixListener;

const COMMANDS: &[(&str, JobMethod)] = &[
    ("jobs.attach", JobMethod::Attach),
    ("jobs.submit", JobMethod::Submit),
    ("jobs.cancel", JobMethod::Cancel),
    ("jobs.events", JobMethod::Events),
    ("jobs.get", JobMethod::Get),
    ("jobs.agents", JobMethod::Agents),
    ("jobs.actors", JobMethod::Actors),
    ("jobs.assignments", JobMethod::Assignments),
    ("jobs.assignment", JobMethod::Assignment),
    ("jobs.handoff", JobMethod::Handoff),
    ("jobs.accept", JobMethod::Accept),
    ("jobs.decide", JobMethod::Decide),
    ("jobs.assign", JobMethod::Assign),
    (
        "jobs.responsibility.activate",
        JobMethod::ResponsibilityActivate,
    ),
    (
        "jobs.responsibility.approve_feedback",
        JobMethod::ResponsibilityApproveFeedback,
    ),
    (
        "jobs.responsibility.events",
        JobMethod::ResponsibilityEvents,
    ),
    ("jobs.responsibility.get", JobMethod::ResponsibilityGet),
    ("jobs.responsibility.list", JobMethod::ResponsibilityList),
    ("jobs.responsibility.pause", JobMethod::ResponsibilityPause),
    ("jobs.responsibility.run", JobMethod::ResponsibilityRun),
    ("jobs.responsibility.set", JobMethod::ResponsibilitySet),
    (
        "jobs.responsibility.templates",
        JobMethod::ResponsibilityTemplates,
    ),
];
const EVENTS: &[&str] = &[
    "jobs.progress",
    "jobs.permission",
    "jobs.assignment_updated",
    "jobs.schedule_progress",
];

pub(super) struct Request {
    pub method: JobMethod,
    pub params: Value,
}

pub(super) struct Call {
    pub connection: Arc<String>,
    pub client: String,
    pub request: Request,
    pub reply: oneshot::Sender<Result<Value>>,
}

fn failure(error: anyhow::Error) -> sdk::Error {
    let message = format!("{error:#}");
    let code = message
        .split_once(':')
        .map(|(code, _)| code)
        .filter(|code| !code.contains(' '))
        .unwrap_or("internal_error");
    let number = match code {
        "unknown_method" => -32601,
        "invalid_params" => -32602,
        _ => -32000,
    };
    sdk::Error::new(number, message.clone()).data(json!({"code":code}))
}

#[derive(Default)]
struct Enrollment {
    initialized: bool,
    client: Option<String>,
}

impl Enrollment {
    fn initialize(&mut self, params: Value) -> Result<Value> {
        ensure!(!self.initialized, "invalid_request: already initialized");
        let init: schema::InitializeRequest =
            serde_json::from_value(params).context("invalid_params: initialize")?;
        ensure!(
            init.protocol_version == sdk::schema::ProtocolVersion::V2,
            "invalid_params: ACP v2 required"
        );
        let mut meta = schema::Meta::new();
        meta.insert(
            "teammates/jobs".into(),
            json!({
                "version":1,
                "methods":COMMANDS.iter().map(|(name,_)|name).collect::<Vec<_>>(),
                "notifications":EVENTS,
            }),
        );
        self.initialized = true;
        Ok(serde_json::to_value(
            schema::InitializeResponse::new(
                sdk::schema::ProtocolVersion::V2,
                schema::Implementation::new("teammates-automation", env!("CARGO_PKG_VERSION")),
            )
            .capabilities(schema::AgentCapabilities::new().meta(meta)),
        )?)
    }

    async fn request(
        &mut self,
        message: UntypedMessage,
        connection: &Arc<String>,
        sender: &mpsc::Sender<Call>,
    ) -> Result<Value> {
        if message.method == "initialize" {
            return self.initialize(message.params);
        }
        ensure!(self.initialized, "invalid_request: initialize first");
        let name = message
            .method
            .strip_prefix("_teammates/")
            .context("unknown_method: expected jobs extension")?;
        let method = COMMANDS
            .iter()
            .find_map(|(key, method)| (*key == name).then_some(*method))
            .context("unknown_method: unsupported jobs command")?;
        let client = if method == JobMethod::Attach {
            ensure!(self.client.is_none(), "invalid_request: already attached");
            let id = string(&message.params, "client_instance_id")?;
            protocol::ClientId::parse(id, "client_instance_id")?;
            id.to_owned()
        } else {
            self.client
                .clone()
                .context("permission_denied: attach first")?
        };
        let (reply, response) = oneshot::channel();
        sender
            .send(Call {
                client: client.clone(),
                connection: connection.clone(),
                request: Request {
                    method,
                    params: message.params,
                },
                reply,
            })
            .await
            .map_err(|_| anyhow::anyhow!("automation disconnected"))?;
        let value = response.await??;
        self.client = Some(client);
        Ok(value)
    }
}

pub(super) async fn accept_connections(
    listener: UnixListener,
    uid: u32,
    sender: mpsc::Sender<Call>,
    events: broadcast::Sender<Value>,
) -> Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        if !stream
            .peer_cred()
            .is_ok_and(|credentials| credentials.uid() == uid)
        {
            continue;
        }
        let sender = sender.clone();
        let events = events.clone();
        tokio::spawn(async move {
            if let Err(error) = serve(stream, sender, events).await {
                eprintln!("automation connection closed: {error:#}");
            }
        });
    }
}

pub(super) async fn serve(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    sender: mpsc::Sender<Call>,
    events: broadcast::Sender<Value>,
) -> Result<()> {
    let (reader, writer) = tokio::io::split(stream);
    let (output, input) = acp::transport(reader, writer);
    let (queue, requests) = mpsc::channel(32);
    let endpoint = Agent.v2().name("teammates-automation").on_receive_dispatch(
        async move |message: Dispatch, _| match message {
            Dispatch::Request(request, responder) => queue
                .send((request, responder))
                .await
                .map_err(|_| sdk::Error::internal_error()),
            Dispatch::Notification(_) => Ok(()),
            Dispatch::Response(result, router) => router.route_with_result(result),
        },
        sdk::on_receive_dispatch!(),
    );
    let result = endpoint
        .connect_with(sdk::Lines::new(output, input), async move |client| {
            Ok(forward(client, sender, events, requests).await)
        })
        .await;
    match result {
        Ok(result) => result,
        Err(error) if sdk::is_incoming_transport_closed(&error) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

async fn forward(
    client: ConnectionTo<Client>,
    sender: mpsc::Sender<Call>,
    events: broadcast::Sender<Value>,
    mut requests: mpsc::Receiver<(UntypedMessage, Responder)>,
) -> Result<()> {
    let connection = Arc::new(uuid::Uuid::new_v4().to_string());
    let mut enrollment = Enrollment::default();
    let mut notifications = events.subscribe();
    loop {
        tokio::select! {
            _ = client.incoming_closed() => return Ok(()),
            Some((message, responder)) = requests.recv() => {
                let attached = enrollment.client.is_some();
                let result = enrollment.request(message, &connection, &sender).await;
                if !attached && enrollment.client.is_some() {
                    notifications = events.subscribe();
                }
                responder.respond_with_result(result.map_err(failure))?;
            }
            next = notifications.recv(), if enrollment.client.is_some() => {
                let event = next?;
                let method = string(&event, "method")?;
                client.send_notification(UntypedMessage::new(method, event["params"].clone())?)?;
            }
        }
    }
}
