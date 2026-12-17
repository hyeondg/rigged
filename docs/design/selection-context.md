# Selection context for Teammates threads

All seven stages are implemented. Teammates uses versioned Rope projections,
native discussion lookup, same-document Tree-sitter context and opt-in
language server lookups.
Both editors, ACP, the context skill and agent runs use the selection API.
See [hardening and measurements](#hardening-and-measurements) for the test
workload and results.

A Teammates thread pairs a discussion with code in a replicated workspace. When
someone selects `retry(|| client.fetch(request))`, show the discussions on
that expression, what the symbols mean, and the decisions attached to their
definitions. VS Code, Neovim, agents using ACP, and the context skill should
see the same evidence for the same selection and workspace version.

## Starting point

At revision `8bf14ef`, Loro holds project history and SQLite stores checkpoints
and operation receipts. Workspace rebuilds a map of text indexes after every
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

Teammates uses the [vendored Zed text and rope crates](../../vendor/zed/README.md).
The workspace and language-server mirrors share an immutable `Arc<Document>`.
Its text snapshot supplies byte offsets and line coordinates. The [GPUI SumTree](https://crates.io/crates/gpui_sum_tree)
indexes the rope’s chunks and the separate discussion and symbol intervals.
Teammates supplies the interval summaries and attachment rules.

```text
WorkspaceSnapshot(workspace ID, Loro frontier)
  document ID -> Document(path claims, retirement, hash, BufferSnapshot)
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

The split follows Zed's [language snapshot](https://github.com/zed-industries/zed/blob/7de85334f17d1260bd7b1ab88657028a2973f9d9/crates/language/src/buffer.rs#L195),
[coordinate conversions](https://github.com/zed-industries/zed/blob/7de85334f17d1260bd7b1ab88657028a2973f9d9/crates/language/src/language.rs#L1756)
and [project commands](https://github.com/zed-industries/zed/blob/7de85334f17d1260bd7b1ab88657028a2973f9d9/crates/project/src/lsp_command.rs#L380).

- `Document::snapshot()` borrows the vendored `text::BufferSnapshot`.
  The [LSP adapter](../../crates/coordinates/src/lsp.rs) takes this snapshot
  and the server's negotiated encoding.
- `Document::language_snapshot` pairs the same text with cached Tree-sitter
  evidence. [semantic::BufferSnapshot](../../crates/semantic/src/semantic.rs)
  dereferences to the text snapshot and offers [selection, declaration_at
  and symbols](../../crates/semantic/src/index.rs). Memory indexes names from
  complete parses, including qualified definitions and candidate references.
  A name match alone cannot establish a language-server resolution.
- [LSP requests](../../crates/service/src/lsp_query.rs) run in the service.
  A server mirror pins the document and its LSP version. The request also
  pins the thread version. Only a current reply can expand a target name
  into its declaration using that document's syntax.

Each loaded grammar owns its syntax cache. It retains at most 16 documents,
4 MiB of source and 50,000 indexed definitions and references. Trees drop
before their native grammar library unloads. A matching document ID, path
and text can reuse syntax at a new frontier. Public occurrences receive
version-specific IDs. Attachments always come from the requested Loro view.

For changed text, Teammates finds a common prefix and suffix at Unicode character
boundaries. The single replacement between those boundaries supplies exact
old and new byte and row/byte-column positions for Tree-sitter's `InputEdit`.
This also works when several edits have merged or a request goes backwards
through retained history. A cache miss uses a full parse. Parser cancellation
leaves the previous tree intact.

The grammar's queries run again on changed text because text predicates and
sibling conditions can change matches outside the edited nodes. The symbol
SumTree retains identical prefixes and suffixes of sorted range/index pairs,
splices the changed middle, and rebuilds the name lookup from current captures.

Add optional reference captures to an existing trusted query. For Rust, a
query that finds simple calls and functions can use:

```scheme
(function_item name: (identifier) @name body: (block) @body) @definition.function
(call_expression function: (identifier) @name) @reference.call
```

The shorter `(call_expression function: (identifier) @reference.call)` also
works. A reference with a nested `@name` uses that name's range. Otherwise
the capture itself should mark the identifier. Definition-only queries can
identify an enclosing declaration but cannot supply call edges. Adding
captures changes the query fingerprint, which affects compatibility with
older semantic selectors. Their native positions and quotations remain usable.

### Language servers

The [owner configuration](../../README.md#cross-file-selection-context)
maps extensions to trusted stdio language servers. Each server starts lazily
and has a unique generation. A selection captures immutable Rope snapshots
for up to 256 registered documents and 16 MiB of source for its server.
Retired documents, conflicting path claims and symlinks are excluded.
The owner sends didOpen, versioned didChange and didClose notifications
before querying. Incremental servers receive a replacement of the previous
full range. An unchanged hash needs no update.

The owner polls provider work alongside incoming requests. Only one lookup
can use a server at a time. A competing lookup returns local context with
`busy` coverage. The timeout includes startup, synchronization and lookup.
After a timeout or transport error, the next query starts a new generation.
Each response belongs to a specific process and request ID. Teammates checks
the workspace version and paths again before attaching any evidence.
A workspace change discards the whole observation, even for a change to an
unrelated document. Historical selections use local evidence.

Query up to 24 selected references or definition names, falling back to
the selection start. Use advertised definition, declaration, type definition,
implementation, document symbol and hover capabilities. References require
explicit opt-in. Keep LocationLink selection and full target ranges separate.
For a name-only target, try an enclosing document symbol or a Tree-sitter
declaration. A verified target gets a Rope slice and its own native thread
lookup. Treat the server's symbol choice as an observation with no edit
authority. A server can consult its own disk index independently of the mirrors.

Convert negotiated UTF-8, UTF-16 or UTF-32 positions to UTF-8 byte ranges
using the exact mirrored text. Reject split code points, surrogate pairs and
invalid lines. Match provider URIs against existing mirrors only. Teammates
never opens a returned URI. Resolve relevant CodeLens titles when supported
and discard command identifiers, arguments and opaque data. The owner denies
server requests to apply edits.

## Protocol and consumers

The local owner advertises `native_selection_context` and `local_symbol_context`
over stdio and its Unix socket. With a configured server it also advertises
`lsp_selection_context`. The public discussion WebSocket excludes these methods.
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
| `coverage` | Native and explicit discussion bindings plus the local parser status. |
| `semantic` | Local parser provenance, references and declaration regions for a live selection. |

The default `max_depth` is 1. Use 0 to request only the native selection.
The local index follows references intersecting the selection and includes
selected definition names and the smallest enclosing declaration. A reference
links to zero-based positions in `semantic.regions` through `targets`.
The `enclosing` field is a region index or null. Same-document name matching
can be `inferred`, `ambiguous` or `unresolved`. These links do not prove scope,
resolve dispatch, rebind discussions or authorize edits.

Each region carries a declaration range and an independent `seed`. Its
`preview` includes the Rope slice and a first page of intersecting threads,
even if that page is empty. Use the preview's own handle for detail reads.
Top-level thread counts refer only to the direct selection. Follow at most
24 reference captures and include up to 48 unique regions. Previews share
a 128 KiB budget. If `semantic.truncated` is true, narrow the selection or
pass a deferred region's `seed` to `context.selection` for its source and
threads. If the combined result exceeds the frame budget, the native page
takes priority and semantic coverage reports `frame_limit`.

Pass the entire `next` object as the parameters of `context.page`. Pages
contain up to 64 discussions and target 128 KiB of encoded thread data.
A single larger thread is allowed within the existing frame bound. Only the
initial response includes the selected source. To get all replies, workflow
state, claims and native evidence, call `context.read` with the returned
`context` object and one matching `annotation_id`. The owner rechecks membership
at that frontier. The focal thread always comes first, including after deletion.
Other results follow range order, then thread and claim ID.

While validating a candidate snapshot, group original and active binding
IDs by document. Determine ambiguity across all documents before grouping.
Publish this directory with the snapshot after SQLite commits. A first
lookup reads the selected document's records from Loro, resolves their
native origins and builds its interval SumTree. Replies and status updates
keep cached spans. Imports and rebindings invalidate all positional indexes
conservatively. Historical reads rebuild the directory from the requested
frontier. Explicit `annotation.list` requests retain their previous behavior.

### Agent runs and editors

VS Code and Neovim capture the source and byte range before awaiting
synchronization or a prompt. For an outstanding edit, the client can use its
authored version from the journal receipt. Both clients verify paired code
against the captured text. The [run API](../protocol.md) validates the full
buffer before admitting a selected run. Assignments use the focal thread at
the workspace frontier preceding the assignment record. If the workspace
changes during an assignment lookup, the owner rejects stale admission.

SQLite stores the initial selection page, its content digest and the logical
request manifest with the run. The 2 MiB limit applies to this context.
An unrelated thread body stays out of the initial page. Direct matches beyond
the first page remain reachable via the recorded handle. The agent can
read the saved selection and expand its recorded target seeds at depth zero.
Explicit workspace searches run on demand against the retained version.
Tool result events preserve retrieved evidence for replay. An unmatched buffer
has no workspace lookup authority.

Use `run.context` to inspect the initial evidence and `session.events` to
review subsequent reads. The [context skill](../../.agents/skills/teammates-context/SKILL.md)
and ACP use the same private owner methods. Public WebSocket members retain
the discussion allowlist. Sharing one thread grants no access to adjacent
threads, counts, private paths or related source.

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

## Hardening and measurements

The [history tests](../../crates/workspace/src/thread.rs) compare interval
results and complete context pages with exhaustive discussion reads after
each step of two seeded edit histories. Two replicas also exchange concurrent
changes over five rounds, including duplicate deliveries, rebindings to
different documents and a restart. Tests compare retained versions as well
as the merged head.

The [shared server tests](../../tests/shared.py) exercise a failed publication,
a forced stop during a selected run and a WebSocket member with a real owner
handle. The member can read the shared conversation and one allowed thread.
The other overlapping discussion and the private context API remain inaccessible.
On restart the interrupted run retains its original evidence. Replay verifies
the payload and manifest digests and checks the recorded context hash when
the manifest includes one.

The benchmark uses the default 128 KiB thread page budget and local syntax
limits of 24 references and 48 regions. Live language servers have a
configurable timeout with a default of 1.5 seconds.

### Reproduce the read benchmark

```sh
CARGO_PROFILE_RELEASE_LTO=false \
CARGO_PROFILE_RELEASE_OPT_LEVEL=2 \
CARGO_PROFILE_RELEASE_CODEGEN_UNITS=32 \
cargo test -p workspace --release --locked --lib selection_scale -- --ignored --nocapture --test-threads=1
```

The [fixture](../../crates/workspace/src/context.rs) batches 100,000 threads
into Loro across 1,000 small Rust documents. One call has 10,000 overlapping
threads. The other 90,000 threads are distributed across the remaining 999
documents. The sparse query matches one thread in a document with 91.
The fixture checks page order through the last match and follows a local
Tree-sitter reference to its declaration. CI runs a smaller version of the
same test. The full workload runs on demand.

One Linux x86-64 run on an AMD EPYC 9V74 with a four-CPU quota produced
the following times in milliseconds. Cold figures are single observations.
Warm figures are p95 over 200 calls per case.

| Operation | One match | 10,000 matches | Warm p95 target |
| --- | ---: | ---: | ---: |
| First interval lookup before the directory | 793.65 | 1,211.80 | — |
| First interval lookup with the directory | 1.79 | 106.61 | — |
| First syntax page with a built interval index | 0.42 | 10.19 | — |
| Warm interval lookup | 0.0008 | 0.8942 | 5 |
| Warm first page with direct threads | 0.0562 | 3.4060 | — |
| Warm first page with local syntax and previews | 0.2620 | 10.1752 | 20 |
| Follow a retained declaration seed at depth zero | 0.0493 | 0.0062 | 50 |

The declaration has one thread in the sparse case and none in the dense
case. The final row measures a read using the previously returned target
coordinates. It excludes live language server work. All timings exclude
fixture ingestion, SQLite writes and RPC transport. Full snapshot validation
and projection still traverse the workspace and took 1.42 seconds before
the first lookup. Historical reconstruction and larger source files need
separate measurements. These timings are observations on one machine and
are unsuitable as hard CI thresholds.
