import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import * as v from "vscode";
import * as path from "node:path";
import { responsibilities } from "./responsibilities";
import { Reviews, Target } from "./review";
import { threadHistory } from "./threadHistory";
import { Sidebar } from "./sidebar";
import { avatarUri } from "./avatar";
import { startDevelopmentOwner } from "./development";
import {
  Capture,
  Journal,
  Wire,
  hash,
  normalize,
  span,
  tracked,
  validThreadId,
  patch,
} from "./core";

type Repo = {
  rootUri: v.Uri;
  state: {
    HEAD?: { name?: string; commit?: string };
    onDidChange: v.Event<void>;
  };
};
type Git = {
  getRepository(uri: v.Uri): Repo | undefined;
  onDidOpenRepository: v.Event<Repo>;
  onDidCloseRepository: v.Event<Repo>;
};
type Doc = v.TextDocument;
type Binding = {
  doc: Doc;
  key: string;
  epoch: number;
  version: number;
  expected?: {
    before: number;
    text: string;
    seen: boolean;
    raw: string;
    view: any;
  };
};
type Thread = {
  root: Root;
  key: string;
  capture?: Capture;
  id?: string;
  annotation?: any;
  op?: string;
};
const threads = new Map<v.CommentThread, Thread>();
const roots = new Map<string, Root>();
const config = () => v.workspace.getConfiguration("teammates");
let controller: v.CommentController;
let git: Git;
let development: Awaited<ReturnType<typeof startDevelopmentOwner>>;
let debugSidebar: Sidebar | undefined;
async function chooseAgent(root: Root) {
  const ids = root.j.state.agents ?? [];
  if (!ids.length)
    throw Error(
      "Configure agents in ~/.config/teammates/agents.json and restart teammates-automation.",
    );
  if (ids.length === 1) return ids[0];
  const choice = await v.window.showQuickPick(
    ids.map((id) => ({
      id,
      label: root.actors[id]?.name ?? id,
      description: id,
    })),
    { title: "Choose an agent" },
  );
  return choice?.id;
}
let storage: string;
let status: v.StatusBarItem;
const message = (e: unknown) =>
  v.window.showErrorMessage("Teammates · " + String(e));
function projects(
  raw: string,
  changes: readonly v.TextDocumentContentChangeEvent[],
  target: string,
) {
  // VS Code can simplify a replace to smaller changes. Replay the actual
  // disjoint ranges against the captured preimage before suppressing them.
  let result = raw;
  for (const c of [...changes].sort((a, b) => b.rangeOffset - a.rangeOffset)) {
    result =
      result.slice(0, c.rangeOffset) +
      c.text +
      result.slice(c.rangeOffset + c.rangeLength);
  }
  return normalize(result) === target;
}
function point(text: string, offset: number) {
  const lines = Buffer.from(text).subarray(0, offset).toString().split("\n");
  return new v.Position(lines.length - 1, lines.at(-1)!.length);
}
function comment(body: string, name: string): v.Comment {
  return {
    body,
    author: { name, iconPath: v.Uri.parse(avatarUri(name)) },
    mode: v.CommentMode.Preview,
  };
}
function route(doc: Doc) {
  if (doc.uri.scheme !== "file" || doc.isClosed)
    throw Error("Use a working-tree file");
  const repo = git.getRepository(doc.uri);
  if (!repo) throw Error("Open the owning Git repository");
  return connectRepository(repo);
}
function connectRepository(repo: Repo) {
  const dir = repo.rootUri.fsPath;
  const socket = development
    ? development.root === dir && development.socket
    : config().get<Record<string, string>>("roots")?.[dir] ||
      (v.workspace.workspaceFolders?.length === 1 &&
        v.workspace.workspaceFolders[0].uri.fsPath === dir &&
        config().get<string>("socket"));
  if (!socket) throw Error("Configure teammates.roots for " + dir);
  const threadId = development
    ? undefined
    : config().get<Record<string, string>>("threadIds")?.[dir];
  if (threadId !== undefined && !validThreadId(threadId))
    throw Error("Expected a child Thread ID for " + dir);
  let root = roots.get(dir);
  if (!root) {
    root = new Root(repo, dir, socket, threadId);
    roots.set(dir, root);
  }
  if (root.threadId !== threadId) {
    root.fence();
    throw Error("Thread changed. Reload the window to open its journal.");
  }
  if (root.socket !== socket || root.fenced)
    throw Error("Checkout changed. Review the journal before reconnecting.");
  return root;
}
function freeze(uri?: v.Uri) {
  const editor = v.window.activeTextEditor;
  if (
    !editor ||
    editor.selections.length !== 1 ||
    (uri && uri.toString() !== editor.document.uri.toString())
  )
    throw Error("Select one range in the active editor");
  const doc = editor.document,
    selection = editor.selection,
    version = doc.version;
  const raw = doc.getText(),
    source = span(
      raw,
      doc.offsetAt(selection.start),
      doc.offsetAt(selection.end),
    );
  const root = route(doc),
    key = path.relative(root.dir, doc.uri.fsPath);
  const binding = root.bindings.get(doc);
  const existing = binding && root.j.state.docs[key];
  if (existing && existing.text !== source.text)
    throw Error("Wait for pending source recovery");
  if (binding?.expected) throw Error("Shared edit in progress");
  return {
    root,
    key,
    editor,
    doc,
    selection,
    version,
    source,
    binding,
    sequence: existing?.sequence ?? 0,
    ref: existing && { ...existing.source },
    epoch: root.epoch,
  };
}
async function capture(uri?: v.Uri) {
  const f = freeze(uri);
  const { root, key, source, doc, version } = f;
  const index = await tracked(root.dir, doc.uri.fsPath);
  if (doc.isClosed || root.epoch !== f.epoch || root.fenced)
    throw Error("Attachment changed");
  if (!f.ref && version !== doc.version)
    throw Error("Changed during initial registration. Select again.");
  const d = root.attach(doc);
  if (!d || d.blocked || (d.text !== source.text && !f.ref))
    throw Error(d?.blocked || "Invalid binding");
  const capture: Capture = {
    ...source,
    ...(f.ref || d.source),
    index,
    path: key,
    head: root.repo.state.HEAD?.commit,
    editorVersion: version,
    epoch: f.epoch,
    sequence: f.sequence,
  };
  return { ...f, capture };
}

