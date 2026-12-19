# protocol

This crate defines the Rust types shared by the Teammates owner, storage
layers and agent adapters. Start with [protocol.rs](src/protocol.rs) for the
wire envelope and [the protocol reference](../../docs/protocol.md) for
endpoint parameters. The [service](../service/README.md) decides which
requests each connection may execute.

[lifecycle.rs](src/lifecycle.rs) isolates the v1 conversation and job records.
Historical decoding does not authorize a method. `project_workspace_changes` preserves the sequence and version of old execution publications as `workspace.checkpoint` entries.
Job commands use the [automation endpoint](../automation/src/jobs.rs) and have no workspace request variants. The
[baseline](../../tests/v1-methods.txt) freezes the original 92 wire names.
The additional review and language messages are routed through a separate
[ACP extension registry](../acp/src/provider.rs). Adding a private method
never publishes it over ACP.

## Reading a request

A local shared client starts with a JSON line such as this one.

```json
{"v":1,"id":"hello-1","method":"hello","params":{"client_instance_id":"f63d46ef-301a-4ff8-a243-9429db16ccf9"}}
```

`Request` deserializes the version, string correlation ID, `Method` and
JSON parameters. Omitted parameters default to JSON null. The helpers
`response` and `error` echo the request ID. A `notification` carries an
event name and data, so a client must be able to receive events while it
waits for a response. The frame limit is 8 MiB. The buffer body limit is
1 MiB. The transport and capture code enforce these limits separately.

[method.rs](src/method.rs) generates the enum, exact wire spellings and
group predicates from one list. Unknown names map to `Method::Unknown`.
A spelling change can affect persisted fingerprints and Thread history.
When adding a method, check dispatch, transport access, replay behavior and
the protocol reference together.

## Choosing an identifier

| Question | Representation | Example |
| --- | --- | --- |
| Which object? | Typed UUID | `DocumentId` survives a rename. |
| Which observation? | `Identifier<DocumentId>` | A document UUID with its Thread ID and causal frontiers. |
| Which logical write? | `OperationId` | Reuse it with the same input after a lost reply. |
| Which request on this connection? | `Request.id` | A string such as `hello-1`. |

[identity.rs](src/identity.rs) accepts canonical lowercase, hyphenated,
non-nil UUID strings. The sealed `EntityId` trait covers parsing and typed
keys. Only types implementing `Pinnable` can be paired with a checkout.
`DocumentId` selects `Version` and `Publication` selects `PublishedVersion`.
Adding a new UUID type never grants it a checkout or a revision.

A document pin contains `uuid: DocumentId` and `version: Version`. The
version holds `thread_id` and `frontiers`. Detached checkouts can carry
this pair without appearing in the publication log.

`Identifier<Publication>` carries a UUID and a `PublishedVersion`. This
wraps the checkout with a `u64` revision, flattened into one `version`
object on the wire. The UUID derives from the domain `publication` and
the UTF-8 key `<thread UUID>/<canonical base64 frontiers>`. The ordinal
is verified against the log independently. Deserialization validates shape
and encoding. Only the workspace can establish that a pin was admitted.

`encode_frontiers` produces standard base64 of Loro's canonical encoding.
`decode_frontiers` rejects malformed and noncanonical data. Decoding cannot
establish Thread membership. The [workspace](../workspace/README.md)
checks the selected Thread's origin, fork markers and retained history.
Only published frontiers can select a fork point or a Memory view.

Each `thread.ancestry` item identifies the child origin and its parent
publication. History entries carry `transition.before` and `transition.after`
pins. A child's first local transition starts at its own origin. Follow
the parent pin to cross a fork, including one at revision zero.
Lexical ordering of base64 strings cannot establish causal order.

## Identifier registry

Register each shared record identity once in [identity.rs](src/identity.rs)
and document it here in declaration order. The `random` group allows fresh
allocation. The `derived` group requires an existing identity or encoded
input and has no random constructor. Both groups support canonical parsing.
Use the registered type for the owning struct, references, and map keys.
Reuse the same type when a field refers to an existing entity. For example,
`Approval.id` refers to the candidate and therefore uses `ReviewCandidateId`.
Review and integration each publish a field named `candidate_id`, but they
identify different records.

Only this module handles raw UUIDs. Use `DocumentId::random()` for a new
document and `DocumentId::parse(value, "document_id")` for external text.
Prefer a named constructor for a derived key. Keep
canonical strings at the wire and SQLite boundaries. A string carries no
type tag, so the receiving endpoint must check the record, its scope and
the caller's authority. External identifiers such as model profile names,
provider call IDs and request correlation strings follow their own protocols.

