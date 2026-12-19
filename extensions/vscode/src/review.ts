import { randomUUID } from "node:crypto";
import * as v from "vscode";
import { Wire, hash, normalize } from "./core";

export type Target = {
  wire: Wire;
  file: string;
  language: string;
  source: v.TextDocument;
  path: string;
  check: () => void;
};

type Candidate = {
  candidate_id: string;
  thread_id: string;
  file_id: string;
  target_path: string;
  path: string;
  status: "clean" | "conflict" | "resolved";
  target_text: string;
  text: string;
  result_hash: string;
  draft?: {
    actor?: { name: string };
    reason: string;
    proposal_id: string;
    profile_actor_id?: string;
  };
};

type Review = {
  target: Target;
  candidate: Candidate;
  verification?: string;
  operation: string;
};

function handle(candidate: Candidate) {
  return {
    thread_id: candidate.thread_id,
    candidate_id: candidate.candidate_id,
  };
}

export class Reviews implements v.TextDocumentContentProvider {
  private content = new Map<string, string>();
  private open = new Map<string, Review>();

  constructor(context: v.ExtensionContext) {
    context.subscriptions.push(
      v.workspace.registerTextDocumentContentProvider("teammates-review", this),
      v.workspace.onDidCloseTextDocument((doc) => {
        this.open.delete(doc.uri.toString());
        this.content.delete(doc.uri.toString());
      }),
    );
  }

  provideTextDocumentContent(uri: v.Uri) {
    return this.content.get(uri.toString());
  }

  private snapshot(label: string, text: string) {
    const uri = v.Uri.from({
      scheme: "teammates-review",
      path: "/" + randomUUID() + "/" + label,
    });
    this.content.set(uri.toString(), text);
    return uri;
  }

  async start(target: Target) {
    const { wire, file, check } = target;
    const {
      actors,
    }: {
      actors: {
        actor_id: string;
        name?: string;
        model: string | null;
        peers?: string[];
        subagents?: string[];
      }[];
    } = await wire.request("jobs.actors");
    if (!actors.length)
      throw Error("Configure TEAMMATES_ACP_CONFIG on the owner first.");
    const actor = await v.window.showQuickPick(
      actors.flatMap((actor) => {
        const single = {
          label: actor.name ?? actor.actor_id,
          actor_id: actor.actor_id,
          description: [actor.actor_id, actor.model]
            .filter(Boolean)
            .join(" · "),
          detail: "Single reviewer in a new child Thread",
          coordinated: false,
        };
        const recipients = [
          ...new Set([...(actor.peers ?? []), ...(actor.subagents ?? [])]),
        ];
        return recipients.length
          ? [
              single,
              {
                ...single,
                coordinated: true,
                description: "Coordinate · " + single.description,
                detail: "Up to 3 additional runs with " + recipients.join(", "),
              },
            ]
          : [single];
      }),
      { title: "Choose a teammate" },
    );
    if (!actor) return;
    const prompt = await v.window.showInputBox({
      prompt: actor.coordinated
        ? "The selected agents may receive the file, history and questions. Drafts stay in child Threads."
        : "Request a review in a new child Thread. The agent may receive this file and its history.",
    });
    if (!prompt?.trim()) return;
    const head = await wire.request("thread.read");
    const pinned = await wire.request("document.read", {
      document_id: file,
      frontiers: head.frontiers,
    });
    check();
    if (
      pinned.text !== normalize(target.source.getText()) ||
      pinned.path !== target.path
    )
      throw Error(
        "The synchronized file changed. Refresh before sending it to a teammate.",
      );
    const scopeHead = actor.coordinated
      ? head
      : await wire.request("thread.fork", {
          op_id: randomUUID(),
          frontiers: head.frontiers,
        });
    check();
    const run = await wire.request("jobs.submit", {
      thread_id: scopeHead.thread_id,
      frontiers: scopeHead.frontiers,
      ...(actor.coordinated
        ? { limits: { max_delegations: 3 }, delegate_drafts_only: true }
        : {}),
      file_id: file,
      actor_id: actor.actor_id,
      prompt,
      op_id: randomUUID(),
    });
    const scope = { thread_id: scopeHead.thread_id, run_id: run.run_id };
    return v.window.withProgress(
      {
        location: v.ProgressLocation.Notification,
        title: "Teammates · " + actor.label,
        cancellable: true,
      },
      async (_, token) => {
        for (;;) {
          const current = await wire.request("jobs.get", scope);
          if (current.status !== "running") {
            if (current.status !== "completed")
              throw Error("Agent run " + run.run_id + " " + current.status);
            const childDrafts = current.dependents?.some(
              (entry: { proposal_id?: string }) => entry.proposal_id,
            );
            const choice = await v.window.showInformationMessage(
              current.answer,
              ...(current.draft
                ? ["Review draft"]
                : childDrafts
                  ? ["Review child changes"]
                  : []),
            );
            if (choice === "Review child changes") {
              check();
              return this.choose(target);
            }
            if (choice === "Review draft") {
              check();
              return this.preview(
                target,
                await wire.request("integration.prepare", {
                  thread_id: head.thread_id,
                  source_thread_id: scopeHead.thread_id,
                  file_id: file,
                  proposal_id: current.draft.id,
                }),
              );
            }
            return run.run_id;
          }
          if (token.isCancellationRequested) {
            await wire.request("jobs.cancel", {
              ...scope,
              generation: current.generation,
              op_id: randomUUID(),
            });
            return;
          }
          await new Promise((resolve) => setTimeout(resolve, 1000));
        }
      },
    );
  }

