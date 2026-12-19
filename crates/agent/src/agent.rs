//! Native Rig sessions and snapshot-scoped automation over ACP v2.
mod agent_thread;
mod command;
mod conversation;
mod model_execution_loop;
mod native_agent;
mod prompt;
mod registry;
mod stdio;
mod task;
mod tools;

use agent_thread::AgentThread;
use native_agent::NativeAgent;
use prompt::PromptPlan;
use registry::Backend;
pub use stdio::{SESSION_SCHEMA, serve_stdio};
pub use task::{Call, Task};

use std::path::PathBuf;

use agent_client_protocol::v2::schema;
use anyhow::{Context, Result, bail, ensure};
use protocol::{Actor, MAX_FRAME_BYTES, Permission, Snapshot, ToolPermissionMode};
pub use registry::{Profile, Registry};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

#[derive(Debug)]
pub struct AgentInput {
    pub task: Task,
    pub actor: Actor,
    pub snapshot: Snapshot,
    pub prompt: String,
    pub agent_id: String,
    /// Immutable annotation and symbol projections at one retained frontier.
    pub workspace_context: Value,
}

#[derive(Debug)]
pub struct AgentOutput {
    pub answer: String,

    /// The prompt and final reply appended to the session history.
    pub messages: Value,
}

#[derive(Debug)]
pub enum AgentEvent {
    Invoke {
        call: Call,
        turn: usize,
        reply: oneshot::Sender<Result<Value>>,
    },
    Confirm {
        permission: Permission,
        target: String,
        detail: String,
        reply: oneshot::Sender<bool>,
    },
    Durable {
        kind: String,
        payload: Value,
        acknowledgement: oneshot::Sender<Result<String>>,
    },
}

/// Wait for a durable receipt before returning tool output to the agent.
async fn record(events: &mpsc::Sender<AgentEvent>, kind: &str, payload: Value) -> Result<String> {
    let (acknowledgement, receiver) = oneshot::channel();
    events
        .send(AgentEvent::Durable {
            kind: kind.into(),
            payload,
            acknowledgement,
        })
        .await
        .context("agent event receiver closed")?;
    receiver
        .await
        .context("durable event acknowledgement lost")?
}

async fn authorize(
    actor: &Actor,
    events: &mpsc::Sender<AgentEvent>,
    permission: Permission,
    target: &str,
    detail: &str,
) -> Result<()> {
    match actor.decision(permission, target) {
        ToolPermissionMode::Allow => return Ok(()),
        ToolPermissionMode::Deny => bail!("permission_denied: tool blocked by policy"),
        ToolPermissionMode::Confirm => {}
    }
    let (reply, receive) = oneshot::channel();
    events
        .send(AgentEvent::Confirm {
            permission,
            target: target.to_owned(),
            detail: detail.to_owned(),
            reply,
        })
        .await
        .context("owner disconnected")?;
    ensure!(
        receive.await.unwrap_or(false),
        "permission_denied: tool was not approved"
    );
    Ok(())
}

const READ_FILE: &str = "_teammates/read_text_file";
const PROPOSE_EDIT: &str = "_teammates/propose_edit";
const CONTEXT: &str = "_teammates/context";
const MODEL_EVENT: &str = "_teammates/model_event";
const TASK_TOOLS: &str = "_teammates/tools";

fn callback_permission(method: &str) -> Option<Permission> {
    match method {
        READ_FILE => Some(Permission::ReadFile),
        PROPOSE_EDIT => Some(Permission::ProposeEdit),
        CONTEXT => Some(Permission::ReadContext),
        _ => None,
    }
}

fn supports(actor: &Actor, method: &str) -> bool {
    callback_permission(method).is_some_and(|permission| actor.grants.enabled(permission))
}

enum Session {
    Native(Box<NativeAgent>),
    Stdio(Box<command::Connection>),
}

pub async fn run(
    root: PathBuf,
    profile: Profile,
    mut cancelled: oneshot::Receiver<()>,
    input: AgentInput,
    events: mpsc::Sender<AgentEvent>,
) -> Result<AgentOutput> {
    let actor = &input.actor;
    let mut expected = profile.grants();
    expected.scope_to_path(input.snapshot.path.as_str());
    ensure!(
        matches!(actor.kind, protocol::ActorKind::Agent { .. }) && actor.grants == expected,
        "permission_denied: actor does not match the configured agent"
    );
    if !input.workspace_context.is_null() && supports(actor, CONTEXT) {
        tokio::select! {
            _ = &mut cancelled => bail!("cancelled"),
            result = authorize(
                actor,
                &events,
                Permission::ReadContext,
                input.snapshot.path.as_str(),
                "Include pinned workspace context in the prompt",
            ) => result?,
        }
    }

    let plan = PromptPlan::task(&root, &input);
    let (session_id, mut session) = match profile.backend {
        Backend::Native(config) => (
            schema::SessionId::new(protocol::RigSessionId::random().to_string()),
            Session::Native(Box::new(NativeAgent::new(config))),
        ),
        Backend::Stdio(config) => {
            let (id, connection) = tokio::select! {
                _ = &mut cancelled => bail!("cancelled"),
                result = command::Connection::open(root, &config, &input, &events) => result?,
            };
            (id, Session::Stdio(Box::new(connection)))
        }
    };
    let prompt = plan.request(session_id, &input.task, actor)?;
    let prepared = json!({"agent_id":input.agent_id,"request":prompt});
    ensure!(
        serde_json::to_vec(&prepared)?.len() <= MAX_FRAME_BYTES,
        "ACP request exceeds frame limit"
    );
    record(&events, "acp.request_prepared", prepared).await?;

    // Dropping the native future also drops its in-flight model or tool wait.
    // A subprocess must receive explicit cancellation before we close its pipes.
    let result = tokio::select! {
        biased;
        _ = &mut cancelled => {
            if let Session::Stdio(connection) = &mut session {
                connection.cancel().await?;
            }
            bail!("cancelled");
        }
        result = async {
            match &mut session {
                Session::Stdio(connection) => connection.prompt(prompt).await,
                Session::Native(agent) => {
                    let broker = tools::ToolBroker::task(&input.task, actor, events.clone())?;
                    agent.submit(prompt.session_id, plan, broker, &events).await
                }
            }
        } => result,
    };
    record(
        &events,
        "acp.request_outcome",
        json!({"success":result.is_ok()}),
    )
    .await?;
    let answer = result?;
    let messages = json!([
        {"role": "user", "content": input.prompt},
        {"role": "assistant", "agent_id": input.agent_id, "content": answer}
    ]);
    Ok(AgentOutput { answer, messages })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn durable_acknowledgement_preserves_the_error_source() -> Result<()> {
        let (events, mut receiver) = mpsc::channel(1);
        let worker = tokio::spawn(async move { record(&events, "tool.result", json!({})).await });
        let Some(AgentEvent::Durable {
            acknowledgement, ..
        }) = receiver.recv().await
        else {
            bail!("expected a durable event");
        };
        let cause = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let error = anyhow::Error::new(cause).context("cannot persist receipt");
        ensure!(
            acknowledgement.send(Err(error)).is_ok(),
            "worker disconnected"
        );

        let error = worker.await?.err().context("expected a storage error")?;
        assert_eq!(error.to_string(), "cannot persist receipt");
        let source = error
            .downcast_ref::<std::io::Error>()
            .context("lost I/O source")?;
        assert_eq!(source.kind(), std::io::ErrorKind::PermissionDenied);
        Ok(())
    }
}
