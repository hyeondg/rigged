const { test } = require("node:test");
const assert = require("node:assert/strict");
const { registerHooks } = require("node:module");
const { pathToFileURL } = require("node:url");

exports.workspace = {
  registerTextDocumentContentProvider() {},
  onDidCloseTextDocument() {},
};
exports.ProgressLocation = { Notification: 1 };
exports.window = {
  showInputBox: async () => "Review this file",
  withProgress: async (_, run) => run({}, { isCancellationRequested: false }),
  showInformationMessage: async () => undefined,
};
const hooks = registerHooks({
  resolve(specifier, context, next) {
    if (specifier === "vscode")
      return { url: pathToFileURL(__filename).href, shortCircuit: true };
    return next(specifier, context);
  },
});
const { Reviews } = require("../dist/review");
const { responsibilities } = require("../dist/responsibilities");
hooks.deregister();

test("coordination requires a separate choice and keeps draft branches directly reviewable", async () => {
  const reviews = new Reviews({ subscriptions: [] });
  const requests = [];
  const target = {
    check() {},
    file: "file",
    path: "file.rs",
    source: { getText: () => "pinned\n" },
    wire: {
      async request(method, params) {
        requests.push([method, params]);
        switch (method) {
          case "actor.list":
            return {
              actors: [
                {
                  actor_id: "native:review",
                  name: "Code Reviewer",
                  model: "test",
                  peers: ["native:reader"],
                  subagents: ["native:writer"],
                },
              ],
            };
          case "thread.read":
            return { thread_id: "parent", version: "base" };
          case "document.read":
            return { text: "pinned\n", path: "file.rs" };
          case "thread.fork":
            return { thread_id: "child", version: "initial" };
          case "agent.start":
            return { run_id: "run" };
          case "agent.get":
            return { status: "completed", answer: "Done" };
          default:
            assert.fail(method);
        }
      },
    },
  };
  for (const coordinated of [false, true]) {
    requests.length = 0;
    exports.window.showQuickPick = async (options) => {
      assert.equal(options.length, 2);
      assert.equal(options[Number(coordinated)].label, "Code Reviewer");
      assert.match(options[1].detail, /native:reader, native:writer/);
      return options[Number(coordinated)];
    };
    await reviews.start(target);
    assert.equal(
      requests.some(([name]) => name === "thread.fork"),
      !coordinated,
    );
    const start = requests.find(([name]) => name === "agent.start")[1];
    assert.equal(start.actor_id, "native:review");
    assert.equal(start.thread_id, coordinated ? "parent" : "child");
    assert.equal(start.version, coordinated ? "base" : "initial");
    assert.equal(start.delegate_drafts_only, coordinated ? true : undefined);
    assert.equal(start.limits?.max_delegations, coordinated ? 3 : undefined);
  }
});

test("responsibilities require explicit activation and revision-bound approval", async () => {
  const calls = [];
  const plan = {
    responsibility_id: "schedule",
    revision: 2,
    actor_id: "native:a",
    prompt: "Explain",
    active: false,
    trigger: { kind: "on_change", debounce_seconds: 30 },
    last: { revision: 2, occurrence_id: "slot", status: "completed" },
  };
  const target = {
    file: "file",
    path: "file.rs",
    check() {},
    wire: {
      async request(method, params) {
        if (method === "thread.read") return { thread_id: "parent" };
        if (method === "responsibility.list")
          return { items: [plan], done: true };
        if (method === "actor.list")
          return {
            actors: [
              { actor_id: "native:b" },
              {
                actor_id: "native:a",
                name: "Scheduled Reviewer",
                allow_schedules: true,
                allow_drafts: true,
              },
            ],
          };
        if (method === "responsibility.templates")
          return { items: [{ template_id: "reliability", prompt: "Review" }] };
        calls.push([method, params]);
        return {};
      },
    },
  };
  let choices = [0, 0, 0, 1];
  exports.window.showQuickPick = async (items) => items[choices.shift()];
  await responsibilities(target);
  assert.equal(calls.length, 1);
  const [method, params] = calls[0];
  assert.equal(method, "responsibility.set");
  assert.equal(params.actor_id, "native:a");
  assert.equal(params.expected_revision, 0);
  assert.equal(params.allow_drafts, false);
  assert.deepEqual(params.trigger, plan.trigger);
  for (const confirm of [undefined, "Confirm"]) {
    choices = [1, 2];
    exports.window.showWarningMessage = async () => confirm;
    await responsibilities(target);
    assert.equal(calls.length, confirm ? 2 : 1);
  }
  assert.equal(calls[1][0], "responsibility.activate");
  choices = [1, 3];
  await responsibilities(target);
  assert.equal(calls[2][0], "responsibility.approve_feedback");
  assert.equal(calls[2][1].expected_revision, 2);
  assert.equal(calls[2][1].occurrence_id, "slot");
  assert.equal(calls[2][1].prompt, "Review this file");
});
