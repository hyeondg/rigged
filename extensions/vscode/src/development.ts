import { spawn } from "node:child_process";
import { realpathSync, writeFileSync } from "node:fs";
import * as path from "node:path";
import { createInterface } from "node:readline";
import * as v from "vscode";
import { hash } from "./core";

export async function startDevelopmentOwner(context: v.ExtensionContext) {
  const workspace = v.workspace.workspaceFile;
  if (
    context.extensionMode === v.ExtensionMode.Production ||
    !v.workspace.isTrusted ||
    workspace?.scheme !== "file"
  )
    return;
  const root = realpathSync(path.resolve(context.extensionPath, "../.."));
  if (
    realpathSync(workspace.fsPath) !==
    path.join(root, ".vscode/teammates.code-workspace")
  )
    return;

  // This pipe also ties the owner's lifetime to the host if the debugger
  // stops it without waiting for deactivate().
  const server = spawn(
    path.join(root, "target/debug/teammates"),
    ["debug-server", "--root", root],
    { cwd: root },
  );
  let diagnostic = "";
  server.stderr.setEncoding("utf8").on("data", (text) => {
    diagnostic = (diagnostic + text).slice(-4096);
  });
  let stopping = false;
  const closed = new Promise<void>((resolve) =>
    server.once("close", () => resolve()),
  );
  const lines = createInterface({ input: server.stdout });
  const socket = await new Promise<string>((resolve, reject) => {
    const timeout = setTimeout(() => {
      reject(Error("Teammates debug server startup timed out"));
      server.kill();
    }, 15000);
    server.once("error", reject);
    server.once("close", (code, signal) => {
      clearTimeout(timeout);
      if (stopping) return;
      const error = Error(
        "Teammates debug server exited: " +
          (diagnostic.trim() || signal || code),
      );
      reject(error);
      void v.window.showErrorMessage(error.message);
    });
    lines.once("line", (line) => {
      clearTimeout(timeout);
      resolve(line);
    });
  });
  // The owner removes this private directory even if the debugger kills the host.
  try {
    writeFileSync(path.join(path.dirname(socket), "vscode-" + hash(root)), "", {
      flag: "wx",
      mode: 0o600,
    });
  } catch (error) {
    stopping = true;
    server.stdin.end();
    throw error;
  }
  return {
    root,
    socket,
    stop() {
      stopping = true;
      server.stdin.end();
      return closed;
    },
  };
}
