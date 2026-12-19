import { randomUUID } from "node:crypto";
import * as v from "vscode";
import type { Target } from "./review";

type Plan = {
  responsibility_id: string;
  actor_id: string;
  prompt: string;
  revision: number;
  active: boolean;
  blocked?: string;
  running_run_id?: string;
  trigger: { kind: string };
  allow_drafts: boolean;
  next_at?: number;
  last?: {
    run_id?: string;
    run_thread_id?: string;
    status: string;
    revision: number;
    occurrence_id: string;
    coalesced: number;
    denial?: string;
  };
};

async function create(target: Target, thread_id: string) {
  const { wire, file, check } = target;
  const {
    actors,
  }: {
    actors: {
      actor_id: string;
      name?: string;
      model: string | null;
      allow_schedules: boolean;
      allow_drafts: boolean;
    }[];
  } = await wire.request("jobs.actors");
  const profiles = actors
    .filter((a) => a.allow_schedules)
    .flatMap((a) => {
      const profile = [a.actor_id, a.model].filter(Boolean).join(" · ");
      const read = {
        label: a.name ?? a.actor_id,
        actor_id: a.actor_id,
        description: profile + " · read only",
        allow_drafts: false,
      };
      return a.allow_drafts
        ? [
            read,
            {
              ...read,
              description: profile + " · draft in a child Thread",
              allow_drafts: true,
            },
          ]
        : [read];
    });
  if (!profiles.length)
    throw Error("Set allow_schedules on an agent profile on the owner first.");
  const actor = await v.window.showQuickPick(profiles, {
    title: "Choose the agent and permissions",
  });
  if (!actor) return;
  const { items }: { items: { template_id: string; prompt: string }[] } =
    await wire.request("jobs.responsibility.templates");
  const template = await v.window.showQuickPick(
    items.map((t) => ({ label: t.template_id, detail: t.prompt })),
    { title: "Choose a responsibility template" },
  );
  if (!template) return;
  const choice = await v.window.showQuickPick(
    [
      { label: "Manual only", trigger: { kind: "manual" } },
      {
        label: "After file changes · 30 seconds quiet",
        trigger: { kind: "on_change", debounce_seconds: 30 },
      },
      {
        label: "Every 24 hours",
        trigger: { kind: "interval", every_seconds: 86400 },
      },
      {
        label: "Friday at 09:00 · choose time zone",
        trigger: { kind: "weekly", weekday: 5, hour: 9, minute: 0 },
      },
    ],
    { title: "Save an inactive responsibility" },
  );
  if (!choice) return;
  let timezone;
  if (choice.trigger.kind === "weekly") {
    timezone = (
      await v.window.showInputBox({
        prompt: "IANA time zone",
        value: Intl.DateTimeFormat().resolvedOptions().timeZone,
      })
    )?.trim();
    if (!timezone) return;
  }
  check();
  await wire.request("jobs.responsibility.set", {
    op_id: randomUUID(),
    thread_id,
    file_id: file,
    actor_id: actor.actor_id,
    template_id: template.label,
    trigger: timezone ? { ...choice.trigger, timezone } : choice.trigger,
    allow_drafts: actor.allow_drafts,
    expected_revision: 0,
  });
  void v.window.showInformationMessage(
    "Saved inactive. Reopen Manage Responsibilities to run once or activate.",
  );
}

export async function responsibilities(target: Target) {
  const { wire, file, check } = target;
  const { thread_id } = await wire.request("thread.read");
  const plans: Plan[] = [];
  let after = 0;
  for (;;) {
    const page = await wire.request("jobs.responsibility.list", {
      thread_id,
      file_id: file,
      after,
    });
    plans.push(...page.items);
    if (page.done) break;
    after = page.next;
  }
  const selection = await v.window.showQuickPick(
    [
      { label: "New responsibility", plan: undefined },
      ...plans.map((plan) => ({
        label: plan.actor_id + " · " + plan.trigger.kind,
        description:
          (plan.blocked || (plan.active ? "active" : "inactive")) +
          " · " +
          (plan.last?.status ?? "never run") +
          (plan.active && !plan.blocked && plan.next_at
            ? " · next " + new Date(plan.next_at * 1000).toLocaleString()
            : ""),
        detail: plan.prompt,
        plan,
      })),
    ],
    { title: "Responsibilities for " + target.path },
  );
  if (!selection) return;
  const plan = selection.plan;
  if (!plan) return create(target, thread_id);
  const last = plan.last;
  const actions: { label: string; method: string }[] = [];
  if (last) actions.push({ label: "Inspect latest result", method: "inspect" });
  if (plan.active || plan.running_run_id)
    actions.push({ label: "Pause and cancel any active run", method: "pause" });
  if (!plan.running_run_id) {
    actions.push({ label: "Run once", method: "run" });
    if (!plan.active && plan.trigger.kind !== "manual")
      actions.push({ label: "Activate", method: "activate" });
    if (last?.revision === plan.revision)
      actions.push({
        label: "Approve revised instructions",
        method: "approve_feedback",
      });
  }
  const action = await v.window.showQuickPick(actions, {
    title: plan.actor_id + " · " + JSON.stringify(plan.trigger),
  });
  if (!action) return;
  if (action.method === "inspect" && last) {
    const result = last.run_id
      ? await wire.request("jobs.get", {
          thread_id: last.run_thread_id,
          run_id: last.run_id,
        })
      : undefined;
    const content = [
      plan.actor_id + " · " + last.status + " · revision " + last.revision,
      "Earlier triggers combined: " + last.coalesced,
      last.denial ?? result?.answer ?? "",
      result?.draft ? "Inspect the draft with Review Child Changes." : "",
    ].join("\n");
    return v.window.showTextDocument(
      await v.workspace.openTextDocument({ content, language: "plaintext" }),
    );
  }
  let correction;
  if (action.method === "approve_feedback") {
    const prompt = await v.window.showInputBox({
      prompt: "Replace the instructions for future runs",
      value: plan.prompt,
    });
    if (!prompt?.trim() || prompt === plan.prompt) return;
    correction = { prompt, occurrence_id: last?.occurrence_id };
  }
  if (action.method !== "pause") {
    const confirm = await v.window.showWarningMessage(
      action.label + " for " + target.path + "?",
      {
        modal: true,
        detail: [
          plan.actor_id + " may receive this file and its history.",
          plan.allow_drafts ? "Drafts require human review." : "Read only.",
          action.method === "run" ? "One run" : JSON.stringify(plan.trigger),
          correction?.prompt ?? plan.prompt,
        ].join("\n"),
      },
      "Confirm",
    );
    if (confirm !== "Confirm") return;
  }
  check();
  const receipt = await wire.request("jobs.responsibility." + action.method, {
    op_id: randomUUID(),
    thread_id,
    responsibility_id: plan.responsibility_id,
    expected_revision: plan.revision,
    ...correction,
  });
  void v.window.showInformationMessage(
    "Teammates · " +
      (receipt.denial ||
        receipt.blocked ||
        receipt.status ||
        (receipt.active ? "active" : "inactive")),
  );
}
