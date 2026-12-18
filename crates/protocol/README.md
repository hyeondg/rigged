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
A spelling change can affect persisted fingerprints and replicated history.
When adding a method, check dispatch, transport access, replay behavior and
the protocol reference together.

## Choosing an identifier

| Question | Representation | Example |
| --- | --- | --- |
| Which object? | Typed UUID | `DocumentId` survives a rename. |
| Which observation? | `Identifier<DocumentId>` | A document UUID paired with a `Version`. |
| Which logical write? | `OperationId` | Reuse it with the same input after a lost reply. |
| Which request on this connection? | `Request.id` | A string such as `hello-1`. |

[identity.rs](src/identity.rs) accepts canonical lowercase, hyphenated,
non-nil UUID strings. `stable_uuid` derives repeatable IDs using a domain
and key. Keep the domain stable when reconstructing existing records.
A standalone `Identifier` has fields `uuid` and `version`. Endpoints can
carry the same information under specific names such as `document_id`
and `version`.

A `Version` encodes a scope UUID and base64 Loro state frontiers. The
primary Thread uses the workspace UUID as its scope. A fork uses the child
Thread UUID. This matters when a document appears in two siblings.

1. Decode with `Version::parse`. Treat the token as opaque on the client.
2. Obtain the expected scope from the owning Thread and use
   `checked_frontiers` when resolving that Thread's version.
3. Let the [workspace](../workspace/README.md) check history availability
   and ancestry. Parsing a token alone cannot establish either property.

`Version::current` observes the current checkout, including a detached
checkout. Lexical ordering of tokens and local SQLite sequence numbers
cannot establish causal order.

## Preserving a capture

[snapshot.rs](src/snapshot.rs) distinguishes an editor capture with a
`BufferLease` from a workspace capture with a document and version. The
lease includes the editor instance, buffer number, attachment generation
and change counter. A workspace capture already contains its complete text.

For an editor body `"abc"` with `endofline = true`, `body()` returns
`"abc"` and `text()` returns `"abc\n"`. `blob_hash()` covers the former
and backs the legacy `content_hash` field. `text_hash()` covers the latter.
`Proposal::replacement_text` joins replacement lines with LF and honors
the base capture's final newline flag. Use complete text when checking a
proposal against a shared document. `ProjectPath` checks lexical form.
The store separately checks filesystem paths.

## Resolving authority

[actor.rs](src/actor.rs) represents humans and agents with one `Actor`.
A delegated agent receives a new ID, its immediate parent's ID and the
parent's restrictions. `Run::agent` rejects missing or human attribution.
The v1 `access` projection is derived from the actor.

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

The unit tests cover version namespaces, wire spellings, actor decoding
and policy composition. For a client change, also build the binary with
`cargo build --workspace --locked` and run [tests/protocol.py](../../tests/protocol.py)
with Python 3.