| Rust type | Identity or reference |
| --- | --- |
| `SessionId` | Durable automation session shared by snapshots, runs and events |
| `SnapshotId` | Immutable source capture for a run or proposal |
| `WorkspaceId` | Project workspace shared across replicas |
| `ThreadId` | Primary or forked Thread, including the owner of a pinned observation |
| `DocumentId` | Document across renames, also exposed as `file_id` |
| `AnnotationId` | Anchored annotation (`annotation_id` in Delta history, `discussion_id` in memory search) |
| `ActorId` | Human or agent identity, including an agent's parent |
| `RunId` | Agent execution, including parent and child execution references |
| `TaskId` | Assignment or task spanning execution attempts |
| `ClientId` | Enrolled editor or automation client instance |
| `OperationId` | Logical mutation, including scoped and retry identities |
| `ReplicaId` | Local replica that owns independent change streams |
| `ReviewSourceId` | Pinned source issued for delegated review |
| `ReviewCandidateId` | Staged document replacement and the approval referencing it |
| `ReadReceiptId` | Successful delegated read required to stage that replacement |
| `ProposalId` | Durable edit proposed by an automation run |
| `EventId` | Stored execution event, also referenced by permission requests and handoff `offer_id` |
| `InvocationReceiptId` | Task tool result, including the read required by a task draft |
| `ApplyToken` | Application attempt recorded for a proposal |
| `ResponsibilityId` | Recurring responsibility across plan revisions |
| `OccurrenceId` | One scheduled or manual occurrence of a responsibility |
| `ConnectionId` | Live transport connection used to fence stale clients |
| `ServerGenerationId` | Running language server instance associated with evidence |
| `RigSessionId` | Session issued by the Rig ACP endpoint |
| `MessageId` | Persisted Rig user or agent message |
| `DeltaId` | Edge derived from the Thread and admitted operation |
| `Publication` | A single admitted Thread checkout, including revision zero. |
| `ClaimId` | Binding, workflow or rename claim, including staged rename previews |
| `ReplyId` | Discussion reply and its reference in observed replies |
| `ContextId` | Deterministic selection or discussion context |
| `RootId` | Workspace root derived from the workspace identity |
| `IntegrationCandidateId` | Prepared or resolved Thread comparison |
| `VerificationId` | Round-trip verification evidence for an integration candidate |
| `StreamId` | Primary or child change stream scoped to a replica |

The protocol tests compare this table with the registry and verify canonical
serialization. The workspace dependency test restricts direct use of the
`uuid` crate to `protocol`. Clippy flags raw UUIDs outside the identity module.

## Values outside the registry

- `ReviewGrant` is a single-use bearer credential. Issue it at capture,
  store only `token_hash()` and consume it with `into_wire()` for the private
  response. Parsing a presented grant checks UUID syntax. The atomic database
  update checks its owner, Thread, expiry and connection. Debug output is
  redacted. The type implements neither `Display` nor `Serialize`.
- A permission prompt gets a fresh ACP `ToolCallId` at the adapter boundary.
  A provider call ID still belongs to the provider.
- `DocumentId::semantic_key` supplies the syntax index with a scoped string.
  This cache key must never replace a document ID in a response.
- A handoff uses the issuing `task.offered` event’s `EventId`. Its wire
  field remains `offer_id`. The store validates both event and payload.

## Preserving a capture

[snapshot.rs](src/snapshot.rs) binds each capture to a document ID,
Thread ID and causal frontiers. The SHA-256 digest in `content_hash` covers the entire
UTF-8 text, including any final LF. A trailing empty element in `lines`
preserves that LF when `Proposal::replacement_text` joins the lines.
`ProjectPath` checks lexical form. The store also checks filesystem paths.

## Resolving authority

[actor.rs](src/actor.rs) represents humans and agents with one `Actor`.
A delegated agent receives a new ID, its immediate parent's ID and the
parent's restrictions. `Run::agent` rejects missing or human attribution.
The ACP endpoint receives only the negotiated access metadata.

[permission.rs](src/permission.rs) first checks capability flags. Drafting
requires file access. Within a tool policy, matching deny rules precede
confirmation rules, then allow rules, then the tool or global default.
Across inherited policies the most restrictive decision wins. Call
`decision` with the actual path or destination profile. The service still
checks resource scope, destination restrictions and execution budgets.

## Verification

Run from the repository root.

```sh
cargo test --locked -p protocol
cargo test --locked -p protocol delegation_never_expands_either_set_of_grants
```

The unit tests cover independent Thread identity and frontier encoding, wire spellings, actor decoding
and policy composition. For a client change, also build the binary with
`cargo build --workspace --locked` and run [tests/protocol.py](../../tests/protocol.py)
with Python 3.
