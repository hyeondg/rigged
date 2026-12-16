mod model;

use std::collections::BTreeMap;

use serde::Serialize;
use tokio::sync::oneshot;
use url::{Host, Url};

use super::*;
use crate::protocol::Run;
use crate::store::native::{Command, Invocation, Outcome, handle};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profiles {
    profiles: BTreeMap<String, Profile>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    base_url: String,
    model: String,
    api_key_env: String,
    instructions: String,
    #[serde(default)]
    allow_drafts: bool,
}

impl Profile {
    fn revision(&self) -> Result<String> {
        Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(self)?)))
    }
}

impl Profiles {
    pub(super) fn load() -> Result<Self> {
        let Some(path) = std::env::var_os("RIGGED_NATIVE_CONFIG") else { return Ok(Self::default()) };
        let registry: Self = serde_json::from_slice(&std::fs::read(path)?).context("invalid native configuration")?;
        ensure!(registry.profiles.len() <= 128, "too many native profiles");
        for (name, profile) in &registry.profiles {
            let url = Url::parse(&profile.base_url)?;
            let local = match url.host() {
                Some(Host::Ipv4(ip)) => ip.is_loopback(),
                Some(Host::Ipv6(ip)) => ip.is_loopback(),
                _ => false,
            };
            ensure!(
                url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.fragment().is_none()
                    && url.query().is_none()
                    && (url.scheme() == "https" || (url.scheme() == "http" && local)),
                "invalid native provider endpoint"
            );
            ensure!(
                (1..=64).contains(&name.len())
                    && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
                    && (1..=128).contains(&profile.api_key_env.len())
                    && profile.api_key_env.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                    && !profile.model.trim().is_empty()
                    && profile.model.len() <= 256
                    && (1..=65536).contains(&profile.instructions.len()),
                "invalid native profile"
            );
        }
        Ok(registry)
    }

