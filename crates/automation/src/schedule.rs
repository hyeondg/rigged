use std::time::{Duration, SystemTime, UNIX_EPOCH};

use store::StagedFork;
use store::schedule::{Admission, Occurrence, Plan, Slot, Trigger};
use tokio::time::{Interval, MissedTickBehavior};

use super::*;

const TEMPLATES: [(&str, &str); 2] = [
    (
        "reliability",
        "Review the assigned file for retry, cancellation and failure-handling regressions. Cite the exact evidence. If a correction is necessary and drafting is allowed, propose a minimal patch for human review.",
    ),
    (
        "explain_change",
        "Inspect the assigned file and its edit provenance. Explain the latest change, cite the relevant Delta IDs and distinguish observations from hypotheses.",
    ),
];

fn clock() -> Result<i64> {
    Ok(i64::try_from(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
    )?)
}

fn prompt(input: &Value) -> Result<String> {
    let text = input["prompt"]
        .as_str()
        .context("invalid_params: prompt required")?;
    ensure!(
        !text.trim().is_empty() && text.len() <= 65536 && !text.contains('\0'),
        "invalid_params: invalid responsibility prompt"
    );
    Ok(text.to_owned())
}

fn fields(input: &Value, extra: &[&str]) -> Result<()> {
    ensure!(
        input
            .as_object()
            .is_some_and(|map| map.keys().all(|field| matches!(
                field.as_str(),
                "op_id" | "thread_id" | "responsibility_id" | "expected_revision"
            ) || extra.contains(&field.as_str()))),
        "invalid_params: unexpected responsibility parameters"
    );
    Ok(())
}

struct Prepared {
    profile: Profile,
    context: Value,
    capture: store::WorkspaceCapture,
    fork: Option<StagedFork>,
}

impl Service {
    pub(crate) fn schedule_timer(&self) -> Result<(Interval, i64)> {
        let mut timer = tokio::time::interval(Duration::from_secs(1));
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        Ok((timer, self.store.schedule_head()?))
    }

