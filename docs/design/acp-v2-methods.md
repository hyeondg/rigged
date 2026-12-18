# Teammates v1 method disposition under ACP v2

**Proposed · [Migration plan](acp-v2-provider.md) · [Current wire contract](../protocol.md)**

This inventory covers all 92 named methods in [Method at 0ab4bbd](https://github.com/hyeondg/teammates/blob/0ab4bbd8fbdd194fc6c9520c3d5699512a078f97/crates/protocol/src/method.rs). The fallback `Unknown` is not a method. Only the first column lists existing v1 methods. Rows describe final ownership. Priority marks when to resolve the dependency, not permission to remove a live path immediately.

- **Keep** exposes the v1 operation as a typed ACP request, for example `document.read` becomes `_teammates/document.read`. Existing request fields and canonical receipt names survive.
- **Simplify** extracts a narrower provider operation or moves a responsibility to a standard ACP method. Implement its replacement before retiring old callers.
- **Move** assigns a feature to the agent, ACP client, automation host, archive or local administration. It is excluded from the public provider registry.
- **Internal** preserves implementation or historical decoding only. Neither direct calls nor forwarding through the provider are allowed.

Every retained method still requires explicit capability negotiation, subject authorization, version checks and input validation. The inventory is a maximum possible surface across roles. A model does not receive the editor's method set.

## Workspace, Thread and Memory

| Current methods | Priority | Change and destination | Risk and required guard |
| --- | --- | --- | --- |
| `hello` | P0 | **Simplify** into standard ACP `initialize` and an authenticated `workspace.attach` extension. Preserve the private enrollment handler until old journals migrate. | Critical. Negotiation cannot establish identity. Bind UID or verified member, client instance, root, workspace and optional child. |
| `workspace.status`, `workspace.subscribe`, `workspace.page`, `workspace.changes` | P0 | **Keep** the existing pinned snapshot and contiguous change protocol. Provide negotiated invalidation notifications. | High. Subscribe before reading pages. Preserve snapshot tokens and reconnect on a gap. |
| `workspace.export`, `workspace.import` | P0 | **Move** to trusted offline administration only. Preserve local import validation and convergence tests. | Critical. Unrestricted export discloses complete history and import changes provenance. |
| `workspace.record` | P0 | **Internal** historical claims and service records only. | Critical. A caller must never fabricate an assignment, publication or approval. |
| `document.list`, `document.read` | P0 | **Keep** scoped reads at a published version. Resolve stable identity before returning content. | High. Avoid leaking hidden paths through lists and counts. |
| `document.open`, `document.rename`, `document.retire` | P0 | **Keep** editor-only lifecycle of shared files, including explicit seed text for new shared paths and observed claims. | High. Opening an existing document cannot overwrite it. A rename cannot change its logical ID. |
| `document.edit`, `document.edit_local`, `document.replace` | P0 | **Keep** distinct splice, offline chain and checked replacement semantics on one mutation implementation. Only authorized editors may call these directly. | Critical. Enforce the observed base and issuer-qualified operation ID. Reject caller-controlled agent origin. |
| `document.undo`, `document.redo` | P1 | **Keep** editor-local selective undo. Return the existing scope in provider status. | High. Reconnect and agent edits must not extend another actor's undo history. |
| `document.capture` | P0 | **Simplify** into an immutable checkout and source receipt independent of a chat session. Ordinary reads need no capture record. | Critical. Preserve document, content, path, Thread and version binding without a session foreign key. |
| `buffer.capture` | P1 | **Move** unregistered attachments and editor leases to the ACP client. Rebind through a checked workspace operation before canonical application. | High. Preserve end-of-line and encoding semantics. Never substitute disk content for an unsaved buffer. |
| `annotation.create`, `annotation.reply`, `annotation.rebind`, `annotation.set_status` | P0 | **Keep** explicit discussion mutations, immutable authorship and observed rebindings. | High. Imported or replayed mentions cannot launch work. |
| `annotation.list`, `annotation.read`, `annotation.resolve` | P1 | **Keep** versioned discussion reads and anchor resolution. | High. Ambiguous or deleted ranges must remain visible as such. |
| `thread.list`, `thread.read`, `thread.history`, `thread.children`, `thread.ancestry`, `worktree.list` | P0 | **Keep** scoped topology, paged Deltas and Worktree mapping. | High. Verify the selected Thread, inherited bound, access and continuation identity. |
| `thread.fork` | P0 | **Keep** explicit, idempotent forks at a verified parent checkout. | Critical. A subagent announcement cannot authorize a fork. Reconcile retries with the original operation. |
| `integration.list`, `integration.get`, `integration.prepare`, `integration.resolve`, `integration.verify` | P1 | **Keep** parent-side comparison, immutable conflict resolutions and scratch verification. Read eligible sealed drafts through a workspace interface. | Critical. Remove the dependency on live task status without allowing an unsealed draft into a comparison. |
| `integration.commit`, `integration.reject` | P0 | **Keep** explicitly authorized final decisions and durable integration receipts. | Critical. Revalidate both versions, verification ID and parent identity. A rejected draft cannot reappear through replay. |
| `memory.for_file`, `memory.for_thread`, `memory.related` | P1 | **Keep** pinned forward and reverse evidence queries. | High. Filter before expansion and ranking. Preserve retired file citations, renamed paths and scoped cursors. |
| `memory.search` | P1 | **Move** private conversation full-text search to the authenticated ACP client or archive. | High. A Thread Memory query must never return private model prompts by accident. |
| `context.selection`, `context.page`, `context.read` | P1 | **Keep** direct, syntax and language evidence composition. Reuse the same evidence builders as standalone language extensions. | High. Bind continuations to scope, version, budget and caller. |
| `semantic.status`, `semantic.symbols` | P1 | **Simplify** to explicit `treesitter.status` and `treesitter.symbols`. Add bounded references and enclosing queries. | Medium. Advertise supported grammars only. Return per-source coverage and fingerprint. |
| `semantic.bind` | P0 | **Move** to trusted configuration. Existing language overrides remain readable as metadata. | High. A model must never configure parser binaries, queries or subprocesses. |

## Agent lifecycle and policy

| Current methods | Priority | Change and destination | Risk and required guard |
| --- | --- | --- | --- |
| `session.open`, `session.list`, `session.resume` | P0 | **Simplify** to `session/new`, `session/list` and `session/resume` on the selected endpoint. Add standard `session/close` at the same boundary. | High. Never concatenate endpoint IDs or replay prompts to reconstruct missing sessions. |
| `session.events` | P0 | **Move** live and replayed conversation state to `session/update` and `session/resume` with a replay cursor. Keep legacy event pages in the archive. | High. Historical approval and tool updates cannot initiate new effects. |
| `run.start`, `agent.start` | P0 | **Simplify** to one ACP `session/prompt` path for selected text, assigned files and tasks. A host may select a fresh session. | Critical. Remove both old dispatchers before retiring the migration switch. Enforce a single authority per submission. |
| `run.cancel`, `agent.cancel` | P0 | **Simplify** to `session/cancel` for foreground work, `$/cancel_request` for pending requests and `session/close` for teardown. | Critical. Session cancellation has broader scope than a single queued prompt. Fence write authority independently. |
| `run.context` | P1 | **Move** exact historical model input to the private archive. Use pinned provider evidence handles for future lookups. | High. Never substitute a current selection for the original evidence. |
| `agent.get`, `agent.events` | P1 | **Move** to a client projection of ACP messages, tool IDs and state updates, with resume for reconstruction. Retain private audit for legacy jobs. | High. An acceptance receipt cannot mark a job complete. Optional status queries require negotiation. |
| `agent.list`, `actor.list` | P0 | **Move** endpoint profiles and actor selection to trusted client configuration. Keep stable contributor identity in workspace history. | High. ACP initialization describes a connected peer. It does not discover every installed agent or convey grants. |
| `permission.respond` | P0 | **Simplify** to the response to the exact pending ACP `session/request_permission`. | Critical. Verify session, attempt, option and deadline. A forged, late or unsolicited response grants nothing. |
| `permission.grant`, `permission.revoke` | P0 | **Simplify** to local administration of scoped workspace rights. Keep revocation and expiry checks in the provider. | Critical. Interactive allow-once cannot become a durable direct-write right. |
| `proposal.get`, `proposal.commit`, `proposal.reject` | P0 | **Simplify** to provider candidate read, checked commit and rejection. Use a workspace-owned candidate identity. | Critical. Preserve exact reviewed digest, authority, transaction journal, generation protection and idempotency. |
| `proposal.prepare`, `proposal.record` | P1 | **Move** external editor application bookkeeping to the trusted editor. Keep recovery of existing prepared intents. | High. A lost projection acknowledgment must not cause a second filesystem write or canonical edit. |
| `annotation.assign` | P0 | **Simplify** to inert assignment provenance plus a separate explicit ACP submission by the authorized client. | Critical. Persist the assignment intent once. Never trigger work simply by scanning or synchronizing comments. |
| `task.get`, `task.list` | P1 | **Move** execution views to the ACP client. Link optional workspace evidence by stable reference. | Medium. Preserve authorized review discovery after process loss. |
| `task.handoff`, `task.accept` | P1 | **Move** offer and acceptance policy to ACP-side coordination. Create an ACP successor only after fencing the predecessor. | Critical. Enforce latest-offer compare-and-swap, idempotency and descendant revocation. |
| `responsibility.templates`, `responsibility.set`, `responsibility.get`, `responsibility.list` | P1 | **Move** plan definitions, revisions and visibility to an optional scheduler. | High. Preserve pinned target and limits without carrying credentials into the workspace. |
| `responsibility.activate`, `responsibility.pause`, `responsibility.run`, `responsibility.approve_feedback`, `responsibility.events` | P1 | **Move** execution, policy, approvals and audit to the scheduler as an ACP client. | Critical. Coalesce occurrences and fence the old poller before enabling the new one. |
| `access.list`, `access.grant`, `access.revoke` | P0 | **Move** to restricted workspace administration outside the agent-facing extension surface. | Critical. Preserve verified GitHub membership, account revocation and scope-aware caching. |
| `shared.list`, `shared.read`, `shared.reply` | P1 | **Simplify** guest access into a separate restricted projection. Keep permitted discussion replies, route authorized historical session views to the archive. | Critical. Do not upgrade a WebSocket guest to an owner or enable private Memory through a transport change. |

## Existing ACP callbacks and new operations

These are outside the 92-method v1 inventory. Their current implementations are in [the client](../../crates/agent/src/agent.rs), [task broker](../../crates/agent/src/task.rs), [Rig endpoint](../../crates/agent/src/rig_agent.rs) and [editor adapter](../../crates/acp/src/acp.rs).

| Existing callback or gap | Priority | Change | Risk and required guard |
| --- | --- | --- | --- |
| `_teammates/read_text_file` | P0 | Replace registered-file access with scoped `document.read` and a receipt. Retain a separate negotiated editor callback for unbound text where needed. | High. Never open an arbitrary path or infer document identity from a pathname. |
| `_teammates/context` | P1 | Replace the free-form query name with typed Memory, context, Tree-sitter and LSP operations. | High. Preserve allowlists, bounded pages and pinned targets. |
| `_teammates/propose_edit` | P0 | Map to a proposed `_teammates/candidate.stage`. Add `candidate.read`, `candidate.seal`, `candidate.commit` and `candidate.reject` only for authorized roles. | Critical. Agents may stage only. The trusted reviewer or separately authorized policy performs the effect. |
| `_teammates/tools` | P1 | Move batch dispatch and tool correlation to the agent or host. Issue independent typed provider operations. Keep parallel batch identity in the trusted tool executor. | Critical. A batch cannot satisfy its own prior-read rule. ACP does not permit JSON-RPC batches. |
| `_teammates/model_event` | P1 | Move raw model telemetry to the agent's private audit. Publish only appropriate standard ACP messages and tool updates. | High. Avoid disclosing prompts, credentials or private reasoning through workspace publications. |
| `_teammates/event` | P0 | Replace unrestricted passthrough with negotiated, scoped workspace and Thread invalidations. Use standard ACP session updates for conversation state. | High. Never emit another session's payload or expose workspace state to a guest. |
| Missing public language operations | P1 | Add the [typed language projections](acp-v2-provider.md#language-and-memory-contracts) using existing query and parsing code. | High. Never provide a generic LSP tunnel, arbitrary query execution or process configuration. |
| Missing attach and scope binding | P0 | Add `_teammates/workspace.attach` for authenticated editor and delegated connections. Resolve restricted grants from trusted local policy. | Critical. A client cannot select a more privileged role through parameters. |

## Drift check

At the audited revision, compare the first column of the first two tables with the body of `methods!`. Each named method must occur exactly once. During implementation replace the static inventory check with a Rust exhaustiveness test against `Method`, a negative test for `Unknown` and generated capability snapshots. A newly added owner method must remain unpublished until separately classified and tested.
