//! One native conversation owns its FIFO queue and at most one model turn.
//! SQLite is the sole durable transcript. Replaying it never schedules work.
use std::collections::VecDeque;

use agent_client_protocol::{self as sdk, schema::MaybeUndefined, v2::Responder};
use anyhow::{Result, bail};
use futures_util::future::{AbortHandle, AbortRegistration};
use protocol::{MessageId, RigSessionId};
use rig::message::Message;
use rusqlite::{Connection, OptionalExtension, params};
use sdk::v2::schema::{
    self, ContentBlock, IdempotencyKey, PromptRequest, PromptResponse, SessionUpdate,
};
use serde_json::Value;

use crate::prompt::PromptPlan;

const MAX_QUEUED: usize = 64;
const MAX_WAITERS: usize = 64;

/// A standalone submission contains user text and optional delegated source
/// metadata. No task, instructions, policy or limits can enter through ACP.
pub(super) struct Submission {
    key: Option<IdempotencyKey>,
    blocks: Vec<ContentBlock>,
    source: Value,
}

impl Submission {
    pub fn from_request(request: PromptRequest) -> Option<Self> {
        if request
            .prompt
            .iter()
            .any(|block| !matches!(block, ContentBlock::Text(_)))
            || text(&request.prompt).trim().is_empty()
        {
            return None;
        }
        let source = request
            .meta
            .and_then(|mut meta| meta.remove("teammates"))
            .and_then(|mut data| data.get_mut("source").map(Value::take))
            .unwrap_or_default();
        Some(Self {
            key: request.idempotency_key,
            blocks: request.prompt,
            source,
        })
    }
}

struct Pending {
    submission: Submission,
    replies: Vec<Responder>,
}

/// The endpoint polls the future. This conversation controls its lifetime,
/// including any pending provider requests, permissions and tool callbacks.
struct RunningTurn {
    message: MessageId,
    handle: AbortHandle,
}

impl Drop for RunningTurn {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

pub(super) struct AcceptedPrompt {
    pub message: MessageId,
    pub update: SessionUpdate,
    pub plan: PromptPlan,
    pub history: Vec<Message>,
    pub source: Value,
    pub registration: AbortRegistration,
}

pub(super) struct NativeConversation {
    id: RigSessionId,
    held: VecDeque<Pending>,
    active: Option<RunningTurn>,
}

impl NativeConversation {
    pub fn new(id: RigSessionId) -> Self {
        Self {
            id,
            held: VecDeque::new(),
            active: None,
        }
    }

    pub fn is_running(&self) -> bool {
        self.active.is_some()
    }

    pub fn messages(&self, database: &Connection) -> Result<Vec<SessionUpdate>> {
        let mut query =
            database.prepare("SELECT body FROM rig_messages WHERE session=? ORDER BY rowid")?;
        query
            .query_map([self.id.to_string()], |row| row.get::<_, String>(0))?
            .map(|row| Ok(serde_json::from_str(&row?)?))
            .collect()
    }

    fn append(
        &self,
        database: &Connection,
        message: MessageId,
        key: Option<&IdempotencyKey>,
        update: &SessionUpdate,
    ) -> Result<()> {
        database.execute(
            "INSERT INTO rig_messages(id,session,submission,body) VALUES(?,?,?,?)",
            params![
                message.to_string(),
                self.id.to_string(),
                key.map(IdempotencyKey::as_str),
                serde_json::to_string(update)?
            ],
        )?;
        Ok(())
    }