    pub(crate) async fn poll_schedule(&mut self, cursor: &mut i64) -> Result<()> {
        let now = clock()?;
        let mut capacity = self.store.schedule_capacity()?;
        if capacity > 0 {
            for (plan, slot) in self.store.due_plans(now)? {
                match self.dispatch_occurrence(&plan, slot, now, None) {
                    Ok(receipt) if receipt["status"] == "running" => {
                        capacity -= 1;
                        if capacity == 0 {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(error) => eprintln!(
                        "could not admit responsibility {}: {error:#}",
                        plan.responsibility_id
                    ),
                }
            }
        }
        if self.store.schedule_head()? > *cursor {
            let page = self.store.schedule_events(None, None, *cursor)?;
            for event in page["items"].as_array().context("missing notifications")? {
                let mut event = event.clone();
                event["default_thread"] =
                    json!(event["thread_id"] == self.workspace.primary().id().to_string());
                self.emit("jobs.schedule_progress", event).await?;
            }
            *cursor = page["next"]
                .as_i64()
                .context("missing notification cursor")?;
        }
        Ok(())
    }

    fn scheduled_profile(&self, actor: &str) -> Result<&Profile> {
        self.agents
            .get(actor)
            .filter(|profile| profile.allow_schedules)
            .context("permission_denied: profile does not permit scheduled work")
    }

    pub(crate) async fn responsibility_request(&mut self, request: &Request) -> Result<Value> {
        let input = &request.params;
        let method = request.method;
        if method == JobMethod::ResponsibilityTemplates {
            return Ok(
                json!({"items":TEMPLATES.iter().map(|(id,prompt)|json!({"template_id":id,"prompt":prompt})).collect::<Vec<_>>() }),
            );
        }
        let thread = string(input, "thread_id")?;
        let id = input
            .get("responsibility_id")
            .map(|_| string(input, "responsibility_id"))
            .transpose()?;
        let after = input.get("after").map_or(Ok(0), |v| {
            v.as_i64()
                .filter(|n| *n >= 0)
                .context("invalid_params: invalid cursor")
        })?;
        match method {
            JobMethod::ResponsibilityList => {
                return self.store.plans(
                    thread,
                    input
                        .get("file_id")
                        .map(|_| string(input, "file_id"))
                        .transpose()?,
                    after,
                );
            }
            JobMethod::ResponsibilityEvents => {
                return self.store.schedule_events(Some(thread), id, after);
            }
            JobMethod::ResponsibilityGet => {
                let id = id.context("invalid_params: missing responsibility_id")?;
                if let Some(rev) = input.get("revision") {
                    return self.store.plan_revision(
                        thread,
                        id,
                        rev.as_i64().context("invalid_params: expected revision")?,
                    );
                }
                return self.store.plan_view(&self.store.plan(thread, id)?);
            }
            JobMethod::ResponsibilitySet
            | JobMethod::ResponsibilityActivate
            | JobMethod::ResponsibilityPause
            | JobMethod::ResponsibilityRun
            | JobMethod::ResponsibilityApproveFeedback => {}
            _ => bail!("unknown_method: unsupported responsibility command"),
        }
        let command = command(request, thread)?;
        if let Some(saved) = self.store.task_replay(&command)? {
            return Ok(saved);
        }
        let expected = input["expected_revision"]
            .as_i64()
            .context("invalid_params: expected_revision required")?;
        let existing = id.map(|id| self.store.plan(thread, id)).transpose()?;
        ensure!(
            existing.as_ref().map_or(0, |plan| plan.revision) == expected,
            "stale_revision: responsibility changed"
        );
        let now = clock()?;
        let mut plan = if method == JobMethod::ResponsibilitySet {
            fields(
                input,
                &[
                    "file_id",
                    "actor_id",
                    "prompt",
                    "template_id",
                    "trigger",
                    "allow_drafts",
                ],
            )?;
            let actor = string(input, "actor_id")?;
            let allow_drafts = input.get("allow_drafts").map_or(Ok(false), |value| {
                value.as_bool().context("invalid_params: expected boolean")
            })?;
            let file = string(input, "file_id")?;
            let document = self.workspace.thread(thread)?.document(file, None)?;
            let profile = self.scheduled_profile(actor)?;
            let revision = profile.revision()?;
            ensure!(
                !allow_drafts
                    || profile
                        .grants
                        .decision(Permission::ProposeEdit, document.path_str()?)
                        != protocol::ToolPermissionMode::Deny,
                "permission_denied: drafts disabled"
            );
            ensure!(
                document.path_candidates.len() == 1
                    && !document.retired
                    && document.byte_length() <= 256 * 1024,
                "invalid_params: expected a live unambiguous file of up to 256 KiB"
            );
            let template = input
                .get("template_id")
                .map(|_| string(input, "template_id"))
                .transpose()?;
            let text = if let Some(name) = template {
                ensure!(
                    input.get("prompt").is_none(),
                    "invalid_params: use one template or prompt"
                );
                TEMPLATES
                    .iter()
                    .find(|(id, _)| *id == name)
                    .context("invalid_params: unknown template")?
                    .1
                    .to_owned()
            } else {
                prompt(input)?
            };
            Plan {
                responsibility_id: id
                    .map(|value| protocol::ResponsibilityId::parse(value, "responsibility_id"))
                    .transpose()?
                    .unwrap_or_else(protocol::ResponsibilityId::random),
                revision: expected,
                thread_id: protocol::ThreadId::parse(thread, "thread_id")?,
                file_id: protocol::DocumentId::parse(file, "file_id")?,
                actor_id: actor.to_owned(),
                profile_revision: revision,
                owner: json!(self.workspace.store().local_actor()),
                prompt: text,
                template_id: template.map(str::to_owned),
                trigger: params(&input["trigger"])?,
                allow_drafts,
                active: false,
                feedback_from: None,
            }
        } else {
            let mut plan = existing.context("invalid_params: responsibility_id required")?;
            if method == JobMethod::ResponsibilityApproveFeedback {
                fields(input, &["occurrence_id", "prompt"])?;
                plan.prompt = prompt(input)?;
                plan.template_id = None;
                plan.feedback_from = Some(protocol::OccurrenceId::parse(
                    string(input, "occurrence_id")?,
                    "occurrence_id",
                )?);
            } else {
                fields(input, &[])?;
                match method {
                    JobMethod::ResponsibilityRun => {
                        ensure!(
                            self.store.schedule_capacity()? > 0,
                            "busy: scheduled worker capacity reached"
                        );
                        return self.dispatch_occurrence(
                            &plan,
                            Slot::manual(&command.fingerprint, now),
                            now,
                            Some(&command),
                        );
                    }
                    JobMethod::ResponsibilityActivate => {
                        ensure!(
                            !plan.active && !matches!(plan.trigger, Trigger::Manual),
                            "invalid_state: expected an inactive automatic schedule"
                        );
                        ensure!(
                            self.scheduled_profile(&plan.actor_id)?.revision()?
                                == plan.profile_revision,
                            "stale_revision: profile changed, review the definition"
                        );
                        plan.active = true;
                    }
                    JobMethod::ResponsibilityPause => plan.active = false,
                    _ => bail!("unknown_method: unsupported responsibility command"),
                }
            }
            plan
        };
        plan.revision = expected.checked_add(1).context("revision exhausted")?;
        plan.owner = json!(self.workspace.store().local_actor());
        let (receipt, cancelled) = self.store.save_plan(&command, &plan, method, now)?;
        if let Some(id) = cancelled {
            let run = RunId::parse(&id, "run_id")?;
            self.forget_confirmations(&run);
            self.tasks.remove(&run);
            let context = self.store.run_context(&id)?;
            self.progress(&id, string(&context, "thread_id")?, "run.cancelled")
                .await?;
        }
        Ok(receipt)
    }

    fn dispatch_occurrence(
        &mut self,
        plan: &Plan,
        slot: Slot,
        now: i64,
        command: Option<&Command>,
    ) -> Result<Value> {
        let source_frontiers = match &slot.frontiers {
            Some(frontiers) => frontiers.clone(),
            None => protocol::encode_frontiers(
                &self
                    .workspace
                    .thread(&plan.thread_id.to_string())?
                    .current_frontiers(),
            ),
        };
        let occurrence = Occurrence {
            id: protocol::OccurrenceId::random(),
            task: protocol::TaskId::random(),
            source_frontiers,
            plan,
            slot,
            now,
        };
        let prepared = match self.prepare_occurrence(&occurrence)? {
            Admission::Approved(prepared) => prepared,
            Admission::Denied(code) => {
                return Ok(self
                    .store
                    .admit_occurrence(&occurrence, command, Admission::Denied(code))?
                    .0);
            }
        };
        let input = TaskInput {
            capture: prepared.capture,
            actor_id: plan.actor_id.clone(),
            prompt: plan.prompt.clone(),
            context: &prepared.context,
        };
        let (receipt, run) = self.store.admit_occurrence(
            &occurrence,
            command,
            Admission::Approved((input, prepared.fork)),
        )?;
        self.launch_task(
            run.context("missing scheduled run")?,
            prepared.profile,
            plan.file_id,
            8,
            16,
        )?;
        Ok(receipt)
    }

    fn prepare_occurrence(&mut self, occurrence: &Occurrence<'_>) -> Result<Admission<Prepared>> {
        let plan = occurrence.plan;
        let Ok(profile) = self.scheduled_profile(&plan.actor_id) else {
            return Ok(Admission::Denied("permission_denied"));
        };
        if profile.revision()? != plan.profile_revision {
            return Ok(Admission::Denied("profile_changed"));
        }
        if !profile.available() {
            return Ok(Admission::Denied("credential_unavailable"));
        };
        let mut profile = profile.clone();
        profile.restrict(0);
        profile.grants.allow_drafts &= plan.allow_drafts;
        let actor = self
            .workspace
            .store()
            .agent_actor(&plan.actor_id, profile.name.as_deref())
            .with_grants(profile.grants.clone());
        let branch = self.workspace.thread(&plan.thread_id.to_string())?;
        let document = branch.document(
            &plan.file_id.to_string(),
            Some(&occurrence.source_frontiers),
        )?;
        if document.retired
            || document.path_candidates.len() != 1
            || document.byte_length() > 256 * 1024
        {
            return Ok(Admission::Denied("file_unavailable"));
        }
        if validate_source_path(&self.root, document.path_str()?).is_err() {
            return Ok(Admission::Denied("path_unavailable"));
        }
        profile.grants.scope_to_path(document.path_str()?);
        let fork = if actor.grants.enabled(Permission::ProposeEdit) {
            Some(branch.stage_fork(
                branch.publication(&document.version.frontiers)?,
                actor.clone(),
            )?)
        } else {
            None
        };
        let (thread, frontiers) = match &fork {
            Some(child) => (
                protocol::ThreadId::parse(string(child.receipt(), "thread_id")?, "thread_id")?,
                child.receipt()["frontiers"]
                    .as_str()
                    .context("missing child frontiers")?,
            ),
            None => (plan.thread_id, occurrence.source_frontiers.as_str()),
        };
        let context = json!({"actor":actor,"task_id":occurrence.task,"revision":0,"thread_id":thread,"file_id":plan.file_id,"frontiers":frontiers,
            "path":document.path,"content_hash":document.content_hash,"profile_revision":plan.profile_revision,
            "model":profile.model(),"limits":{"max_model_calls":8,"max_tool_calls":16,"max_delegations":0},
            "responsibility":{"responsibility_id":plan.responsibility_id,"revision":plan.revision,
                "occurrence_id":occurrence.id,"source_frontiers":occurrence.source_frontiers,"thread_id":plan.thread_id,
                "slot":occurrence.slot.key,"delta_id":occurrence.slot.delta}});
        Ok(Admission::Approved(Prepared {
            profile,
            context,
            capture: Self::workspace_capture(&document, fork.as_ref())?,
            fork,
        }))
    }
}
