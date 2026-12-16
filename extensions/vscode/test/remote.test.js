const { test } = require("node:test");
const assert = require("node:assert/strict");
const { Remote, hostCommand, serverOrigin } = require("../dist/remote");

test("server settings accept an origin and restrict cleartext to loopback", () => {
  assert.equal(
    serverOrigin(" https://HOST.example.org/ "),
    "https://host.example.org",
  );
  for (const url of [
    "http://127.0.0.1:8787",
    "http://[::1]:8080",
    "https://host.example.org:9443",
  ])
    assert.equal(serverOrigin(url), url);
  for (const url of [
    "",
    "http://localhost",
    "http://10.0.0.1",
    "ws://localhost",
    "https://host/rpc",
    "https://host?",
    "https://u:p@host",
    "https://host#abc",
    "https://host:99999",
    "https://host:0",
    "https://host/../",
  ])
    assert.throws(() => serverOrigin(url));
});

test("the owner command accepts a public ID and a single valid port", () => {
  const id = "Ov23li0123456789abcd";
  assert.equal(
    hostCommand(id, "8787"),
    "TEAMMATES_GITHUB_CLIENT_ID=" + id + " just serve 8787",
  );
  for (const value of [
    "",
    "1234567",
    "ghp_example",
    "github_pat_test",
    "0".repeat(40),
    "a;echo test",
    "a\nls",
    "$HOME",
  ])
    assert.throws(() => hostCommand(value, "8787"));
  for (const port of ["", "-1", "0", "65536", "1234 && ls", "1.2", "2e3"])
    assert.throws(() => hostCommand(id, port));
});

function fixture() {
  const transports = [];
  class FakeWire {
    constructor(endpoint, _available, closed, event) {
      this.endpoint = endpoint;
      this.closed = closed;
      this.event = event;
      transports.push(this);
    }
    request(method) {
      assert.equal(method, "hello");
      return new Promise((resolve, reject) => {
        this.resolve = resolve;
        this.reject = reject;
      });
    }
    close() {
      this.reject(Error("Disconnected"));
      this.closed();
    }
    code(user_code) {
      this.event("auth.github", { user_code });
    }
  }
  const remote = new Remote(() => {}, FakeWire);
  return { remote, transports };
}
const hello = { username: "octocat", capabilities: ["shared_discussions"] };
const server = "https://example.org";

test("a single connection owns the GitHub code and the signed-in user", async () => {
  const { remote, transports } = fixture();
  const codes = [];
  const login = remote.connect(server, true, (code) => codes.push(code));
  const wire = transports[0];
  assert.deepEqual(wire.endpoint, { server, github: true });
  wire.code("<script>");
  assert.equal(remote.state.code, undefined);
  wire.code("ABCD-1234");
  wire.code("EFGH-5678");
  assert.deepEqual(codes, ["ABCD-1234"]);
  assert.equal(remote.state.code, "ABCD-1234");
  wire.resolve(hello);
  await login;
  wire.code("IJKL-1234");
  assert.equal(remote.state.code, undefined);
  assert.equal(remote.state.user, "octocat");
  assert.equal((await remote.connect(server + "/", true)).wire, wire);
  assert.equal(transports.length, 1);
  wire.closed();
  assert.equal(remote.state, undefined);
});

test("cancel and late events cannot update a replacement connection", async () => {
  const { remote, transports } = fixture();
  const first = remote.connect(server, true);
  remote.disconnect();
  const second = remote.connect(server, false);
  transports[0].code("ABCD-1234");
  transports[0].closed();
  transports[1].code("EFGH-5678");
  assert.equal(remote.state.code, undefined);
  assert.equal(await first, undefined);
  transports[1].resolve({
    principal_id: "member:test",
    capabilities: hello.capabilities,
  });
  assert.equal((await second).user, "member:test");
  remote.disconnect(transports[0]);
  assert.equal(remote.state.user, "member:test");
});

test("sign-in failures clear the code and allow retry", async () => {
  const { remote, transports } = fixture();
  const first = remote.connect(server, true);
  transports[0].code("ABCD-1234");
  transports[0].reject(Error("Login expired"));
  await assert.rejects(first, /expired/);
  assert.equal(remote.state, undefined);
  const second = remote.connect(server, true);
  transports[1].resolve({ username: "invalid", capabilities: [] });
  await assert.rejects(second, /Incompatible/);
  assert.equal(remote.state, undefined);
});
