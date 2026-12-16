import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import * as v from "vscode";
import { Remote, hostCommand, serverOrigin } from "./remote";

const config = () => v.workspace.getConfiguration("teammates");
const device = v.Uri.parse("https://github.com/login/device");
const token = Boolean(process.env.TEAMMATES_TOKEN);
type Host = { clientId: string; port: string };

export class Sidebar implements v.WebviewViewProvider {
  readonly remote = new Remote(() => this.refresh());
  private view?: v.WebviewView;
  private ownerStatus?: string;
  private agents: string[] = [];
  private saving = false;
  private error = "";

  constructor(private context: v.ExtensionContext) {
    context.subscriptions.push(
      v.window.registerWebviewViewProvider("teammates.connection", this),
      v.workspace.onDidChangeConfiguration((event) => {
        if (
          event.affectsConfiguration("teammates.server") ||
          event.affectsConfiguration("teammates.authentication")
        ) {
          this.error = "";
          this.remote.disconnect();
          this.refresh();
        }
      }),
      { dispose: () => this.remote.disconnect() },
    );
  }

  resolveWebviewView(view: v.WebviewView) {
    this.view = view;
    const web = view.webview;
    const media = v.Uri.joinPath(this.context.extensionUri, "media");
    web.options = { enableScripts: true, localResourceRoots: [media] };
    const receive = web.onDidReceiveMessage(async (message) => {
      if (view !== this.view) return;
      try {
        await this.handle(message);
      } catch (error) {
        const detail =
          error instanceof Error ? error.message : "Request failed";
        if (message?.type === "host") {
          void web.postMessage({ type: "hostError", error: detail });
          return;
        }
        this.error = detail;
        this.refresh();
      }
    });
    view.onDidDispose(() => {
      receive.dispose();
      if (this.view === view) this.view = undefined;
    });
    const nonce = randomUUID().replaceAll("-", "");
    web.html = readFileSync(
      v.Uri.joinPath(media, "sidebar.html").fsPath,
      "utf8",
    )
      .replaceAll("$nonce", nonce)
      .replace("$source", web.cspSource)
      .replace(
        "$style",
        web.asWebviewUri(v.Uri.joinPath(media, "sidebar.css")).toString(),
      )
      .replace(
        "$script",
        web.asWebviewUri(v.Uri.joinPath(media, "sidebar.js")).toString(),
      );
  }

  showAgents(agents: string[]) {
    this.agents = agents;
    void this.view?.webview.postMessage({ type: "agents", agents });
  }

  showOwnerStatus(status: string) {
    if (this.ownerStatus === status) return;
    this.ownerStatus = status;
    void this.view?.webview.postMessage({ type: "owner", status });
  }

  private refresh() {
    void this.view?.webview.postMessage({
      type: "state",
      ownerStatus: this.ownerStatus,
      agents: this.agents,
      server: config().get<string>("server") || "",
      github:
        !token ||
        config().get("authentication") === "github" ||
        !config().get("server"),
      tokenAvailable: token,
      host: this.context.globalState.get<Host>("host"),
      connection: this.remote.state,
      error: this.error,
    });
  }

  private async handle(msg: any) {
    switch (msg?.type) {
      case "ready":
        return this.refresh();
      case "disconnect":
        this.error = "";
        return this.remote.disconnect();
      case "device":
        if (this.remote.state?.code) await v.env.openExternal(device);
        return;
      case "copy": {
        const code = this.remote.state?.code;
        if (code) {
          await v.env.clipboard.writeText(code);
          void this.view?.webview.postMessage({ type: "copied" });
        }
        return;
      }
      case "guide":
        return v.env.openExternal(
          v.Uri.parse(
            "https://github.com/hyeondg/rigged/blob/main/docs/guest-onboarding.md",
          ),
        );
      case "settings":
        return v.commands.executeCommand(
          "workbench.action.openSettings",
          "@ext:teammates-local.teammates",
        );
      case "discussions":
        if (this.remote.state?.user)
          await v.commands.executeCommand("teammates.shared");
        return;
      case "host": {
        if (typeof msg.clientId !== "string" || typeof msg.port !== "string")
          return;
        const clientId = msg.clientId.trim();
        const port = msg.port;
        const command = hostCommand(clientId, port);
        await v.env.clipboard.writeText(command);
        await this.context.globalState.update("host", { clientId, port });
        void this.view?.webview.postMessage({ type: "hostCopied" });
        return;
      }
      case "save":
      case "connect": {
        if (
          this.saving ||
          this.remote.state ||
          typeof msg.server !== "string" ||
          typeof msg.github !== "boolean"
        )
          return;
        this.saving = true;
        let server: string;
        const github = !token || msg.github;
        try {
          server =
            msg.type === "save" && !msg.server.trim()
              ? ""
              : serverOrigin(msg.server);
          const settings = config();
          if (
            server &&
            !github &&
            (server !== settings.get("server") ||
              settings.get("authentication") === "github")
          ) {
            const ok = await v.window.showWarningMessage(
              "Allow Teammates to send your legacy TEAMMATES_TOKEN to " +
                server +
                "?",
              { modal: true },
              "Trust server",
            );
            if (!ok) return;
          }
          this.error = "";
          // Select GitHub before changing the origin so a failed write cannot forward a legacy token.
          if (github)
            await settings.update(
              "authentication",
              "github",
              v.ConfigurationTarget.Global,
            );
          await settings.update(
            "server",
            server || undefined,
            v.ConfigurationTarget.Global,
          );
          if (!github)
            await settings.update(
              "authentication",
              "auto",
              v.ConfigurationTarget.Global,
            );
          if (
            (config().get<string>("server") || "") !== server ||
            (token && (config().get("authentication") === "github") !== github)
          )
            throw Error(
              "Check the Teammates settings on the workspace host before connecting.",
            );
          this.refresh();
        } finally {
          this.saving = false;
        }
        if (msg.type === "connect") await this.remote.connect(server, github);
        else void this.view?.webview.postMessage({ type: "saved" });
        return;
      }
    }
  }

  async forDiscussions() {
    const settings = config();
    const github = !token || settings.get("authentication") === "github";
    const configured = settings.get<string>("server");
    if (!github && !configured)
      throw Error(
        "Configure teammates.server before using a legacy TEAMMATES_TOKEN",
      );
    const server =
      configured ||
      this.remote.state?.server ||
      (
        await v.window.showInputBox({
          prompt: "Enter your trusted Teammates server URL",
          placeHolder: "https://teammates.example.org",
        })
      )?.trim();
    if (!server) return;
    this.error = "";
    return this.remote.connect(server, github, (code, wire) => {
      void v.window
        .showInformationMessage(
          "Sign in to " + server + " with GitHub",
          {
            modal: true,
            detail:
              "Enter " +
              code +
              " at github.com/login/device. Verify the app and its permissions before authorizing.",
          },
          "Open GitHub",
        )
        .then(async (choice) => {
          if (this.remote.state?.code !== code) return;
          if (!choice) return this.remote.disconnect(wire);
          void v.window.showInformationMessage(
            "GitHub device code for " + server + ": " + code,
          );
          await v.env.openExternal(device);
        });
    });
  }
}
