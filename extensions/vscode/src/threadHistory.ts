import * as v from "vscode";
import type { Wire } from "./core";

type Entry = {
  thread_id: string;
  kind: string;
  updated_at: number;
  parent_id?: string;
};

export async function threadHistory(
  wire: Pick<Wire, "request">,
  bound?: string,
) {
  let id = bound;
  let cursor = {};
  while (!id) {
    const page = await wire.request("thread.list", cursor);
    const choices: (v.QuickPickItem & { id?: string })[] = page.items.map(
      (item: Entry) => ({
        id: item.thread_id,
        label: item.kind + " · " + new Date(item.updated_at).toLocaleString(),
        description: item.thread_id,
        detail: item.parent_id ? "From " + item.parent_id : undefined,
      }),
    );
    if (!page.done) choices.push({ label: "Older threads…" });
    const choice = await v.window.showQuickPick(choices, {
      title: "Thread history",
      matchOnDescription: true,
      matchOnDetail: true,
    });
    if (!choice) return;
    id = choice.id;
    cursor = { revision: page.revision, offset: page.next };
  }
  const head = await wire.request("thread.read", { thread_id: id });
  const after = Math.max(0, head.through - 64);
  const ancestry = await wire.request("thread.ancestry", { thread_id: id });
  const history = await wire.request("thread.history", { ...head, after });
  const lines = [
    "Thread " + id,
    "Frontiers " + head.frontiers,
    "",
    "Fork ancestry · nearest first",
  ];
  if (!ancestry.items.length) lines.push("Primary thread");
  for (const edge of ancestry.items) {
    lines.push(
      "Parent " + edge.parent.version.thread_id,
      "  Fork point " + edge.parent.version.frontiers,
      "  Inherited changes " + edge.inherited_through,
    );
  }
  if (!ancestry.done) lines.push("Showing the nearest 64 ancestors.");
  lines.push("", "Changes · newest first");
  if (!history.items.length) lines.push("No changes yet.");
  for (const item of history.items.reverse()) {
    lines.push(
      "#" +
        item.sequence +
        "  " +
        item.method +
        (item.inherited
          ? "  · inherited from " + item.transition.after.version.thread_id
          : ""),
      "  " + item.delta_id,
    );
  }
  if (after) lines.push(after + " earlier changes retained.");
  const document = await v.workspace.openTextDocument({
    language: "plaintext",
    content: lines.join("\n"),
  });
  await v.window.showTextDocument(document, {
    preview: true,
    viewColumn: v.ViewColumn.Beside,
  });
}
