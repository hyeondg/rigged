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
non-nil UUID strings. `stable_uuid` derives repeatable IDs using a domain
and key. Keep the domain stable when reconstructing existing records.
A document pin has three fields, `uuid`, `thread_id` and `frontiers`.
An endpoint can use `document_id` for the entity or select a Thread once
for an entire request. A Thread stores its ID once. Its origin and local
Delta entries contain Loro `Frontiers` without any UUID prefix.

`encode_frontiers` produces standard base64 of Loro's canonical encoding.
`decode_frontiers` rejects malformed and noncanonical data. Decoding cannot
establish Thread membership. The [workspace](../workspace/README.md)
checks the selected Thread's origin, fork markers and retained history.
Only published frontiers can select a fork point or a Memory view.

The immutable `origin` in a `thread.ancestry` item equals the child's
`frontiers` at creation. Use `parent.thread_id` with `parent.frontiers`
to reopen the parent checkout. A mixed history page supplies
`origin_thread_id` for each Delta. Preserve it when extracting a citation.
Lexical ordering of base64 strings cannot establish causal order.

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
