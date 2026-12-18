# semantic

This crate uses trusted Tree-sitter grammars to extract declarations and
references from registered documents. It supplies local selection context
and helps locate annotations after code moves. The owner chooses which
documents to supply. A successful query describes that set and the
configured captures, with no guarantee of repository-wide coverage.

## Configuring a language

`SemanticIndex::from_config(None)` produces an empty registry. Positional
annotations still work. To enable Rust function extraction, adapt this
manifest to a locally installed grammar and pass its path to
`teammates serve --treesitter-config` alongside the normal owner options.

```json
{
  "schema_version": 1,
  "languages": [
    {
      "name": "rust",
      "parser": "parsers/rust.so",
      "extensions": ["rs"],
      "query": "(function_item name: (identifier) @name body: (block) @body) @definition.function"
    }
  ],
  "documents": {"src/generated.inc": "rust"}
}
```

[registry.rs](src/registry.rs) resolves relative parser and query paths
against the manifest directory. Use either `query` or `query_path`.
The default export is `tree_sitter_<name>`. Override `symbol` when needed.
Native libraries execute in the owner process. Load only trusted builds.

Language selection checks an explicit document binding, a configured path,
an exact filename and finally an extension, in that order. Resolve ties
with a manifest path mapping. In standalone mode, `semantic.bind` calls
`bind_document`. The shared owner treats the language as a hint and
returns `hint_accepted` alongside the effective profile.

Invalid manifest structure fails startup. A missing grammar can leave
one language unavailable. Inspect `SemanticIndex::status` or `semantic.status` before
debugging an empty result.

The [ACP v2 syntax methods](../../docs/acp-provider.md#pinned-evidence)
use the same snapshot cache. Start with `treesitter.status` for a pinned
document. Compare the parser fingerprint on every subsequent page.
`treesitter.references` requires `@reference.*` captures. An inferred target
identifies a same-file declaration with a matching name.

## Choosing a result type

| API | Result | Typical use |
| --- | --- | --- |
| `extract` | Owned `ParsedDocument` | Inspect occurrences, parse quality, references and coverage. |
| `snapshot` | `BufferSnapshot<'a>` | Query syntax and byte coordinates against a borrowed Zed snapshot. |
| `selector` | Optional serializable `SemanticSelector` | Save the original quote, enclosing occurrence and parser fingerprint. |
| `resolve` | JSON projection | Present current candidates, confidence and native evidence to a caller. |

Supply `snapshot` with the SHA-256 digest of the **exact buffer bytes**.
The fast path trusts that digest. The wrapper borrows the text and holds
shared syntax. References returned by `selection` borrow the snapshot.
An owned selector can persist beyond that borrow. The raw text and internal
symbol index are skipped during `ParsedDocument` serialization, so rebuild
a live snapshot before performing new coordinate queries.

## Parsing and lookup

[cache.rs](src/cache.rs) keeps a per-grammar cache bounded by 16 documents,
4 MiB of source and 50,000 total occurrences and references. An exact hit
can reuse syntax across checkouts. Retagging recomputes version-specific
occurrence IDs. Changed text at the same ID and path can reuse an edited
copy of the previous tree via [coordinates](../coordinates/README.md).

[index.rs](src/index.rs) stores spans in a SumTree with byte bounds.
`selection` prunes disjoint spans, finds enclosing declarations and
collects reference candidates. Check `truncated` when results reach the
48-region or 24-reference limits. `declaration_at` expands a name to its
smallest enclosing declaration. `symbols` returns `None` for incomplete
coverage. Add `@reference.*` captures for call-site queries. A same-name
candidate may need [LSP resolution](../service/src/lsp_query.rs).

## Interpreting an attachment

[semantic.rs](src/semantic.rs) derives a logical symbol ID from the
introduction operation. It chooses the smallest enclosing occurrence
and requires complete parse quality. A `historical` request creates no
selector. `fragment` follows the quote, while `symbol` can select a
declaration, signature or body.

For example, consider a function copied to a second file and then removed
from the first. While native anchors and compatible syntax identify the
original, the projection can remain `confirmed`. After removal a unique
structural match may be `inferred`. Multiple matches can be `ambiguous`.
Changed parser fingerprints, incomplete evidence or a query that filters
out the function can leave the result `pending`. Absence alone cannot prove
deletion. Keep the native resolution available and explicitly rebind an
inferred target before a direct edit.

## Verification

Run from the repository root with a C compiler available.

```sh
cargo test --locked -p semantic
cargo test --locked -p semantic incremental_and_cold_evidence_agree_across_edits_and_history
cargo build --locked
python3 tests/treesitter.py
```

The [process suite](../../tests/treesitter.py) uses
[locally cached parser sources](../../tests/parser_fixtures.py). Unit tests
also cover duplicate moves, query predicates and incomplete syntax.
