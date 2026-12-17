#[path = "native_model.rs"]
mod model;
#[path = "native_schedule.rs"]
mod schedule;

use std::collections::BTreeMap;

use protocol::{Grants, Method, Run};
use serde::Serialize;
use store::native::{Command, Invocation, NativeInput, Outcome, handle};
use tokio::sync::oneshot;
use url::{Host, Url};
use workspace::Actor;

use super::*;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profiles {
    profiles: BTreeMap<String, Profile>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    base_url: String,
    model: String,
    api_key_env: String,
    instructions: String,
    #[serde(flatten)]
    grants: Grants,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    allow_schedules: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    peers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    subagents: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    accept_handoffs_from: Vec<String>,
}

impl Profile {
    fn restrict(&mut self, limit: usize) {
        if limit == 0 {
            self.peers.clear();
            self.subagents.clear();
        } else {
            self.peers.retain(|id| {
                self.grants.decision(Permission::Message, id) != protocol::ToolPermissionMode::Deny
            });
            self.subagents.retain(|id| {
                self.grants.decision(Permission::SpawnAgent, id)
                    != protocol::ToolPermissionMode::Deny
            });
        }
    }

    fn restrict_to(&mut self, source: Grants) {
        self.restrict(0);
        self.grants = self.grants.clone().intersect(source);
    }

    fn credential(&self) -> Option<String> {
        std::env::var(&self.api_key_env)
            .ok()
            .filter(|value| !value.trim().is_empty())
    }

    fn revision(&self) -> Result<String> {
        Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(self)?)))
    }
}

