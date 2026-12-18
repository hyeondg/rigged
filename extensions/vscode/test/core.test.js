const { test } = require("node:test");
const assert = require("node:assert/strict");
const {
  mkdtempSync,
  writeFileSync,
  readFileSync,
  symlinkSync,
} = require("node:fs");
const { tmpdir } = require("node:os");
const { join } = require("node:path");
const { execFileSync } = require("node:child_process");
const {
  span,
  patch,
  tracked,
  Journal,
  Wire,
  validThreadId,
} = require("../dist/core");
const { avatarUri } = require("../dist/avatar");

test("child thread bindings accept only stable thread UUIDs", () => {
  const id = "693d64aa-645c-5128-a17b-bc608b9546e2";
  assert.equal(validThreadId(id), true);
  for (const invalid of [
    id + "@7",
    id + ":AA==",
    id.toUpperCase(),
    "00000000-0000-0000-0000-000000000000",
  ])
    assert.equal(validThreadId(invalid), false);
});

test("round avatars are local, stable and safe for untrusted names", () => {
  const svg = (name) =>
    Buffer.from(avatarUri(name).split(",")[1], "base64").toString();
  assert.equal(avatarUri("github:alice"), avatarUri("Alice"));
  assert.match(svg("홍길동"), />홍<\/text>/);
  assert.match(svg("Alice"), /<circle cx="20" cy="20" r="20"/);
  assert.match(svg("uid:42"), /<path/);
  assert.doesNotMatch(svg("A</text><script>bad()</script>"), /script/);
});

const temp = () => mkdtempSync(join(tmpdir(), "teammates-test-"));
test("frozen UTF-16 selection, CRLF, combining mark, supplementary scalar and final LF", () => {
  const s = span("X\r\n한😀é\r\n", 3, 8);
  assert.deepEqual(
    [s.text, s.start, s.end, s.quote],
    ["X\n한😀é\n", 2, 12, "한😀é"],
  );
  assert.throws(() => span("😀", 0, 1));
  assert.throws(() => span("abc", 1, 1));
  assert.deepEqual(patch("한😀x", "한🦊x"), { start: 3, end: 7, text: "🦊" });
  assert.equal(span("a", 0, 1).text, "a");
});
test("literal clean, ignored, untracked and staged index membership", async () => {
  const dir = temp(),
    file = join(dir, "--[x]*\t 한\n");
  const git = (...args) => execFileSync("git", ["-C", dir, ...args]);
  git("init", "-q");
  writeFileSync(file, "x");
  await assert.rejects(tracked(dir, file));
  git("add", ".");
  const first = await tracked(dir, file);
  git(
    "-c",
    "user.name=Test",
    "-c",
    "user.email=test@example.com",
    "-c",
    "commit.gpgSign=false",
    "commit",
    "-qm",
    "seed",
  );
  assert.equal(await tracked(dir, file), first);
  writeFileSync(join(dir, ".gitignore"), "*\n");
  writeFileSync(file, "y");
  assert.equal(await tracked(dir, file), first);
});
test("a symlinked temp root permits tracked files but not links inside the repository", async () => {
  const dir = temp(),
    alias = join(temp(), "root");
  symlinkSync(dir, alias, "dir");
  execFileSync("git", ["init", "-q", dir]);
  writeFileSync(join(dir, "tracked.txt"), "x");
  symlinkSync("tracked.txt", join(dir, "link.txt"));
  execFileSync("git", ["-C", dir, "add", "--force", "tracked.txt", "link.txt"]);
  assert.equal(
    await tracked(alias, join(alias, "tracked.txt")),
    await tracked(dir, join(dir, "tracked.txt")),
  );
  await assert.rejects(
    tracked(alias, join(alias, "link.txt")),
    /regular working-tree file/,
  );
});
test("exclusive journal replays an unknown outcome unchanged and retains a capture prefix", async () => {
  const file = join(temp(), "queue"),
    j = new Journal(file);
  assert.throws(() => new Journal(file));
  j.observe("a", "one");
  const d = j.observe("a", "two");
  const source = { ...span("two", 0, 2), ...d.source, path: "a" };
  j.observe("a", "three");
  j.state.agents = ["review", "edit"];
  j.submit(
    "a",
    "annotation.create",
    { body: "@review @edit @review test@edit @unregistered" },
    source,
  );
  let lost;
  await assert.rejects(
    j.drain(
      {
        request: async (m, p) => {
          lost = JSON.stringify(p);
          throw Error("lost");
        },
      },
      () => {},
    ),
  );
  j.close();
  const next = new Journal(file);
  assert.equal(next.state.client, j.state.client);
  assert.equal(JSON.stringify(next.state.queue[0].request), lost);
  const sent = [];
  await next.drain(
    {
      request: async (m, p) => {
        sent.push(p);
        if (m === "document.open")
          return {
            document_id: "d",
            frontiers: "v",
            text: "one",
            path_candidates: ["a"],
          };
        if (m === "document.edit_local")
          return {
            authored_frontiers: "prefix" + p.sequence,
            frontiers: "merged",
          };
        return { annotation_id: "server-id" };
      },
    },
    () => {},
  );
  assert.equal(sent[2].previous_op, sent[1].op_id);
  assert.deepEqual(next.selection(source), {
    document_id: "d",
    frontiers: "prefix1",
    start: 0,
    end: 2,
  });
  assert.equal(sent[3].frontiers, "prefix1");
  assert.equal(sent[3].quote, "tw");
  assert.equal(sent[4].annotation_id, "server-id");
  assert.deepEqual(
    sent.slice(4).map((item) => item.agent_id),
    ["review", "edit"],
  );
  assert.equal(JSON.parse(readFileSync(file)).queue.length, 0);
  next.close();
});
test("conflicting seed is retained without publishing dependent edits", async () => {
  const j = new Journal(join(temp(), "queue"));
  j.observe("x", "local");
  j.observe("x", "pending");
  await assert.rejects(
    j.drain(
      {
        request: async () => ({
          document_id: "d",
          text: "other",
          frontiers: "v",
        }),
      },
      () => {},
    ),
    /Registration/,
  );
  assert.equal(j.state.docs.x.text, "pending");
  assert.equal(j.state.queue.length, 2);
  j.close();
});