  async choose(target: Target) {
    const { wire, file } = target;
    const { thread_id } = await wire.request("thread.read");
    const options: {
      label: string;
      description: string;
      source_thread_id: string;
      proposal_id?: string;
    }[] = [];
    let after = 0;
    for (;;) {
      const page = await wire.request("integration.list", {
        thread_id,
        file_id: file,
        after,
      });
      for (const item of page.items)
        options.push({
          ...item,
          label: item.actor?.name || item.actor_id || "Child edit",
          description: [
            item.actor?.name && item.actor_id,
            item.source_thread_id,
            item.run_id,
          ]
            .filter(Boolean)
            .join(" · "),
        });
      if (page.done) break;
      after = page.next;
    }
    if (!options.length)
      return v.window.showInformationMessage(
        "No child edits or pending drafts for this file.",
      );
    const item =
      options.length === 1
        ? options[0]
        : await v.window.showQuickPick(options, {
            title: "Review changes from a child Thread",
          });
    if (!item) return;
    target.check();
    const candidate = await wire.request("integration.prepare", {
      thread_id,
      file_id: file,
      source_thread_id: item.source_thread_id,
      proposal_id: item.proposal_id,
    });
    return this.preview(target, candidate);
  }

  private async preview(target: Target, candidate: Candidate) {
    target.check();
    if (
      candidate.file_id !== target.file ||
      candidate.target_text !== normalize(target.source.getText()) ||
      candidate.target_path !== target.path
    )
      throw Error("The parent changed. Refresh before reviewing.");
    const conflict = candidate.status === "conflict";
    const proof = conflict
      ? undefined
      : await target.wire.request("integration.verify", handle(candidate));
    if (
      !conflict &&
      (proof.evidence.content_hash !== hash(candidate.text) ||
        proof.evidence.candidate_id !== candidate.candidate_id)
    )
      throw Error("The verified change differs from the preview.");
    const left = this.snapshot("parent", candidate.target_text);
    const right = conflict
      ? (
          await v.workspace.openTextDocument({
            content: candidate.text,
            language: target.language,
          })
        ).uri
      : this.snapshot("candidate", candidate.text);
    const title =
      candidate.target_path === candidate.path
        ? candidate.path
        : candidate.target_path + " → " + candidate.path;
    const review = {
      target,
      candidate,
      operation: randomUUID(),
      verification: proof?.verification_id,
    };
    this.open.set(right.toString(), review);
    await v.commands.executeCommand(
      "vscode.diff",
      left,
      right,
      "Teammates · " +
        title +
        " · " +
        (conflict ? "Resolve overlap" : "Snapshot verified"),
      { preview: false },
    );
    void v.window.showInformationMessage(
      (candidate.draft?.actor?.name ? candidate.draft.actor.name + "\n" : "") +
        (candidate.draft?.profile_actor_id
          ? "Subagent · " + candidate.draft.profile_actor_id + "\n"
          : "") +
        (candidate.draft?.reason ? candidate.draft.reason + "\n" : "") +
        (conflict
          ? "Edit the right pane, then run Teammates: Resolve Integration."
          : "Inspect the right pane, then run Teammates: Approve Integration."),
    );
    return candidate.candidate_id;
  }

  private active() {
    const document = v.window.activeTextEditor?.document;
    const review = document && this.open.get(document.uri.toString());
    if (!review || !document)
      throw Error("Focus the right pane of a Teammates integration preview.");
    review.target.check();
    return { review, document };
  }

  async resolve() {
    const { review, document } = this.active();
    if (review.candidate.status !== "conflict")
      throw Error("No conflict in this preview.");
    const resolution = normalize(document.getText());
    const candidate = await review.target.wire.request("integration.resolve", {
      ...handle(review.candidate),
      text: resolution,
    });
    if (candidate.text !== resolution)
      throw Error("Resolution changed during verification.");
    return this.preview(review.target, candidate);
  }

  async decide(approve: boolean) {
    const { review, document } = this.active();
    const { candidate, target } = review;
    if (
      approve &&
      (!review.verification || normalize(document.getText()) !== candidate.text)
    )
      throw Error("Resolve the conflict and review the verified result first.");
    if (!approve && !candidate.draft)
      throw Error("Close the preview to leave the child unchanged.");
    const action = approve ? "Approve" : "Reject draft";
    const question = approve
      ? "Apply the reviewed change to " +
        candidate.path +
        " and close this child to further integrations?"
      : "Reject this agent proposal?";
    if (
      (await v.window.showWarningMessage(
        question,
        { modal: true, detail: "Candidate " + candidate.candidate_id },
        action,
      )) !== action
    )
      return;
    target.check();
    if (document.isClosed || v.window.activeTextEditor?.document !== document)
      throw Error("Review closed or changed.");
    const result = approve
      ? await target.wire.request("integration.commit", {
          ...handle(candidate),
          verification_id: review.verification,
          op_id: review.operation,
        })
      : await target.wire.request("integration.reject", handle(candidate));
    this.open.delete(document.uri.toString());
    void v.window.showInformationMessage(
      approve
        ? "Integrated into the shared Thread. Disk unchanged."
        : "Draft rejected.",
    );
    return result;
  }
}
