const { runTests } = require("@vscode/test-electron");
const fs = require("node:fs"),
  path = require("node:path"),
  os = require("node:os");
const { spawn, execFileSync } = require("node:child_process");
const { setTimeout: delay } = require("node:timers/promises");
async function waitForSocket(path, child) {
  for (let attempt = 0; attempt < 200; attempt++) {
    if (child.exitCode !== null)
      throw Error("Teammates stopped during startup");
    if (fs.existsSync(path)) return;
    await delay(50);
  }
  throw Error("Socket unavailable " + path);
}
async function main(automation) {
  // Keep the Unix socket short and pass the same physical root to both editors.
  const temp = process.platform === "darwin" ? "/tmp" : os.tmpdir();
  const home = fs.realpathSync(fs.mkdtempSync(path.join(temp, "teammates-")));
  const root = path.join(home, "repo"),
    socket = path.join(home, "owner");
  const jobs = path.join(home, "automation");
  fs.mkdirSync(root);
  execFileSync("git", ["init", "-q", root]);
  fs.writeFileSync(path.join(root, "demo.txt"), "A한😀éZ\n");
  fs.writeFileSync(path.join(root, "target.txt"), "new home\n");
  execFileSync("git", ["-C", root, "add", "demo.txt", "target.txt"]);
  const user = path.join(home, "data");
  fs.mkdirSync(path.join(user, "User"), { recursive: true });
  fs.writeFileSync(
    path.join(user, "User/settings.json"),
    JSON.stringify({
      "teammates.socket": socket,
      "teammates.automationSockets": automation ? { [root]: jobs } : {},
      "git.openRepositoryInParentFolders": "always",
      "workbench.startupEditor": "none",
      "security.workspace.trust.enabled": false,
    }),
  );
  const registry = path.join(home, "agents.json");
  fs.writeFileSync(
    registry,
    JSON.stringify({
      agents: {
        edit: {
          backend: {
            kind: "stdio",
            executable: path.resolve("../../tests/acp_agent.py"),
            args: ["edit"],
          },
          allow_read_file: true,
          allow_read_context: true,
          allow_drafts: true,
        },
      },
    }),
  );
  const server = spawn(
    path.resolve("../../target/debug/teammates"),
    [
      "serve",
      "--socket",
      socket,
      "--root",
      root,
      "--db",
      path.join(home, "db"),
    ],
    {
      stdio: "inherit",
      env: { ...process.env, TEAMMATES_ACP_CONFIG: registry },
    },
  );
  let controller;
  try {
    if (automation) {
      await waitForSocket(socket, server);
      controller = spawn(
        path.resolve("../../target/debug/teammates-automation"),
        [
          "--workspace-socket",
          socket,
          "--socket",
          jobs,
          "--root",
          root,
          "--db",
          path.join(home, "db"),
        ],
        {
          stdio: "inherit",
          env: { ...process.env, TEAMMATES_ACP_CONFIG: registry },
        },
      );
      await waitForSocket(jobs, controller);
    }
    await runTests({
      version: process.env.VSCODE_VERSION || "stable",
      vscodeExecutablePath: process.env.CODE_BIN,
      extensionDevelopmentPath: path.resolve("."),
      extensionTestsPath: path.resolve("test/suite.js"),
      extensionTestsEnv: {
        TEAMMATES_TEST_HOME: home,
        TEAMMATES_TEST_AUTOMATION: String(automation),
        TEAMMATES_NVIM: execFileSync("which", ["nvim"], {
          encoding: "utf8",
        }).trim(),
      },
      launchArgs: [
        root,
        "--no-sandbox",
        "--disable-gpu",
        "--disable-extensions",
        "--disable-workspace-trust",
        "--user-data-dir=" + user,
        "--extensions-dir=" + path.join(home, "ext"),
      ],
    });
  } finally {
    controller?.kill();
    server.kill();
  }
}
main(false)
  .then(() => main(true))
  .catch((e) => {
    console.error(e);
    process.exitCode = 1;
  });