test("a pending journal cannot be replayed under a different Thread", () => {
  const file = join(temp(), "child.json");
  const first = new Journal(file, "child-A");
  first.observe("file", "queued");
  const operation = first.state.queue[0].params.op_id;
  first.close();
  assert.throws(() => new Journal(file, "child-B"), /different Thread/);
  assert.throws(() => new Journal(file), /different Thread/);
  const resumed = new Journal(file, "child-A");
  assert.equal(resumed.state.queue[0].params.op_id, operation);
  assert.equal(resumed.state.docs.file.text, "queued");
  resumed.close();
});

test("only a negotiated ACP v2 connection can control jobs or request permissions", async (t) => {
  const net = require("node:net");
  const { Duplex } = require("node:stream");
  const sent = [];
  const events = [];
  const owner = {
    workspace_id: "workspace",
    stream_id: "replica",
    primary_thread_id: "thread",
  };
  const workspace = new Duplex({
    read() {},
    write(chunk, encoding, done) {
      sent.push(JSON.parse(chunk));
      done();
    },
  });
  const automation = new Duplex({
    read() {},
    write(chunk, encoding, done) {
      const request = JSON.parse(chunk);
      sent.push(request);
      const result =
        request.method === "initialize"
          ? {
              protocolVersion: 2,
              capabilities: {
                _meta: {
                  "teammates/jobs": {
                    version: 1,
                    methods: ["jobs.attach", "jobs.submit"],
                    notifications: [
                      "jobs.permission",
                      "jobs.schedule_progress",
                    ],
                  },
                },
              },
            }
          : request.method === "_teammates/jobs.attach"
            ? { ...owner, protocol_version: 2, capabilities: ["agent_tasks"] }
            : { run_id: "run" };
      let frames =
        JSON.stringify({ jsonrpc: "2.0", id: request.id, result }) + "\n";
      if (request.method === "_teammates/jobs.attach")
        frames +=
          JSON.stringify({
            jsonrpc: "2.0",
            method: "_teammates/jobs.schedule_progress",
            params: {},
          }) + "\n";
      setImmediate(() => this.push(frames));
      done();
    },
  });
  t.mock.method(net, "createConnection", (endpoint) =>
    endpoint === "workspace" ? workspace : automation,
  );
  const wire = new Wire(
    "workspace",
    () => {},
    () => {},
    (name) => events.push(name),
  );
  t.after(() => wire.close());
  await assert.rejects(wire.request("jobs.submit"), /agent_configuration/);
  workspace.push(
    JSON.stringify({ v: 1, event: "jobs.permission", data: {} }) + "\n",
  );
  await wire.attachAutomation("automation", "editor", owner);
  assert.deepEqual(events, ["jobs.schedule_progress"]);
  automation.push(
    JSON.stringify({
      jsonrpc: "2.0",
      method: "_teammates/jobs.permission",
      params: {},
    }) + "\n",
  );
  assert.deepEqual(await wire.request("jobs.submit", { prompt: "check" }), {
    run_id: "run",
  });
  assert.deepEqual(events, ["jobs.schedule_progress", "jobs.permission"]);
  for (const method of [
    "jobs.cancel",
    "agent.start",
    "session.open",
    "permission.grant",
    "memory.search",
    "session/prompt",
    "proposal.commit",
  ])
    await assert.rejects(wire.request(method), /agent_configuration/);
  assert.deepEqual(
    sent.map((frame) => frame.method),
    ["initialize", "_teammates/jobs.attach", "_teammates/jobs.submit"],
  );
  assert.equal(sent[0].params.protocolVersion, 2);
  assert.ok(sent.every((frame) => frame.jsonrpc === "2.0" && !("v" in frame)));
  automation.destroy();
  await new Promise((resolve) => automation.once("close", resolve));
  assert.equal(wire.agentTasks, false);
  await assert.rejects(wire.request("jobs.submit"), /agent_configuration/);
});
