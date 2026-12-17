use std::time::{Duration, SystemTime, UNIX_EPOCH};

use protocol::Method;
use store::StagedFork;
use store::schedule::{Occurrence, Plan, Slot, Trigger};
use tokio::time::{Interval, MissedTickBehavior};
use uuid::Uuid;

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
    key: String,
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
                    json!(event["thread_id"] == self.workspace.primary().default_thread_id());
                self.emit("responsibility.progress", event).await?;
            }
            *cursor = page["next"]
                .as_i64()
                .context("missing notification cursor")?;
        }
        Ok(())
    }

    fn scheduled_profile(&self, actor: &str) -> Result<&Profile> {
        actor
            .strip_prefix("native:")
            .and_then(|id| self.profiles.profiles.get(id))
            .filter(|profile| profile.allow_schedules)
            .context("permission_denied: profile does not permit scheduled work")
    }

    pub(crate) async fn responsibility_request(&mut self, request: &Request) -> Result<Value> {
        let input = &request.params;
        let method = request.method;
        if method == Method::ResponsibilityTemplates {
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
            Method::ResponsibilityList => {
                return self.store.plans(
                    thread,
                    input
                        .get("file_id")
                        .map(|_| string(input, "file_id"))
                        .transpose()?,
                    after,
                );
            }
            Method::ResponsibilityEvents => {
                return self.store.schedule_events(Some(thread), id, after);
            }
            Method::ResponsibilityGet => {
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
            Method::ResponsibilitySet
            | Method::ResponsibilityActivate
            | Method::ResponsibilityPause
            | Method::ResponsibilityRun
            | Method::ResponsibilityApproveFeedback => {}
            _ => bail!("unknown_method: unsupported responsibility command"),
        }
        let command = command(request, thread)?;
        if let Some(saved) = self.store.native_replay(&command)? {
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
        let mut plan = if method == Method::ResponsibilitySet {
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
            let document = self.workspace.scoped_thread(thread)?.document(file, None)?;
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
                    .map(str::to_owned)
                    .unwrap_or_else(|| Uuid::new_v4().to_string()),
                revision: expected,
                thread_id: thread.to_owned(),
                file_id: file.to_owned(),
                actor_id: actor.to_owned(),
                profile_revision: revision,
                owner: json!(self.workspace.primary().local_actor()),
                prompt: text,
                template_id: template.map(str::to_owned),
                trigger: params(&input["trigger"])?,
                allow_drafts,
                active: false,
                feedback_from: None,
            }
        } else {
            let mut plan = existing.context("invalid_params: responsibility_id required")?;
            if method == Method::ResponsibilityApproveFeedback {
                fields(input, &["occurrence_id", "prompt"])?;
                plan.prompt = prompt(input)?;
                plan.template_id = None;
                plan.feedback_from = Some(string(input, "occurrence_id")?.to_owned());
            } else {
                fields(input, &[])?;
                match method {
                    Method::ResponsibilityRun => {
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
                    Method::ResponsibilityActivate => {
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
                    Method::ResponsibilityPause => plan.active = false,
                    _ => bail!("unknown_method: unsupported responsibility command"),
                }
            }
            plan
        };
        plan.revision = expected.checked_add(1).context("revision exhausted")?;
        plan.owner = json!(self.workspace.primary().local_actor());
        let (receipt, cancelled) = self.store.save_plan(&command, &plan, method, now)?;
        if let Some(id) = cancelled {
            self.forget_confirmations(&id);
            if let Some(worker) = self.tasks.remove(&id) {
                worker.abort();
            }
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
        command: Option<&Command<'_>>,
    ) -> Result<Value> {
        let source_version = match &slot.version {
            Some(version) => version.clone(),
            None => self
                .workspace
                .scoped_thread(&plan.thread_id)?
                .head_version()
                .to_owned(),
        };
        let occurrence = Occurrence {
            id: Uuid::new_v4().to_string(),
            task: Uuid::new_v4().to_string(),
            source_version,
            plan,
            slot,
            now,
        };
        let prepared = match self.prepare_occurrence(&occurrence)? {
            Ok(prepared) => prepared,
            Err(code) => {
                return Ok(self
                    .store
                    .admit_occurrence(&occurrence, command, Err(code))?
                    .0);
            }
        };
        let input = NativeInput {
            capture: prepared.capture,
            actor_id: plan.actor_id.clone(),
            prompt: plan.prompt.clone(),
            context: &prepared.context,
        };
        let (receipt, run) =
            self.store
                .admit_occurrence(&occurrence, command, Ok((input, prepared.fork)))?;
        self.launch_native(
            run.context("missing scheduled run")?,
            prepared.profile,
            prepared.key,
            plan.file_id.clone(),
            8,
            16,
        );
        Ok(receipt)
    }

    fn prepare_occurrence(
        &mut self,
        occurrence: &Occurrence<'_>,
    ) -> Result<Result<Prepared, &'static str>> {
        let plan = occurrence.plan;
        let Ok(profile) = self.scheduled_profile(&plan.actor_id) else {
            return Ok(Err("permission_denied"));
        };
        if profile.revision()? != plan.profile_revision {
            return Ok(Err("profile_changed"));
        }
        let Some(key) = profile.credential() else {
            return Ok(Err("credential_unavailable"));
        };
        let mut profile = profile.clone();
        profile.restrict(0);
        profile.grants.allow_drafts &= plan.allow_drafts;
        let branch = self.workspace.scoped_thread(&plan.thread_id)?;
        let document = branch.document(&plan.file_id, Some(&occurrence.source_version))?;
        if document.retired
            || document.path_candidates.len() != 1
            || document.byte_length() > 256 * 1024
        {
            return Ok(Err("file_unavailable"));
        }
        if validate_source_path(&self.root, document.path_str()?).is_err() {
            return Ok(Err("path_unavailable"));
        }
        profile.grants.scope_to_path(document.path_str()?);
        let actor = branch
            .agent_actor(&plan.actor_id, profile.name.as_deref())
            .with_grants(profile.grants.clone());
        let fork = if actor.grants.enabled(Permission::ProposeEdit) {
            Some(branch.stage_fork(&occurrence.source_version, actor.clone())?)
        } else {
            None
        };
        let (thread, version) = match &fork {
            Some(child) => (
                string(child.receipt(), "thread_id")?,
                child.receipt()["version"]
                    .as_str()
                    .context("missing child version")?,
            ),
            None => (plan.thread_id.as_str(), occurrence.source_version.as_str()),
        };
        let context = json!({"actor":actor,"task_id":occurrence.task,"revision":0,"thread_id":thread,"file_id":plan.file_id,"version":version,
            "path":document.path,"content_hash":document.content_hash,"profile_revision":plan.profile_revision,
            "model":profile.model,"limits":{"max_model_calls":8,"max_tool_calls":16,"max_delegations":0},
            "responsibility":{"responsibility_id":plan.responsibility_id,"revision":plan.revision,
                "occurrence_id":occurrence.id,"source_version":occurrence.source_version,"thread_id":plan.thread_id,
                "slot":occurrence.slot.key,"delta_id":occurrence.slot.delta}});
        Ok(Ok(Prepared {
            profile,
            key,
            context,
            capture: Self::workspace_capture(&document, fork.as_ref())?,
            fork,
        }))
    }
}
