use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use rig::completion::{CompletionResponse, FinishReason};
use rig::message::{Message, ToolCall};
use rig::tool::{ToolOutput, ToolResult};
use rig_agent::run::{
    AgentRunStep, InvalidToolCallAction, ModelTurn, ModelTurnOutcome, PendingToolCall,
    PreparedRequest, PromptError, RunSpec, prepare_request,
};
use rig_agent::{Agent, AgentRun, ModelHandle};
use serde_json::json;

use crate::{Call, tools::ToolBroker};

/// One task owns the run until completion or cancellation. Rig reissues a pending
/// step on another advance, so every effect must settle before the next advance.
pub(super) struct ModelExecutionLoop {
    spec: RunSpec,
    model: ModelHandle,
    run: AgentRun,
}

impl ModelExecutionLoop {
    pub(super) fn new(
        agent: &Agent,
        prompt: Message,
        history: Vec<Message>,
        turns: usize,
        preamble_suffix: String,
    ) -> Result<Self> {
        let mut spec = agent.run_spec();
        spec.max_turns = Some(turns);
        spec.max_invalid_tool_call_retries = 0;
        if !preamble_suffix.is_empty() {
            spec.preamble
                .get_or_insert_default()
                .push_str(&preamble_suffix);
        }
        let history = history.into_iter().map(Arc::new).collect();
        let run = AgentRun::from_spec(&spec, prompt, Some(history));
        let model = agent.handlers().bind(agent.model_key())?;
        Ok(Self { spec, model, run })
    }

    pub(super) async fn drive(mut self, broker: &mut ToolBroker) -> Result<String> {
        loop {
            match self.run.next_step() {
                Ok(AgentRunStep::CallModel {
                    prompt,
                    history,
                    turn,
                }) => {
                    self.call_model(broker, prompt, &history, turn).await?;
                }
                Ok(AgentRunStep::CallTools { calls }) => self.call_tools(broker, calls).await?,
                Ok(AgentRunStep::Done(response)) => return Ok(response.output()),
                Err(PromptError::MaxTurns { .. }) => bail!("budget_exceeded"),
                Err(error) => return Err(error).context("incomplete_response"),
            }
        }
    }

    async fn call_model(
        &mut self,
        broker: &ToolBroker,
        prompt: Arc<Message>,
        history: &[Arc<Message>],
        turn: usize,
    ) -> Result<()> {
        let PreparedRequest {
            mut request,
            policy,
            ..
        } = prepare_request(
            &self.spec,
            &self.model.capabilities(),
            prompt,
            history,
            broker.definitions(),
            self.run.output_tool_name(),
            None,
        )?;
        // The host also recognizes denial-only handlers. Hiding those names from
        // the provider must still allow a denial receipt beside an authorized call.
        request
            .tools
            .retain(|tool| broker.advertised(tool.name.as_str()));
        self.run.advertise_tools(turn, request.tools.clone());
        broker
            .model_event("model.requested", json!({"turn": turn}))
            .await?;
        self.run.set_previous_model(self.model.label());
        let response = self.model.call(request).await.context("provider_error")?;
        validate_response(broker, turn, &response).await?;

        match self
            .run
            .model_response(ModelTurn::from_policy(&response, policy))?
        {
            ModelTurnOutcome::Continue { .. } => Ok(()),
            ModelTurnOutcome::NeedsResolution(_) => self
                .run
                .resolve_invalid_tool_call(InvalidToolCallAction::fail())
                .map(|_| ())
                .context("invalid_tool_call"),
            ModelTurnOutcome::TurnRetried => bail!("invalid_tool_call"),
        }
    }

    async fn call_tools(
        &mut self,
        broker: &mut ToolBroker,
        pending: Vec<PendingToolCall>,
    ) -> Result<()> {
        let mut slots = Vec::with_capacity(pending.len());
        let mut calls = Vec::with_capacity(pending.len());
        for item in pending {
            let PendingToolCall::Execute(slot) = item else {
                bail!("invalid_tool_call");
            };
            calls.push(provider_call(slot.tool_call())?);
            slots.push(slot);
        }
        // Each broker reply channel belongs to one issued call. The broker returns
        // them in emission order. Rig accepts partial answers, so check first.
        let replies = broker.invoke(calls, self.run.turn()).await?;
        ensure!(replies.len() == slots.len(), "invalid_tool_results");
        let answers = slots.into_iter().zip(replies).map(|(slot, reply)| {
            slot.answer(ToolResult::success(ToolOutput::text(reply.to_string())))
        });
        self.run.answer_all(answers)?;
        Ok(())
    }
}

