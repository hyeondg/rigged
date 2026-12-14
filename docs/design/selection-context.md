# Selection context for Rigged threads

Stages 1–3 implement versioned Rope projections, the native thread SumTree
and local selection context. Stages 4–7 describe planned work. Semantic
expansion and agent run integration are still pending.

A Rigged thread pairs a discussion with code in a replicated workspace. When
someone selects `retry(|| client.fetch(request))`, show the discussions on
that expression, what the symbols mean, and the decisions attached to their
definitions. VS Code, Neovim, agents using ACP, and the context skill should
see the same evidence for the same selection and workspace version.

## Starting point

At revision `8bf14ef`, Loro holds project history and SQLite stores checkpoints
and operation receipts. Workspace rebuilds a map of Ropey indexes after every
mutation. Range resolution materializes text again for each thread.
Service::pinned_context enumerates annotations, parses all registered documents,
and collects every occurrence before applying a 2 MiB limit. The skill pages
through IDs and issues individual reads. A small selection can therefore cost
as much as the entire workspace.

See [replicated workspace](replicated-workspace.md) for existing invariants
and [architecture](architecture.md) for the agent evidence model.

## Storage and identity

Keep Loro authoritative for original quotations, native cursors, surviving
character origins, authors, replies, binding claims and status history. SQLite
remains the durability boundary. Indexes are disposable and local. Never sync
tree nodes, parser handles, language server responses or derived offsets as
CRDT identities.

