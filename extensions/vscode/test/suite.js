const v = require("vscode"),
  assert = require("node:assert/strict"),
  path = require("node:path"),
  fs = require("node:fs");
const { spawn } = require("node:child_process");
async function until(f, note) {
  for (let i = 0; i < 300; i++) {
    if (f()) return;
    await new Promise((r) => setTimeout(r, 50));
  }
  throw Error("Timed out: " + note);
}
exports.run = async () => {
  const home = process.env.TEAMMATES_TEST_HOME,
    root = path.join(home, "repo");
  const api = await v.extensions
    .getExtension("teammates-local.teammates")
    .activate();
  await v.commands.executeCommand("teammates.configure");
  const doc = await v.workspace.openTextDocument(path.join(root, "demo.txt"));
  const editor = await v.window.showTextDocument(doc);
  await until(() => {
    api.scan();
    return api.roots.get(root)?.j.state.docs["demo.txt"]?.id;
  }, "registered");
  const r = api.roots.get(root);
  const nv = spawn(
    process.env.TEAMMATES_NVIM,
    ["--headless", "-u", "NONE", "-l", "tests/cross.lua", home],
    { cwd: path.resolve(__dirname, "../../.."), stdio: "inherit" },
  );
  try {
    await until(
      () => fs.existsSync(path.join(home, "attached")),
      "Neovim attachment",
    );
    editor.selection = new v.Selection(0, 1, 0, 4);
    const t = await v.commands.executeCommand("teammates.add");
    assert.ok(t);
    await editor.edit((e) => e.insert(new v.Position(0, 0), "!"));
    const other = await v.window.showTextDocument(doc, v.ViewColumn.Beside);
    other.selection = new v.Selection(0, 0, 0, 1);
    await v.commands.executeCommand("teammates.post", {
      thread: t,
      text: "frozen",
    });
    await until(() => api.threads.get(t)?.annotation, "comment");
    const a = api.threads.get(t).annotation;
    assert.equal(a.original.quote, "한😀");
    await until(() => t.comments.some((c) => c.body === "from nvim"), "reply");
    for (const entry of t.comments) {
      assert.equal(entry.author.iconPath?.scheme, "data");
    }
    await until(() => doc.getText().includes("NV"), "nvim edit");
    await v.commands.executeCommand("teammates.resolve", t);
    await until(
      () =>
        api.threads.get(t).annotation.status === "open" &&
        api.threads.get(t).annotation.status_claims.length > 0,
      "reopen",
    );
    await v.window.showTextDocument(doc, v.ViewColumn.One);
    r.delay = 2500;
    r.wire.close();
    await until(() => !r.ready, "offline");
    await editor.edit((e) => e.insert(new v.Position(0, 0), "VS"));
    editor.selection = new v.Selection(0, 0, 0, 2);
    const offline = await v.commands.executeCommand("teammates.add");
    await editor.edit((e) => e.insert(new v.Position(0, 0), "++"));
    await v.commands.executeCommand("teammates.post", {
      thread: offline,
      text: "offline",
    });
    fs.writeFileSync(path.join(home, "go"), "");
    await until(() => api.threads.get(offline)?.annotation, "offline replay");
    assert.equal(api.threads.get(offline).annotation.original.quote, "VS");
    await until(
      () => fs.existsSync(path.join(home, "done")),
      "Neovim convergence",
    );
    assert.equal(
      doc.getText(),
      fs.readFileSync(path.join(home, "done"), "utf8"),
    );
    assert.equal(doc.getText().split("NV").length, 2);
    assert.equal(doc.getText().split("VS").length, 2);
    assert.equal(doc.getText().split("peer").length, 2);
    assert.equal(
      (await r.wire.request("annotation.list")).annotations.length,
      3,
    );
    assert.equal(fs.readFileSync(doc.uri.fsPath, "utf8"), "A한😀éZ\n");
    console.log("Cross-editor convergence verified", doc.getText());
    const parent = await r.wire.request("workspace.subscribe");
    const child = await r.wire.request("thread.fork", {
      op_id: require("node:crypto").randomUUID(),
      frontiers: parent.frontiers,
    });
    fs.writeFileSync(path.join(home, "child.tmp"), child.thread_id);
    fs.renameSync(path.join(home, "child.tmp"), path.join(home, "child"));
    await until(
      () => fs.existsSync(path.join(home, "child-done")),
      "Neovim child edit",
    );
    const scoped = await r.wire.request("document.read", {
      thread_id: child.thread_id,
      document_id: r.j.state.docs["demo.txt"].id,
    });
    assert.equal(scoped.text, "child:" + doc.getText());
    assert.deepEqual(await r.wire.request("workspace.subscribe"), parent);
    assert.equal(fs.readFileSync(doc.uri.fsPath, "utf8"), "A한😀éZ\n");
    console.log("Verified isolated Neovim edit on the VS Code fork");
    await v.window.showTextDocument(doc, v.ViewColumn.One);
    const candidateId = await v.commands.executeCommand(
      "teammates.reviewIntegration",
    );
    assert.match(
      candidateId,
      /^[a-f0-9]{8}-[a-f0-9]{4}-8[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/,
    );
    const head = await r.wire.request("thread.read");
    const candidate = await r.wire.request("integration.get", {
      thread_id: head.thread_id,
      candidate_id: candidateId,
    });
    assert.equal(candidate.text, scoped.text);
    assert.equal(candidate.target_text, doc.getText());
    assert.equal(
      candidate.verification.evidence.content_hash,
      candidate.result_hash,
    );
    await until(
      () =>
        v.window.visibleTextEditors.some(
          (view) =>
            view.document.uri.scheme === "teammates-review" &&
            view.document.getText() === scoped.text,
        ),
      "Neovim child diff in VS Code",
    );
    assert.deepEqual(await r.wire.request("workspace.subscribe"), parent);
    await v.commands.executeCommand("workbench.action.closeActiveEditor");
    await v.window.showTextDocument(doc, v.ViewColumn.One);
    console.log("Verified child change review leaves parent unchanged");
    const target = await v.workspace.openTextDocument(
      path.join(root, "target.txt"),
    );
    const next = await v.window.showTextDocument(target);
    await until(() => r.j.state.docs["target.txt"]?.id, "second document");
    next.selection = new v.Selection(0, 0, 0, 3);
    t.collapsibleState = v.CommentThreadCollapsibleState.Expanded;
    await v.commands.executeCommand("teammates.rebind", t);
    const moved = () =>
      [...api.threads].find(
        ([candidate, meta]) =>
          candidate.uri.fsPath === target.uri.fsPath &&
          meta.id === a.annotation_id,
      )?.[0];
    await until(moved, "cross-file relocation");
    assert.ok(api.threads.has(t));
    await v.commands.executeCommand("teammates.post", {
      thread: t,
      text: "reply through original composer",
    });
    await until(
      () =>
        moved().comments.some(
          (c) => c.body === "reply through original composer",
        ),
      "preserved composer",
    );
    if (process.env.TEAMMATES_TEST_AUTOMATION === "true") {
      await v.commands.executeCommand("teammates.assign", moved());
      await until(() => !r.j.state.queue.length, "explicit assignment");
      const tasks = (await r.wire.request("jobs.assignments")).tasks;
      assert.equal(tasks.length, 1);
      assert.equal(tasks[0].actor_id, "edit");
    } else {
      assert.equal(r.wire.agentTasks, false);
      await assert.rejects(
        r.wire.request("jobs.assignments"),
        /agent_configuration/,
      );
      assert.deepEqual(r.j.state.agents, []);
    }
    const active = await v.window.showTextDocument(target);
    active.selection = new v.Selection(0, 0, 0, 3);
    const page = await v.commands.executeCommand("teammates.context");
    assert.equal(page.root.text, "new");
    assert.ok(
      page.threads.some((thread) => thread.annotation_id === a.annotation_id),
    );
    assert.deepEqual(
      page,
      await r.wire.request("context.selection", page.context.seed),
    );
    console.log(
      "Selection, relocation, reply and execution capabilities verified",
    );
  } finally {
    nv.kill();
  }
};