async function frozenSelection() {
  const { root, capture: source, epoch, doc } = await capture();
  const wire = root.wire;
  if (!root.ready || !wire)
    throw Error("Selection context requires a connected owner");
  if (source.dependency && !root.j.state.receipts[source.dependency]) {
    root.refresh();
    let pending = root.syncing;
    while (pending && !root.j.state.receipts[source.dependency]) {
      await pending;
      if (pending === root.syncing) break;
      pending = root.syncing;
    }
  }
  if (
    root.epoch !== epoch ||
    doc.isClosed ||
    root.stopped ||
    root.fenced ||
    root.wire !== wire
  )
    throw Error("Attachment changed");
  return { root, wire, source, selection: root.j.selection(source) };
}

class Root {
  syncing?: Promise<void>;
  selectionRuns = false;
  username?: string;
  actors: Record<string, { name: string }> = {};
  j: Journal;
  wire?: Wire;
  ready = false;
  stopped = false;
  fenced = false;
  busy = false;
  dirty = false;
  epoch = 0;
  delay = 250;
  bindings = new Map<Doc, Binding>();
  watcher: v.Disposable;
  timer?: NodeJS.Timeout;
  constructor(
    readonly repo: Repo,
    readonly dir: string,
    readonly socket: string,
    readonly threadId?: string,
  ) {
    const scope = dir + "\0" + socket + (threadId ? "\0" + threadId : "");
    this.j = new Journal(path.join(storage, hash(scope) + ".json"), threadId);
    const check = () => {
      const head = repo.state.HEAD;
      if (!head) return;
      const branch = JSON.stringify([head.name, head.commit]);
      if (this.j.state.branch && this.j.state.branch !== branch) this.fence();
      else {
        this.j.state.branch = branch;
        this.j.save();
      }
    };
    this.watcher = repo.state.onDidChange(check);
    check();
    if (!this.fenced) this.connect();
  }
  fence() {
    this.epoch++;
    this.fenced = true;
    this.wire?.close();
    this.show("Checkout changed · review required");
  }
  show(note: string) {
    debugSidebar?.showOwnerStatus(note);
    status.text =
      "$(comment-discussion) Teammates · " +
      (this.threadId ? this.threadId.slice(7, 15) + " · " : "") +
      note;
    status.tooltip =
      this.dir +
      " · " +
      this.j.state.queue.length +
      " queued · selective undo resets on server restart";
    status.show();
  }
  dispose() {
    this.stopped = true;
    clearTimeout(this.timer);
    this.watcher.dispose();
    this.wire?.close();
    this.j.failed = true;
    this.j.close();
  }
  connect() {
    if (this.stopped || this.fenced) return;
    this.show("Connecting");
    const w = (this.wire = new Wire(
      this.socket,
      () => this.refresh(),
      () => {
        if (this.stopped || this.fenced) return;
        this.ready = false;
        this.username = undefined;
        this.show("Offline");
        this.timer = setTimeout(() => this.connect(), this.delay);
        this.delay = Math.min(15000, this.delay * 2);
      },
      (name, data) => {
        if (this.stopped || this.fenced || w !== this.wire) return;
        if (name === "jobs.permission") {
          void v.window
            .showWarningMessage(
              `${data.name} (${data.agent_id}) requests ${data.tool} on ${data.target}`,
              { modal: true, detail: `${this.dir}\n${data.detail}` },
              { title: "Allow once" },
              { title: "Deny", isCloseAffordance: true },
            )
            .then((choice) => {
              if (
                this.stopped ||
                this.fenced ||
                w !== this.wire ||
                !w.agentTasks
              )
                return;
              return w
                .request("jobs.decide", {
                  request_id: data.request_id,
                  decision:
                    choice?.title === "Allow once" ? "allow_once" : "deny",
                })
                .catch(message);
            });
          return;
        }
        if (name === "jobs.assignment_updated" && w.automationThread) {
          const label = data.has_draft ? "draft ready for review" : data.status;
          void v.window
            .showInformationMessage(
              "Teammates · " + data.agent_id + " · " + label,
              "Show assignment",
            )
            .then(async (choice) => {
              if (!choice || this.stopped || this.fenced || w !== this.wire)
                return;
              const task = await w.request("jobs.get", {
                thread_id: data.thread_id,
                run_id: data.run_id,
              });
              const document = await v.workspace.openTextDocument({
                language: "plaintext",
                content: task.answer || "Assignment " + task.status,
              });
              if (!this.stopped && !this.fenced && w === this.wire)
                await v.window.showTextDocument(document, v.ViewColumn.Beside);
            })
            .then(undefined, message);
          return;
        }
        if (name === "jobs.schedule_progress") {
          if (data.status !== "running") {
            const path = Object.keys(this.j.state.docs).find(
              (key) => this.j.state.docs[key].id === data.file_id,
            );
            void v.window.showInformationMessage(
              "Teammates · " +
                data.actor_id +
                " · " +
                (path ?? data.file_id) +
                " · " +
                (data.denial ?? data.status) +
                ". Open Manage Responsibilities to inspect.",
            );
          }
          return;
        }
      },
      this.threadId,
    ));
    const s = this.j.state;
    w.request("hello", { client_instance_id: s.client })
      .then(async (h) => {
        if (this.stopped || this.fenced || w !== this.wire) return;
        if (
          h.thread_id !== this.threadId ||
          (this.threadId && !h.capabilities?.includes("thread_tree")) ||
          !h.capabilities?.includes("edit_local") ||
          !h.capabilities.includes("automatic_sync") ||
          (s.workspace && s.workspace !== h.workspace_id) ||
          (s.stream && s.stream !== h.stream_id)
        ) {
          this.fence();
          throw Error("Wrong workspace or incompatible service");
        }
        this.username = h.username;
        const socket =
          !this.threadId &&
          !development &&
          config().get<Record<string, string>>("automationSockets")?.[this.dir];
        let jobs: any = { capabilities: [] };
        if (socket) {
          try {
            jobs = await w.attachAutomation(socket, s.client, h);
          } catch (error) {
            message(error);
            jobs = { capabilities: [] };
          }
          if (this.stopped || this.fenced || w !== this.wire) return;
        }
        s.agents = jobs.acp?.agents ?? [];
        this.actors = jobs.acp?.actors ?? {};
        debugSidebar?.showAgents(s.agents ?? []);
        this.selectionRuns =
          w.agentTasks && jobs.capabilities.includes("run_selection_context");
        s.workspace = h.workspace_id;
        s.stream = h.stream_id;
        this.j.save();
        this.ready = true;
        this.delay = 250;
        this.refresh();
      })
      .catch((e) => {
        if (e.message !== "Disconnected") message(e);
        w.close();
      });
  }
  attach(doc: Doc) {
    const key = path.relative(this.dir, doc.uri.fsPath),
      text = normalize(doc.getText());
    if (this.fenced || doc.isClosed) return;
    const old = Object.hasOwn(this.j.state.docs, key)
      ? this.j.state.docs[key]
      : undefined;
    if (!this.bindings.has(doc)) {
      if (old && old.text !== text && doc.isDirty) {
        old.blocked = "Dirty reopen differs from journal";
        this.j.save();
      }
      this.bindings.set(doc, {
        doc,
        key,
        epoch: this.epoch,
        version: doc.version,
      });
    }
    const d = old || this.j.observe(key, text);
    this.refresh();
    return d;
  }
  changed(e: v.TextDocumentChangeEvent) {
    const b = this.bindings.get(e.document);
    if (!b || !e.contentChanges.length || this.fenced) return;
    const text = normalize(b.doc.getText()),
      expected = b.expected;
    b.version = b.doc.version;
    if (
      expected &&
      !expected.seen &&
      expected.before + 1 === b.version &&
      expected.text === text &&
      projects(expected.raw, e.contentChanges, text)
    ) {
      expected.seen = true;
      return;
    }
    // A keystroke after the projection event belongs to the projected source,
    // even if applyEdit's promise has not settled yet.
    if (expected?.seen && expected.before + 2 === b.version) {
      const d = this.j.state.docs[b.key];
      d.text = expected.text;
      d.base = expected.view;
      d.source = { frontiers: expected.view.frontiers };
    }
    if (expected && !expected.seen && text === expected.text) {
      const d = this.j.state.docs[b.key];
      d.blocked = "Uncertain projection event. Review before resuming.";
      this.j.save();
      this.show("Reconciliation needed");
      return;
    }
    if (
      !b.doc.isDirty &&
      normalize(readFileSync(b.doc.uri.fsPath, "utf8")) === text &&
      !e.reason
    ) {
      this.fence();
      return;
    }
    const base = this.j.state.docs[b.key];
    if (
      !projects(base.text, e.contentChanges, text) &&
      !projects(base.text.replace(/\n/g, "\r\n"), e.contentChanges, text)
    ) {
      base.blocked = "Edit preimage differs from the journal";
      this.j.save();
      this.show("Reconciliation needed");
      return;
    }
    this.j.observe(b.key, text);
    this.refresh();
  }
  refresh() {
    this.dirty = true;
    if (this.busy || !this.ready || this.stopped || this.fenced) return;
    this.busy = true;
    this.syncing = this.sync(this.wire!)
      .catch((e) => {
        this.show(String(e.message).slice(0, 70));
        if (e.message !== "Disconnected") message(e);
      })
      .finally(() => {
        this.busy = false;
        if (this.dirty && !this.j.failed) this.refresh();
      });
  }
  async sync(w: Wire) {
    this.dirty = false;
    const s = this.j.state;
    await this.j.drain(w, (op, r) => {
      if (r.rejected) {
        message(r.rejected);
        return;
      }
      for (const [t, a] of threads)
        if (a.op === op) {
          a.id = r.annotation_id;
          a.capture = undefined;
          t.contextValue = "admitted";
          t.canReply = true;
        }
    });
    const head = await w.request("workspace.subscribe");
    if (this.stopped || this.fenced || w !== this.wire) return;
    // Persist invalidations independently of projecting any open buffer.
    if (s.cursor !== undefined && s.cursor <= head.sequence) {
      while (s.cursor < head.sequence) {
        const page = await w.request("workspace.changes", {
          stream_id: s.stream,
          after: s.cursor,
        });
        if (this.stopped || this.fenced || w !== this.wire) return;
        if (
          !page.events.length ||
          page.events.some(
            (e: any, i: number) => e.sequence !== s.cursor! + i + 1,
          )
        )
          break;
        s.cursor = Math.min(head.sequence, page.events.at(-1).sequence);
        this.j.save();
      }
    }
    s.cursor = head.sequence;
    this.j.save();
    for (const b of this.bindings.values()) {
      const d = s.docs[b.key];
      if (!d.id || d.blocked || s.queue.length) continue;
      const view = await w.request("document.read", {
        document_id: d.id,
        frontiers: head.frontiers,
      });
      if (!this.valid(b) || s.queue.length) continue;
      if (
        view.retired ||
        view.path !== b.key ||
        view.path_candidates.length !== 1
      ) {
        d.blocked = "Path moved or ambiguous";
        this.j.save();
        continue;
      }
      await this.project(b, view);
    }
    if (this.stopped || this.fenced || s.queue.length) return;
    const list = await w
      .request("annotation.list", { frontiers: head.frontiers })
      .catch(async (err) => {
        if (!/frame|result_too_large/i.test(err.message)) throw err;
        const annotations = [];
        for (let offset = 0; ; offset += 128) {
          const { ids } = await w.request("workspace.page", {
            frontiers: head.frontiers,
            kind: "annotations",
            offset,
          });
          for (const annotation_id of ids)
            annotations.push(
              await w.request("annotation.read", {
                annotation_id,
                frontiers: head.frontiers,
              }),
            );
          if (ids.length < 128) break;
        }
        return { annotations };
      });
    if (this.stopped || this.fenced || s.queue.length) return;
    for (const a of list.annotations) this.render(a);
    s.projected = head.sequence;
    this.j.save();
    this.show(
      Object.values(s.docs).some((d) => d.blocked)
        ? "Reconciliation needed"
        : "Connected",
    );
  }
  valid(b: Binding) {
    return (
      !this.stopped &&
      !this.fenced &&
      this.bindings.get(b.doc) === b &&
      !b.doc.isClosed &&
      b.epoch === this.epoch
    );
  }
  async project(b: Binding, view: any) {
    const { doc, key } = b,
      d = this.j.state.docs[key],
      raw = doc.getText();
    if (
      !this.valid(b) ||
      doc.version !== b.version ||
      this.j.state.queue.length
    )
      return;
    if (normalize(raw) !== d.text && doc.isDirty)
      throw Error("Projection preimage changed");
    if (normalize(raw) !== view.text) {
      const edit = new v.WorkspaceEdit();
      const before = normalize(raw),
        delta = patch(before, view.text);
      edit.replace(
        doc.uri,
        new v.Range(point(before, delta.start), point(before, delta.end)),
        delta.text,
      );
      const pending = {
        before: b.version,
        text: view.text,
        seen: false,
        raw,
        view,
      };
      b.expected = pending;
      let ok = false;
      try {
        ok = await v.workspace.applyEdit(edit);
      } finally {
        b.expected = undefined;
      }
      if (!this.valid(b)) return;
      if (!ok || !pending.seen) {
        if (pending.seen) {
          d.blocked = "Uncertain projection";
          this.j.save();
        }
        throw Error("Projection failed");
      }
      if (
        doc.version !== pending.before + 1 ||
        normalize(doc.getText()) !== view.text
      )
        return;
    }
    d.text = view.text;
    d.source = { frontiers: view.frontiers };
    d.base = view;
    this.j.save();
  }
  render(a: any) {
    const resolution = a.semantic_resolution || a.resolution;
    const live =
      resolution.targets?.length === 1 &&
      !["deleted", "ambiguous", "pending", "unavailable_history"].includes(
        resolution.status,
      ) &&
      typeof resolution.targets[0].start === "number";
    const target = live ? resolution.targets[0] : a.original;
    const b = [...this.bindings.values()].find(
      (x) => this.j.state.docs[x.key]?.id === target.document_id,
    );
    if (!b || !this.valid(b) || this.j.state.docs[b.key].blocked) {
      for (const [t, m] of threads)
        if (m.root === this && m.id === a.annotation_id) {
          t.range = undefined as unknown as v.Range;
          t.label = "Attachment unavailable · " + a.original.quote.slice(0, 80);
          m.annotation = a;
        }
      return;
    }
    const text = this.j.state.docs[b.key].text;
    const range = live
      ? new v.Range(point(text, target.start), point(text, target.end))
      : undefined;
    let thread: v.CommentThread | undefined;
    for (const [t, m] of threads)
      if (m.root === this && m.id === a.annotation_id) {
        if (m.key === b.key) thread = t;
        else
          t.label = "Moved to " + b.key + " · existing replies still post here";
      }
    // VS Code supports file comments with an undefined range at runtime.
    if (!thread)
      thread = controller.createCommentThread(b.doc.uri, range as v.Range, []);
    threads.set(thread, {
      root: this,
      key: b.key,
      id: a.annotation_id,
      annotation: a,
    });
    thread.range = range as v.Range;
    thread.contextValue = "admitted";
    thread.label = [a.status, resolution.status, resolution.confidence]
      .filter(Boolean)
      .join(" · ");
    thread.state =
      a.status === "resolved"
        ? v.CommentThreadState.Resolved
        : v.CommentThreadState.Unresolved;
    thread.comments = [
      comment(
        a.body + (live ? "" : "\nOriginal selection: " + a.original.quote),
        a.author,
      ),
      ...a.replies.map((r: any) => comment(r.body, r.author)),
    ];
  }
}
export async function activate(context: v.ExtensionContext) {
  storage = context.globalStorageUri.fsPath;
  controller = v.comments.createCommentController("teammates", "Teammates");
  status = v.window.createStatusBarItem(v.StatusBarAlignment.Left);
  status.command = "teammates.status";
  context.subscriptions.push(controller, status);
  const extension = v.extensions.getExtension("vscode.git")!;
  git = (await extension.activate()).getAPI(1);
  development = await startDevelopmentOwner(context);
  if (development) storage = path.dirname(development.socket);
  function command(id: string, fn: (...args: any[]) => any) {
    context.subscriptions.push(
      v.commands.registerCommand("teammates." + id, async (...args) => {
        try {
          return await fn(...args);
        } catch (e) {
          message(e);
          throw e;
        }
      }),
    );
  }
  const avatars = v.window.createTextEditorDecorationType({});
  context.subscriptions.push(avatars);
  const sidebar = new Sidebar(context);
  if (development) {
    debugSidebar = sidebar;
    sidebar.showOwnerStatus("Waiting for Git");
  }
  command("configure", () =>
    v.commands.executeCommand("teammates.connection.focus"),
  );
  command("disconnect", () => sidebar.remote.disconnect());
  const reviews = new Reviews(context);
  function reviewTarget(start = false): Target {
    const document = v.window.activeTextEditor?.document;
    if (!document) throw Error("Open a synchronized file first.");
    const root = route(document),
      binding = root.bindings.get(document);
    if (start && !root.wire?.agentTasks)
      throw Error(
        "Connect teammates-automation to start a review for this worktree.",
      );
    if (start && root.threadId)
      throw Error("Start a teammate from the default Thread.");
    const wire = root.wire,
      file = binding && root.j.state.docs[binding.key]?.id;
    if (!wire || !file || !binding)
      throw Error("Wait for this file to synchronize.");
    const epoch = root.epoch;
    const check = () => {
      const state = root.j.state.docs[binding.key];
      if (
        !root.ready ||
        root.wire !== wire ||
        root.fenced ||
        root.stopped ||
        root.epoch !== epoch ||
        root.j.state.queue.length ||
        state?.blocked ||
        state?.id !== file ||
        document.isClosed ||
        root.bindings.get(document) !== binding ||
        binding.expected ||
        state.text !== normalize(document.getText())
      )
        throw Error("Synchronize this file and reopen the review.");
    };
    check();
    return {
      wire,
      file,
      check,
      language: document.languageId,
      source: document,
      path: binding.key,
    };
  }
  command("responsibilities", () => responsibilities(reviewTarget(true)));
  command("agentReview", () => reviews.start(reviewTarget(true)));
  command("reviewIntegration", () => reviews.choose(reviewTarget()));
  command("resolveIntegration", () => reviews.resolve());
  command("approveIntegration", () => reviews.decide(true));
  command("rejectIntegration", () => reviews.decide(false));
  command("threadHistory", async () => {
    const doc = v.window.activeTextEditor?.document;
    if (!doc) throw Error("Open a tracked file first");
    const root = route(doc);
    if (!root.wire || !root.ready)
      throw Error("Connect to the private owner first.");
    await threadHistory(root.wire, root.threadId);
  });
  command("forkThread", async () => {
    const doc = v.window.activeTextEditor?.document;
    if (!doc) throw Error("Open a tracked file first");
    const root = route(doc);
    const wire = root.wire;
    if (!wire || !root.ready || root.j.state.queue.length)
      throw Error("Wait for the shared journal to synchronize before forking");
    const head = await wire.request("thread.read");
    const child = await wire.request("thread.fork", {
      op_id: randomUUID(),
      frontiers: head.frontiers,
    });
    const action = await v.window.showInformationMessage(
      "Forked the last synchronized version. Child Thread " + child.thread_id,
      "Copy Thread ID",
    );
    if (action) await v.env.clipboard.writeText(child.thread_id);
    return child.thread_id;
  });
  command("shared", async () => {
    const session = await sidebar.forDiscussions();
    if (!session) return;
    const { wire, user } = session;
    try {
      type Item = { kind: string; id: string; title: string; reply?: boolean };
      const { items }: { items: Item[] } = await wire.request("shared.list");
      if (!items.length) {
        void v.window.showInformationMessage(
          "Signed in as " +
            user +
            ". Ask the owner to grant access, then reopen Shared Discussions.",
        );
        return;
      }
      const choice = await v.window.showQuickPick(
        items.map((item) => ({
          label: item.title,
          description: item.kind + " · " + item.id,
          item,
        })),
        { title: "Shared with " + user },
      );
      if (!choice) return;
      const { id, kind, reply } = choice.item;
      let after = "0",
        content = "",
        firstLine = 0;
      const authorLines: number[] = [];
      for (;;) {
        const page = await wire.request("shared.read", { kind, id, after });
        const lines = page.text.split("\n");
        for (const line of page.author_lines ?? []) {
          if (Number.isInteger(line) && line >= 0 && line < lines.length)
            authorLines.push(firstLine + line);
        }
        firstLine += lines.length - 1;
        content += page.text;
        if (page.done) break;
        after = page.next;
      }
      const doc = await v.workspace.openTextDocument({
        language: "plaintext",
        content: content || "No messages yet.",
      });
      const editor = await v.window.showTextDocument(doc, { preview: true });
      editor.setDecorations(
        avatars,
        authorLines.map((line) => {
          const { range, text } = doc.lineAt(line);
          return {
            range,
            renderOptions: {
              before: {
                contentIconPath: v.Uri.parse(avatarUri(text)),
                margin: "0 0.45em 0 0",
              },
            },
          };
        }),
      );
      if (
        reply &&
        (await v.window.showInformationMessage(
          "Reply to this shared thread?",
          "Reply",
        )) === "Reply"
      ) {
        const body = await v.window.showInputBox({
          prompt: "Reply to " + choice.label,
        });
        if (body?.trim()) {
          await wire.request("shared.reply", { id, body, op_id: randomUUID() });
          void v.window.showInformationMessage("Reply posted");
        }
      }
    } catch (error) {
      sidebar.remote.disconnect(wire);
      throw error;
    }
  });
  command("context", async () => {
    const { wire, selection, source } = await frozenSelection();
    const page = await wire.request("context.selection", selection);
    if (
      page.root?.document_hash !== source.source_hash ||
      page.root.text !== source.quote
    )
      throw Error("Selection differs from the registered version");
    const view = await v.workspace.openTextDocument({
      language: "json",
      content: JSON.stringify(page, null, 2),
    });
    await v.window.showTextDocument(view, v.ViewColumn.Beside);
    return page;
  });
  command("askSelection", async () => {
    const { root, wire, selection, source } = await frozenSelection();
    if (!root.selectionRuns)
      throw Error("The owner does not support selection runs");
    const agent_id = await chooseAgent(root);
    if (!agent_id) return;
    const prompt = await v.window.showInputBox({
      prompt: "Ask Teammates about the captured selection",
    });
    if (!prompt?.trim()) return;
    if (root.stopped || root.fenced || wire !== root.wire)
      throw Error("Attachment changed");
    if (!wire.automationThread)
      throw Error("Configure the automation socket for this worktree");

    const run = await wire.request("jobs.submit", {
      op_id: randomUUID(),
      thread_id: wire.automationThread,
      selection,
      source_hash: source.source_hash,
      prompt,
      agent_id,
    });
    const scope = { run_id: run.run_id, thread_id: run.thread_id };
    return v.window.withProgress(
      {
        location: v.ProgressLocation.Notification,
        title: "Teammates · " + agent_id,
        cancellable: true,
      },
      async (_, token) => {
        while (!root.stopped && !root.fenced && root.wire === wire) {
          const current = await wire.request("jobs.get", scope);
          if (current.status !== "running") {
            if (current.status !== "completed")
              throw Error("Selection task " + current.status);
            const answer = await v.workspace.openTextDocument({
              language: "markdown",
              content:
                current.answer +
                (current.draft
                  ? "\n\nDraft available in Review Child Changes."
                  : ""),
            });
            await v.window.showTextDocument(answer, v.ViewColumn.Beside);
            return current;
          }
          if (token.isCancellationRequested)
            return wire.request("jobs.cancel", {
              ...scope,
              op_id: randomUUID(),
              generation: current.generation,
            });
          await new Promise((resolve) => setTimeout(resolve, 500));
        }
      },
    );
  });
  command("add", async (uri?: v.Uri) => {
    const f = await capture(uri),
      t = controller.createCommentThread(f.doc.uri, f.selection, []);
    t.collapsibleState = v.CommentThreadCollapsibleState.Expanded;
    t.label = "New comment · " + f.source.quote.slice(0, 48);
    threads.set(t, { root: f.root, key: f.key, capture: f.capture });
    return t;
  });
  command("post", async ({ thread: t, text }: v.CommentReply) => {
    const m = threads.get(t)!;
    if (!text.trim() || m.root.fenced || (!m.id && m.op))
      throw Error("Cannot submit this comment");
    if (m.capture) await tracked(m.root.dir, t.uri.fsPath);
    if (m.root.fenced || m.root.stopped || (!m.id && m.op))
      throw Error("Checkout changed or already posted");
    const op = m.root.j.submit(
      m.key,
      m.id ? "annotation.reply" : "annotation.create",
      { annotation_id: m.id, body: text },
      m.capture,
    );
    if (!m.id) {
      m.op = op;
      t.canReply = false;
    }
    t.comments = [...t.comments, comment(text, m.root.username || "Queued")];
    t.label = "Queued";
    m.root.refresh();
  });
  for (const action of ["resolve", "reopen", "assign", "rebind"])
    command(action, async (t: v.CommentThread) => {
      const m = threads.get(t)!,
        a = m.annotation;
      if (!a || m.root.fenced) throw Error("Wait for synchronization");
      const params: any = {
        annotation_id: m.id,
        observed_frontiers: a.frontiers,
      };
      let key = m.key,
        source: Capture | undefined;
      if (action === "rebind") {
        const f = await capture();
        if (f.root !== m.root) throw Error("Different workspace");
        key = f.key;
        source = f.capture;
        params.supersedes = a.resolution.claim_ids;
      } else if (action === "assign") {
        if (!m.root.wire?.agentTasks)
          throw Error(
            "Configure teammates.automationSockets for this worktree to assign an agent.",
          );
        params.agent_id = await chooseAgent(m.root);
        if (!params.agent_id) return;
        if (m.root.fenced || m.root.stopped) throw Error("Attachment changed");
        params.mode = "review";
      } else params.status = action === "resolve" ? "resolved" : "open";
      m.root.j.submit(
        key,
        action === "assign"
          ? "jobs.assign"
          : action === "rebind"
            ? "annotation.rebind"
            : "annotation.set_status",
        params,
        source,
      );
      m.root.refresh();
    });
  for (const action of ["undo", "redo"])
    command(action, () => {
      const doc = v.window.activeTextEditor!.document,
        r = route(doc),
        b = r.bindings.get(doc);
      if (!b) throw Error("No shared document");
      r.j.submit(b.key, "document." + action, {});
      r.refresh();
    });
  command("status", () =>
    v.window.showInformationMessage(
      [...roots.values()]
        .map(
          (r) =>
            r.dir +
            " · " +
            (r.ready ? "connected" : "offline") +
            (r.username ? " as " + r.username : "") +
            " · " +
            r.j.state.queue.length +
            " queued · " +
            r.j.file,
        )
        .join("\n") || "No configured repository",
    ),
  );
  command("reconcile", async () => {
    const doc = v.window.activeTextEditor!.document,
      r = route(doc),
      b = r.bindings.get(doc)!;
    const s = r.j.state,
      d = s.docs[b.key];
    if (
      !d.blocked ||
      !d.id ||
      s.queue.some((i) => i.path === b.key && i.method !== "document.open")
    )
      throw Error("Preserve and review pending work first");
    if (
      (await v.window.showWarningMessage(
        "Replace this buffer with shared text?",
        { modal: true },
        "Accept",
      )) !== "Accept"
    )
      return;
    s.queue = s.queue.filter((i) => i.path !== b.key);
    d.blocked = undefined;
    d.text = normalize(doc.getText());
    r.j.save();
    r.refresh();
  });
  async function open(doc: Doc) {
    let r: Root;
    try {
      r = route(doc);
    } catch {
      return;
    }
    const key = path.relative(r.dir, doc.uri.fsPath);
    if (!Object.hasOwn(r.j.state.docs, key)) {
      try {
        await tracked(r.dir, doc.uri.fsPath);
      } catch {
        return;
      }
    }
    if (!r.stopped && !r.fenced && !doc.isClosed) r.attach(doc);
  }
  const scan = () => {
    if (development) {
      const repo = git.getRepository(v.Uri.file(development.root));
      if (
        repo &&
        repo.rootUri.fsPath === development.root &&
        !roots.has(development.root)
      ) {
        connectRepository(repo);
      }
    }
    v.workspace.textDocuments.forEach((d) => void open(d).catch(message));
  };
  context.subscriptions.push(
    git.onDidOpenRepository(scan),
    git.onDidCloseRepository((repo) => roots.get(repo.rootUri.fsPath)?.fence()),
    v.workspace.onDidOpenTextDocument((doc) => void open(doc).catch(message)),
    v.workspace.onDidCloseTextDocument((doc) => {
      for (const r of roots.values()) r.bindings.delete(doc);
    }),
    v.workspace.onDidChangeTextDocument((e) => {
      try {
        for (const r of roots.values()) r.changed(e);
      } catch (err) {
        message(err);
      }
    }),
  );
  scan();
  // Resolving the webview may itself wait for extension activation.
  if (development)
    void v.commands
      .executeCommand("teammates.connection.focus")
      .then(undefined, message);
  return { roots, threads, scan };
}
export async function deactivate() {
  debugSidebar = undefined;
  for (const root of roots.values()) root.dispose();
  roots.clear();
  threads.clear();
  await development?.stop();
  development = undefined;
}