Follow the separation of concerns in Zed's
[Rope](https://github.com/zed-industries/zed/blob/890f6d5bb5294ecccbaa0967872fcda7afa15a80/crates/rope/src/rope.rs),
[buffer snapshots](https://github.com/zed-industries/zed/blob/890f6d5bb5294ecccbaa0967872fcda7afa15a80/crates/text/src/text.rs)
and [language service](https://github.com/zed-industries/zed/blob/890f6d5bb5294ecccbaa0967872fcda7afa15a80/crates/project/src/lsp_store.rs).
Retain Ropey for text. Use the Apache-2.0
[GPUI SumTree](https://crates.io/crates/gpui_sum_tree) for interval metadata.
Rigged supplies its own summaries and attachment rules.

```text
WorkspaceSnapshot(workspace ID, Loro frontier)
  document ID -> DocumentSnapshot(path claims, retirement, hash, Rope)
                   thread SumTree -> thread and binding IDs
                   symbol SumTree -> occurrences, syntax ranges
  thread ID -> original evidence, claims, replies and state
  symbol catalog -> definition candidates and reverse dependencies
```

A version is an opaque workspace frontier. Use stable document IDs throughout.
Share unchanged immutable roots between versions. A region owns a snapshot
reference and a byte range. Slice its Rope on demand. Keep a bounded cache
and reconstruct evicted historical views from retained Loro history. Fork the
exact frontier or freeze owned projections before leaving the serialized owner.
A reference clone of the live Loro document can observe future writes.

Construct candidate indexes from actual committed text. Publish only after
the SQLite transaction succeeds. A failed write must leave the previous
projection intact. Reuse identical text across versions, but never infer
attachment survival from bytes. Delete and reinsert can reproduce the same
text with different origin IDs.

| Operation | Projection maintenance |
| --- | --- |
| Open, edit, replace, undo, redo | Reconcile affected text, ranges, syntax and dependent symbols |
| Reply or status | Refresh discussion data, retain positional roots |
| Create or rebind | Refresh binding spans in both old and new documents |
| Rename or retire | Update path claims, availability, language and dependents |
| Import | Validate actual merged state, reconcile changed documents and bindings |
| Restart or historical read | Reconstruct from the requested checkpoint or fork |

Start with conservative rebuilds of potentially affected indexes. Optimize
suffix shifts, batched origin scans and reverse dependencies after differential
tests pass. Adding a duplicate definition in another document can invalidate
a previously unique inferred match.

## Retrieval contract

1. Pin one version. Accept a registered document and a selection or a focal
   thread ID. Keep the focal thread by identity, even when deleted or ambiguous.
   Return its original quotation and authored version separately from any
   current targets. Never guess a target from a path with conflicting claims.
2. Query **all intersecting threads**. Include exact, nested, enclosing and
   partial matches, resolved discussions and surviving partial deletions.
   Explicit rebinding claims take precedence. Label inferred evidence and
   separate conflicting candidates. Exclude collapsed deletions from live
   results. Preserve the existing confirmed-target rule for direct editing.
3. Find identifiers, calls, imports and type references in the selection and
   the smallest enclosing declaration. Avoid expanding unrelated references
   elsewhere in the enclosing body.
4. Resolve definitions, declarations and types. Preserve overloads and the
   provider of each edge. Expand a target name to the corresponding declaration
   or body when supported by reliable syntax. Keep the exact returned range
   when expansion is uncertain.
5. For every authorized target, take a Rope slice and query that document's
   thread SumTree using the same intersection rules. Include source even
   when no thread exists. Keep original document coordinates on every region.
6. Return a graph with unique regions keyed by version, document and range,
   unique threads keyed by ID, and distinct labeled edges. Traverse one hop
   by default. Track visited regions to stop cycles during explicit expansion.

### Range semantics

Use half-open UTF-8 byte offsets in the canonical text. Reject invalid
boundaries. Two nonempty intervals overlap when `a.start < b.end` and
`b.start < a.end`. A caret matches `start <= caret < end`. Adjacent intervals
do not match. Treat genuine point annotations separately from deleted spans.

Order thread items by start, end, annotation ID and binding identity. Summarize
each subtree by count, minimum start and maximum end, with an explicit empty
identity. A filtered cursor skips subtrees ending at or before the query start
or starting at or after the query end. Apply exact checks to leaves, with
separate point rules. Looking only at spans that start inside the selection
loses enclosing discussions. Measure dense overlap separately.

### Syntax and language intelligence

Extend the trusted grammar manifest with optional reference captures beside
the existing definition, name and body captures. Maintain a Tree-sitter tree
and a SumTree of occurrences per document and parser fingerprint. Apply
InputEdit only when old and new byte positions and row/column deltas are
known. Reparse changed scopes, including shifted ranges. Fall back to a full
parse after uncertain merges or configuration changes. Track incomplete
query coverage and parse errors. Structural similarity alone cannot establish
symbol identity.

Use opt-in, owner-managed language servers per trusted project and language.
Maintain didOpen/didChange mirrors and observe server capabilities. Support
definition, declaration, typeDefinition, implementation, documentSymbol,
hover and optional references. Accept Location, LocationLink, multiple results
and null. Keep targetSelectionRange distinct from targetRange. Resolve
CodeLens metadata when supported. Never execute lens commands or interpret
opaque command arguments as authoritative navigation targets.

Convert between Loro character positions, Ropey byte/character offsets,
Tree-sitter byte columns and negotiated LSP UTF-8/16/32 positions (default
UTF-16). Reject split code points and surrogate pairs. Account for normalized
line endings and the editor snapshot's final newline.

Run provider work outside the owner lock. Track source and target identities,
server generation, document versions, text hashes and request frontier.
Validate results against pinned registered documents. A server response is an
observation, not a historical snapshot guarantee. Discard stale answers.
Historical queries use verified cached evidence or local syntax. Report
missing coverage instead of substituting current results. Never read an
arbitrary file or follow an untrusted URI returned by a provider.

## Protocol and consumers

The local owner advertises `native_selection_context` over stdio and its
Unix socket. The public discussion WebSocket does not expose these methods.
Send this request with the normal protocol version and request ID. Use the
frontier after the discussions you want to include, even when the text
has not changed.

```json
{
  "method": "context.selection",
  "params": {
    "document_id": "doc-main",
    "version": "workspace-version",
    "start": 420,
    "end": 462
  }
}
```

A thread seed uses `annotation_id` and `version` instead of document coordinates.
The initial response contains the following fields.

| Field | Local behavior |
| --- | --- |
| `context` | A seed and deterministic digest. This is a replay handle, not an access grant. |
| `root` | Document ID, path, selection offsets, selected text and whole document hash. Null for a focal discussion without a unique live target. |
| `focus` | Focal annotation ID and native resolution status for a thread seed. |
| `threads` | Unique discussions with author, body, original quotation and matching ranges. Each match carries a claim ID when rebound and an ambiguity flag. |
| `total`, `next` | Total unique discussions and continuation parameters or null. |
| `coverage` | Native and explicit bindings only. No inferred targets, syntax or server lookups yet. |

Pass the entire `next` object as the parameters of `context.page`. Pages
contain up to 64 discussions and target 128 KiB of encoded thread data.
A single larger thread is allowed within the existing frame bound. Only the
initial response includes the selected source. To get all replies, workflow
state, claims and native evidence, call `context.read` with the returned
`context` object and one matching `annotation_id`. The owner rechecks membership
at that frontier. The focal thread always comes first, including after deletion.
Other results follow range order, then thread and claim ID.

Current indexes are built on first lookup per document. A cold lookup
reads the annotation and binding maps. Only matching document ranges need
native origin resolution. Replies and status updates keep cached spans.
Imports and rebindings invalidate all positional indexes conservatively.
Historical reads rebuild from retained history. Existing `annotation.list`
and agent runs retain their previous behavior.

### Planned semantic expansion and consumers

Extend the response with regions, edges and provider provenance. Add a
`max_depth` option when expansion is supported. Preserve the protocol frame
limit and 2 MiB run limit. Never silently discard direct matches.

Freeze the selection before either editor awaits synchronization. Carry its
document version or the focal assignment ID into StartParams before recording
assignment metadata advances the frontier. Verify the source matches the
captured snapshot. Retain captured-buffer-only behavior for unmatched buffers.
Persist the context manifest, digest and evidence atomically with the run.
Record tool reads for replay without rerunning live providers.

Offer selection_context, read_context_region and expand_symbol alongside
query_threads, read_thread and find_symbols. Keep explicit workspace searches
available. Expose the same owner contract through ACP and
`.agents/skills/rigged-context/scripts/context.py`. Keep the public WebSocket
discussion allowlist unchanged. Access to one thread does not grant visibility
into adjacent threads, counts, private paths or related source.

## Implementation sequence and acceptance criteria

1. **Versioned Rope projections.** Share unchanged Ropes across commits,
   preserve pinned reads and verify rollback and restart behavior.
2. **Thread SumTree.** Compare native interval results against exhaustive
   resolution through edits, rebinds, undo, imports and historical reads.
3. **Selection context.** Add pinned, paginated local retrieval for both seed
   kinds. Prove that a large unrelated discussion cannot exhaust a small query.
4. **Semantic index.** Incrementally index occurrences and support local
   declaration expansion with target source and discussions.
5. **Language intelligence.** Resolve cross-file targets, validate provider
   generations and prove that missing or stale providers degrade safely.
6. **Consumers.** Connect assignments, agent tools, skills, ACP and both
   editors. Verify equal results for equal selections and immutable run replay.
7. **Hardening.** Exercise randomized edit histories, replication convergence,
   permission boundaries and recovery. Measure cold builds and warm reads.

Test Unicode, combining characters, CRLF normalization, trailing newlines,
point and nested ranges, identical replacements, concurrent replies and
rebindings, moved definitions, cycles, ambiguous paths, malformed syntax,
unavailable history, stale responses and large paginated results.

Benchmark 1,000 documents and 100,000 threads, including dense overlaps.
Initial targets for warm p95 are 5 ms for local interval lookup, 20 ms with
local syntax and 50 ms with cached semantic edges. These are goals, not
measurements. Start with a 128 KiB initial page, 24 related symbols, 48
related regions and a 1.5 s provider timeout. Tune after measurements and
always surface partial coverage.
