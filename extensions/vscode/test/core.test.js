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
  validThreadId,
} = require("../dist/core");
const { avatarUri } = require("../dist/avatar");

test("child thread bindings retain the exact unsigned revision", () => {
  const id = "693d64aa-645c-5128-a17b-bc608b9546e2";
  for (const suffix of ["", "@7", "@18446744073709551615"])
    assert.equal(validThreadId(id + suffix), true);
  for (const suffix of [
    "@",
    "@0",
    "@07",
    "@-2",
    "@18446744073709551616",
    "@2/../",
  ])
    assert.equal(validThreadId(id + suffix), false);
  assert.equal(validThreadId("00000000-0000-0000-0000-000000000000@1"), false);
});

test("round avatars are local, stable and safe for untrusted names", () => {
  const svg = (name) =>
    Buffer.from(avatarUri(name).split(",")[1], "base64").toString();
  assert.equal(avatarUri("github:alice"), avatarUri("Alice"));
  assert.match(svg("member:홍길동"), />홍<\/text>/);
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
            version: "v",
            text: "one",
            path_candidates: ["a"],
          };
        if (m === "document.edit_local")
          return { authored_version: "prefix" + p.sequence, version: "merged" };
        return { annotation_id: "server-id" };
      },
    },
    () => {},
  );
  assert.equal(sent[2].previous_op, sent[1].op_id);
  assert.deepEqual(next.selection(source), {
    document_id: "d",
    version: "prefix1",
    start: 0,
    end: 2,
  });
  assert.equal(sent[3].version, "prefix1");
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
          version: "v",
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
