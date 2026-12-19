use super::*;
use std::collections::HashSet;
use std::path::Path;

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
    pub(super) fn metadata(&self, actor: &Actor) -> Value {
        let mut value = json!({"limits":{"max_model_calls":self.turns,"max_tool_calls":self.tools},
            "peers":self.peers,"subagents":self.subagents});
        if actor.grants.allow_read_file || actor.grants.allow_read_context {
            value["file_id"] = json!(self.file_id);
        }
        value
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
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
        let mut ids = HashSet::new();
        ensure!(
            !calls.is_empty()
                && calls.iter().all(|c| !c.call_id.is_empty()
                    && c.call_id.len() <= 256
                    && ids.insert(&c.call_id)),
            "invalid tool calls"
        );
        ensure!(
            self.turn < self.max_turns && calls.len() <= self.remaining,
            "budget_exceeded"
        );
        self.remaining -= calls.len();
        self.turn += 1;
        // Admit the entire batch before waiting. Two peers may need to run concurrently.
        let mut pending = Vec::new();
        for call in calls {
            let (reply, receiver) = oneshot::channel();
            events
                .send(AgentEvent::Invoke {
                    call,
                    turn: self.turn,
                    reply,
                })
                .await
                .context("owner disconnected")?;
            pending.push(receiver);
        }
        let mut results = Vec::new();
        for receiver in pending {
            results.push(receiver.await.context("missing tool receipt")??);
        }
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
}
