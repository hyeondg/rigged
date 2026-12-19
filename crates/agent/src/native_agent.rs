use rig::message::Message;
use rig::providers::openai::OpenAIConfig;
use rig_agent::{Agent, AgentBuilder};
use tokio::sync::OnceCell;

use crate::model_execution_loop::ModelExecutionLoop;
use crate::registry::NativeConfig;
use crate::tools::ToolBroker;
use crate::{AgentEvent, AgentThread, PromptPlan};
use agent_client_protocol::v2::schema::{
    self, PromptResponse, SessionUpdate, StateUpdate, StopReason,
};
use anyhow::{Context, Result};
use tokio::sync::mpsc;

/// Only immutable provider configuration is shared across conversations.
/// Credentials are first needed on a live turn. Replay never opens a provider.
pub(super) struct NativeAgent {
    config: NativeConfig,
    agent: OnceCell<Agent>,
}

impl NativeAgent {
    pub(super) fn new(config: NativeConfig) -> Self {
        Self {
            config,
            agent: OnceCell::new(),
        }
    }

    fn build(&self) -> Result<Agent> {
        let key = self.config.credential().context("missing Rig credential")?;
        // Redirects can forward private prompts even after stripping the key.
        // Reissuing an uncertain request also bypasses the run's call budget.
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .context("transport_error")?;
        let model = OpenAIConfig::new(key)
            .with_base_url(self.config.base_url.clone())
            .connect(rig_reqwest::ReqwestClient::from(http))
            .chat(self.config.model.clone());
        Ok(AgentBuilder::new(model)
            .preamble(self.config.instructions.clone())
            .max_tokens(8192)
            .build())
    }

    pub(super) async fn generate(
        &self,
        plan: PromptPlan,
        history: Vec<Message>,
        mut broker: ToolBroker,
    ) -> Result<String> {
        let agent = self
            .agent
            .get_or_try_init(|| async { self.build() })
            .await?;
        let mut suffix = String::new();
        broker.extend_preamble(&mut suffix);
        let turns = plan.turns;
        let execution = ModelExecutionLoop::new(agent, plan.message()?, history, turns, suffix)?;
        execution.drive(&mut broker).await
    }

    /// Automation opens a fresh, single-submission session. Its durable insertion
    /// receipt belongs to the job log, so there is no second conversation database.
    pub(super) async fn submit(
        &self,
        session: schema::SessionId,
        plan: PromptPlan,
        broker: ToolBroker,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Result<String> {
        let mut thread = AgentThread::default();
        let receipt = PromptResponse::new(protocol::MessageId::random().to_string());
        thread.accept(&session, receipt, events).await?;
        thread.update(SessionUpdate::StateUpdate(StateUpdate::Running(
            schema::RunningStateUpdate::new(),
        )))?;
        let answer = self.generate(plan, Vec::new(), broker).await?;
        thread.update(SessionUpdate::AgentMessage(
            schema::AgentMessage::new(protocol::MessageId::random().to_string())
                .content(vec![answer.into()]),
        ))?;
        thread.update(SessionUpdate::StateUpdate(StateUpdate::Idle(
            schema::IdleStateUpdate::new().stop_reason(StopReason::EndTurn),
        )))?;
        thread.finish()
    }
}