    fn actors(&self) -> Result<Value> {
        let actors = self
            .profiles
            .iter()
            .map(|(id, profile)| {
                Ok(json!({"actor_id":format!("native:{id}"),"model":profile.model,
                "profile_revision":profile.revision()?,"allow_drafts":profile.allow_drafts}))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(json!({"actors":actors}))
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Limits {
    max_model_calls: Option<usize>,
    max_tool_calls: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    op_id: String,
    actor_id: String,
    thread_id: String,
    file_id: String,
    version: String,
    prompt: String,
    #[serde(default)]
    limits: Limits,
}

enum Action {
    Event(&'static str, Value),
    Invoke(Invocation, model::Input),
    Finish(Result<String, &'static str>),
}

pub(super) struct RequestMessage {
    run_id: String,
    generation: String,
    action: Action,
    reply: oneshot::Sender<Result<Value>>,
}

fn command<'a>(request: &'a Request, thread: &'a str) -> Result<Command<'a>> {
    let operation = string(&request.params, "op_id")?;
    ensure!(operation.len() <= 256, "invalid_params: long operation id");
    let bytes = serde_json::to_vec(&(&request.method, &request.params))?;
    Ok(Command { thread, operation, fingerprint: format!("{:x}", Sha256::digest(bytes)) })
}

impl Service {
    pub(super) async fn native_request(&mut self, request: &Request) -> Result<Value> {
        let input = &request.params;
        if request.method == "actor.list" {
            return self.profiles.actors();
        }
        let thread = string(input, "thread_id")?;
        if request.method == "agent.start" {
            let command = command(request, thread)?;
            if let Some(receipt) = self.store.native_replay(&command)? {
                return Ok(receipt);
            }
            return self.start_native(command, params(input)?);
        }
        let id = string(input, "run_id")?;
        let (run, context) = self.native_run(id)?;
        ensure!(context["thread_id"] == thread, "thread_mismatch: run belongs to another Thread");
        match request.method.as_str() {
            "agent.get" => {
                let mut view = handle(&run, &context);
                view["answer"] = json!(run.answer);
                view["limits"] = context["limits"].clone();
                let drafts = self.store.proposals(&run.session_id)?;
                if let Some(draft) = drafts.iter().find(|draft| draft.run_id == id) {
                    view["draft"] = self.proposal_view(draft)?;
                }
                Ok(view)
            }
            "agent.events" => {
                let after = match input.get("after_sequence") {
                    None => "0",
                    Some(value) => value.as_str().context("invalid_params: expected a sequence string")?,
                };
                let limit = match input.get("limit") {
                    None => 100,
                    Some(value) => value
                        .as_u64()
                        .filter(|number| (1..=100).contains(number))
                        .context("invalid_params: expected limit in 1..100")?,
                };
                self.store.scoped_event_page(&run.session_id, Some(id), after, limit as usize, false)
            }
            "agent.cancel" => {
                let command = command(request, thread)?;
                if let Some(receipt) = self.store.native_replay(&command)? {
                    return Ok(receipt);
                }
                let receipt = self.store.cancel_native(&command, id, string(input, "generation")?, &context)?;
                if let Some(task) = self.tasks.remove(id) {
                    task.abort();
                }
                self.progress(id, thread, "run.cancelled").await?;
                Ok(receipt)
            }
            _ => bail!("unknown_method: unsupported native command"),
        }
    }

    fn native_run(&self, id: &str) -> Result<(Run, Value)> {
        let run = self.store.get_run(id)?;
        ensure!(run.agent_id.starts_with("native:"), "not_found: unknown native run");
        Ok((run, self.store.run_context(id)?))
    }

    fn start_native(&mut self, command: Command<'_>, input: Start) -> Result<Value> {
        ensure!(
            input.op_id == command.operation && !input.prompt.trim().is_empty() && input.prompt.len() <= 64 * 1024,
            "invalid_params: expected a nonempty prompt up to 64 KiB"
        );
        let profile = input
            .actor_id
            .strip_prefix("native:")
            .and_then(|id| self.profiles.profiles.get(id))
            .context("permission_denied: unknown native actor")?
            .clone();
        let key = std::env::var(&profile.api_key_env)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .context("unavailable: missing native provider credential")?;
        let turns = input.limits.max_model_calls.unwrap_or(8);
        let tools = input.limits.max_tool_calls.unwrap_or(16);
        ensure!((1..=8).contains(&turns) && tools <= 16, "invalid_params: native run limits exceed policy");
        let document =
            self.workspace.scoped_thread(&input.thread_id)?.document(&input.file_id, Some(&input.version))?;
        ensure!(
            document.version == input.version && document.path_candidates.len() == 1 && !document.retired,
            "invalid_params: require one live, unambiguous file at the pinned version"
        );
        ensure!(document.byte_length <= 256 * 1024, "budget_exceeded: native file exceeds 256 KiB");
        let context = json!({"thread_id":input.thread_id,"file_id":input.file_id,"version":input.version,
            "path":document.path,"content_hash":document.content_hash,"profile_revision":profile.revision()?,
            "model":profile.model,"allow_drafts":profile.allow_drafts,"limits":{"max_model_calls":turns,"max_tool_calls":tools}});
        let capture = self.workspace_capture(String::new(), &document);
        let (run, receipt) = self.store.start_native(&command, capture, &input.actor_id, input.prompt, &context)?;
        let worker = model::Worker::new(self.runtime_tx.clone(), &run);
        let task = tokio::spawn(worker.run(profile, key, run.prompt, input.file_id, turns, tools));
        self.tasks.insert(run.id, task);
        Ok(receipt)
    }

    async fn progress(&self, id: &str, thread: &str, kind: &str) -> Result<()> {
        self.emit(
            "agent.progress",
            json!({"thread_id":thread,"default_thread":thread==self.workspace.default_thread_id(),
            "run_id":id,"kind":kind}),
        )
        .await
    }

    pub(super) async fn native_message(&mut self, message: RequestMessage) -> Result<()> {
        let RequestMessage { run_id, generation, action, reply } = message;
        let terminal = matches!(action, Action::Finish(_));
        let result = self.native_action(&run_id, &generation, action);
        if terminal {
            self.tasks.remove(&run_id);
        }
        match result {
            Ok((thread, kind, value)) => {
                // A timeout can drop the receiver after the transaction has committed.
                drop(reply.send(Ok(value)));
                self.progress(&run_id, &thread, kind).await
            }
            Err(error) => {
                if terminal && !is_fenced(&error) {
                    self.store.fail_run(&run_id, &generation, "native_storage_error: unable to complete run")?;
                }
                drop(reply.send(Err(error)));
                Ok(())
            }
        }
    }

    fn native_action(&mut self, id: &str, generation: &str, action: Action) -> Result<(String, &'static str, Value)> {
        let (run, context) = self.native_run(id)?;
        ensure!(run.generation == generation && run.status == "running", "stale_generation: inactive native run");
        let thread = string(&context, "thread_id")?.to_owned();
        let (kind, result) = match action {
            Action::Event(kind, payload) => {
                self.store.record_tool_event(id, generation, kind, &payload)?;
                (kind, Value::Null)
            }
            Action::Invoke(call, input) => {
                let outcome = self.native_tool(&run, &context, input)?;
                ("tool.result", self.store.native_result(id, generation, &call, outcome)?)
            }
            Action::Finish(Ok(answer)) => {
                let history = json!([{"role":"user","content":run.prompt},{"role":"assistant","content":answer}]);
                self.store.complete_run(id, generation, &answer, &history)?;
                ("run.completed", Value::Null)
            }
            Action::Finish(Err(code)) => {
                self.store.fail_run(id, generation, code)?;
                ("run.failed", Value::Null)
            }
        };
        Ok((thread, kind, result))
    }

    fn native_tool(&mut self, run: &Run, context: &Value, input: model::Input) -> Result<Outcome> {
        use model::Input;
        let file = string(context, "file_id")?;
        let thread = string(context, "thread_id")?;
        let version = context["version"].as_str().context("missing native version")?;
        match input {
            Input::Read(id) | Input::Memory(id) if id != file => Ok(Outcome::Denied("permission_denied")),
            Input::Read(_) => {
                let snapshot = self.store.snapshot(&run.snapshot_id)?;
                Ok(Outcome::Read(json!({"thread_id":thread,"version":version,"file_id":file,
                    "path":snapshot.path,"content_hash":snapshot.content_hash,"text":snapshot.lines.join("\n")})))
            }
            Input::Memory(_) => {
                let page = self.workspace.memory(
                    "memory.for_file",
                    &json!({"thread_id":thread,"file_id":file,"version":version}),
                    &self.semantics,
                )?;
                let item = page["items"]
                    .as_array()
                    .and_then(|items| items.iter().find(|item| item["file_id"] == file))
                    .context("unknown_version: file absent from Memory")?;
                let evidence = item["evidence"]
                    .as_array()
                    .context("missing file evidence")?
                    .iter()
                    .filter(|citation| citation["file_id"] == file)
                    .collect::<Vec<_>>();
                Ok(Outcome::Read(json!({"thread_id":thread,"version":version,"file_id":file,
                    "evidence":evidence,"discussion_ids":item["discussion_ids"]})))
            }
            Input::Propose(patch) if context["allow_drafts"] == true => {
                let branch = self.workspace.scoped_thread(thread)?;
                let current = branch.document(file, None)?;
                if current.retired
                    || current.path_candidates.len() != 1
                    || context["path"] != current.path
                    || context["content_hash"] != current.content_hash
                    || branch.validate_text_base(file, version).is_err()
                {
                    return Ok(Outcome::Denied("stale_version"));
                }
                if patch.text.len() > 256 * 1024
                    || patch.reason.len() > 16384
                    || patch.reason.trim().is_empty()
                    || patch.text.contains(['\r', '\0'])
                    || patch.reason.contains('\0')
                    || patch.text == current.text
                {
                    return Ok(Outcome::Denied("invalid_patch"));
                }
                Ok(Outcome::Draft { read_receipt: patch.read_receipt, text: patch.text, reason: patch.reason })
            }
            Input::Invalid => Ok(Outcome::Denied("invalid_arguments")),
            _ => Ok(Outcome::Denied("permission_denied")),
        }
    }
}
