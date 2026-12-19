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
const { threadHistory } = require("../dist/threadHistory");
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
          case "jobs.actors":
            return {
              actors: [
                {
                  actor_id: "review",
                  name: "Code Reviewer",
                  model: null,
                  peers: ["reader"],
                  subagents: ["writer"],
                },
                { actor_id: "reader", model: "test" },
              ],
            };
          case "thread.read":
            return { thread_id: "parent", frontiers: "base" };
          case "document.read":
            return { text: "pinned\n", path: "file.rs" };
          case "thread.fork":
            return { thread_id: "child", frontiers: "initial" };
          case "jobs.submit":
            return { run_id: "run" };
          case "jobs.get":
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
      assert.equal(options.length, 3);
      assert.equal(options[Number(coordinated)].label, "Code Reviewer");
      assert.equal(options[0].description, "review");
      assert.equal(options[1].description, "Coordinate · review");
      assert.equal(options[2].description, "reader · test");
      assert.match(options[1].detail, /reader, writer/);
      return options[Number(coordinated)];
    };
    await reviews.start(target);
    assert.equal(
      requests.some(([name]) => name === "thread.fork"),
      !coordinated,
    );
    const start = requests.find(([name]) => name === "jobs.submit")[1];
    assert.equal(start.actor_id, "review");
    assert.equal(start.thread_id, coordinated ? "parent" : "child");
    assert.equal(start.frontiers, coordinated ? "base" : "initial");
    assert.equal(start.delegate_drafts_only, coordinated ? true : undefined);
    assert.equal(start.limits?.max_delegations, coordinated ? 3 : undefined);
  }
});

test("responsibilities require explicit activation and revision-bound approval", async () => {
  const calls = [];
  const plan = {
    responsibility_id: "schedule",
    revision: 2,
    actor_id: "a",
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
        if (method === "jobs.responsibility.list")
          return { items: [plan], done: true };
        if (method === "jobs.actors")
          return {
            actors: [
              { actor_id: "b", model: "test" },
              {
                actor_id: "a",
                name: "Scheduled Reviewer",
                model: null,
                allow_schedules: true,
                allow_drafts: true,
              },
            ],
          };
        if (method === "jobs.responsibility.templates")
          return { items: [{ template_id: "reliability", prompt: "Review" }] };
        calls.push([method, params]);
        return {};
      },
    },
  };
  let choices = [0, 0, 0, 1];
  exports.window.showQuickPick = async (items, options) => {
    if (options.title === "Choose the agent and permissions")
      assert.equal(items[0].description, "a · read only");
    return items[choices.shift()];
  };
  await responsibilities(target);
  assert.equal(calls.length, 1);
  const [method, params] = calls[0];
  assert.equal(method, "jobs.responsibility.set");
  assert.equal(params.actor_id, "a");
  assert.equal(params.expected_revision, 0);
  assert.equal(params.allow_drafts, false);
  assert.deepEqual(params.trigger, plan.trigger);
  for (const confirm of [undefined, "Confirm"]) {
    choices = [1, 2];
    exports.window.showWarningMessage = async () => confirm;
    await responsibilities(target);
    assert.equal(calls.length, confirm ? 2 : 1);
  }
  assert.equal(calls[1][0], "jobs.responsibility.activate");
  choices = [1, 3];
  await responsibilities(target);
  assert.equal(calls[2][0], "jobs.responsibility.approve_feedback");
  assert.equal(calls[2][1].expected_revision, 2);
  assert.equal(calls[2][1].occurrence_id, "slot");
  assert.equal(calls[2][1].prompt, "Review this file");
});

test("thread history pins the tail and shows the original fork point without switching branches", async () => {
  const requests = [];
  const wire = {
    async request(method, params) {
      requests.push(method);
      switch (method) {
        case "thread.list":
          if (!params.offset)
            return { items: [], done: false, next: 64, revision: 91 };
          assert.deepEqual(params, { offset: 64, revision: 91 });
          return {
            items: [{ kind: "fork", thread_id: "child", updated_at: 1 }],
            done: true,
          };
        case "thread.read":
          assert.equal(params.thread_id, "child");
          return {
            thread_id: "child",
            frontiers: "tip",
            stream_id: "stream",
            through: 90,
          };
        case "thread.ancestry":
          return {
            done: true,
            items: [
              {
                parent: {
                  version: {
                    thread_id: "parent",
                    frontiers: "base",
                    revision: 2,
                  },
                  uuid: "fork-point",
                },
                inherited_through: 89,
              },
            ],
          };
        case "thread.history":
          assert.equal(params.stream_id, "stream");
          assert.equal(params.through, 90);
          assert.equal(params.after, 26);
          return {
            items: [
              {
                sequence: 89,
                method: "document.open",
                inherited: true,
                transition: { after: { version: { thread_id: "parent" } } },
                delta_id: "old",
              },
              {
                sequence: 90,
                method: "document.edit",
                inherited: false,
                delta_id: "new",
              },
            ],
          };
        default:
          assert.fail(method);
      }
    },
  };
  exports.window.showQuickPick = async (items) => items[0];
  exports.workspace.openTextDocument = async (doc) => doc;
  exports.ViewColumn = { Beside: 2 };
  exports.window.showTextDocument = async ({ content }) => {
    assert.match(content, /Parent parent\n  Fork point base/);
    assert.match(
      content,
      /#90  document.edit[\s\S]+#89  document.open  · inherited from parent/,
    );
    assert.match(content, /26 earlier changes retained/);
  };
  await threadHistory(wire);
  assert.deepEqual(requests, [
    "thread.list",
    "thread.list",
    "thread.read",
    "thread.ancestry",
    "thread.history",
  ]);
  requests.length = 0;
  await threadHistory(wire, "child");
  assert.deepEqual(requests, [
    "thread.read",
    "thread.ancestry",
    "thread.history",
  ]);
});
