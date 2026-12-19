#[path = "schedule.rs"]
mod schedule;
use agent::Profile;
use protocol::Run;
use store::task::{Command, Invocation, Outcome, TaskInput, handle};
use tokio::sync::oneshot;
use workspace::Actor;

use super::*;

impl Service {
    fn actors(&self) -> Result<Value> {
        let actors = self.agents.profiles()
            .map(|(actor_id, profile)| {
                let actor = self.workspace.store().agent_actor(actor_id, profile.name.as_deref())
                    .with_grants(profile.grants.clone());
                Ok(json!({"actor_id":actor_id,"name":actor.name,"id":actor.id,"model":profile.model(),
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
    op_id: protocol::OperationId,
    actor_id: String,
    thread_id: protocol::ThreadId,
    file_id: protocol::DocumentId,
    frontiers: String,
    prompt: String,
    #[serde(default)]
    limits: Limits,
    #[serde(default)]
    delegate_drafts_only: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Patch {
    read_receipt: String,
    text: String,
    reason: String,
}

enum Input {
    Coordinate {
        actor: String,
        prompt: String,
        name: Option<String>,
    },
    Read(String),
    Memory(String),
    Propose(Patch),
    Invalid,
    Forbidden,
}

impl Input {
    fn decode(call: &Invocation) -> Self {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct File {
            file_id: String,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Peer {
            actor_id: String,
            question: String,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Child {
            actor_id: String,
            task: String,
            name: Option<String>,
        }
        let args = call.arguments.clone();
        match call.name.as_str() {
            "read_file" => serde_json::from_value::<File>(args).map(|f| Self::Read(f.file_id)),
            "memory_for_file" => {
                serde_json::from_value::<File>(args).map(|f| Self::Memory(f.file_id))
            }
            "propose_patch" => serde_json::from_value(args).map(Self::Propose),
            "message" => serde_json::from_value::<Peer>(args).map(|q| Self::Coordinate {
                actor: q.actor_id,
                prompt: q.question,
                name: None,
            }),
            "spawn_agent" => serde_json::from_value::<Child>(args).map(|c| Self::Coordinate {
                actor: c.actor_id,
                prompt: c.task,
                name: c.name,
            }),
            _ => return Self::Forbidden,
        }
        .unwrap_or(Self::Invalid)
    }
}

pub(super) struct Waiter {
    parent: RunId,
    generation: String,
    invocation: Invocation,
    reply: oneshot::Sender<Result<Value>>,
}

enum Dispatch {
    Immediate(Value),
    Waiting {
        child: RunId,
        invocation: Invocation,
    },
}

pub(super) struct RequestMessage {
    run_id: RunId,
    generation: String,
    call: Invocation,
    input: Input,
    reply: oneshot::Sender<Result<Value>>,
}

pub(super) fn command(request: &Request, thread: &str) -> Result<Command> {
    let operation = string(&request.params, "op_id")?;
    let bytes = serde_json::to_vec(&(request.method.as_str(), &request.params))?;
    Ok(Command {
        thread: protocol::ThreadId::parse(thread, "thread_id")?,
        operation: protocol::OperationId::parse(operation, "op_id")?,
        fingerprint: format!("{:x}", Sha256::digest(bytes)),
    })
}

impl Service {
    pub(super) async fn task_request(&mut self, request: &Request) -> Result<Value> {
        let input = &request.params;
        if request.method == JobMethod::Actors {
            return self.actors();
        }
        let thread = string(input, "thread_id")?;
        if request.method == JobMethod::Submit {
            let command = command(request, thread)?;
            if let Some(receipt) = self.store.task_replay(&command)? {
                return Ok(receipt);
            }
            return self.submit_context(command, input.clone(), Value::Null, None);
        }
        let id = string(input, "run_id")?;
        let (run, context) = self.task_run(id)?;
        ensure!(
            context["thread_id"] == thread,
            "thread_mismatch: run belongs to another Thread"
        );
        match request.method {
            JobMethod::Handoff | JobMethod::Accept => self.handoff(request, &run, &context).await,
            JobMethod::Get => {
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
                if let Some(draft) = drafts.iter().find(|draft| draft.run_id == run.id) {
                    view["draft"] = self.proposal_view(draft)?;
                }
                Ok(view)
            }
            JobMethod::Events => {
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
            JobMethod::Cancel => {
                let command = command(request, thread)?;
                if let Some(receipt) = self.store.task_replay(&command)? {
                    return Ok(receipt);
                }
                let receipt =
                    self.store
                        .cancel_task(&command, id, string(input, "generation")?, &context)?;
                self.forget_confirmations(&run.id);
                self.tasks.remove(&run.id);
                self.finish_coordination(&run.id).await?;
                self.assignment_result(id, &context).await?;
                self.progress(id, thread, "run.cancelled").await?;
                Ok(receipt)
            }
            _ => bail!("unknown_method: unsupported task command"),
        }
    }

    fn task_run(&self, id: &str) -> Result<(Run, Value)> {
        let run = self.store.get_run(id)?;
        ensure!(self.store.is_task_run(id)?, "not_found: unknown task run");
        Ok((run, self.store.run_context(id)?))
    }

    pub(super) fn submit_context(
        &mut self,
        command: Command,
        mut input: Value,
        page: Value,
        annotation: Option<&str>,
    ) -> Result<Value> {
        input["op_id"] = json!(command.operation);
        input["thread_id"] = json!(command.thread);
        self.start_task(command, params(&input)?, page, annotation)
    }

    fn start_task(
        &mut self,
        command: Command,
        input: Start,
        page: Value,
        annotation: Option<&str>,
    ) -> Result<Value> {
        ensure!(
            input.op_id == command.operation
                && !input.prompt.trim().is_empty()
                && input.prompt.len() <= 64 * 1024,
            "invalid_params: expected a nonempty prompt up to 64 KiB"
        );
        let mut profile = self
            .agents
            .get(&input.actor_id)
            .context("permission_denied: unknown agent profile")?
            .clone();
        ensure!(
            profile.available(),
            "unavailable: missing provider credential"
        );
        let limit = input.limits.max_delegations.unwrap_or(0);
        ensure!(
            limit <= 3,
            "invalid_params: delegation limit exceeds policy"
        );
        let revision = profile.revision()?;
        profile.restrict(limit);
        let turns = input.limits.max_model_calls.unwrap_or(8);
        let tools = input.limits.max_tool_calls.unwrap_or(16);
        ensure!(
            (1..=8).contains(&turns) && tools <= 16,
            "invalid_params: task run limits exceed policy"
        );
        let document = self
            .workspace
            .thread(&input.thread_id.to_string())?
            .document(&input.file_id.to_string(), Some(&input.frontiers))?;
        ensure!(
            protocol::encode_frontiers(&document.version.frontiers) == input.frontiers
                && document.path_candidates.len() == 1
                && !document.retired,
            "invalid_params: require one live, unambiguous file at the pinned frontiers"
        );
        ensure!(
            document.byte_length() <= 256 * 1024,
            "budget_exceeded: task file exceeds 256 KiB"
        );
        profile.grants.scope_to_path(document.path_str()?);
        let allow_subagent_drafts = profile.grants.allow_drafts && !profile.subagents.is_empty();
        profile.grants.allow_drafts &= !input.delegate_drafts_only;
        let actor = self
            .workspace
            .store()
            .agent_actor(&input.actor_id, profile.name.as_deref())
            .with_grants(profile.grants.clone());
        let mut context = json!({"actor":actor,"task_id":protocol::TaskId::random(),"revision":0,"thread_id":input.thread_id,"file_id":input.file_id,"frontiers":input.frontiers,
            "path":document.path,"content_hash":document.content_hash,"profile_revision":revision,
            "peers":profile.peers,"subagents":profile.subagents,"model":profile.model(),
            "allow_subagent_drafts":allow_subagent_drafts,
            "limits":{"max_model_calls":turns,"max_tool_calls":tools,"max_delegations":limit}});
        if !page.is_null() {
            ensure!(
                profile.grants.enabled(Permission::ReadContext)
                    && page["frontiers"] == input.frontiers,
                "permission_denied: pinned context is unavailable for this profile"
            );
            if let Some(id) = annotation {
                context["annotation_id"] = json!(id);
            }
            context["selection"] = page;
        }
        let fork = if context.get("selection").is_some()
            && actor.grants.enabled(Permission::ProposeEdit)
        {
            let branch = self.workspace.thread(&input.thread_id.to_string())?;
            let child =
                branch.stage_fork(branch.publication(&document.version.frontiers)?, actor)?;
            context["source_thread_id"] = json!(input.thread_id);
            context["thread_id"] = child.receipt()["thread_id"].clone();
            context["frontiers"] = child.receipt()["frontiers"].clone();
            Some(child)
        } else {
            None
        };
        let capture = Self::workspace_capture(&document, fork.as_ref())?;
        let (run, receipt) = self.store.start_scoped_task(
            &command,
            TaskInput {
                capture,
                actor_id: input.actor_id,
                prompt: input.prompt,
                context: &context,
            },
            fork,
        )?;
        self.launch_task(run, profile, input.file_id, turns, tools)?;
        Ok(receipt)
    }

    fn launch_task(
        &mut self,
        run: Run,
        profile: Profile,
        file_id: protocol::DocumentId,
        turns: usize,
        tools: usize,
    ) -> Result<()> {
        let input = AgentInput {
            actor: run.agent()?.clone(),
            snapshot: self.store.snapshot(&run.snapshot_id)?,
            prompt: run.prompt.clone(),
            agent_id: run.agent_id.clone(),
            workspace_context: self.store.run_context(&run.id.to_string())?["selection"].take(),
            task: agent::Task {
                run_id: run.id,
                file_id,
                turns,
                tools,
                peers: profile.peers.clone(),
                subagents: profile.subagents.clone(),
            },
        };
        self.launch_agent(&run, profile, input);
        Ok(())
    }

    pub(super) async fn progress(&self, id: &str, thread: &str, kind: &str) -> Result<()> {
        self.emit(
            "jobs.progress",
            json!({"thread_id":thread,"default_thread":thread==self.workspace.primary().id().to_string(),
            "run_id":id,"kind":kind}),
        )
        .await
    }

    pub(super) async fn invoke(
        &mut self,
        run_id: RunId,
        generation: String,
        call: agent::Call,
        turn: usize,
        reply: oneshot::Sender<Result<Value>>,
    ) -> Result<()> {
        use protocol::ToolPermissionMode;
        let call = Invocation {
            turn,
            name: call.name,
            arguments: call.arguments,
            call_id: call.call_id,
        };
        let message = RequestMessage {
            run_id,
            generation,
            input: Input::decode(&call),
            call,
            reply,
        };
        let call = &message.call;
        let input = &message.input;
        {
            let (run, context) = self.task_run(&message.run_id.to_string())?;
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
                    ToolPermissionMode::Deny => return self.execute_tool(message, false).await,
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
                                confirmation::Invocation::Task(Box::new(message)),
                            )
                            .await;
                    }
                }
            }
        }
        self.execute_tool(message, true).await
    }

    pub(super) async fn execute_tool(
        &mut self,
        mut message: RequestMessage,
        allowed: bool,
    ) -> Result<()> {
        if message.reply.is_closed() {
            return Ok(());
        }
        if !allowed {
            message.input = Input::Forbidden;
        }
        let RequestMessage {
            run_id,
            generation,
            call,
            input,
            reply,
        } = message;
        let result = self
            .task_action(&run_id.to_string(), &generation, call, input)
            .await;
        match result {
            Ok((thread, kind, Dispatch::Waiting { child, invocation })) => {
                self.waiting_peers.insert(
                    child,
                    Waiter {
                        parent: run_id,
                        generation,
                        invocation,
                        reply,
                    },
                );
                self.progress(&run_id.to_string(), &thread, kind).await
            }
            Ok((thread, kind, Dispatch::Immediate(value))) => {
                // A timeout can drop the receiver after the transaction has committed.
                drop(reply.send(Ok(value)));
                self.progress(&run_id.to_string(), &thread, kind).await
            }
            Err(error) => {
                drop(reply.send(Err(error)));
                Ok(())
            }
        }
    }

    async fn task_action(
        &mut self,
        id: &str,
        generation: &str,
        call: Invocation,
        input: Input,
    ) -> Result<(String, &'static str, Dispatch)> {
        let (run, context) = self.task_run(id)?;
        ensure!(
            run.generation == generation && run.status == "running",
            "stale_generation: inactive task run"
        );
        let thread = string(&context, "thread_id")?.to_owned();
        if let Input::Coordinate {
            actor,
            prompt,
            name,
        } = input
        {
            let dispatch = self.coordinate(&run, &context, call, actor, prompt, name)?;
            let kind = if matches!(dispatch, Dispatch::Waiting { .. }) {
                "coordination.started"
            } else {
                "tool.result"
            };
            return Ok((thread, kind, dispatch));
        }
        let outcome = self.task_tool(&run, &context, input).await?;
        let value = self
            .store
            .invocation_result(id, generation, &call, outcome)?;
        Ok((thread, "tool.result", Dispatch::Immediate(value)))
    }

    pub(super) async fn finish_task(
        &mut self,
        id: &str,
        generation: &str,
        output: Result<AgentOutput>,
    ) -> Result<()> {
        let (run, context) = self.task_run(id)?;
        if run.status != "running" || run.generation != generation {
            return Ok(());
        }
        let result = match output {
            Ok(output) => self
                .store
                .complete_run(id, generation, &output.answer, &output.messages)
                .map(|_| "run.completed"),
            Err(error) => self
                .store
                .fail_run(
                    id,
                    generation,
                    &error.to_string().chars().take(4096).collect::<String>(),
                )
                .map(|_| "run.failed"),
        };
        let kind = match result {
            Ok(kind) => kind,
            Err(error) if is_fenced(&error) => return Ok(()),
            Err(_) => {
                self.store
                    .fail_run(id, generation, "storage_error: unable to complete run")?;
                "run.failed"
            }
        };
        self.finish_coordination(&run.id).await?;
        self.assignment_result(id, &context).await?;
        self.progress(id, string(&context, "thread_id")?, kind)
            .await
    }

    async fn assignment_result(&self, id: &str, context: &Value) -> Result<()> {
        let Some(annotation) = context.get("annotation_id") else {
            return Ok(());
        };
        let run = self.store.get_run(id)?;
        let draft = run.status == "completed"
            && self
                .store
                .proposals(&run.session_id)?
                .iter()
                .any(|proposal| proposal.run_id == run.id && proposal.status == "proposed");
        self.emit(
            "jobs.assignment_updated",
            json!({
                "id":context["task_id"],
                "annotation_id": annotation,
                "agent_id":run.agent_id,
                "run_id":id,
                "thread_id":context["thread_id"],
                "status":run.status,
                "has_draft":draft
            }),
        )
        .await
    }

    async fn task_tool(&mut self, run: &Run, context: &Value, input: Input) -> Result<Outcome> {
        let file = string(context, "file_id")?;
        let thread = string(context, "thread_id")?;
        let frontiers = context["frontiers"]
            .as_str()
            .context("missing pinned frontiers")?;
        let actor = run.agent()?;
        match input {
            Input::Read(id) | Input::Memory(id) if id != file => {
                Ok(Outcome::Denied("permission_denied"))
            }
            Input::Read(_) if actor.grants.enabled(Permission::ReadFile) => {
                let snapshot = self.store.snapshot(&run.snapshot_id)?;
                Ok(Outcome::Read(
                    json!({"thread_id":thread,"frontiers":frontiers,"file_id":file,
                    "path":snapshot.path,"content_hash":snapshot.blob_hash(),"text":snapshot.text()}),
                ))
            }
            Input::Memory(_) if actor.grants.enabled(Permission::ReadContext) => {
                let page = self.file_memory(thread, file, frontiers).await?;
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
                    json!({"thread_id":thread,"frontiers":frontiers,"file_id":file,
                    "evidence":evidence,"discussion_ids":item["discussion_ids"]}),
                ))
            }
            Input::Propose(patch) if actor.grants.enabled(Permission::ProposeEdit) => {
                let branch = self.workspace.thread(thread)?;
                let current = branch.document(file, None)?;
                if current.retired
                    || current.path_candidates.len() != 1
                    || context["path"] != current.path_str()?
                    || context["content_hash"] != current.content_hash
                    || branch.validate_text_base(file, frontiers).is_err()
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
                    read_receipt: match protocol::InvocationReceiptId::parse(
                        &patch.read_receipt,
                        "read_receipt",
                    ) {
                        Ok(id) => id,
                        Err(_) => return Ok(Outcome::Denied("read_receipt_required")),
                    },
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
                .invocation_result(
                    &parent.id.to_string(),
                    &parent.generation,
                    &call,
                    Outcome::Denied(code),
                )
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
        if self.store.dependents(&parent.id.to_string())?.len() >= limit {
            return deny(&mut self.store, "budget_exceeded");
        }
        let Some(mut profile) = self.agents.get(actor.as_str()).cloned() else {
            return deny(&mut self.store, "permission_denied");
        };
        if !profile.available() {
            return deny(&mut self.store, "unavailable");
        };
        let profile_revision = profile.revision()?;
        let author = parent.agent()?;
        let thread = string(context, "thread_id")?;
        let file = string(context, "file_id")?.to_owned();
        let frontiers = context["frontiers"]
            .as_str()
            .context("missing pinned frontiers")?;
        let profile_actor = self
            .workspace
            .store()
            .agent_actor(&actor, profile.name.as_deref());
        let branch = self.workspace.thread(thread)?;
        let document = branch.document(&file, Some(frontiers))?;

        let (identity, mut child_actor, fork) = if spawn {
            let child = author.delegated_agent(name.as_deref().unwrap_or(&profile_actor.name))?;
            (
                format!("subagent:{}", child.id),
                child,
                Some(branch.stage_fork(
                    branch.publication(&document.version.frontiers)?,
                    author.clone(),
                )?),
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
            json!(protocol::TaskId::random())
        } else {
            context["task_id"].clone()
        };
        let child_context = json!({
            "task_id":task,"revision":if spawn {json!(0)} else {context["revision"].clone()},
            "thread_id":scope["thread_id"],"frontiers":scope["frontiers"],"file_id":file,
            "path":document.path,"content_hash":document.content_hash,"profile_revision":profile_revision,
            "actor":child_actor,"profile_actor_id":actor,"model":profile.model(),
            "limits":{"max_model_calls":turns,"max_tool_calls":tools,"max_delegations":0},
            "parent":{"task_id":context["task_id"],"run_id":parent.id,"generation":parent.generation,"actor_id":parent.agent_id,
                "thread_id":thread,"call_id":call.call_id,"kind":call.name}
        });
        let input = TaskInput {
            capture: Self::workspace_capture(&document, fork.as_ref())?,
            actor_id: identity,
            prompt,
            context: &child_context,
        };
        let run = self
            .store
            .start_dependent(parent, &call, input, fork, limit)?;
        let child = run.id;
        self.launch_task(
            run,
            profile,
            protocol::DocumentId::parse(&file, "file_id")?,
            turns,
            tools,
        )?;
        Ok(Dispatch::Waiting {
            child,
            invocation: call,
        })
    }

    async fn finish_coordination(&mut self, id: &RunId) -> Result<()> {
        let abandoned: Vec<_> = self
            .waiting_peers
            .iter()
            .filter(|(_, waiter)| waiter.parent == *id)
            .map(|(child, _)| *child)
            .collect();
        for child in abandoned {
            self.waiting_peers.remove(&child);
            self.forget_confirmations(&child);
            self.tasks.remove(&child);
            let context = self.store.run_context(&child.to_string())?;
            self.progress(
                &child.to_string(),
                string(&context, "thread_id")?,
                "run.cancelled",
            )
            .await?;
        }
        let Some(waiter) = self.waiting_peers.remove(id) else {
            return Ok(());
        };
        let result = self
            .store
            .dependent_result(&id.to_string())
            .and_then(|result| {
                self.store.invocation_result(
                    &waiter.parent.to_string(),
                    &waiter.generation,
                    &waiter.invocation,
                    Outcome::Reply(result),
                )
            });
        let recorded = result.is_ok();
        drop(waiter.reply.send(result));
        if recorded {
            let context = self.store.run_context(&waiter.parent.to_string())?;
            self.progress(
                &waiter.parent.to_string(),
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
        if let Some(receipt) = self.store.task_replay(&command)? {
            return Ok(receipt);
        }
        let accepting = request.method == JobMethod::Accept;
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
        let mut profile = self
            .agents
            .get(actor)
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
            self.progress(&run.id.to_string(), thread, "task.offered")
                .await?;
            return Ok(receipt);
        }
        let mut expected = offer;
        let offer_id = protocol::EventId::parse(string(input, "offer_id")?, "offer_id")?;
        expected["offer_id"] = json!(offer_id);
        ensure!(
            profile.available(),
            "unavailable: missing provider credential"
        );
        profile.restrict_to(run.agent()?.grants.clone());
        profile.grants.scope_to_path(string(context, "path")?);
        let file = string(context, "file_id")?.to_owned();
        let frontiers = context["frontiers"]
            .as_str()
            .context("missing pinned frontiers")?;
        let document = self
            .workspace
            .thread(thread)?
            .document(&file, Some(frontiers))?;
        let mut next = context.clone();
        next["revision"] = revision
            .checked_add(1)
            .context("task revision exhausted")?
            .into();
        next["predecessor"] = json!({"run_id":run.id,"actor_id":run.agent_id,"offer_id":offer_id});
        next["actor"] = json!(
            self.workspace
                .store()
                .agent_actor(actor, profile.name.as_deref())
                .with_grants(profile.grants.clone())
        );
        next["profile_revision"] = profile_revision.into();
        next["model"] = json!(profile.model());
        next.as_object_mut()
            .context("invalid handoff context")?
            .remove("grants");
        next["allow_subagent_drafts"] = false.into();
        next["peers"] = json!([]);
        next["subagents"] = json!([]);
        next["limits"]["max_delegations"] = 0.into();
        let turns = serde_json::from_value(next["limits"]["max_model_calls"].clone())?;
        let tools = serde_json::from_value(next["limits"]["max_tool_calls"].clone())?;
        let input = TaskInput {
            capture: Self::workspace_capture(&document, None)?,
            actor_id: actor.to_owned(),
            prompt: run.prompt.clone(),
            context: &next,
        };
        let (successor, receipt) = self.store.accept_handoff(&command, run, &expected, input)?;
        self.forget_confirmations(&run.id);
        self.tasks.remove(&run.id);
        self.launch_task(
            successor,
            profile,
            protocol::DocumentId::parse(&file, "file_id")?,
            turns,
            tools,
        )?;
        self.finish_coordination(&run.id).await?;
        self.progress(&run.id.to_string(), thread, "run.cancelled")
            .await?;
        Ok(receipt)
    }
}