impl Profiles {
    pub(super) fn load() -> Result<Self> {
        let Some(path) = std::env::var_os("TEAMMATES_NATIVE_CONFIG") else {
            return Ok(Self::default());
        };
        let registry: Self = serde_json::from_slice(&std::fs::read(path)?)
            .context("invalid native configuration")?;
        ensure!(registry.profiles.len() <= 128, "too many native profiles");
        for (name, profile) in &registry.profiles {
            for targets in [
                &profile.peers,
                &profile.subagents,
                &profile.accept_handoffs_from,
            ] {
                ensure!(
                    targets.len() <= registry.profiles.len()
                        && targets.iter().all(|target| target
                            .strip_prefix("native:")
                            .is_some_and(|id| id != name && registry.profiles.contains_key(id))),
                    "invalid native coordination target for {name}"
                );
            }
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
                profile.name.as_deref().is_none_or(Actor::valid_name)
                    && (1..=64).contains(&name.len())
                    && name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
                    && (1..=128).contains(&profile.api_key_env.len())
                    && profile
                        .api_key_env
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                    && !profile.model.trim().is_empty()
                    && profile.model.len() <= 256
                    && (1..=65536).contains(&profile.instructions.len()),
                "invalid native profile"
            );
        }
        Ok(registry)
    }

    fn actors(&self, workspace: &Workspace) -> Result<Value> {
        let actors = self
            .profiles
            .iter()
            .map(|(id, profile)| {
                let actor_id = format!("native:{id}");
                let actor = workspace.primary().agent_actor(&actor_id, profile.name.as_deref())
                    .with_grants(profile.grants.clone());
                Ok(json!({"actor_id":actor_id,"name":actor.name,"id":actor.id,"model":profile.model,
                "profile_revision":profile.revision()?,"kind":"agent",
                "tool_permissions":actor.grants.tool_permissions,"allow_read_file":actor.grants.allow_read_file,"allow_read_context":actor.grants.allow_read_context,
                "allow_drafts":actor.grants.allow_drafts,"allow_schedules":profile.allow_schedules,"peers":profile.peers,"subagents":profile.subagents,
                "accept_handoffs_from":profile.accept_handoffs_from}))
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
    max_delegations: Option<usize>,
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
    #[serde(default)]
    delegate_drafts_only: bool,
}

enum Action {
    Event(&'static str, Value),
    Invoke(Invocation, model::Input),
    Finish(Result<String, &'static str>),
}

pub(super) struct Waiter {
    parent: String,
    generation: String,
    invocation: Invocation,
    reply: oneshot::Sender<Result<Value>>,
}

enum Dispatch {
    Immediate(Value),
    Waiting {
        child: String,
        invocation: Invocation,
    },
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
    Ok(Command {
        thread,
        operation,
        fingerprint: format!("{:x}", Sha256::digest(bytes)),
    })
}

impl Service {
    pub(super) async fn native_request(&mut self, request: &Request) -> Result<Value> {
        let input = &request.params;
        if request.method == Method::ActorList {
            return self.profiles.actors(&self.workspace);
        }
        let thread = string(input, "thread_id")?;
        if request.method == Method::AgentStart {
            let command = command(request, thread)?;
            if let Some(receipt) = self.store.native_replay(&command)? {
                return Ok(receipt);
            }
            return self.start_native(command, params(input)?);
        }
        let id = string(input, "run_id")?;
        let (run, context) = self.native_run(id)?;
        ensure!(
            context["thread_id"] == thread,
            "thread_mismatch: run belongs to another Thread"
        );
        match request.method {
            Method::TaskHandoff | Method::TaskAccept => self.handoff(request, &run, &context).await,
            Method::AgentGet => {
                let mut view = handle(&run, &context);
                view["answer"] = json!(run.answer);
                view["limits"] = context["limits"].clone();
                let dependents = self.store.dependents(id)?;
                view["waiting_for"] = json!(
                    dependents
                        .iter()
                        .filter(|link| link["status"] == "running")
                        .map(|link| &link["run_id"])
                        .collect::<Vec<_>>()
                );
                view["dependents"] = json!(dependents);
                if let Some(transfer) = self.store.latest_handoff(id)? {
                    view["handoff"] = transfer;
                }
                if let Some(predecessor) = context.get("predecessor") {
                    view["predecessor"] = predecessor.clone();
                }
                if let Some(origin) = context.get("responsibility") {
                    view["responsibility"] = origin.clone();
                }
                if let Some(parent) = context.get("parent") {
                    view["parent"] = parent.clone();
                    view["profile_actor_id"] = context["profile_actor_id"].clone();
                }
                let drafts = self.store.proposals(&run.session_id)?;
                if let Some(draft) = drafts.iter().find(|draft| draft.run_id == id) {
                    view["draft"] = self.proposal_view(draft)?;
                }
                Ok(view)
            }
            Method::AgentEvents => {
                let after = match input.get("after_sequence") {
                    None => "0",
                    Some(value) => value
                        .as_str()
                        .context("invalid_params: expected a sequence string")?,
                };
                let limit = match input.get("limit") {
                    None => 100,
                    Some(value) => value
                        .as_u64()
                        .filter(|number| (1..=100).contains(number))
                        .context("invalid_params: expected limit in 1..100")?,
                };
                self.store.scoped_event_page(
                    &run.session_id,
                    Some(id),
                    after,
                    limit as usize,
                    false,
                )
            }
            Method::AgentCancel => {
                let command = command(request, thread)?;
                if let Some(receipt) = self.store.native_replay(&command)? {
                    return Ok(receipt);
                }
                let receipt = self.store.cancel_native(
                    &command,
                    id,
                    string(input, "generation")?,
                    &context,
                )?;
                self.forget_confirmations(id);
                if let Some(task) = self.tasks.remove(id) {
                    task.abort();
                }
                self.finish_coordination(id).await?;
                self.progress(id, thread, "run.cancelled").await?;
                Ok(receipt)
            }
            _ => bail!("unknown_method: unsupported native command"),
        }
    }

    fn native_run(&self, id: &str) -> Result<(Run, Value)> {
        let run = self.store.get_run(id)?;
        ensure!(
            run.agent_id.starts_with("native:"),
            "not_found: unknown native run"
        );
        Ok((run, self.store.run_context(id)?))
    }

    fn start_native(&mut self, command: Command<'_>, input: Start) -> Result<Value> {
        ensure!(
            input.op_id == command.operation
                && !input.prompt.trim().is_empty()
                && input.prompt.len() <= 64 * 1024,
            "invalid_params: expected a nonempty prompt up to 64 KiB"
        );
        let mut profile = input
            .actor_id
            .strip_prefix("native:")
            .and_then(|id| self.profiles.profiles.get(id))
            .context("permission_denied: unknown native actor")?
            .clone();
        let key = profile
            .credential()
            .context("unavailable: missing native provider credential")?;
        let limit = input.limits.max_delegations.unwrap_or(0);
        ensure!(
            limit <= 3,
            "invalid_params: native delegation limit exceeds policy"
        );
        let revision = profile.revision()?;
        profile.restrict(limit);
        let turns = input.limits.max_model_calls.unwrap_or(8);
        let tools = input.limits.max_tool_calls.unwrap_or(16);
        ensure!(
            (1..=8).contains(&turns) && tools <= 16,
            "invalid_params: native run limits exceed policy"
        );
        let document = self
            .workspace
            .scoped_thread(&input.thread_id)?
            .document(&input.file_id, Some(&input.version))?;
        ensure!(
            document.version == input.version
                && document.path_candidates.len() == 1
                && !document.retired,
            "invalid_params: require one live, unambiguous file at the pinned version"
        );
        ensure!(
            document.byte_length() <= 256 * 1024,
            "budget_exceeded: native file exceeds 256 KiB"
        );
        profile.grants.scope_to_path(document.path_str()?);
        let allow_subagent_drafts = profile.grants.allow_drafts && !profile.subagents.is_empty();
        profile.grants.allow_drafts &= !input.delegate_drafts_only;
        let actor = self
            .workspace
            .primary()
            .agent_actor(&input.actor_id, profile.name.as_deref())
            .with_grants(profile.grants.clone());
        let context = json!({"actor":actor,"task_id":uuid::Uuid::new_v4().to_string(),"revision":0,"thread_id":input.thread_id,"file_id":input.file_id,"version":input.version,
            "path":document.path,"content_hash":document.content_hash,"profile_revision":revision,
            "peers":profile.peers,"subagents":profile.subagents,"model":profile.model,
            "allow_subagent_drafts":allow_subagent_drafts,
            "limits":{"max_model_calls":turns,"max_tool_calls":tools,"max_delegations":limit}});
        let capture = Self::workspace_capture(&document, &document.version)?;
        let (run, receipt) = self.store.start_native(
            &command,
            NativeInput {
                capture,
                actor_id: input.actor_id,
                prompt: input.prompt,
                context: &context,
            },
        )?;
        self.launch_native(run, profile, key, input.file_id, turns, tools);
        Ok(receipt)
    }

    fn launch_native(
        &mut self,
        run: Run,
        profile: Profile,
        key: String,
        file: String,
        turns: usize,
        tools: usize,
    ) {
        let worker = model::Worker::new(self.runtime_tx.clone(), &run);
        let task = tokio::spawn(worker.run(profile, key, run.prompt, file, turns, tools));
        self.tasks.insert(run.id, task);
    }

    async fn progress(&self, id: &str, thread: &str, kind: &str) -> Result<()> {
        self.emit(
            "agent.progress",
            json!({"thread_id":thread,"default_thread":thread==self.workspace.primary().default_thread_id(),
            "run_id":id,"kind":kind}),
        )
        .await
    }

    pub(super) async fn native_message(&mut self, message: RequestMessage) -> Result<()> {
        use model::Input;
        use protocol::ToolPermissionMode;
        if let Action::Invoke(call, input) = &message.action {
            let (run, context) = self.native_run(&message.run_id)?;
            if run.status != "running" || run.generation != message.generation {
                drop(
                    message
                        .reply
                        .send(Err(anyhow::anyhow!("stale_generation: inactive run"))),
                );
                return Ok(());
            }
            // Replaying a completed call returns its original result without a new prompt.
            if let Some(result) = self.store.previous_invocation(&run, call).transpose() {
                drop(message.reply.send(result));
                return Ok(());
            }
            let path = string(&context, "path")?;
            let file = string(&context, "file_id")?;
            let scope = match input {
                Input::Read(id) if id == file => Some((Permission::ReadFile, path)),
                Input::Memory(id) if id == file => Some((Permission::ReadContext, path)),
                Input::Propose(_) => Some((Permission::ProposeEdit, path)),
                Input::Coordinate { actor, .. } => {
                    let (permission, list) = if call.name == "spawn_agent" {
                        (Permission::SpawnAgent, "subagents")
                    } else {
                        (Permission::Message, "peers")
                    };
                    context[list]
                        .as_array()
                        .filter(|ids| ids.iter().any(|id| id == actor))
                        .map(|_| (permission, actor.as_str()))
                }
                _ => None,
            };
            if let Some((permission, target)) = scope {
                match run.agent()?.decision(permission, target) {
                    ToolPermissionMode::Deny => return self.execute_native(message, false).await,
                    ToolPermissionMode::Allow => {}
                    ToolPermissionMode::Confirm => {
                        let detail = match input {
                            Input::Coordinate { prompt, .. } => prompt.clone(),
                            Input::Propose(patch) => patch.reason.chars().take(1024).collect(),
                            _ => call.name.clone(),
                        };
                        return self
                            .confirm(
                                run.id,
                                run.generation,
                                permission,
                                target.to_owned(),
                                detail,
                                confirmation::Invocation::Native(Box::new(message)),
                            )
                            .await;
                    }
                }
            }
        }
        self.execute_native(message, true).await
    }

    pub(super) async fn execute_native(
        &mut self,
        mut message: RequestMessage,
        allowed: bool,
    ) -> Result<()> {
        if message.reply.is_closed() {
            return Ok(());
        }
        if !allowed && let Action::Invoke(_, input) = &mut message.action {
            *input = model::Input::Forbidden;
        }
        let RequestMessage {
            run_id,
            generation,
            action,
            reply,
        } = message;
        let terminal = matches!(action, Action::Finish(_));
        let result = self.native_action(&run_id, &generation, action);
        if terminal {
            self.forget_confirmations(&run_id);
            self.tasks.remove(&run_id);
        }
        match result {
            Ok((thread, kind, Dispatch::Waiting { child, invocation })) => {
                self.waiting_native.insert(
                    child,
                    Waiter {
                        parent: run_id.clone(),
                        generation,
                        invocation,
                        reply,
                    },
                );
                self.progress(&run_id, &thread, kind).await
            }
            Ok((thread, kind, Dispatch::Immediate(value))) => {
                if terminal {
                    self.finish_coordination(&run_id).await?;
                }
                // A timeout can drop the receiver after the transaction has committed.
                drop(reply.send(Ok(value)));
                self.progress(&run_id, &thread, kind).await
            }
            Err(error) => {
                if terminal && !is_fenced(&error) {
                    self.store.fail_run(
                        &run_id,
                        &generation,
                        "native_storage_error: unable to complete run",
                    )?;
                    self.finish_coordination(&run_id).await?;
                }
                drop(reply.send(Err(error)));
                Ok(())
            }
        }
    }

    fn native_action(
        &mut self,
        id: &str,
        generation: &str,
        action: Action,
    ) -> Result<(String, &'static str, Dispatch)> {
        let (run, context) = self.native_run(id)?;
        ensure!(
            run.generation == generation && run.status == "running",
            "stale_generation: inactive native run"
        );
        let thread = string(&context, "thread_id")?.to_owned();
        let (kind, result) = match action {
            Action::Event(kind, payload) => {
                self.store
                    .record_tool_event(id, generation, kind, &payload)?;
                (kind, Value::Null)
            }
            Action::Invoke(
                call,
                model::Input::Coordinate {
                    actor,
                    prompt,
                    name,
                },
            ) => {
                let dispatch = self.coordinate(&run, &context, call, actor, prompt, name)?;
                let kind = if matches!(dispatch, Dispatch::Waiting { .. }) {
                    "coordination.started"
                } else {
                    "tool.result"
                };
                return Ok((thread, kind, dispatch));
            }
            Action::Invoke(call, input) => {
                let outcome = self.native_tool(&run, &context, input)?;
                (
                    "tool.result",
                    self.store.native_result(id, generation, &call, outcome)?,
                )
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
        Ok((thread, kind, Dispatch::Immediate(result)))
    }

    fn native_tool(&mut self, run: &Run, context: &Value, input: model::Input) -> Result<Outcome> {
        use model::Input;
        let file = string(context, "file_id")?;
        let thread = string(context, "thread_id")?;
        let version = context["version"]
            .as_str()
            .context("missing native version")?;
        let actor = run.agent()?;
        match input {
            Input::Read(id) | Input::Memory(id) if id != file => {
                Ok(Outcome::Denied("permission_denied"))
            }
            Input::Read(_) if actor.grants.enabled(Permission::ReadFile) => {
                let snapshot = self.store.snapshot(&run.snapshot_id)?;
                Ok(Outcome::Read(
                    json!({"thread_id":thread,"version":version,"file_id":file,
                    "path":snapshot.path,"content_hash":snapshot.text_hash(),"text":snapshot.text()}),
                ))
            }
            Input::Memory(_) if actor.grants.enabled(Permission::ReadContext) => {
                let page = self.workspace.memory(
                    Method::MemoryForFile,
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
                Ok(Outcome::Read(
                    json!({"thread_id":thread,"version":version,"file_id":file,
                    "evidence":evidence,"discussion_ids":item["discussion_ids"]}),
                ))
            }
            Input::Propose(patch) if actor.grants.enabled(Permission::ProposeEdit) => {
                let branch = self.workspace.scoped_thread(thread)?;
                let current = branch.document(file, None)?;
                if current.retired
                    || current.path_candidates.len() != 1
                    || context["path"] != current.path_str()?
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
                    || coordinates::matches_text(current.rope(), &patch.text)
                {
                    return Ok(Outcome::Denied("invalid_patch"));
                }
                Ok(Outcome::Draft {
                    read_receipt: patch.read_receipt,
                    text: patch.text,
                    reason: patch.reason,
                })
            }
            Input::Invalid => Ok(Outcome::Denied("invalid_arguments")),
            _ => Ok(Outcome::Denied("permission_denied")),
        }
    }
}

impl Service {
    fn coordinate(
        &mut self,
        parent: &Run,
        context: &Value,
        call: Invocation,
        actor: String,
        prompt: String,
        name: Option<String>,
    ) -> Result<Dispatch> {
        let deny = |store: &mut Store, code| {
            store
                .native_result(&parent.id, &parent.generation, &call, Outcome::Denied(code))
                .map(Dispatch::Immediate)
        };
        let spawn = call.name == "spawn_agent";
        let allowed = if spawn {
            &context["subagents"]
        } else {
            &context["peers"]
        };
        if !allowed
            .as_array()
            .is_some_and(|targets| targets.iter().any(|id| id == &actor))
        {
            return deny(&mut self.store, "permission_denied");
        }
        if name.as_deref().is_some_and(|name| !Actor::valid_name(name))
            || prompt.len() > 16384
            || prompt.trim().is_empty()
            || prompt.contains('\0')
        {
            return deny(&mut self.store, "invalid_arguments");
        }
        let limit: usize = serde_json::from_value(context["limits"]["max_delegations"].clone())?;
        if self.store.dependents(&parent.id)?.len() >= limit {
            return deny(&mut self.store, "budget_exceeded");
        }
        let Some(mut profile) = actor
            .strip_prefix("native:")
            .and_then(|id| self.profiles.profiles.get(id))
            .cloned()
        else {
            return deny(&mut self.store, "permission_denied");
        };
        let Some(key) = profile.credential() else {
            return deny(&mut self.store, "unavailable");
        };
        let profile_revision = profile.revision()?;
        let author = parent.agent()?;
        let thread = string(context, "thread_id")?;
        let file = string(context, "file_id")?.to_owned();
        let version = context["version"]
            .as_str()
            .context("missing native version")?;
        let branch = self.workspace.scoped_thread(thread)?;
        let document = branch.document(&file, Some(version))?;
        let profile_actor = branch.agent_actor(&actor, profile.name.as_deref());
        let (identity, mut child_actor, fork) = if spawn {
            let child = author.delegated_agent(name.as_deref().unwrap_or(&profile_actor.name))?;
            (
                format!("native:subagent:{}", child.id),
                child,
                Some(branch.stage_fork(version, author.clone())?),
            )
        } else {
            (actor.clone(), profile_actor, None)
        };
        // Draft-only delegation reserves this capability for the child. The
        // parent's path rules and the destination profile still constrain it.
        let mut source = if spawn {
            child_actor.grants.clone()
        } else {
            author.grants.clone()
        };
        source.allow_drafts = spawn && context["allow_subagent_drafts"] == true;
        profile.restrict_to(source);
        profile.grants.scope_to_path(document.path_str()?);
        child_actor.grants = profile.grants.clone();
        let turns =
            serde_json::from_value::<usize>(context["limits"]["max_model_calls"].clone())?.min(4);
        let tools =
            serde_json::from_value::<usize>(context["limits"]["max_tool_calls"].clone())?.min(4);
        let scope = fork.as_ref().map_or(context, store::StagedFork::receipt);
        let task = if spawn {
            json!(uuid::Uuid::new_v4().to_string())
        } else {
            context["task_id"].clone()
        };
        let child_context = json!({
            "task_id":task,"revision":if spawn {json!(0)} else {context["revision"].clone()},
            "thread_id":scope["thread_id"],"version":scope["version"],"file_id":file,
            "path":document.path,"content_hash":document.content_hash,"profile_revision":profile_revision,
            "actor":child_actor,"profile_actor_id":actor,"model":profile.model,
            "limits":{"max_model_calls":turns,"max_tool_calls":tools,"max_delegations":0},
            "parent":{"task_id":context["task_id"],"run_id":parent.id,"generation":parent.generation,"actor_id":parent.agent_id,
                "thread_id":thread,"call_id":call.call_id,"kind":call.name}
        });
        let input = NativeInput {
            capture: Self::workspace_capture(&document, string(scope, "version")?)?,
            actor_id: identity,
            prompt,
            context: &child_context,
        };
        let run = self
            .store
            .start_dependent(parent, &call, input, fork, limit)?;
        let child = run.id.clone();
        self.launch_native(run, profile, key, file, turns, tools);
        Ok(Dispatch::Waiting {
            child,
            invocation: call,
        })
    }

    async fn finish_coordination(&mut self, id: &str) -> Result<()> {
        let abandoned: Vec<_> = self
            .waiting_native
            .iter()
            .filter(|(_, waiter)| waiter.parent == id)
            .map(|(child, _)| child.clone())
            .collect();
        for child in abandoned {
            self.waiting_native.remove(&child);
            self.forget_confirmations(&child);
            if let Some(task) = self.tasks.remove(&child) {
                task.abort();
            }
            let context = self.store.run_context(&child)?;
            self.progress(&child, string(&context, "thread_id")?, "run.cancelled")
                .await?;
        }
        let Some(waiter) = self.waiting_native.remove(id) else {
            return Ok(());
        };
        let result = self.store.dependent_result(id).and_then(|result| {
            self.store.native_result(
                &waiter.parent,
                &waiter.generation,
                &waiter.invocation,
                Outcome::Reply(result),
            )
        });
        let recorded = result.is_ok();
        drop(waiter.reply.send(result));
        if recorded {
            let context = self.store.run_context(&waiter.parent)?;
            self.progress(
                &waiter.parent,
                string(&context, "thread_id")?,
                "tool.result",
            )
            .await?;
        }
        Ok(())
    }
}

impl Service {
    async fn handoff(&mut self, request: &Request, run: &Run, context: &Value) -> Result<Value> {
        let input = &request.params;
        let thread = string(input, "thread_id")?;
        let command = command(request, thread)?;
        if let Some(receipt) = self.store.native_replay(&command)? {
            return Ok(receipt);
        }
        let accepting = request.method == Method::TaskAccept;
        ensure!(
            input
                .as_object()
                .is_some_and(|params| params.keys().all(|field| matches!(
                    field.as_str(),
                    "op_id"
                        | "thread_id"
                        | "run_id"
                        | "generation"
                        | "task_id"
                        | "revision"
                        | "actor_id"
                ) || (accepting
                    && field == "offer_id"))),
            "invalid_params: handoff accepts identifiers only"
        );
        ensure!(
            context.get("parent").is_none() && context.get("responsibility").is_none(),
            "permission_denied: cannot transfer a dependent or scheduled run"
        );
        ensure!(
            run.status == "running"
                && input["generation"] == run.generation
                && input["task_id"] == context["task_id"]
                && input["revision"] == context["revision"],
            "stale_generation: handoff requires the current assignee and revision"
        );
        let actor = string(input, "actor_id")?;
        let mut profile = actor
            .strip_prefix("native:")
            .and_then(|name| self.profiles.profiles.get(name))
            .filter(|profile| profile.accept_handoffs_from.contains(&run.agent_id))
            .context("permission_denied: recipient has not authorized this handoff")?
            .clone();
        let revision = context["revision"]
            .as_u64()
            .context("missing task revision")?;
        let profile_revision = profile.revision()?;
        let offer = json!({"task_id":context["task_id"],"revision":revision,"generation":run.generation,
            "thread_id":thread,"run_id":run.id,"actor_id":actor,"profile_revision":profile_revision});
        if !accepting {
            let receipt = self.store.offer_handoff(&command, run, offer)?;
            self.progress(&run.id, thread, "task.offered").await?;
            return Ok(receipt);
        }
        let mut expected = offer;
        expected["offer_id"] = string(input, "offer_id")?.into();
        let key = profile
            .credential()
            .context("unavailable: missing native provider credential")?;
        profile.restrict_to(run.agent()?.grants.clone());
        profile.grants.scope_to_path(string(context, "path")?);
        let file = string(context, "file_id")?.to_owned();
        let version = context["version"]
            .as_str()
            .context("missing native version")?;
        let document = self
            .workspace
            .scoped_thread(thread)?
            .document(&file, Some(version))?;
        let mut next = context.clone();
        next["revision"] = revision
            .checked_add(1)
            .context("task revision exhausted")?
            .into();
        next["predecessor"] =
            json!({"run_id":run.id,"actor_id":run.agent_id,"offer_id":expected["offer_id"]});
        next["actor"] = json!(
            self.workspace
                .primary()
                .agent_actor(actor, profile.name.as_deref())
                .with_grants(profile.grants.clone())
        );
        next["profile_revision"] = profile_revision.into();
        next["model"] = json!(profile.model);
        next.as_object_mut()
            .context("invalid handoff context")?
            .remove("grants");
        next["allow_subagent_drafts"] = false.into();
        next["peers"] = json!([]);
        next["subagents"] = json!([]);
        next["limits"]["max_delegations"] = 0.into();
        let turns = serde_json::from_value(next["limits"]["max_model_calls"].clone())?;
        let tools = serde_json::from_value(next["limits"]["max_tool_calls"].clone())?;
        let input = NativeInput {
            capture: Self::workspace_capture(&document, &document.version)?,
            actor_id: actor.to_owned(),
            prompt: run.prompt.clone(),
            context: &next,
        };
        let (successor, receipt) = self.store.accept_handoff(&command, run, &expected, input)?;
        self.forget_confirmations(&run.id);
        if let Some(task) = self.tasks.remove(&run.id) {
            task.abort();
        }
        self.launch_native(successor, profile, key, file, turns, tools);
        self.finish_coordination(&run.id).await?;
        self.progress(&run.id, thread, "run.cancelled").await?;
        Ok(receipt)
    }
}
