const { runTests } = require("@vscode/test-electron");
const fs = require("node:fs"),
  path = require("node:path"),
  os = require("node:os");
const { spawn, execFileSync } = require("node:child_process");
async function main(legacy) {
  // Keep the Unix socket short and pass the same physical root to both editors.
  const temp = process.platform === "darwin" ? "/tmp" : os.tmpdir();
  const home = fs.realpathSync(fs.mkdtempSync(path.join(temp, "teammates-")));
  const root = path.join(home, "repo"),
    socket = path.join(home, "owner");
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
          command: path.resolve("../../tests/acp_agent.py"),
          args: ["edit"],
          allow_read_file: true,
          allow_read_context: true,
          allow_drafts: true,
        },
      },
    }),
  );
  const server = spawn(
    path.resolve(
      legacy
        ? "../../target/debug/teammates-legacy"
        : "../../target/debug/teammates",
    ),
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
  try {
    await runTests({
      version: process.env.VSCODE_VERSION || "stable",
      vscodeExecutablePath: process.env.CODE_BIN,
      extensionDevelopmentPath: path.resolve("."),
      extensionTestsPath: path.resolve("test/suite.js"),
      extensionTestsEnv: {
        TEAMMATES_TEST_HOME: home,
        TEAMMATES_TEST_LEGACY: String(legacy),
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
    server.kill();
  }
}
main(false)
  .then(() => main(true))
  .catch((e) => {
    console.error(e);
    process.exitCode = 1;
  });