fn provider_call(call: &ToolCall) -> Result<Call> {
    // A Rig-minted fallback ID cannot identify an invocation across replays.
    let id = call.id.provider().context("missing_call_id")?.as_str();
    ensure!(
        call.function.invalid_arguments.is_none(),
        "invalid_tool_call"
    );
    Ok(Call {
        call_id: id.to_owned(),
        name: call.function.name.as_str().to_owned(),
        arguments: call.function.arguments_value(),
    })
}

async fn validate_response(
    broker: &ToolBroker,
    turn: usize,
    response: &CompletionResponse,
) -> Result<()> {
    ensure!(
        response.error.is_none()
            && response.aborted.is_none()
            && response.unfinished_calls().next().is_none(),
        "incomplete_response"
    );
    let calls = response
        .tool_calls()
        .map(provider_call)
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        calls.is_empty() || Call::valid_batch(&calls),
        "invalid_tool_call"
    );
    let text = response.text();
    let event = json!({
        "turn": turn, "text": text, "calls": calls,
        "usage": response.usage, "finish_reason": response.finish_reason()
    });
    ensure!(
        event.to_string().len() <= protocol::MAX_BUFFER_BYTES,
        "response_too_large"
    );
    // The durable response must precede any tool effect, including a denial.
    broker.model_event("model.responded", event).await?;
    match response.finish_reason() {
        Some(FinishReason::Stop) if calls.is_empty() && !text.trim().is_empty() => Ok(()),
        Some(FinishReason::ToolCalls) if !calls.is_empty() => Ok(()),
        _ => bail!("incomplete_response"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentEvent, Task};
    use protocol::{Actor, DocumentId, Grants, RunId};
    use rig::message::{AssistantContent, ToolName, ToolResultContent};
    use rig::tool::DynamicTool;
    use rig_agent::AgentBuilder;
    use rig_agent::test_utils::{MockCompletionModel, MockTurn};
    use serde_json::Value;
    use std::time::Duration;
    use tokio::sync::{mpsc, oneshot};
    use tokio::task::JoinHandle;
    use tokio::time::timeout;

    const LIMIT: Duration = Duration::from_secs(5);

    fn answer() -> MockTurn {
        MockTurn::text("done").with_finish_reason(FinishReason::Stop)
    }

    fn read(id: &str) -> MockTurn {
        MockTurn::tool_call(id, "read_file", json!({})).with_finish_reason(FinishReason::ToolCalls)
    }

    fn batch(second_id: &str) -> Result<MockTurn> {
        Ok(MockTurn::from_contents([
            AssistantContent::tool_call("a", ToolName::new("read_file")?, json!({})),
            AssistantContent::tool_call(second_id, ToolName::new("memory_for_file")?, json!({})),
        ])
        .with_finish_reason(FinishReason::ToolCalls))
    }

    fn history() -> Vec<Message> {
        vec![Message::user("previous"), Message::assistant("committed")]
    }

    struct Scenario {
        model: MockCompletionModel,
        events: mpsc::Receiver<AgentEvent>,
        running: JoinHandle<Result<String>>,
    }

    impl Scenario {
        fn start(script: Vec<MockTurn>, turns: usize, tools: usize) -> Result<Self> {
            let model = MockCompletionModel::from_turns(script);
            let agent = AgentBuilder::new(model.clone())
                .preamble("instructions")
                .max_tokens(8192)
                .build();
            let task = Task {
                run_id: RunId::random(),
                file_id: DocumentId::random(),
                turns,
                tools,
                peers: Vec::new(),
                subagents: Vec::new(),
            };
            let actor = Actor::agent("test", "reader", None).with_grants(Grants {
                allow_read_file: true,
                ..Grants::default()
            });
            let (sender, events) = mpsc::channel(8);
            let mut broker = ToolBroker::task(&task, &actor, sender)?;
            let execution = ModelExecutionLoop::new(
                &agent,
                Message::user("question"),
                history(),
                turns,
                "\ncontext".into(),
            )?;
            assert_eq!(agent.run_spec().preamble.as_deref(), Some("instructions"));
            let running = tokio::spawn(async move { execution.drive(&mut broker).await });
            Ok(Self {
                model,
                events,
                running,
            })
        }

        async fn next(&mut self) -> Result<AgentEvent> {
            timeout(LIMIT, self.events.recv())
                .await?
                .context("missing event")
        }

        async fn audit(&mut self, expected: &str, turn: usize) -> Result<Value> {
            let AgentEvent::Durable {
                kind,
                payload,
                acknowledgement,
            } = self.next().await?
            else {
                bail!("expected {expected}");
            };
            assert_eq!(kind, expected);
            assert_eq!(payload["turn"], turn);
            assert_eq!(
                self.model.request_count(),
                if expected == "model.requested" {
                    turn - 1
                } else {
                    turn
                }
            );
            assert!(self.events.is_empty());
            assert!(acknowledgement.send(Ok("recorded".into())).is_ok());
            Ok(payload)
        }

        async fn model_step(&mut self, turn: usize) -> Result<Value> {
            self.audit("model.requested", turn).await?;
            self.audit("model.responded", turn).await
        }

        async fn invocation(
            &mut self,
            id: &str,
            expected_turn: usize,
        ) -> Result<oneshot::Sender<Result<Value>>> {
            let AgentEvent::Invoke { call, turn, reply } = self.next().await? else {
                bail!("expected tool call {id}");
            };
            assert_eq!(turn, expected_turn);
            assert_eq!(call.call_id, id);
            Ok(reply)
        }

        async fn finish(mut self) -> Result<String> {
            let result = timeout(LIMIT, &mut self.running).await??;
            assert!(self.events.is_empty());
            result
        }
    }

    #[tokio::test]
    async fn plain_and_multiround_histories_match_rigs_automatic_runner() -> Result<()> {
        for script in [vec![answer()], vec![read("a"), read("b"), answer()]] {
            let turns = script.len();
            let reference = MockCompletionModel::from_turns(script.clone());
            let tool = DynamicTool::new(ToolName::new("read_file")?, "Read", json!({}), |_| {
                Box::pin(async { Ok(ToolOutput::text(json!({"text":"file"}).to_string())) })
            });
            let expected = AgentBuilder::new(reference.clone())
                .preamble("instructions\ncontext")
                .max_tokens(8192)
                .dynamic_tool(tool)
                .build()
                .prompt("question")
                .history(history())
                .max_turns(turns)
                .run()
                .await?;
            let mut scenario = Scenario::start(script, turns, 2)?;
            let model = scenario.model.clone();
            for turn in 1..turns {
                let event = scenario.model_step(turn).await?;
                let id = if turn == 1 { "a" } else { "b" };
                assert_eq!(
                    event["calls"],
                    json!([{"call_id":id,"name":"read_file","arguments":{}}])
                );
                let reply = scenario.invocation(id, turn).await?;
                assert!(reply.send(Ok(json!({"text":"file"}))).is_ok());
            }
            let last = scenario.model_step(turns).await?;
            assert_eq!(last["text"], "done");
            assert_eq!(scenario.finish().await?, expected.output());
            assert_eq!(model.request_count(), expected.requests());
            for (actual, expected) in model.requests().iter().zip(reference.requests()) {
                assert_eq!(actual.chat_history, expected.chat_history);
                assert_eq!(actual.max_tokens, Some(8192));
                assert_eq!(actual.tools.len(), 1);
                assert_eq!(
                    actual.tools.first().map(|tool| tool.name.as_str()),
                    Some("read_file")
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn mixed_permissions_keep_call_order_when_denial_arrives_first() -> Result<()> {
        let mut scenario = Scenario::start(vec![batch("b")?, answer()], 2, 2)?;
        scenario.model_step(1).await?;
        let read = scenario.invocation("a", 1).await?;
        let memory = scenario.invocation("b", 1).await?;
        let denied = json!({"error":"permission_denied"});
        let allowed = json!({"text":"file"});
        assert!(memory.send(Ok(denied.clone())).is_ok());
        assert_eq!(scenario.model.request_count(), 1);
        assert!(read.send(Ok(allowed.clone())).is_ok());
        scenario.model_step(2).await?;
        let requests = scenario.model.requests();
        let last = requests.last().context("no follow-up")?;
        assert_eq!(last.tools.len(), 1);
        assert_eq!(
            last.tools.first().map(|tool| tool.name.as_str()),
            Some("read_file")
        );
        let Some(Message::User { content }) = last.chat_history.last().map(Arc::as_ref) else {
            bail!("missing results");
        };
        assert_eq!(content.len(), 2);
        for (item, (id, output)) in content.iter().zip([("a", allowed), ("b", denied)]) {
            let result = item.as_tool_result().context("missing result")?;
            assert_eq!(result.call.to_string(), id);
            assert_eq!(
                result.content,
                [ToolResultContent::text(output.to_string())]
            );
        }
        assert_eq!(scenario.finish().await?, "done");
        Ok(())
    }

    #[tokio::test]
    async fn incomplete_unknown_or_over_budget_batches_cannot_advance() -> Result<()> {
        for (first, tools, error) in [
            (batch("b")?, 1, "budget_exceeded"),
            (
                MockTurn::tool_call("x", "unknown", json!({}))
                    .with_finish_reason(FinishReason::ToolCalls),
                2,
                "invalid_tool_call",
            ),
            (
                MockTurn::text("  ").with_finish_reason(FinishReason::Stop),
                2,
                "incomplete_response",
            ),
            (
                MockTurn::text("cut").with_finish_reason(FinishReason::Length),
                2,
                "incomplete_response",
            ),
            (MockTurn::text("missing reason"), 2, "incomplete_response"),
        ] {
            let mut scenario = Scenario::start(vec![first, answer()], 2, tools)?;
            scenario.model_step(1).await?;
            let model = scenario.model.clone();
            assert_eq!(
                scenario.finish().await.expect_err("must fail").to_string(),
                error
            );
            assert_eq!(model.request_count(), 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn malformed_envelopes_fail_before_response_audit_or_dispatch() -> Result<()> {
        for (first, error) in [
            // Rig replaces the second occurrence of a duplicate with a local ID.
            (batch("a")?, "missing_call_id"),
            (read(""), "missing_call_id"),
            (read(&"x".repeat(257)), "invalid_tool_call"),
            (
                MockTurn::tool_call("x", "read_file", json!([1]))
                    .with_finish_reason(FinishReason::ToolCalls),
                "invalid_tool_call",
            ),
            (
                MockTurn::text("x".repeat(1024 * 1024)).with_finish_reason(FinishReason::Stop),
                "response_too_large",
            ),
            (MockTurn::error("failure"), "provider_error"),
        ] {
            let mut scenario = Scenario::start(vec![first, answer()], 2, 2)?;
            scenario.audit("model.requested", 1).await?;
            assert_eq!(
                scenario.finish().await.expect_err("must fail").to_string(),
                error
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn model_budget_stops_before_another_dispatch() -> Result<()> {
        let mut scenario = Scenario::start(vec![read("a"), answer()], 1, 2)?;
        scenario.model_step(1).await?;
        let reply = scenario.invocation("a", 1).await?;
        assert!(reply.send(Ok(json!({}))).is_ok());
        let model = scenario.model.clone();
        assert_eq!(
            scenario.finish().await.expect_err("budget").to_string(),
            "budget_exceeded"
        );
        assert_eq!(model.request_count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn missing_receipt_and_cancellation_discard_pending_work() -> Result<()> {
        let mut scenario = Scenario::start(vec![batch("b")?, answer()], 2, 2)?;
        scenario.model_step(1).await?;
        let first = scenario.invocation("a", 1).await?;
        let second = scenario.invocation("b", 1).await?;
        assert!(first.send(Ok(json!({}))).is_ok());
        drop(second);
        let model = scenario.model.clone();
        assert!(scenario.finish().await.is_err());
        assert_eq!(model.request_count(), 1);

        let mut scenario = Scenario::start(vec![read("a"), answer()], 2, 1)?;
        scenario.model_step(1).await?;
        let pending = scenario.invocation("a", 1).await?;
        scenario.running.abort();
        assert!(
            scenario
                .running
                .await
                .expect_err("cancelled")
                .is_cancelled()
        );
        assert!(pending.send(Ok(json!({}))).is_err());
        assert_eq!(scenario.model.request_count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn rejected_audit_stops_the_dependent_effect() -> Result<()> {
        for before_request in [true, false] {
            let mut scenario = Scenario::start(vec![read("a"), answer()], 2, 1)?;
            if !before_request {
                scenario.audit("model.requested", 1).await?;
            }
            let AgentEvent::Durable {
                acknowledgement, ..
            } = scenario.next().await?
            else {
                bail!("expected model event");
            };
            assert!(
                acknowledgement
                    .send(Err(anyhow::anyhow!("storage error")))
                    .is_ok()
            );
            let model = scenario.model.clone();
            assert!(scenario.finish().await.is_err());
            assert_eq!(model.request_count(), usize::from(!before_request));
        }
        Ok(())
    }
}
