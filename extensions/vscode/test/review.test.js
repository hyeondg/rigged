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