    fn receipt(&self, database: &Connection, key: &IdempotencyKey) -> Result<Option<String>> {
        Ok(database
            .query_row(
                "SELECT id FROM rig_messages WHERE session=? AND submission=?",
                params![self.id.to_string(), key.as_str()],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// An accepted key always returns its original receipt. Retries of a
    /// queued key share its FIFO position, even when the queue is full.
    pub fn enqueue(
        &mut self,
        database: &Connection,
        submission: Submission,
        responder: Responder,
    ) -> Result<()> {
        if let Some(key) = &submission.key {
            if let Some(message) = self.receipt(database, key)? {
                return Ok(responder.respond(serde_json::to_value(PromptResponse::new(message))?)?);
            }
            if let Some(held) = self
                .held
                .iter_mut()
                .find(|held| held.submission.key == submission.key)
            {
                if held.replies.len() >= MAX_WAITERS {
                    return Ok(responder.respond_with_error(sdk::Error::new(
                        -32000,
                        "Too many pending retries",
                    ))?);
                }
                held.replies.push(responder);
                return Ok(());
            }
        }
        if self.held.len() >= MAX_QUEUED {
            return Ok(responder.respond_with_error(sdk::Error::new(-32000, "Session queue full"))?);
        }
        self.held.push_back(Pending {
            submission,
            replies: vec![responder],
        });
        Ok(())
    }

    /// Only the queue head may be inserted. Read prior history first, then
    /// persist the message and key together before sending any receipt.
    pub fn start_next(&mut self, database: &Connection) -> Result<Option<AcceptedPrompt>> {
        if self.is_running() {
            return Ok(None);
        }
        let Some(Pending {
            submission,
            replies,
        }) = self.held.pop_front()
        else {
            return Ok(None);
        };
        let mut history = Vec::new();
        for update in self.messages(database)? {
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

        let plan = PromptPlan::standalone(text(&submission.blocks));
        let message = MessageId::random();
        let update = SessionUpdate::UserMessage(
            schema::UserMessage::new(message.to_string()).content(submission.blocks),
        );
        self.append(database, message, submission.key.as_ref(), &update)?;
        let response = serde_json::to_value(PromptResponse::new(message.to_string()))?;
        for reply in replies {
            reply.respond(response.clone())?;
        }
        let (handle, registration) = AbortHandle::new_pair();
        self.active = Some(RunningTurn { message, handle });
        Ok(Some(AcceptedPrompt {
            message,
            update,
            plan,
            history,
            source: submission.source,
            registration,
        }))
    }

    /// A cancelled turn can never complete a subsequent prompt.
    pub fn finish(&mut self, message: MessageId) -> bool {
        self.active
            .take_if(|turn| turn.message == message)
            .is_some()
    }

    pub fn record_answer(&self, database: &Connection, answer: String) -> Result<SessionUpdate> {
        let message = MessageId::random();
        let update = SessionUpdate::AgentMessage(
            schema::AgentMessage::new(message.to_string()).content(vec![answer.into()]),
        );
        self.append(database, message, None, &update)?;
        Ok(update)
    }

    /// Request cancellation only withdraws one waiter before insertion.
    pub fn withdraw(&mut self, id: &schema::RequestId) -> Result<bool> {
        for held in &mut self.held {
            if let Some(index) = held.replies.iter().position(|reply| reply.id() == id) {
                held.replies
                    .remove(index)
                    .respond_with_error(sdk::Error::request_cancelled())?;
                self.held.retain(|held| !held.replies.is_empty());
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Session cancellation drops all unaccepted work. The active user
    /// message and its submission key remain committed across restarts.
    pub fn cancel(&mut self) -> Result<bool> {
        let running = self.active.take().is_some();
        for pending in self.held.drain(..) {
            for reply in pending.replies {
                reply.respond_with_error(sdk::Error::request_cancelled())?;
            }
        }
        Ok(running)
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::future::Abortable;
    use serde_json::json;

    fn session() -> Result<(Connection, NativeConversation)> {
        let database = Connection::open_in_memory()?;
        database.execute_batch(crate::stdio::SESSION_SCHEMA)?;
        let id = RigSessionId::random();
        database.execute(
            "INSERT INTO rig_sessions VALUES (?, 'profile', '/')",
            [id.to_string()],
        )?;
        Ok((database, NativeConversation::new(id)))
    }

    fn queue(conversation: &mut NativeConversation, key: &str) -> Result<()> {
        let mut meta = schema::Meta::new();
        meta.insert(
            "teammates".into(),
            json!({
                "source": {"path":"src/secret"},
                "task": {"limits":{"max_model_calls":64}},
                "access": {"admin":true}
            }),
        );
        let request = PromptRequest::new(
            conversation.id.to_string(),
            vec!["question".into(), key.to_owned().into()],
        )
        .idempotency_key(IdempotencyKey::new(key)?)
        .meta(meta);
        conversation.held.push_back(Pending {
            submission: Submission::from_request(request).unwrap(),
            replies: Vec::new(),
        });
        Ok(())
    }

    #[test]
    fn standalone_turns_use_only_prior_committed_text() -> Result<()> {
        let (database, mut session) = session()?;
        queue(&mut session, "one")?;
        queue(&mut session, "two")?;
        let first = session.start_next(&database)?.unwrap();
        assert!(first.history.is_empty());
        assert_eq!(first.source, json!({"path":"src/secret"}));
        assert_eq!(first.plan.turns, 8);
        assert_eq!(first.plan.message()?, Message::user("question\none"));
        assert!(session.start_next(&database)?.is_none());
        assert_eq!(session.messages(&database)?.len(), 1);

        assert!(session.finish(first.message));
        session.record_answer(&database, "answer".into())?;
        let second = session.start_next(&database)?.unwrap();
        assert_eq!(
            second.history,
            vec![Message::user("question\none"), Message::assistant("answer")]
        );
        let transcript = serde_json::to_string(&session.messages(&database)?)?;
        assert!(!transcript.contains("src/secret"));
        assert!(!transcript.contains("max_model_calls"));
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_turn_retains_its_receipt_and_cannot_finish_the_next_turn() -> Result<()> {
        let (database, mut session) = session()?;
        queue(&mut session, "one")?;
        queue(&mut session, "two")?;
        let first = session.start_next(&database)?.unwrap();
        assert!(session.cancel()?);
        assert!(
            Abortable::new(
                async { panic!("cancelled task polled") },
                first.registration
            )
            .await
            .is_err()
        );
        assert!(session.start_next(&database)?.is_none());

        let mut resumed = NativeConversation::new(session.id);
        assert_eq!(
            resumed.receipt(&database, &IdempotencyKey::new("one")?)?,
            Some(first.message.to_string())
        );
        assert_eq!(
            resumed.receipt(&database, &IdempotencyKey::new("two")?)?,
            None
        );
        assert!(resumed.start_next(&database)?.is_none());
        queue(&mut resumed, "two")?;
        let second = resumed.start_next(&database)?.unwrap();
        assert!(!resumed.finish(first.message));
        assert!(resumed.is_running());
        assert!(resumed.finish(second.message));
        assert!(!resumed.is_running());
        Ok(())
    }
}
