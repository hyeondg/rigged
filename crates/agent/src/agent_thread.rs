use crate::{AgentEvent, record};
use agent_client_protocol::schema::MaybeUndefined;
use agent_client_protocol::v2::schema::{
    self, ContentBlock, PromptResponse, SessionUpdate, StateUpdate, StopReason,
};
use anyhow::{Context, Result, bail, ensure};
use protocol::MAX_BUFFER_BYTES;
use serde_json::json;
use std::collections::HashMap;
use tokio::sync::mpsc;

#[derive(Default)]
pub(super) struct AgentThread {
    receipt: Option<schema::MessageId>,
    running: bool,
    idle: Option<schema::IdleStateUpdate>,
    order: Vec<schema::MessageId>,
    messages: HashMap<schema::MessageId, String>,
    bytes: usize,
}

impl AgentThread {
    pub(super) async fn accept(
        &mut self,
        session: &schema::SessionId,
        receipt: PromptResponse,
        events: &mpsc::Sender<AgentEvent>,
    ) -> Result<()> {
        ensure!(self.receipt.is_none(), "duplicate prompt receipt");
        record(
            events,
            "acp.prompt_accepted",
            json!({"session_id": session,"message_id": receipt.message_id}),
        )
        .await?;
        self.receipt = Some(receipt.message_id);
        Ok(())
    }

    // An endpoint may publish the last update before its insertion receipt.
    // The idle state at session creation never completes a submission.
    pub(super) fn complete(&self) -> bool {
        self.receipt.is_some() && self.idle.is_some()
    }

    pub(super) fn finish(self) -> Result<String> {
        ensure!(self.receipt.is_some(), "missing prompt receipt");
        let idle = self.idle.as_ref().context("missing ACP completion")?;
        match &idle.stop_reason {
            Some(StopReason::EndTurn) | None => Ok(self.answer()),
            Some(StopReason::Error(failure)) => {
                let message = failure
                    .error
                    .as_ref()
                    .map_or("agent error", |error| error.message.as_str());
                bail!("ACP session/prompt failed: {message}")
            }
            Some(reason) => bail!("agent stopped: {reason:?}"),
        }
    }

    pub(super) fn update(&mut self, update: SessionUpdate) -> Result<()> {
        match update {
            SessionUpdate::StateUpdate(
                StateUpdate::Running(_) | StateUpdate::RequiresAction(_),
            ) => self.running = true,
            SessionUpdate::StateUpdate(StateUpdate::Idle(idle)) if self.running => {
                self.idle = Some(idle)
            }
            SessionUpdate::AgentMessageChunk(chunk) => {
                let text = self.message(chunk.message_id)?;
                if let ContentBlock::Text(content) = chunk.content {
                    text.push_str(&content.text);
                    self.bytes += content.text.len();
                }
            }
            SessionUpdate::AgentMessage(message) => {
                let text = self.message(message.message_id)?;
                let before = text.len();
                match message.content {
                    MaybeUndefined::Undefined => (),
                    MaybeUndefined::Null => text.clear(),
                    MaybeUndefined::Value(blocks) => {
                        text.clear();
                        for block in blocks {
                            if let ContentBlock::Text(content) = block {
                                text.push_str(&content.text);
                            }
                        }
                    }
                }
                let after = text.len();
                self.bytes = self.bytes - before + after;
            }
            _ => (),
        }
        ensure!(self.bytes <= MAX_BUFFER_BYTES, "ACP answer exceeds limit");
        Ok(())
    }

    fn message(&mut self, id: schema::MessageId) -> Result<&mut String> {
        if !self.messages.contains_key(&id) {
            ensure!(
                self.order.len() < 4096 && id.0.len() <= 1024,
                "ACP message limit exceeded"
            );
            self.order.push(id.clone());
        }
        Ok(self.messages.entry(id).or_default())
    }

    fn answer(self) -> String {
        self.order
            .iter()
            .filter_map(|id| self.messages.get(id))
            .map(String::as_str)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaved_v2_updates_replace_only_the_named_message() -> Result<()> {
        let mut output = AgentThread::default();
        output.update(SessionUpdate::StateUpdate(StateUpdate::Idle(
            schema::IdleStateUpdate::new(),
        )))?;
        ensure!(output.idle.is_none());
        output.update(SessionUpdate::StateUpdate(StateUpdate::Running(
            schema::RunningStateUpdate::new(),
        )))?;
        output.update(SessionUpdate::AgentMessageChunk(schema::ContentChunk::new(
            "old".into(),
            "a",
        )))?;
        output.update(SessionUpdate::AgentMessageChunk(schema::ContentChunk::new(
            " second".into(),
            "b",
        )))?;
        output.update(SessionUpdate::AgentMessage(
            schema::AgentMessage::new("a").content(vec!["first".into()]),
        ))?;
        output.update(SessionUpdate::AgentMessage(schema::AgentMessage::new("b")))?;
        output.update(SessionUpdate::AgentMessageChunk(schema::ContentChunk::new(
            "discard".into(),
            "c",
        )))?;
        output.update(serde_json::from_value(
            json!({"sessionUpdate":"agent_message","messageId":"c","content":null}),
        )?)?;
        ensure!(output.bytes == "first second".len());
        assert_eq!(output.answer(), "first second");
        Ok(())
    }

    #[tokio::test]
    async fn receipt_and_post_activity_idle_are_both_required_in_either_order() -> Result<()> {
        for receipt_first in [true, false] {
            let mut thread = AgentThread::default();
            let (events, mut receiver) = mpsc::channel(1);
            let session = schema::SessionId::new("test");
            let idle = || {
                SessionUpdate::StateUpdate(StateUpdate::Idle(
                    schema::IdleStateUpdate::new().stop_reason(StopReason::EndTurn),
                ))
            };
            thread.update(idle())?;
            assert!(!thread.complete());
            let acknowledge = async {
                let Some(AgentEvent::Durable {
                    kind,
                    acknowledgement,
                    ..
                }) = receiver.recv().await
                else {
                    bail!("missing acceptance");
                };
                assert_eq!(kind, "acp.prompt_accepted");
                ensure!(acknowledgement.send(Ok("committed".into())).is_ok());
                Ok::<_, anyhow::Error>(())
            };
            let activity = |thread: &mut AgentThread| -> Result<()> {
                thread.update(SessionUpdate::StateUpdate(StateUpdate::Running(
                    schema::RunningStateUpdate::new(),
                )))?;
                thread.update(idle())
            };
            if !receipt_first {
                activity(&mut thread)?;
                assert!(!thread.complete());
            }
            tokio::try_join!(
                thread.accept(&session, PromptResponse::new("inserted"), &events),
                acknowledge
            )?;
            if receipt_first {
                assert!(!thread.complete());
                activity(&mut thread)?;
            }
            assert!(thread.complete());
            assert_eq!(thread.finish()?, "");
        }
        Ok(())
    }
}
