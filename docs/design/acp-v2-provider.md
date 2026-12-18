# ACP v2 as the sole agent protocol

**Proposed migration · 18 December 2026 · [Audited revision 0ab4bbd](https://github.com/hyeondg/teammates/tree/0ab4bbd8fbdd194fc6c9520c3d5699512a078f97)**

[Current protocol](../protocol.md) · [All 92 method decisions](acp-v2-methods.md) · [Invariant trace](#invariant-trace) · [Delivery order](#delivery-order) · [Cutover tests](#cutover-tests)

**Decision.** Make Teammates a workspace provider. It owns synchronization, versioned Threads, document discussions, Memory, language evidence and authorized changes to shared state. Use ACP v2 exclusively for agent connections and conversations. A user can start the provider, edit offline, synchronize, fork, query evidence and integrate a change with no agent profiles, credentials, agent processes or conversation database.

The audited implementation already spoke ACP v2 to command and Rig agents. The remaining duplication is in ownership. The editor adapter translates an ACP prompt to `run.start`. The service persists a run, creates another ACP session, injects history and translates the result back. Both editor integrations can also enter the service directly. Replacing method names while retaining that loop would preserve two lifecycles.

### Implementation status

The [separate endpoints](../acp-provider.md) implement P0 and
[P1 evidence](../acp-provider.md#pinned-evidence). P2 removes the v1 job
dispatcher, chat bridge, confirmation queue and poller from the production
owner. The `teammates` dependency graph excludes Rig, `agent` and `assignment`.
The [archive](../../crates/teammates/README.md#historical-sessions) reads
historical sessions without job recovery. Mixed logs preserve their sequence.

Both editors enroll a separate [automation client](../../crates/automation/README.md)
for assignment, selection, coordination and schedules. It consumes provider
extensions for pinned context and Memory, holds an independent scheduler lock,
and retains the colocated receipt and fork transaction. Human review uses
the private owner's checked child integration path. Regression tests use the
[production ACP v2 endpoints](../../tests/acp.py) and the
[automation client](../../tests/protocol.py). The following sections
retain the original audit and acceptance criteria.

### Decisions at a glance

| Priority | Change | Principal risk |
| --- | --- | --- |
| P0 | Restrict the public surface and preserve identity, cancellation fences and checked commits before moving execution. | A model could inherit editor authority or a cancelled task could still write. |
| P0 | Let the selected agent own the complete ACP conversation, including history and retry. Bring Rig to parity before switching clients. | Two session owners can disagree on completion or submit the same work twice. |
| P1 | Expose typed provider APIs and move clients, delegates and scheduled work onto the separated paths. | Reconnect, version drift and partial handoffs can produce inconsistent evidence. |
| P2 | Remove old lifecycle dispatch and isolate the archive after mixed-client and recovery tests pass. | Retiring a historical decoder can invalidate receipts and stored references. |

The method inventory keeps 41 operations, simplifies 21, moves 29 and reserves one for internal use. These counts describe existing methods. New typed operations are listed separately.

## Target topology

```mermaid
flowchart TD
    E["VS Code or Neovim"]
    H["ACP client in editor or automation host"]
    A["Selected ACP agent, including Rig"]
    P["Teammates workspace provider"]
    W["Threads, CRDT, Memory and language services"]
    E -->|"Editor operations"| H
    H <-->|"ACP v2 session methods and updates"| A
    H <-->|"ACP v2 workspace extensions"| P
    P --> W
```

The editor and ACP client can be one program. The two connections have distinct capability sets, credentials and lifetimes.

| Participant | Owns | Boundary to enforce |
| --- | --- | --- |
| ACP client | Endpoint selection, trusted launcher, initialization, request correlation, permission UI, reconnect and session selection | Connect directly to the chosen agent. Bind its tool callbacks to a restricted workspace principal. Never give an agent the editor's owner socket. |
| Selected ACP agent | Session IDs, prompt insertion, keyed retry, message IDs, history, tool orchestration, child sessions and final state | Own its durable transcript or explicitly declare ephemeral behavior. Rig implements the same protocol. Only the Rig endpoint calls its model provider. |
| Teammates provider | Workspace identity, membership, Thread checkout, documents, annotations, operation receipts, synchronization, Memory, language services, reviewed changes | Act as the ACP responder on a dedicated extension connection. Advertise provider capabilities only. Never create a chat session to read a file. |
| Optional automation host | Schedules, budgets, handoff policy, endpoint configuration and job audit | Act as an ACP client. Start work only through ACP, even with no editor attached. Stop or remove this host independently of the workspace. |

An agent may also connect directly as an **ACP client** to the provider with a separately authenticated, restricted principal. For agents that only initiate tool callbacks on their conversation connection, the client implements the negotiated provider methods and forwards authorized requests over its restricted provider connection. Pick one route per operation. Never retry a denied call through the editor's privileged connection.

**Trust assumption.** A local command with the same operating-system privileges as the owner may bypass application checks by reading the checkout, database or socket directly. Restrict the command's environment and inherited descriptors. Treat arbitrary commands as trusted until process or OS isolation prevents that access. Test with a distinct restricted identity before claiming isolation. Never pass the GitHub token, owner credentials or a general editor connection to a model.

**ACP defines the messages.** Implementations must still start processes, secure sockets, retain transcripts, enforce policy and recover crashes. Put those agent responsibilities in the ACP client or endpoint. Do not add a second public launch, cancel, events or resume API. Existing ACP clients without Teammates extensions can still converse with a configured agent. They acquire no workspace access by default.

The [ACP v2 extensibility specification](https://agentclientprotocol.com/protocol/v2/extensibility) explicitly permits a workspace extension without session support. Omit `capabilities.session` on the provider. Even an empty object commits the responder to the session baseline. Use [initialization](https://agentclientprotocol.com/protocol/v2/initialization), [session setup](https://agentclientprotocol.com/protocol/v2/session-setup), [prompt lifecycle](https://agentclientprotocol.com/protocol/v2/prompt-lifecycle), [tool calls](https://agentclientprotocol.com/protocol/v2/tool-calls) and [subagents](https://agentclientprotocol.com/protocol/v2/subagents) as the normative references. Pin the tested preview schema and SDK in CI. Recheck interoperability before upgrades.

## One review after migration

```mermaid
sequenceDiagram
    participant H as ACP client
    participant P as Workspace provider
    participant A as Selected agent
    H->>P: initialize and bind authorized checkout
    H->>P: Read selection at Thread T and version V
    P-->>H: Pinned evidence and restricted read scope
    H->>A: initialize and session/new or session/resume
    H->>A: session/prompt with key K and permitted context
    A-->>H: Insertion receipt with messageId M
    A->>H: Negotiated read callback
    H->>P: Restricted document.read at T and V
    P-->>H: Snapshot and read receipt R
    H-->>A: Permitted snapshot and R
    A->>H: Stage a change citing R
    H->>P: Stage immutable candidate C
    P-->>H: Candidate ID and digest
    H-->>A: Draft receipt
    A-->>H: session/update reporting idle
    H->>P: Authorized human commit of C with op_id O
    P-->>H: Mutation receipt and new version
```

This is one possible ordering. ACP permits the acknowledgment and updates to arrive in either order. A client must handle tool callbacks while the prompt is pending. Agent completion and human review are independent. The agent can finish while a draft awaits review. Closing its session neither commits nor discards an already reviewable candidate.

1. The client pins a source by workspace, Thread, document UUID, opaque version, observed path and content hash. It supplies only permitted context to the selected endpoint. An attachment from an unsaved external file remains unbound until checked against a canonical document.
2. The endpoint owns the user message, prompt key and replay. Resume the chosen conversation when the user continues it. Do not create a new session for every turn and reconstruct history from `store.history`. A fresh delegated task may deliberately create a fresh session.
3. The provider checks actor, scope and version on every read or proposed effect. The host verifies the tool sequence. The provider stages an immutable candidate with a digest over source, replacement, author and authority. An ACP tool update displays a diff. It carries no right to commit.
4. For reviewed work, a human explicitly selects that exact candidate. Direct application requires a separate live, document-specific delegation. The provider repeats the path, text frontier, source and authorization checks inside the serialized commit path. Child changes go through parent integration.
5. Other editors observe a workspace publication and fetch the changed version. They never derive a workspace cursor from a chat update. A disconnected client recovers the workspace and the conversation independently.

### Lifecycle rules for the ACP client and endpoint

| Operation | Authoritative behavior |
| --- | --- |
| `initialize` | Negotiate v2 separately on each connection. Reject an unsupported agent before sending prompt content. Verify session support on the agent only. |
| `session/new`, `session/list`, `session/resume` | The endpoint lists its own sessions and owns their history. Request `replayFrom: {"type":"start"}` only for replay. Expect exactly one `replay_complete` for the requested root replay, including empty history, followed by current state. Without replay, synchronize current state directly. Never execute a replayed tool. |
| `session/prompt` | Persist acceptance and key together. Coalesce duplicate pending keys. Hold subsequent prompts in order if busy. A pre-insertion failure returns an error. A post-insertion failure keeps its insertion receipt and reports the failure through idle. |
| `session/update` | Keep an ordered session projection. Display live output as it arrives. Track `running`, `requires_action`, `idle` and uncertain state. Never authorize application on an idle snapshot alone. |
| `session/request_permission` | The endpoint asks the client about a precise subject. Check the offered option and live policy. Refuse unknown or stale choices. A host may separately request a human workspace decision. Do not forward a generic permission response as a commit. |
| `$/cancel_request`, `session/cancel`, `session/close` | Withdraw an individual pending request, stop foreground work including held submissions, or release the session respectively. Report `-32800` for a cancelled prompt that was never inserted. Finish active cancellation with an idle update before the close response. |

## Identity and recovery

| Identity | Authority and scope | Retry or recovery rule |
| --- | --- | --- |
| JSON-RPC `id` | Request sender on one connection and direction | Correlation only. Remap IDs across a relay. Cancel the matching request only. Never key a durable edit by this ID. |
| `sessionId` | Endpoint and authenticated account | Opaque, scoped to the issuing agent. Key the client view by endpoint identity, account and session. A Thread can have zero or many conversations. |
| `idempotencyKey` and `messageId` | Agent session | Persist a random prompt key before sending. A retry uses that key with a fresh request ID. An inserted prompt retains its ID for the life of the retained message. Never translate a prompt key to a workspace operation ID. |
| `toolCallId` and invocation receipt | Agent session and tool executor | Correlate chunks and patches by entity type and ID. Record effect identity before retryable calls. A tool call ID alone cannot authorize a write. |
| `workspace_id`, `thread_id`, `document_id`, `version` | Provider | UUIDs route, the version selects a causal checkout. Preserve exact scope and ancestry through relays. A path, line number or chat session is insufficient. |
| `client_instance_id`, `op_id` | Authenticated actor and stable editor journal | Reproduce existing issuer qualification and request fingerprint. Retry the same operation with the same external UUID. A new ACP connection must not generate a new editor identity. |
| `stream_id`, `sequence` | Provider publication stream | Advance only through contiguous publications. Recover missing pages or resnapshot. A mutation receipt never advances this cursor. |
| Candidate, approval, grant and revocation epoch | Workspace effect authority | Bind the precise source, actor, operation and requested effect. Check expiry, revocation and prior receipts at commit. Retain provenance without a foreign key to a live ACP session. |

A legacy `run_id` may remain an archival citation. It must never become an ACP session ID, a replacement for `messageId` on a new endpoint, or a bearer credential.

## Public provider interface

Keep the v1 **domain semantics** and existing operation spellings wherever safe. Use ACP v2 JSON-RPC as the public envelope. The existing v1 JSONL transport can be a temporary private adapter and offline administration channel. Do not tunnel a complete `{"v":1,...}` frame inside `params`. Both transports must call the same typed domain handlers and derive identical operation fingerprints.

The following examples are **proposed**. Retain the existing `_teammates/` namespace during migration. ACP recommends a controlled reverse-DNS prefix. Decide the production namespace before publishing a stable SDK, and never change stored domain method names to match a wire prefix.

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "result": {
    "protocolVersion": 2,
    "info": {"name": "teammates-workspace", "version": "0.1.0"},
    "capabilities": {
      "_meta": {
        "teammates/workspace": {
          "version": 1,
          "methods": ["workspace.attach", "workspace.subscribe", "workspace.page", "workspace.changes", "document.read"]
        },
        "teammates/thread": {"version": 1, "methods": ["thread.read", "thread.history"]},
        "teammates/memory": {"version": 1, "methods": ["memory.for_file", "memory.related"]},
        "teammates/treesitter": {"version": 1, "methods": ["treesitter.symbols"]},
        "teammates/lsp": {"version": 1, "methods": ["lsp.definition", "lsp.hover"]}
      }
    }
  }
}
```

The method list is illustrative for one restricted client. Match exact revisions and methods per connection. A caller advertises supported callbacks and notifications in its own `capabilities._meta`. A receiver advertises its implemented request methods. An omitted group grants no feature support. Feature support never conveys authority. An ordinary provider connection needs no `sessionId`.

```json
{
  "jsonrpc": "2.0",
  "id": "read-7",
  "method": "_teammates/document.read",
  "params": {
    "thread_id": "77c336b7-4961-47bc-9118-54a8c26c1031",
    "document_id": "7bb89cd4-1675-41c9-9e18-10a8524f2c33",
    "version": "<opaque version returned by the provider>"
  }
}
```

- **Admission.** Authenticate at the transport boundary. `_teammates/workspace.attach` binds an authenticated subject to a workspace, a stable journal identity and an optional child Thread. It returns the existing enrollment identities and fences prior connections for that journal. Bind a delegated scope separately. Strip or reject forged actor, grant, author, connection, origin and epoch fields. Never fall back to the primary Thread.
- **Dispatch.** Replace prefix stripping followed by `Method::from_wire` with an exhaustive public registry. Each entry declares request direction, typed parameters and result, capability revision, subject classes, allowed checkout, mutation class, required receipt and limits. Use one explicit Rust handler per operation. Generate schema, client types and coverage tests from that registry. Keep a separate decoder for recorded v1 names.
- **Errors.** Return `-32601` for unknown or unpublished methods and `-32602` for malformed parameters. Define stable application errors with a machine-readable `error.data.code` for denied access, stale versions, missing history, conflict and excessive size. Redact details on denied calls. A cancelled read can end with `-32800`. For a mutation past its commit point return or recover the original receipt. A disconnected caller must not infer failure.
- **Delivery.** Keep the 8 MiB frame bound, existing document and tool budgets, bounded pages and slow-reader handling. Negotiate `_teammates/workspace.available` and `_teammates/thread.available` as one-way invalidations. Never forward arbitrary `_teammates/event` payloads. A polling client can use the same cursor API without notifications.
- **Compatibility.** The first provider release can run over dedicated stdio connected to the private owner socket. Select transport explicitly and keep legacy `hello` off the ACP connection. Preserve the enrolled client identity through the adapter. The current adapter creates a fresh socket client UUID, which cannot safely represent an offline editor journal across reconnects.

## Language and Memory contracts

| Proposed extension surface | Input and response | Implementation boundary |
| --- | --- | --- |
| `context.selection`, `context.page`, `context.read` | Typed selection or annotation seed, pinned context handle and continuations. Direct discussions remain available when either language provider fails. | Reuse [selection preparation](../../crates/service/src/evidence.rs) and [workspace context](../../crates/workspace/src/context.rs). Separate selection from run and assignment admission. |
| `treesitter.status`, `treesitter.symbols`, `treesitter.references`, `treesitter.enclosing` | Pinned document, optional half-open range and page budget. Return local candidates, ranges, parse status, query or grammar fingerprint and source identity. | Reuse [registry](../../crates/semantic/src/registry.rs), [cache](../../crates/semantic/src/cache.rs) and [syntax coordinates](../../crates/coordinates/src/syntax.rs). Expose bounded projections. Keep parser loading and binding local. |
| `lsp.status`, `lsp.definition`, `lsp.declaration`, `lsp.type_definition`, `lsp.implementation`, `lsp.references`, `lsp.hover`, `lsp.symbols`, `lsp.code_lenses` | Pinned document and position or range as applicable. Return coverage, process generation, source hash, server version, normalized links and region seeds. Filter all targets against the same grant. | Extract the allowed lookups from [lsp_query.rs](../../crates/service/src/lsp_query.rs). Reuse [mirror and timeout management](../../crates/service/src/lsp.rs) and [position conversion](../../crates/coordinates/src/lsp.rs). No arbitrary LSP method, server launch, edit or command execution. |
| `memory.for_file`, `memory.for_thread`, `memory.related` | File UUID or path, Thread selection, pinned version and query or cursor as applicable. Return evidence tied to Delta IDs, source identities and original versions. | Reuse [Memory](../../crates/workspace/src/memory.rs). Enforce visibility before ranking, counts, traversal and pagination. Keep conversation search outside this index. |

Use half-open UTF-8 byte offsets on the pinned text throughout the provider API. Convert LSP encodings only at the server boundary. Reject split code points, invalid ranges and mixed versions. A Tree-sitter name match or LSP link is evidence, never edit authority. Retain the current limits of 24 positions, 96 links, eight target documents, 48 regions and 128 KiB of previews per selection. Apply a cumulative budget so separate calls cannot bypass those limits.

Check LSP eligibility before sending text to a configured language server. Revalidate the checkout, mirror generation and versions after asynchronous work. Report `historical`, `stale`, `partial`, `busy`, `timeout` or `unavailable` accurately. Keep current child Thread limitations until isolated mirrors exist. Never query the default checkout for a child or return current locations as historical evidence. Preserve pinned syntax and discussions when LSP is unavailable.

## Invariant trace

Each row identifies the current enforcement point, its destination and a falsifiable migration test. **Keep** retains a domain rule, **simplify** eliminates competing authorities, **move** preserves behavior outside the provider and **implement** closes a gap. Test IDs refer to [cutover tests](#cutover-tests). See the [method inventory](acp-v2-methods.md) for the corresponding API surface.

### Workspace invariants

| ID | Current evidence | Required change and invariant | Priority and failure risk | Test |
| --- | --- | --- | --- | --- |
| W1 | [Shared enrollment and normalization](../../crates/service/src/shared.rs), [member dispatch](../../crates/service/src/websocket.rs) | **Keep** authenticated principal, stable client identity, child enrollment, connection fencing and live grant checks. **Implement** restricted provider subjects and an explicit allowlist in front of both standalone and socket paths. | P0 · Critical. A forwarded method could act as the owner or leak a cached read after revocation. | T1 |
| W2 | [Method names](../../crates/protocol/src/method.rs), [shared operations](../../migrations/003_shared.sql), [workspace receipts](../../migrations/002_workspace.sql) | **Keep** UUID qualification, normalized arguments and exact retry semantics. Map extensions to canonical names before fingerprinting. Reject changed input with the same operation identity. | P0 · Critical. A transport switch could duplicate an offline mutation. | T2 |
| W3 | [Thread scope and published versions](../../crates/workspace/src/thread.rs), [projection](../../crates/workspace/src/projection.rs) | **Keep** distinct entity UUIDs, scoped Loro frontiers, inherited history bounds and immutable fork points. Require published checkouts for cross-Thread reads. | P0 · Critical. A valid UUID can address the wrong history. | T3 |
| W4 | [CRDT edits](../../crates/workspace/src/crdt.rs), [mutation parser](../../crates/workspace/src/mutation.rs), [coordinates](../../crates/coordinates/src/coordinates.rs) | **Keep** observed text bases, UTF-8 boundaries, offline edit chains and selective undo by origin. Reject intervening text edits even after undo restores the bytes. Preserve legitimate metadata-only changes. | P0 · Critical. Hash-only checks allow stale writes. | T2, T3 |
| W5 | [Annotation index](../../crates/workspace/src/annotation.rs), [anchors](../../crates/workspace/src/anchor.rs), [syntax selectors](../../crates/semantic/src/semantic.rs) | **Keep** original insertion identities, quote evidence, observed rebindings and ambiguity. Preserve a retry's original evidence across parser changes. **Remove** execution as a consequence of replicated annotation data. | P0 · High. An ambiguous span could trigger a change on another occurrence. | T3, T8 |
| W6 | [Subscription loop](../../crates/service/src/shared.rs), [publication log](../../migrations/003_shared.sql), [execution triggers](../../migrations/004_execution_publications.sql) | **Keep** subscribe-before-page, pinned pages, ordered catch-up, lag detection and resnapshot. **Separate** job, permission and conversation notifications. Do not filter rows out of a numbered log without a cursor migration. | P0 · Critical. Missing sequence numbers can hide edits or cause endless refresh. | T2, T9 |
| W7 | [Memory selection and replay](../../crates/workspace/src/memory.rs), [private event search](../../crates/service/src/service.rs) | **Simplify** Memory to versioned file, discussion, syntax and Delta evidence. Move private transcript search to the ACP client or archive. Preserve retired paths, rename evidence, bounded continuations and access filtering. | P1 · High. Private prompts or excluded Threads could enter shared search. | T3, T4 |
| W8 | [Selection](../../crates/service/src/evidence.rs), [LSP completion](../../crates/service/src/lsp.rs), [syntax cache](../../crates/semantic/src/cache.rs) | **Implement** independently callable typed language queries. Capture immutable input, release the owner while awaiting a server, revalidate on return and degrade each source independently. | P1 · High. Slow queries could block synchronization or mix versions. | T4 |
| W9 | [Canonical broker](../../crates/service/src/service.rs), [commit journal](../../crates/assignment/src/assignment.rs), [capture bindings](../../migrations/013_snapshot_sources.sql) | **Keep** immutable source binding, unique path, exact text and version, final newline, intent and receipt. **Replace** direct run lookups with provider-owned authorization and immutable actor provenance. Keep editor projection separate from the canonical effect. | P0 · Critical. Approval could overwrite a later edit or apply twice after restart. | T7 |
| W10 | [Integration checks](../../crates/workspace/src/integration.rs), [merge](../../crates/workspace/src/integration_merge.rs), [task draft eligibility](../../crates/store/src/task.rs) | **Keep** direct-child ancestry, fork base, independent source and target versions, candidate digest, scratch verification and parent approval. **Move** eligibility to a sealed workspace candidate. No automatic child-to-parent write. | P0 · Critical. A cancelled child or superseded verification could enter the parent. | T7, T8 |

### Agent invariants

| ID | Current evidence | Required change and invariant | Priority and failure risk | Test |
| --- | --- | --- | --- | --- |
| A1 | [Editor adapter](../../crates/acp/src/acp.rs), [service dispatch](../../crates/service/src/service.rs), [registry](../../crates/agent/src/registry.rs) | **Move** registry, credentials, endpoint selection, process supervision and initialization to the ACP client. **Remove** provider dependency on `agent`, agent configuration and profile resolution. | P0 · Critical. A second path could bypass ACP or expose provider secrets. | T1, T5 |
| A2 | [Outbound exchange](../../crates/agent/src/agent.rs), [Rig server](../../crates/agent/src/rig_agent.rs) | **Implement** a complete session endpoint for Rig before exposing it directly. Today it expects one fixed sequence, uses `"rig"` and exits. Support list, new, resume, close, prompt, cancel, updates and request cancellation, multiple turns, distinct IDs and independently recoverable history. | P0 · High. A one-shot endpoint cannot take over conversation continuity. | T5, T6 |
| A3 | [Prompt insertion and replay](../../crates/acp/src/acp.rs), [key receipts](../../migrations/016_acp_prompts.sql), [run constraint](../../migrations/001_initial.sql) | **Move** prompt queue, durable insertion, retry and replay to the issuing endpoint. Preserve ordered held prompts and coalesced retries. Report each retained message under the same ID. Never resend an uncertain submission automatically when retention is unknown. | P0 · Critical. Duplicate work or lost prompts on reconnect. | T5, T6 |
| A4 | [TurnOutput and Connection](../../crates/agent/src/agent.rs), [runtime events](../../crates/service/src/service.rs) | **Simplify** to one ACP event stream. Route by session, entity kind and ID. Append chunks, patch snapshots, preserve missing fields and clear nulls. Track insertion independently from active-to-idle. Ignore initial idle for completion. Preserve missing stop reason as unknown. | P0 · High. Early completion or duplicated output could be presented as a successful edit. | T5 |
| A5 | [Confirmation](../../crates/automation/src/confirmation.rs), [outbound callback](../../crates/agent/src/agent.rs), [grants](../../crates/assignment/src/assignment.rs) | **Move** interactive prompts to `session/request_permission` on the agent connection. Today generic outbound permission is cancelled and owner confirmation is separate. Keep deny-by-default, the existing 90-second policy limit, one-time scope and independent direct-edit grants. | P0 · Critical. An untrusted agent could ask for broader authority or answer itself. | T1, T7 |
| A6 | [Cancellation and generation](../../crates/store/src/store.rs), [dependent cancellation](../../crates/store/src/task.rs), [adapter close](../../crates/acp/src/acp.rs) | **Move** foreground and request cancellation to ACP. **Keep** provider revocation as a separate write barrier. A cancelled attempt, late callback or stale grant cannot produce a new effect. Close also stops background and child work. | P0 · Critical. Cancelling an RPC alone does not revoke a previously issued right. | T6, T7 |
| A7 | [Task broker](../../crates/agent/src/task.rs), [invocation transaction](../../crates/store/src/task.rs), [Rig loop](../../crates/agent/src/rig_agent.rs) | **Move** tool admission, correlation and budget to the agent runtime or trusted ACP client. Preserve task receipts from an earlier admitted turn in the same attempt, one draft per attempt and ordered pairing of parallel results. Preserve the ordinary editor flow's prior successful snapshot read. | P0 · Critical. A parallel batch could fabricate evidence or spend authority twice. | T7, T8 |
| A8 | [Coordinator](../../crates/automation/src/coordinator.rs), [staged fork](../../crates/store/src/fork.rs), [handoff](../../crates/store/src/task.rs) | **Move** peer selection, delegation, limits and handoff to ACP-side orchestration. Keep the provider responsible for verified Thread forks and scoped access. Announce ACP children before their traffic. A child session never implies a Thread fork by itself. | P1 · Critical. Partial publication, escalation or two active successors. | T8 |
| A9 | [Schedule admission](../../crates/automation/src/schedule.rs), [occurrence receipts](../../crates/store/src/schedule.rs) | **Move** recurrence and manual triggers to an optional automation client. Persist occurrence, profile revision, scope and prompt key before dispatch. Preserve capacity, coalescing, pause, denial, feedback revision checks and interruption semantics. | P1 · High. Two schedulers can launch duplicate agents. | T8, T9 |
| A10 | [Startup recovery](../../crates/store/src/store.rs), [shared session views](../../crates/service/src/websocket.rs), [access storage](../../crates/store/src/github.rs) | **Separate** private transcripts, job audit and shared evidence. Keep old authorized views readable through a restricted archive. Retain actor names and original identities. Preserve revocation and avoid replaying any effect during import. | P1 · High. Migration could expose private history or forget an earlier approval. | T1, T9 |

## The commit and cancellation boundary

The highest-risk change is removing the authority currently derived from `runs.status` and `generation`. Replacing it with the last observed ACP state would allow a delayed callback to race a cancellation.

1. **Issue a restricted workspace grant.** A trusted local policy authority binds an opaque handle to the authenticated subject, allowed methods, workspace, Thread, file, checkout, expiry and revocation epoch. Store rights in the provider. A public `sessionId`, model-supplied `_meta` or editor client UUID cannot mint rights. A connection loss suspends unsealed writes until the trusted party revalidates the scope.
2. **Record evidence.** Return a read receipt bound to the scope and content digest. For task tools, the trusted executor assigns batch numbers and verifies an earlier successful read. Never trust a model-supplied turn index. Enforce draft uniqueness when staging. Missing or unverifiable evidence restricts the endpoint to read-only work.
3. **Separate staging from eligibility.** Staging is immutable and pending. A trusted controller may release the candidate for human review only after the required execution and ancestor checks succeed. Do not expose a public self-approval method to agents. A failed, cancelled or ambiguous completion cannot release a pending draft. Reviewable drafts retain their original provenance after ordinary chat closure.
4. **Serialize revocation and commit.** On cancellation or transfer, stop new callback admission immediately, revoke affected workspace scopes and descendants, and send ACP cancellation without waiting for a stalled peer. Until provider revocation is acknowledged, display cancellation as pending for effects. The provider orders revocation and mutation at the same writer. If revocation wins, reject the write. If commit wins, return the existing receipt. Cancellation never rolls back someone else's edit.
5. **Commit exactly the reviewed bytes.** Recheck identity, observed version, preimage, path, candidate digest, approval or direct grant and live scope as appropriate. A human approving a sealed draft acts with independent human authority. Persist the intent and unique operation, apply through the existing CRDT path and finish the receipt. Reconcile an interrupted intent by the original operation ID before considering another write. Never blindly retry a filesystem effect.

**Authorization interface.** Keep grant creation and revocation in a trusted local control path. Provider requests on a delegated connection may read or stage within that grant. The trusted controller can attest eligibility against the exact staged digest through a separate authenticated provider operation, proposed as `_teammates/candidate.seal`. The provider verifies the original grant, expected epoch and evidence before accepting the attestation. It does not poll a run table. Editor approval calls `_teammates/candidate.commit` with `candidate_id`, `expected_version`, `digest` and `op_id`. Deny both seal and commit on the agent callback route. Return the existing receipt on an authorized exact retry, or a conflict for altered input. This avoids depending on the model's self-reported success.

Use the existing owner journal until this replacement passes fault injection. Workspace grants may authorize reading, staging or applying a specific effect. They must have no start, stop, stream, model, schedule or conversation fields.

### Coordination without a second lifecycle

- **`message`** asks the same question of an allowed peer on the same pinned Thread. Use a distinct ACP conversation with read-only rights and no draft scope. A peer answer cannot become a root answer by appending its chunks.
- **`spawn_agent`** delegates a narrower problem. Intersect destination rules, parent authority, budgets and file scope. Create a child Thread only when isolation is requested. Give the delegated Actor a UUID, readable name and immutable parent. Keep these tools separately defined.
- **Fork transaction.** Today `start_dependent` can save fork, link and execution together. Preserve that transaction during extraction. Before physically splitting stores, have the controller durably reserve a unique delegation and link before publishing an idempotent provider fork. Record the fork receipt before dispatch. A failed link creates no visible fork. A crash after fork retries the same operation and reconciles the link. Do not publish a child as executable until the receipt is known. If atomic visibility cannot be preserved, retain the colocated transaction until it can.
- **Handoff.** Compare the latest offer and revision atomically. Fence predecessor and dependent rights before activating exactly one successor. A restart between those steps must resume from a transfer receipt. Send successor work through a new or resumed ACP session only.
- **Scheduling.** Move each active plan under a single-writer transfer fence. A stable occurrence identity drives one keyed prompt. A lost `session/new` response does not justify assuming that the agent implements idempotent session creation. Never automatically replay an ambiguous unkeyed prompt.

ACP describes child visibility and session operations. Peer choice, task transfer and calendar policy are application behavior. Implement them in the chosen agent or its authorized ACP client. Do not invent standard methods such as `session/spawn` or move them under `_teammates/agent.start`.

## Delivery order

P0 blocks any production cutover. P1 blocks retirement of a feature's current path. P2 removes compatibility code once its users and recovery obligations have moved. Risk describes the consequence of an incorrect migration. Each row is a separately reviewable change. Start with steps 1 and 2, then develop the provider and agent paths independently against recorded fixtures.

| Step | Priority | Change and implementation location | Risk | Exit criterion |
| --- | --- | --- | --- | --- |
| 1 | P0 | **Keep a baseline.** Freeze fixtures for the [92 current operations](acp-v2-methods.md), both enrollment modes, notifications, database upgrades and approval races. Capture redacted example traces of the two editor paths, a Rig turn, a child review and a scheduled run. | High. An unobserved caller can silently lose a workflow. | Every legacy method, callback and persisted fingerprint has an owner, disposition and regression case. |
| 2 | P0 | **Implement the provider entry point.** In [acp.rs](../../crates/acp/src/acp.rs) extract the explicit extension dispatcher. Add a distinct CLI mode in [main.rs](../../crates/teammates/src/main.rs). Start with attach, status, subscription, page, changes and pinned reads. Disable blanket forwarding. Keep the existing chat adapter isolated during migration. | Critical. The current local adapter can forward recognized owner operations. | T1 and read half of T2. Provider starts without agent configuration. A standard client sees no session capability. |
| 3 | P0 | **Split domain dispatch.** Extract workspace handling from [request_as](../../crates/service/src/service.rs), preserving [shared normalization](../../crates/service/src/shared.rs). Split domain types from legacy lifecycle types in [protocol](../../crates/protocol/src/protocol.rs). Add typed mutations, Thread operations, discussion and source receipts. | Critical. Old and new transports could disagree on principal, input hash or version. | T2 and T3. The same edit sent through both transports produces one Delta, one receipt and one publication. |
| 4 | P0 | **Implement safe effects.** Separate grant and journal logic in [assignment](../../crates/assignment/src/assignment.rs) from job tracking. Replace [`apply_agent_edit`](../../crates/workspace/src/thread.rs) dependence on a live Run with validated provenance. Replace [integration](../../crates/workspace/src/integration.rs) reads of task state with an authorized candidate view. | Critical. Human review, child isolation and cancellation currently depend on execution tables. | T7 plus failed, cancelled and rejected child cases from T8. Keep direct application disabled on the new path until these pass. |
| 5 | P0 | **Consolidate ACP control.** Reuse [agent.rs](../../crates/agent/src/agent.rs) as a client outside the workspace service. Separate [registry](../../crates/agent/src/registry.rs) and [Rig](../../crates/agent/src/rig_agent.rs) from the provider build. Implement negotiated, reusable sessions and supported replay. Move confirmation UI and tool execution out of the owner. | Critical. A partial Rig implementation would leave the old adapter implicitly responsible for history and cancellation. | T5 and T6 against Rig and an independent command agent. Exactly one prompt insertion per intended submission. |
| 6 | P1 | **Publish remaining provider APIs.** Add Memory and typed language queries, context continuations, integration and restricted guest access. Reuse the same evidence and mutation code. | High. Language tools could reveal files outside the grant or alter canonical state. | T3, T4 and T7. Provider works with no parser, no LSP and no agent installed. |
| 7 | P1 | **Move coordination and automation.** Extract [coordinator](../../crates/automation/src/coordinator.rs), [scheduler](../../crates/automation/src/schedule.rs), command receipts and private history into the ACP-side runtime. Complete the storage transition below. | Critical. Cross-store races can duplicate delegation or allow a stale successor to write. | T8 and T9 under restarts. The workspace service no longer polls plans, launches agents or waits for model output. |
| 8 | P1 | **Migrate callers.** Move both editors, CLI helpers, context scripts and deployment examples one workflow at a time. Require explicit endpoint configuration. Compare reads in shadow mode only. | High. Mixed clients can corrupt local journals or submit duplicate work. | T10. No production caller sends a lifecycle method to the owner. |
| 9 | P2 | **Retire duplication.** Delete the chat-to-run bridge, owner launch path, run event conversion, confirmation queue and poller. Remove the service dependency on `agent`, and isolate historical decoders and admin commands. Update all READMEs, client help, protocol reference and examples. | High. Removing an old decoder can break archived history. | Provider dependency graph excludes Rig and agent orchestration. All T1–T10 pass on upgraded and fresh installations. Legacy wire dispatch is disabled. |

### Caller migration

| Caller | Current entry point | Replacement |
| --- | --- | --- |
| VS Code | [Selection prompt](../../extensions/vscode/src/extension.ts), [task review](../../extensions/vscode/src/review.ts), [journal](../../extensions/vscode/src/core.ts) | One ACP client for agent sessions. A separate provider connection restores the journal and exposes pinned selection, Memory, review and integration. Persist endpoint/account/session independently of workspace identity. |
| Neovim | [Review](../../lua/teammates/review.lua), [shared owner](../../lua/teammates/shared.lua), [workspace](../../lua/teammates/workspace.lua) | Use the same tested ACP behavior. Preserve extmarks, buffer leases and pending offline chains. Separate comment synchronization from explicit assignment dispatch. |
| Third-party ACP editors | Retired chat adapter | Configure the selected ACP endpoint directly. Connect a compatible provider client or a scoped callback bridge for workspace features. Supply a clear configuration migration. Never silently repurpose a configured chat endpoint as an extension-only responder. |
| CLI and context tooling | [CLI](../../crates/teammates/src/main.rs), [context helper](../../.agents/skills/teammates-context/scripts/context.py) | Use provider methods for selection, pages and evidence. Resolve historical `--run` through archive access. Retain private import, export and policy administration separately. |
| Shared guest and headless operation | [WebSocket guest](../../crates/service/src/websocket.rs), [scheduled work](../../crates/automation/src/schedule.rs) | Preserve restricted guest projections and explicit account revocation. Run automation under a separate trusted client so an editor disconnect need not stop authorized background work. |

### Storage transition and rollback

**Keep the first split logical.** Removing public lifecycle methods does not require moving SQLite files in the same release. First separate ownership in code and deny cross-boundary queries except an explicit compatibility reader. Prepare actor and candidate records that can stand alone. Only then split physical stores.

| Existing data | Destination | Migration proof |
| --- | --- | --- |
| [Workspace](../../migrations/002_workspace.sql), [shared operations](../../migrations/003_shared.sql), [Deltas](../../migrations/007_thread_deltas.sql), [forks](../../migrations/008_thread_tree.sql), [Thread metadata](../../migrations/014_thread_metadata.sql) | Provider | Identical roots, UUIDs, published checkouts, Delta IDs, anchors, receipts and current text on a fresh projection. |
| [Snapshots](../../migrations/013_snapshot_sources.sql), [proposals](../../migrations/001_initial.sql), [integration](../../migrations/010_integration.sql) and canonical journals | Provider source and candidate records, private archive for unbound buffers | Reconcile prepared writes first. Preserve content hashes, provenance, rejected state and prior effect receipts. Unverifiable drafts require a new review. |
| Sessions, transcript events, FTS, [prompt keys](../../migrations/016_acp_prompts.sql), [task membership](../../migrations/015_task_runs.sql) and [coordination](../../migrations/011_coordination.sql) | Restricted legacy archive and ACP runtime storage | Verify event counts, ordering, permissions, prompt digests, message identities and links. Resume in the new runtime only if it can preserve session identity and deduplication. Otherwise offer a read-only archive and an explicit new conversation. |
| [Responsibilities](../../migrations/012_responsibilities.sql), grants, members and [published execution activity](../../migrations/004_execution_publications.sql) | Plan and occurrence state to automation host. Membership and workspace rights stay local to provider. Job activity moves off the workspace feed. | Exactly one poller, no repeated occurrence, no widened grant. Verify [GitHub access](../../migrations/005_github.sql) remains revocable. |

1. **Inventory and checkpoint.** Record database schema markers, active writers, in-flight requests, pending proposals, granted scopes, publication heads and editor journal watermarks. Back up the consistent database and WAL state. Use additive migrations. Preserve immutable history, original method spellings and old operation fingerprints.
2. **Shadow reads only.** Compare pinned reads, ACL outcomes, Memory citations, normalized language results and proposed operation fingerprints. Do not run two actual prompts, two schedulers, two applications or two independent writers for comparison.
3. **Fence and drain.** Persist one routing decision per workspace and workflow epoch. Stop old admissions. Allow active work to drain or cancel it, reconcile approvals, quarantine ambiguous results and preserve lookup of old keys. Do not translate unknown legacy submissions into fresh agent prompts.
4. **Cut over.** New conversations use ACP exclusively. Keep a read-only legacy mapping scoped to the original endpoint and account. Preserve the old publication sequence until changing the stream. If separating the mixed log, issue a new stream ID and require a pinned resnapshot. Keep outstanding outbound journal operations and their original IDs.
5. **Rollback by ownership.** Before new writes, revert the routing decision after fencing new admissions. After writes, retain the authoritative receipts and replay compatible domain changes into the old reader or stay read-only until reconciled. Never restore a stale backup over accepted edits, reactivate a superseded poller or route a partly submitted prompt to a second endpoint. Revoke delegated handles on either transition.

## Cutover tests

Run existing suites as regression evidence, then add the cases below to [CI](../../.github/workflows/ci.yml). These are planned tests. Existing tests cover only parts of the target.

| ID | Existing starting point | Required acceptance test |
| --- | --- | --- |
| T1 | [ACP](../../tests/acp.py), [shared owner](../../tests/shared.py) | Initialize a provider with no profile. Verify the exact capability list. Enumerate every unpublished method, unknown prefix, wrong direction, forged role, guest and wrong child. None reaches a privileged handler. Revoke access and retry a cached read. |
| T2 | [Shared owner](../../tests/shared.py), [cross-editor integration](../../.github/workflows/ci.yml) | Disconnect after persistence but before acknowledgment, then retry over the other transport. Verify one receipt, one publication, correct issuer, identical contents and changed-input conflict. Exercise slow readers, cursor gaps and fresh stream recovery with offline edits still queued. |
| T3 | [Workspace](../../tests/workspace.py), [Thread tests](../../crates/workspace/src/thread.rs), [Memory tests](../../crates/workspace/src/memory.rs) | Fork at a historical version, rename and retire a file, reuse its path, repeat an identical quote and edit then undo. Check child isolation, source identity, inherited bounds and pinned pages across restart. |
| T4 | [Tree-sitter](../../tests/treesitter.py), [LSP](../../tests/lsp.py) | Query emoji, combining characters and CRLF inputs. Change the file while a lookup runs, kill the server, deny one target and change grammar fingerprints. Verify exact ranges, controlled partial coverage and no stale or unauthorized previews. |
| T5 | [Command fixture](../../tests/acp_agent.py), [Rig integration](../../crates/automation/tests/rig_acp.rs), [ACP v2 suite](../../tests/acp.py) | Run two prompts in one session and another concurrently. Reorder acknowledgment and idle, interleave IDs, replace chunks, replay empty and populated sessions, retry a key after restart and exercise denied permissions. Validate frames against an independent ACP implementation. |
| T6 | [Lifecycle tests](../../tests/acp.py), [protocol tests](../../tests/protocol.py) | Withdraw one held prompt, cancel during a tool, close during approval, race late model output and resume after disconnect. Observe one insertion or a pre-insertion error, correct idle state and no stale side effect. |
| T7 | [Proposal and grant tests](../../tests/workspace.py), [shared review](../../tests/shared.py) | Revoke after approval, alter the text and restore its hash, swap a path, reuse a grant, cancel before commit and crash between each journal step. Recover at most one canonical effect and its original receipt. |
| T8 | [Delegation and schedule tests](../../tests/protocol.py) | Deny same-batch reads for drafts, duplicate drafts, excess budget and peer escalation. Fail the dependency insert, interrupt a fork, race handoffs, cancel a parent, reject a verified child and restart a due occurrence. Check for unreachable children and duplicate dispatch. |
| T9 | [Startup recovery](../../crates/store/src/store.rs), [migration tests](../../tests/protocol.py) | Upgrade a populated database with historical keys, shared grants, unfinished writes and mixed publication types. Execute a rollback drill. Verify archival access, no transcript leakage and no repeated prompts or writes. |
| T10 | [Editor and packaging jobs](../../.github/workflows/ci.yml) | Exercise VS Code, Neovim, a generic ACP client and an unattended job. Capture wire methods. Assert zero provider calls to launch, poll, cancel or resume an agent. Shut down all agents and continue editing, forking, searching and integrating. |

**Definition of done.** The provider can run without any agent runtime. Only ACP endpoints create and resume conversations. The provider accepts only explicitly negotiated, authorized domain operations. An agent cannot write through a generic editor method. Every committed edit remains attributable, version-checked, recoverable and observable by all authorized editors.
