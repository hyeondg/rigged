import { createHash, randomUUID } from "node:crypto";
import { Duplex } from "node:stream";
import { execFile, execFileSync, spawn } from "node:child_process";
import { promisify } from "node:util";
import * as fs from "node:fs";
import * as path from "node:path";
import { createConnection } from "node:net";

export const hash = (s: string) => createHash("sha256").update(s).digest("hex");
export function validThreadId(value: string): boolean {
  return (
    typeof value === "string" &&
    value !== "00000000-0000-0000-0000-000000000000" &&
    /^[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}$/.test(value)
  );
}
export function normalize(text: string) {
  if (/[\uD800-\uDFFF]/u.test(text) || text.includes("\0"))
    throw Error("Invalid Unicode or NUL");
  return text.replace(/\r\n/g, "\n");
}
export function span(raw: string, a: number, b: number) {
  const text = normalize(raw),
    start = Buffer.byteLength(normalize(raw.slice(0, a))),
    end = Buffer.byteLength(normalize(raw.slice(0, b)));
  if (a < 0 || b > raw.length || end <= start)
    throw Error("Select one nonempty range");
  return {
    text,
    start,
    end,
    quote: normalize(raw.slice(a, b)),
    source_hash: hash(text),
  };
}
export function patch(before: string, after: string) {
  const a = Array.from(before),
    b = Array.from(after);
  let l = 0,
    r = 0;
  while (l < a.length && a[l] === b[l]) l++;
  while (
    r < Math.min(a.length, b.length) - l &&
    a[a.length - 1 - r] === b[b.length - 1 - r]
  )
    r++;
  return {
    start: Buffer.byteLength(a.slice(0, l).join("")),
    end: Buffer.byteLength(a.slice(0, a.length - r).join("")),
    text: b.slice(l, b.length - r).join(""),
  };
}
export async function tracked(root: string, file: string) {
  const rel = path.relative(root, file);
  if (
    !rel ||
    rel === ".." ||
    rel.startsWith("../") ||
    path.isAbsolute(rel) ||
    // macOS may alias the root through /var. Reject links below the root.
    fs.realpathSync(file) !== path.join(fs.realpathSync(root), rel)
  )
    throw Error("Select a regular working-tree file");
  const { stdout } = await promisify(execFile)("git", [
    "--literal-pathspecs",
    "-C",
    root,
    "ls-files",
    "--cached",
    "--stage",
    "--full-name",
    "--error-unmatch",
    "-z",
    "--",
    rel,
  ]);
  const rows = stdout.split("\0").filter(Boolean);
  if (
    rows.length !== 1 ||
    rows[0].slice(rows[0].indexOf("\t") + 1) !== rel ||
    !/^100(644|755) [a-f0-9]+ 0\t/.test(rows[0])
  )
    throw Error("Resolve the Git index or select a tracked file");
  return rows[0].split("\t")[0];
}
function openServer(endpoint: string, github?: boolean): Duplex {
  if (!/^https?:\/\//.test(endpoint))
    throw Error("Expected an HTTP(S) server origin");
  const child = spawn("teammates", ["connect", "--server", endpoint], {
    stdio: ["pipe", "pipe", "inherit"],
    env: github ? { ...process.env, TEAMMATES_TOKEN: undefined } : process.env,
  });
  const stream = Duplex.from({ readable: child.stdout, writable: child.stdin });
  child.on("error", (error) => stream.destroy(error));
  child.on("close", () => stream.destroy());
  stream.on("close", () => child.kill());
  return stream;
}

export class Wire {
  get agentTasks() {
    return !!this.automation && !this.automation.socket.destroyed;
  }
  private methods = new Set<string>();
  private notifications = new Set<string>();
  private automation?: Wire;
  automationThread?: string;
  private socket;
  private seq = 0;
  private pending = new Map<
    string,
    { resolve: (value: any) => void; reject: (err: Error) => void }
  >();
  constructor(
    endpoint: string | { server: string; github?: boolean },
    available: () => void,
    closed: () => void,
    private readonly event?: (name: string, data: any) => void,
    private readonly threadId?: string,
    private readonly jobs = false,
  ) {
    const s = (this.socket =
      typeof endpoint === "string"
        ? createConnection(endpoint)
        : openServer(endpoint.server, endpoint.github));
    let rest = "";
    let disconnected = "Disconnected";
    s.setEncoding("utf8");
    s.on("data", (part) => {
      const lines = (rest + part).split("\n");
      rest = lines.pop()!;
      if (Buffer.byteLength(rest) > 8388608) {
        s.destroy();
        return;
      }
      try {
        for (const line of lines) {
          if (Buffer.byteLength(line) > 8388608) throw Error("Frame limit");
          const msg = JSON.parse(line);
          if (this.jobs) {
            if (msg.jsonrpc !== "2.0" || "v" in msg)
              throw Error("Expected ACP v2");
            if ("method" in msg) {
              if ("id" in msg || typeof msg.method !== "string")
                throw Error("Unexpected ACP request");
              const name = msg.method.replace(/^_teammates\//, "");
              if (
                msg.method === "_teammates/" + name &&
                this.notifications.has(name)
              )
                // Attachment and the first notification can share one socket read.
                queueMicrotask(() => event?.(name, msg.params));
              continue;
            }
          } else if (msg.v !== 1) throw Error("Expected workspace event");
          if (msg.event === "auth.error" && typeof endpoint !== "string")
            disconnected =
              "GitHub sign-in failed. Check the server URL, OAuth setup and device code, then retry.";
          if (
            (!threadId && msg.event === "workspace.available") ||
            (threadId &&
              msg.event === "thread.available" &&
              msg.data?.thread_id === threadId)
          )
            available();
          if (!this.jobs && msg.event?.startsWith("auth."))
            event?.(msg.event, msg.data);
          const listener = this.pending.get(msg.id);
          this.pending.delete(msg.id);
          if (msg.error) listener?.reject(Error(msg.error.message));
          else listener?.resolve(msg.result);
        }
      } catch {
        s.destroy();
      }
    });
    s.on("error", (error: NodeJS.ErrnoException) => {
      if (typeof endpoint !== "string" && error.code === "ENOENT")
        disconnected =
          "Install teammates on the workspace host and restart VS Code with teammates on PATH.";
      s.destroy();
    });
    s.on("close", () => {
      for (const p of this.pending.values()) p.reject(Error(disconnected));
      this.pending.clear();
      this.automation?.close();
      this.automation = undefined;
      this.automationThread = undefined;
      closed();
    });
  }
  async attachAutomation(socket: string, client: string, owner: any) {
    if (
      this.threadId ||
      this.jobs ||
      this.automation ||
      !owner.workspace_id ||
      !owner.stream_id ||
      !owner.primary_thread_id
    )
      throw Error("Expected a primary workspace");
    const automation = new Wire(
      socket,
      () => {},
      () => {
        if (this.automation !== automation) return;
        this.automationThread = undefined;
        this.automation = undefined;
      },
      (name, data) => {
        if (this.automation === automation && !this.socket.destroyed)
          this.event?.(name, data);
      },
      undefined,
      true,
    );
    try {
      const init = await automation.send("initialize", {
        protocolVersion: 2,
        info: { name: "teammates-vscode", version: "1" },
        capabilities: {},
      });
      const jobs = init?.capabilities?._meta?.["teammates/jobs"];
      if (
        init?.protocolVersion !== 2 ||
        jobs?.version !== 1 ||
        !Array.isArray(jobs.methods) ||
        !jobs.methods.includes("jobs.attach") ||
        !Array.isArray(jobs.notifications)
      )
        throw Error("Expected an ACP v2 jobs endpoint");
      automation.methods = new Set(jobs.methods);
      automation.notifications = new Set(jobs.notifications);
      const hello = await automation.send("_teammates/jobs.attach", {
        client_instance_id: client,
        workspace_id: owner.workspace_id,
        stream_id: owner.stream_id,
      });
      if (
        hello?.protocol_version !== 2 ||
        !hello.capabilities?.includes("agent_tasks") ||
        hello.workspace_id !== owner.workspace_id ||
        hello.stream_id !== owner.stream_id ||
        hello.primary_thread_id !== owner.primary_thread_id ||
        this.socket.destroyed
      )
        throw Error("Wrong automation workspace or incompatible client");
      this.automation = automation;
      this.automationThread = hello.primary_thread_id;
      return hello;
    } catch (error) {
      automation.close();
      throw error;
    }
  }

  request(method: string, params: object = {}): Promise<any> {
    if (
      method.startsWith("jobs.") &&
      method !== "jobs.attach" &&
      this.automation?.methods.has(method)
    )
      return this.automation.send("_teammates/" + method, params);
    if (
      this.jobs ||
      method.includes("/") ||
      /^(jobs|agent|actor|buffer|session|run|permission|proposal|responsibility|task)\.|^(annotation\.assign|document\.capture|memory\.search)$/.test(
        method,
      )
    )
      return Promise.reject(
        Error(
          "agent_configuration: This operation requires a supported ACP v2 jobs connection",
        ),
      );
    if (this.agentTasks && method.startsWith("integration."))
      params = { ...params, review_drafts: true };
    return this.send(method, params);
  }

  private send(method: string, params: object): Promise<any> {
    return new Promise((resolve, reject) => {
      if (this.socket.destroyed) throw Error("Disconnected");
      const id = String(++this.seq);
      if (this.threadId) {
        if ("thread_id" in params && params.thread_id !== this.threadId)
          throw Error("The request belongs to a different Thread");
        params = { ...params, thread_id: this.threadId };
      }
      const line = JSON.stringify(
        this.jobs
          ? { jsonrpc: "2.0", id, method, params }
          : { v: 1, id, method, params },
      );
      if (Buffer.byteLength(line) > 8388608) throw Error("Frame limit");
      this.pending.set(id, { resolve, reject });
      this.socket.write(line + "\n");
    });
  }
  close() {
    this.socket.destroy();
  }
}

type Params = Record<string, any>;
type Source = { version?: string; dependency?: string };
export type Capture = ReturnType<typeof span> &
  Source & {
    path: string;
    index?: string;
    head?: string;
    editorVersion: number;
    epoch: number;
    sequence: number;
  };
type Intent = {
  method: string;
  path: string;
  params: Params;
  capture?: Capture;
  depends?: string;
  request?: Params;
};
type Mirror = {
  id?: string;
  source: Source;
  text: string;
  sequence: number;
  blocked?: string;
  base?: Params;
};
type State = {
  format: 2;
  threadId?: string;
  client: string;
  workspace?: string;
  stream?: string;
  cursor?: number;
  projected?: number;
  branch?: string;
  agents?: string[];
  docs: Record<string, Mirror>;
  queue: Intent[];
  receipts: Record<string, Params>;
};
export class Journal {
  state: State;
  failed = false;
  private lock: number;
  constructor(
    readonly file: string,
    threadId?: string,
  ) {
    fs.mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 });
    this.lock = fs.openSync(file + ".lock", "a", 0o600);
    try {
      // flock on the inherited open file description survives helper exit.
      const stdio: ["ignore", "ignore", "ignore", number] = [
        "ignore",
        "ignore",
        "ignore",
        this.lock,
      ];
      if (process.platform === "darwin") {
        execFileSync(
          "/usr/bin/python3",
          [
            "-I",
            "-S",
            "-c",
            "import fcntl; fcntl.flock(3, fcntl.LOCK_EX | fcntl.LOCK_NB)",
          ],
          { stdio },
        );
      } else {
        execFileSync("/usr/bin/flock", ["-n", "3"], { stdio });
      }
      this.state = fs.existsSync(file)
        ? JSON.parse(fs.readFileSync(file, "utf8"))
        : {
            format: 2,
            threadId,
            client: randomUUID(),
            docs: {},
            queue: [],
            receipts: {},
          };
      if (this.state.format !== 2) throw Error("Unknown journal version");
      if (this.state.threadId !== threadId)
        throw Error("Journal belongs to a different Thread");
      this.save();
    } catch (e) {
      this.close();
      throw e;
    }
  }
  close() {
    fs.closeSync(this.lock);
  }
  save() {
    try {
      const fd = fs.openSync(this.file + ".tmp", "w", 0o600);
      try {
        fs.writeFileSync(fd, JSON.stringify(this.state));
        fs.fsyncSync(fd);
      } finally {
        fs.closeSync(fd);
      }
      fs.renameSync(this.file + ".tmp", this.file);
      const dir = fs.openSync(path.dirname(this.file), "r");
      try {
        fs.fsyncSync(dir);
      } finally {
        fs.closeSync(dir);
      }
    } catch (e) {
      this.failed = true;
      throw e;
    }
  }
  observe(path: string, text: string) {
    const docs = this.state.docs;
    let d = Object.hasOwn(docs, path) ? docs[path] : undefined;
    if (d?.blocked) throw Error(d.blocked);
    const op_id = randomUUID();
    if (!d) {
      d = { text, sequence: 0, source: { dependency: op_id } };
      Object.defineProperty(docs, path, {
        value: d,
        enumerable: true,
        writable: true,
        configurable: true,
      });
      this.state.queue.push({
        method: "document.open",
        path,
        params: { path, text, op_id },
      });
    } else if (d.text !== text) {
      const params: Params = {
        op_id,
        sequence: ++d.sequence,
        before_hash: hash(d.text),
        after_hash: hash(text),
        edits: [patch(d.text, text)],
        base_version: d.source.version,
      };
      this.state.queue.push({
        method: "document.edit_local",
        path,
        params,
        depends: d.source.dependency,
      });
      d.text = text;
      d.source = { dependency: op_id };
    } else return d;
    this.save();
    return d;
  }
  submit(path: string, method: string, params: Params, capture?: Capture) {
    const op_id = randomUUID();
    this.state.queue.push({
      path,
      method,
      params: { ...params, op_id },
      capture,
    });
    if (typeof params.body === "string") {
      const mentions = new Set(
        Array.from(params.body.matchAll(/(?:^|[^\w@])@([\w-]+)/g), (m) => m[1]),
      );
      for (const agent_id of this.state.agents ?? []) {
        if (!mentions.has(agent_id)) continue;
        this.state.queue.push({
          path,
          method: "jobs.assign",
          params: { op_id: randomUUID(), agent_id, mode: "review" },
          depends: op_id,
        });
      }
    }
    this.save();
    return op_id;
  }
  selection(capture: Capture) {
    const doc = this.state.docs[capture.path];
    const receipt =
      capture.dependency && this.state.receipts[capture.dependency];
    const version = receipt
      ? receipt.authored_version || receipt.version
      : capture.version;
    if (!doc?.id || doc.blocked || !version)
      throw Error(doc?.blocked || "Wait for the captured edit to synchronize");
    return {
      document_id: doc.id,
      version,
      start: capture.start,
      end: capture.end,
    };
  }
  async drain(w: Wire, admitted: (op: string, r: Params) => void) {
    const { queue, docs, receipts } = this.state;
    while (queue.length && !this.failed) {
      const item = queue[0];
      if (item.method === "annotation.assign") item.method = "jobs.assign";
      const d = docs[item.path],
        { method, params, capture, depends } = item;
      if (d?.blocked) throw Error(d.blocked);
      if (!item.request) {
        const p = { ...params };
        if (method.startsWith("document.") && method !== "document.open")
          p.document_id = d.id;
        if (depends) {
          const receipt = receipts[depends];
          if (method === "jobs.assign") p.annotation_id = receipt.annotation_id;
          else if (receipt.authored_version) p.previous_op = depends;
          else p.base_version = receipt.version;
        }
        if (capture) {
          const r = capture.dependency && receipts[capture.dependency];
          Object.assign(p, {
            document_id: d.id,
            version: r ? r.authored_version || r.version : capture.version,
            start: capture.start,
            end: capture.end,
            quote: capture.quote,
            source_hash: capture.source_hash,
            index: capture.index,
            git_head: capture.head,
          });
        }
        item.request = p;
        this.save();
      }
      let result;
      try {
        result = await w.request(method, item.request);
      } catch (e) {
        const error = String(e);
        if (
          !error.includes("undo_unavailable:") &&
          !(
            method === "jobs.assign" &&
            /(agent_configuration|unknown_agent|unresolved_target|permission_denied):/.test(
              error,
            )
          )
        )
          throw e;
        receipts[params.op_id] = { rejected: error, request: item.request };
        queue.shift();
        this.save();
        admitted(params.op_id, receipts[params.op_id]);
        continue;
      }
      if (this.failed) return;
      if (method === "document.open") {
        d.id = result.document_id;
        d.base = result;
        if (
          result.retired ||
          result.text !== params.text ||
          result.path_candidates.length !== 1
        ) {
          d.blocked =
            "Registration differs from local seed. Reconcile " + item.path;
          this.save();
          throw Error(d.blocked);
        }
      }
      receipts[params.op_id] = {
        version: result.version,
        authored_version: result.authored_version,
        annotation_id: result.annotation_id,
        id: result.id,
      };
      if (d.source.dependency === params.op_id)
        d.source = { version: result.authored_version || result.version };
      queue.shift();
      this.save();
      admitted(params.op_id, result);
    }
  }
}
