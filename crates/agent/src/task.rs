use crate::{AgentEvent, CONTEXT, PROPOSE_EDIT, READ_FILE, TASK_TOOLS};
use anyhow::{Context, Result, bail, ensure};
use protocol::Actor;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::Path;
use tokio::sync::{mpsc, oneshot};

#[derive(Debug)]
pub struct Task {
    pub run_id: protocol::RunId,
    pub file_id: protocol::DocumentId,
    pub turns: usize,
    pub tools: usize,
    pub peers: Vec<String>,
    pub subagents: Vec<String>,
}

impl Task {
    pub(super) fn visible_file(&self, actor: &Actor) -> Option<protocol::DocumentId> {
        (actor.grants.allow_read_file || actor.grants.allow_read_context).then_some(self.file_id)
    }

    pub(super) fn metadata(&self, actor: &Actor) -> Value {
        let mut value = json!({"limits":{"max_model_calls":self.turns,"max_tool_calls":self.tools},
            "peers":self.peers,"subagents":self.subagents});
        if let Some(file_id) = self.visible_file(actor) {
            value["file_id"] = json!(file_id);
        }
        value
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
}

impl Call {
    pub(super) fn valid_batch(calls: &[Self]) -> bool {
        let mut ids = HashSet::new();
        !calls.is_empty()
            && calls.iter().all(|call| {
                !call.call_id.is_empty() && call.call_id.len() <= 256 && ids.insert(&call.call_id)
            })
    }
}

pub(super) struct Broker {
    file_id: protocol::DocumentId,
    turn: usize,
    max_turns: usize,
    remaining: usize,
    last_read: Option<protocol::InvocationReceiptId>,
}

impl Broker {
    pub(super) fn new(task: &Task) -> Self {
        Self {
            file_id: task.file_id,
            turn: 0,
            max_turns: task.turns,
            remaining: task.tools,
            last_read: None,
        }
    }

    pub(super) async fn callback(
        &mut self,
        events: &mpsc::Sender<AgentEvent>,
        path: &Path,
        method: &str,
        params: &Value,
    ) -> Result<Value> {
        let id = format!("acp-{}", self.turn);
        let calls: Vec<Call> = match method {
            TASK_TOOLS => serde_json::from_value(params["calls"].clone())?,
            CONTEXT => {
                ensure!(
                    params["name"] == "memory_for_file",
                    "unsupported task context query"
                );
                vec![Call {
                    call_id: id,
                    name: "memory_for_file".into(),
                    arguments: params["arguments"].clone(),
                }]
            }
            READ_FILE | PROPOSE_EDIT => {
                ensure!(
                    params["path"].as_str() == path.to_str() && params["path"].is_string(),
                    "only the captured document is available"
                );
                if method == READ_FILE {
                    ensure!(
                        (params["line"].is_null() || params["line"] == 1)
                            && params["limit"].is_null(),
                        "request the full captured file"
                    );
                    vec![Call {
                        call_id: id,
                        name: "read_file".into(),
                        arguments: json!({"file_id":self.file_id}),
                    }]
                } else {
                    let receipt = self
                        .last_read
                        .as_ref()
                        .context("read the snapshot before proposing edits")?;
                    let text = params["content"]
                        .as_str()
                        .context("missing replacement")?
                        .replace("\r\n", "\n");
                    vec![Call {
                        call_id: id,
                        name: "propose_patch".into(),
                        arguments: json!({"read_receipt":receipt,"text":text,"reason":"ACP agent proposed a replacement"}),
                    }]
                }
            }
            _ => bail!("unsupported ACP task callback"),
        };
        let mut results = self.invoke(events, calls, self.turn + 1).await?;
        if method == TASK_TOOLS {
            return Ok(Value::Array(results));
        }
        let result = results.pop().context("missing result")?;
        if let Some(error) = result["error"].as_str() {
            bail!("{error}");
        }
        if method == CONTEXT {
            return Ok(result);
        }
        if method == READ_FILE {
            self.last_read = result["receipt_id"]
                .as_str()
                .map(|id| protocol::InvocationReceiptId::parse(id, "receipt_id"))
                .transpose()?;
            Ok(json!({"content":result["text"]}))
        } else {
            Ok(json!({"status":"draft","applied":false}))
        }
    }

    pub(super) async fn invoke(
        &mut self,
        events: &mpsc::Sender<AgentEvent>,
        calls: Vec<Call>,
        turn: usize,
    ) -> Result<Vec<Value>> {
        ensure!(
            self.turn < turn && turn <= self.max_turns,
            "budget_exceeded"
        );
        admit_batch(&mut self.remaining, &calls)?;
        self.turn = turn;
        // The owner may need both peer requests before it can answer either.
        let mut pending = Vec::with_capacity(calls.len());
        for call in calls {
            let (reply, receiver) = oneshot::channel();
            events
                .send(AgentEvent::Invoke { call, turn, reply })
                .await
                .context("owner disconnected")?;
            pending.push(receiver);
        }
        let mut results = Vec::with_capacity(pending.len());
        for receiver in pending {
            results.push(receiver.await.context("missing tool receipt")??);
        }
        Ok(results)
    }
}

// A rejected batch must not consume budget or allow any call to reach its owner.
pub(super) fn admit_batch(remaining: &mut usize, calls: &[Call]) -> Result<()> {
    ensure!(Call::valid_batch(calls), "invalid tool calls");
    *remaining = remaining
        .checked_sub(calls.len())
        .context("budget_exceeded")?;
    Ok(())
}
