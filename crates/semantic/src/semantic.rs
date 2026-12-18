//! Tree-sitter evidence for durable annotations. Parser node IDs and content
//! hashes are deliberately never used as logical symbol identities.
//!
//! Trees are reusable across frontiers only with the same trusted grammar.
//! Occurrence identities always describe the requested workspace frontiers.

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
mod cache;
mod index;
mod registry;
pub use index::{SelectedReference, Selection, Symbol, SymbolKind};
pub use registry::SemanticIndex;

pub use coordinates::ByteRange;
use coordinates::encloses;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Occurrence {
    pub occurrence_id: String,
    pub document_id: String,
    pub path: String,
    pub frontiers: String,
    pub language: String,
    pub kind: String,
    #[serde(default)]
    pub syntax_kind: String,
    pub name: String,
    pub parent_name: Option<String>,
    pub range: ByteRange,
    pub name_range: Option<ByteRange>,
    pub body_range: Option<ByteRange>,
    pub signature_hash: String,
    pub body_hash: Option<String>,
    pub tokens_hash: String,
    pub parse_quality: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reference {
    pub kind: String,
    pub range: ByteRange,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedDocument {
    pub document_id: String,
    pub path: String,
    pub frontiers: String,
    pub language: Option<String>,
    pub parser_fingerprint: Option<String>,
    pub content_hash: String,
    pub has_error: bool,
    pub missing_nodes: usize,
    pub occurrences: Vec<Occurrence>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<Reference>,
    #[serde(skip)]
    symbols: std::sync::Arc<index::SymbolIndex>,
    #[serde(default)]
    pub index_status: String,
    #[serde(default)]
    pub diagnostic: Option<String>,
    #[serde(default)]
    pub extraction_mode: Option<String>,
    #[serde(default)]
    pub coverage: Value,
    #[serde(skip)]
    pub text: String,
}

/// Language queries and text coordinates for one immutable buffer.
pub struct BufferSnapshot<'a> {
    text: &'a text::BufferSnapshot,
    syntax: std::sync::Arc<ParsedDocument>,
}

impl std::ops::Deref for BufferSnapshot<'_> {
    type Target = text::BufferSnapshot;

    fn deref(&self) -> &Self::Target {
        self.text
    }
}

impl BufferSnapshot<'_> {
    /// Parsed evidence at the requested checkout.
    pub fn syntax(&self) -> &ParsedDocument {
        &self.syntax
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticSelector {
    pub schema_version: u32,
    /// Minted from the introduction operation's identity, not source content.
    pub symbol_id: String,
    pub intent: String,
    pub part: String,
    pub owner: Occurrence,
    pub original_range: ByteRange,
    pub quote: String,
    pub syntax_kind: Option<String>,
    pub parser_fingerprint: String,
}

pub fn selector(
    parsed: &ParsedDocument,
    operation_id: &str,
    requested: ByteRange,
    intent: &str,
    part: &str,
) -> Result<Option<SemanticSelector>> {
    let quote = coordinates::slice(&parsed.text, &requested).ok_or_else(|| {
        anyhow::anyhow!("invalid_range: semantic range is not on UTF-8 boundaries")
    })?;
    ensure!(
        matches!(intent, "fragment" | "symbol" | "historical"),
        "invalid_params: attachment intent must be fragment, symbol, or historical"
    );
    ensure!(
        matches!(part, "declaration" | "body" | "signature"),
        "invalid_params: symbol part must be declaration, body, or signature"
    );
    if intent == "historical" {
        return Ok(None);
    }

    let Some(owner) = parsed
        .occurrences
        .iter()
        .filter(|o| encloses(&o.range, &requested))
        .min_by_key(|o| o.range.end - o.range.start)
    else {
        return Ok(None);
    };
    if owner.parse_quality != "complete" {
        return Ok(None);
    }
    Ok(Some(SemanticSelector {
        schema_version: 1,
        symbol_id: format!("symbol:{}", hash(operation_id.as_bytes())),
        intent: intent.into(),
        part: part.into(),
        owner: owner.clone(),
        original_range: requested,
        quote: quote.into(),
        syntax_kind: None,
        parser_fingerprint: parsed.parser_fingerprint.clone().unwrap_or_default(),
    }))
}

/// Compute a projection, never mutate an attachment claim. Structural matches
/// are evidence for a user-visible candidate, not authority for agent writes.
pub fn resolve(
    selector: &SemanticSelector,
    documents: &[ParsedDocument],
    anchors: &Value,
) -> Value {
    let coverage = json!({
        "scope": "registered_documents", "documents": documents.len(),
        "parsed_documents": documents.iter().filter(|d| matches!(d.index_status.as_str(),"ready"|"parse_error") && d.parser_fingerprint.is_some()).count(),
        "provisional_documents": documents.iter().filter(|d| d.has_error).count(),
        "incomplete_documents":documents.iter().filter(|d|d.coverage["complete"].as_bool()!=Some(true)).count(),
        "fingerprint_mismatches":documents.iter().filter(|d|d.language.as_deref()==Some(selector.owner.language.as_str()) && !compatible(selector,d)).count(),
        "workspace_scan": false,
    });
    let result =
        |status: &str, method: &str, confidence: &str, targets: Vec<Value>, evidence: &str| {
            json!({
                "status": status, "method": method, "confidence": confidence,
                "symbol_id": selector.symbol_id, "targets": targets,
                "evidence_status": evidence, "coverage": coverage,
                "semantic_equivalence_proven": false,
                "native_resolution":anchors,
            })
        };
    let original_doc = documents
        .iter()
        .find(|d| d.document_id == selector.owner.document_id);
    // Explicit native anchors take priority, provided they still intersect the
    // original owner. An empty collapsed cursor is not evidence of survival.
    let anchored = anchors
        .get("targets")
        .and_then(Value::as_array)
        .and_then(|v| if v.len() == 1 { v.first() } else { None });
    if let Some(doc) = original_doc
        && !compatible(selector, doc)
    {
        let targets = if matches!(
            anchors["status"].as_str(),
            Some("present_unchanged" | "present_modified" | "partially_deleted")
        ) {
            anchored.cloned().into_iter().collect()
        } else {
            vec![]
        };
        return result(
            "pending",
            if doc.parser_fingerprint.is_some() {
                "parser_fingerprint_mismatch"
            } else {
                "index_unavailable"
            },
            "unavailable",
            targets,
            "unavailable",
        );
    }
    if let (Some(doc), Some(target)) = (original_doc, anchored)
        && compatible(selector, doc)
        && !matches!(
            anchors["status"].as_str(),
            Some("deleted" | "ambiguous" | "unavailable_history")
        )
        && target["document_id"].as_str() == Some(doc.document_id.as_str())
        && let Ok(range) = coordinates::selection(target)
        && !range.is_empty()
        && coordinates::slice(&doc.text, &range).is_some()
    {
        let owners = doc
            .occurrences
            .iter()
            .filter(|o| o.kind == selector.owner.kind && encloses(&o.range, &range))
            .collect::<Vec<_>>();
        if let Some(owner) = owners
            .into_iter()
            .min_by_key(|o| o.range.end - o.range.start)
        {
            if owner.parse_quality != "complete" {
                return result(
                    "pending",
                    "parse_error",
                    "unavailable",
                    vec![target.clone()],
                    "unavailable",
                );
            }
            // A replacement at the same boundary may create an unrelated
            // declaration. Exact quote or a surviving named owner is required.
            let quote_unchanged =
                coordinates::slice(&doc.text, &range) == Some(selector.quote.as_str());
            if quote_unchanged
                || owner.name == selector.owner.name
                || (owner.body_hash.is_some() && owner.body_hash == selector.owner.body_hash)
            {
                let selected = if selector.intent == "symbol" {
                    target_for(owner, &part_range(owner, &selector.part), doc)
                } else {
                    target_for(owner, &range, doc)
                };
                return result(
                    "present",
                    "crdt_and_syntax",
                    "confirmed",
                    vec![selected],
                    if quote_unchanged {
                        "unchanged"
                    } else {
                        "changed"
                    },
                );
            }
        }
    }
    // Copies retain the original owner when it still exists. Do not give the
    // copied declaration the same identity merely because its body hashes match.
    let in_original = original_doc
        .into_iter()
        .filter(|d| compatible(selector, d))
        .flat_map(|d| d.occurrences.iter().map(move |o| (d, o)))
        .filter(|(_, o)| {
            o.kind == selector.owner.kind
                && o.name == selector.owner.name
                && o.parent_name == selector.owner.parent_name
        })
        .collect::<Vec<_>>();
    let candidates: Vec<_> = if in_original.len() == 1 {
        in_original
    } else {
        documents
            .iter()
            .filter(|d| compatible(selector, d))
            .flat_map(|d| d.occurrences.iter().map(move |o| (d, o)))
            .filter(|(_, o)| {
                o.language == selector.owner.language
                    && o.kind == selector.owner.kind
                    && (o.tokens_hash == selector.owner.tokens_hash
                        || (selector.owner.body_hash.is_some()
                            && o.body_hash == selector.owner.body_hash
                            && o.signature_hash == selector.owner.signature_hash))
            })
            .collect()
    };
    if candidates.len() > 1 {
        let targets = candidates
            .into_iter()
            .map(|(d, o)| target_for(o, &part_range(o, &selector.part), d))
            .collect();
        return result(
            "ambiguous",
            "structural_match",
            "ambiguous",
            targets,
            "unavailable",
        );
    }
    if let Some((doc, owner)) = candidates.first() {
        if owner.parse_quality != "complete" {
            return result(
                "pending",
                "parse_error",
                "unavailable",
                vec![],
                "unavailable",
            );
        }
        if selector.intent == "symbol" {
            let range = part_range(owner, &selector.part);
            let original_evidence_unchanged =
                coordinates::slice(&doc.text, &range) == Some(selector.quote.as_str());
            return result(
                "present",
                "structural_match",
                "inferred",
                vec![target_for(owner, &range, doc)],
                if original_evidence_unchanged {
                    "unchanged"
                } else {
                    "changed"
                },
            );
        }
        let matches = quote_ranges(&doc.text, &owner.range, &selector.quote);
        if matches.len() == 1 {
            return result(
                "present",
                "owner_then_fragment",
                "inferred",
                vec![target_for(owner, &matches[0], doc)],
                "unchanged",
            );
        }
        if matches.len() > 1 {
            return result(
                "ambiguous",
                "fragment_match",
                "ambiguous",
                matches.iter().map(|r| target_for(owner, r, doc)).collect(),
                "unavailable",
            );
        }
        // The owner may survive an extraction while the original expression
        // moves into a new helper. Resolve the fragment independently below.
    }
    if selector.intent == "fragment" && !selector.quote.is_empty() {
        let mut matches = Vec::new();
        for doc in documents
            .iter()
            .filter(|d| compatible(selector, d) && !d.has_error)
        {
            for range in quote_ranges(
                &doc.text,
                &ByteRange {
                    start: 0,
                    end: doc.text.len(),
                },
                &selector.quote,
            ) {
                if let Some(owner) = doc
                    .occurrences
                    .iter()
                    .filter(|o| encloses(&o.range, &range))
                    .min_by_key(|o| o.range.end - o.range.start)
                {
                    matches.push(target_for(owner, &range, doc));
                }
            }
        }
        if !matches.is_empty() {
            return result(
                if matches.len() == 1 {
                    "present"
                } else {
                    "ambiguous"
                },
                "fragment_relocation",
                if matches.len() == 1 {
                    "inferred"
                } else {
                    "ambiguous"
                },
                matches,
                "unchanged",
            );
        }
    }
    if documents.iter().any(|d| {
        d.has_error || !compatible(selector, d) || d.coverage["complete"].as_bool() != Some(true)
    }) {
        result(
            "pending",
            "incomplete_index",
            "unavailable",
            vec![],
            "unavailable",
        )
    } else {
        // A configured query can intentionally omit declarations (including
        // names filtered by a predicate). Absence is not proof of deletion.
        // Native text deletion evidence is still returned independently.
        result(
            "pending",
            "no_candidate_in_registered_documents",
            "unavailable",
            vec![],
            "unavailable",
        )
    }
}

fn compatible(selector: &SemanticSelector, document: &ParsedDocument) -> bool {
    !selector.parser_fingerprint.is_empty()
        && document.language.as_deref() == Some(selector.owner.language.as_str())
        && document.parser_fingerprint.as_deref() == Some(selector.parser_fingerprint.as_str())
}

fn part_range(owner: &Occurrence, part: &str) -> ByteRange {
    match part {
        "body" => owner
            .body_range
            .clone()
            .unwrap_or_else(|| owner.range.clone()),
        "signature" => ByteRange {
            start: owner.range.start,
            end: owner
                .body_range
                .as_ref()
                .map(|r| r.start)
                .unwrap_or(owner.range.end),
        },
        _ => owner.range.clone(),
    }
}

fn target_for(owner: &Occurrence, range: &ByteRange, doc: &ParsedDocument) -> Value {
    json!({ "document_id": doc.document_id, "path": doc.path, "frontiers": doc.frontiers,
        "start": range.start, "end": range.end, "quote": coordinates::slice(&doc.text, range).unwrap_or(""),
        "occurrence_id": owner.occurrence_id, "owner_name": owner.name })
}

fn quote_ranges(text: &str, scope: &ByteRange, quote: &str) -> Vec<ByteRange> {
    if quote.is_empty() {
        return vec![];
    }
    coordinates::slice(text, scope)
        .unwrap_or("")
        .match_indices(quote)
        .map(|(offset, _)| ByteRange {
            start: scope.start + offset,
            end: scope.start + offset + quote.len(),
        })
        .collect()
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    const QUERY: &str =
        "(function_item name: (identifier) @name body: (block) @body) @definition.function";
    #[test]
    fn incremental_and_cold_evidence_agree_across_edits_and_history() -> Result<()> {
        let index = SemanticIndex::fixture("rust", tree_sitter_rust::LANGUAGE.into(), Some(QUERY))?;
        let source = "fn café() { work(); }\nfn keep() {}";
        let initial = index.indexed("d", "file.rs", "v0", source)?;
        let reused = index.indexed("d", "file.rs", "metadata", source)?;
        assert!(std::sync::Arc::ptr_eq(&initial, &reused));
        for (frontiers, text) in [
            ("metadata", source),
            ("v1", "// 🙂\nfn café() { work(); }\nfn keep() {}"),
            ("v2", "// 🙂\nfn cafê() {\n other();\n}\nfn renamed() {}"),
            ("broken", "fn unfinished( {"),
            ("empty", ""),
            ("v0", source),
        ] {
            let warm = index.extract("d", "file.rs", frontiers, text)?;
            let cold =
                SemanticIndex::fixture("rust", tree_sitter_rust::LANGUAGE.into(), Some(QUERY))?
                    .extract("d", "file.rs", frontiers, text)?;
            assert_eq!(
                serde_json::to_value(&warm)?,
                serde_json::to_value(&cold)?,
                "{frontiers}"
            );
            assert!(
                warm.occurrences
                    .iter()
                    .all(|symbol| symbol.frontiers == frontiers)
            );
        }
        assert_eq!(initial.frontiers, "v0");
        assert_eq!(initial.text, source);
        assert_eq!(
            index.extract("d", "file.txt", "v0", source)?.index_status,
            "unconfigured"
        );
        Ok(())
    }

    fn parse(id: &str, path: &str, text: &str) -> ParsedDocument {
        SemanticIndex::fixture(
            "test_language",
            tree_sitter_rust::LANGUAGE.into(),
            Some(QUERY),
        )
        .unwrap()
        .extract(id, path, "view-1", text)
        .unwrap()
    }
    fn selected(text: &str, quote: &str, intent: &str) -> SemanticSelector {
        let doc = parse("old", "src/old.rs", text);
        let start = text.find(quote).unwrap();
        selector(
            &doc,
            "op-1",
            start..start + quote.len(),
            intent,
            "declaration",
        )
        .unwrap()
        .unwrap()
    }
    #[test]
    fn cross_file_move_and_rename_are_inferred_not_proven() {
        let old = "fn compute(x: i32) -> i32 { x + 1 }";
        let s = selected(old, old, "symbol");
        let docs = [
            parse("old", "src/old.rs", ""),
            parse("new", "src/new.rs", "fn calculate(x: i32) -> i32 { x + 1 }"),
        ];
        let r = resolve(&s, &docs, &json!({"targets":[]}));
        assert_eq!(r["status"], "present");
        assert_eq!(r["confidence"], "inferred");
        assert_eq!(r["targets"][0]["path"], "src/new.rs");
        assert_eq!(r["semantic_equivalence_proven"], false);
        let changed_comment = [
            parse("old", "src/old.rs", ""),
            parse(
                "new",
                "src/new.rs",
                "fn compute(x: i32) -> i32 { /* explanation */ x + 1 }",
            ),
        ];
        assert_eq!(
            changed_comment[1].occurrences[0].tokens_hash,
            s.owner.tokens_hash
        );
        let r = resolve(&s, &changed_comment, &json!({"targets":[]}));
        assert_eq!(r["confidence"], "inferred");
        assert_eq!(
            r["evidence_status"], "changed",
            "equal token fingerprints do not imply an unchanged original quote"
        );
    }
    #[test]
    fn duplicate_move_candidates_are_ambiguous_and_copy_keeps_original() {
        let text = "fn compute() { work(); }";
        let s = selected(text, text, "symbol");
        let mut docs = vec![parse("a", "a.rs", text), parse("b", "b.rs", text)];
        assert_eq!(resolve(&s, &docs, &json!({}))["status"], "ambiguous");
        docs.push(parse("old", "src/old.rs", text));
        let r = resolve(&s, &docs, &json!({}));
        assert_eq!(r["targets"][0]["document_id"], "old");
    }
    #[test]
    fn expression_follows_extraction_without_expanding_to_whole_function() {
        let s = selected(
            "fn compute() { let n = x + 1; use_it(n); }",
            "x + 1",
            "fragment",
        );
        let docs = [
            parse("old", "old.rs", "fn compute() { use_it(helper()); }"),
            parse("new", "new.rs", "fn helper() -> i32 { x + 1 }"),
        ];
        let r = resolve(&s, &docs, &json!({}));
        assert_eq!(r["targets"][0]["quote"], "x + 1");
        assert_eq!(r["targets"][0]["document_id"], "new");
    }
    #[test]
    fn literal_or_operator_changes_are_not_equal_fingerprints() {
        let a = parse("a", "a.rs", "fn f() -> i32 { 1 + 2 }");
        let b = parse("a", "a.rs", "fn f() -> i32 { 1 - 2 }");
        assert_ne!(a.occurrences[0].body_hash, b.occurrences[0].body_hash);
        assert_ne!(a.occurrences[0].tokens_hash, b.occurrences[0].tokens_hash);
    }
    #[test]
    fn malformed_and_unsupported_sources_keep_resolution_pending() {
        let s = selected("fn f() { x(); }", "x()", "fragment");
        assert_eq!(
            resolve(&s, &[parse("old", "old.rs", "fn f( {")], &json!({}))["status"],
            "pending"
        );
        assert_eq!(
            resolve(&s, &[parse("old", "old.ts", "function f() {}")], &json!({}))["status"],
            "pending"
        );
    }
    #[test]
    fn configured_query_controls_symbol_kind_and_applies_text_predicates() {
        let query = "((function_item name: (identifier) @name body: (block) @body) @definition.public_api (#eq? @name \"exposed\"))";
        let index =
            SemanticIndex::fixture("custom", tree_sitter_rust::LANGUAGE.into(), Some(query))
                .unwrap();
        let doc = index
            .extract(
                "d",
                "file.rs",
                "view",
                "fn hidden(){} fn exposed(){let s=\"한글\";}",
            )
            .unwrap();
        assert_eq!(doc.index_status, "ready");
        assert_eq!(doc.occurrences.len(), 1);
        assert_eq!(doc.occurrences[0].name, "exposed");
        assert_eq!(doc.occurrences[0].kind, "public_api");
        assert_eq!(doc.occurrences[0].syntax_kind, "function_item");
        assert!(doc.text.is_char_boundary(doc.occurrences[0].range.end));
    }

    #[test]
    fn default_registry_has_no_built_in_language_or_extension_mapping() {
        let doc = SemanticIndex::default()
            .extract("d", "file.rs", "v", "fn f(){}")
            .unwrap();
        assert_eq!(doc.index_status, "unconfigured");
        assert!(doc.language.is_none());
        assert!(doc.occurrences.is_empty());
    }

    #[test]
    fn generic_fields_are_incomplete_and_cannot_establish_deletion() {
        let index =
            SemanticIndex::fixture("custom", tree_sitter_rust::LANGUAGE.into(), None).unwrap();
        let before = index
            .extract("d", "file.rs", "v1", "fn f(){invoke();}")
            .unwrap();
        assert_eq!(before.extraction_mode.as_deref(), Some("generic_fields"));
        assert_eq!(before.occurrences.len(), 1);
        assert_eq!(before.occurrences[0].name, "f");
        assert_eq!(before.coverage["complete"], false);
        let selected = selector(
            &before,
            "intro",
            0..before.text.len(),
            "symbol",
            "declaration",
        )
        .unwrap()
        .unwrap();
        let after = index.extract("d", "file.rs", "v2", "").unwrap();
        assert_eq!(
            resolve(&selected, &[after], &json!({}))["status"],
            "pending"
        );
    }

    #[test]
    fn changed_query_fingerprint_blocks_structural_comparison_but_keeps_native_evidence() {
        let text = "fn f(){work();}";
        let selected = selected(text, text, "symbol");
        let changed = SemanticIndex::fixture(
            "test_language",
            tree_sitter_rust::LANGUAGE.into(),
            Some(&format!("{QUERY}\n; adapter configuration changed")),
        )
        .unwrap();
        let doc = changed.extract("old", "src/old.rs", "v2", text).unwrap();
        let native = json!({"status":"present_unchanged","targets":[{"document_id":"old","start":0,"end":text.len(),"quote":text}]});
        let resolution = resolve(&selected, &[doc], &native);
        assert_eq!(resolution["status"], "pending");
        assert_eq!(resolution["method"], "parser_fingerprint_mismatch");
        assert_eq!(resolution["native_resolution"], native);
        assert_eq!(resolution["targets"][0]["quote"], text);
    }

    #[test]
    fn unsupported_query_directives_are_rejected_instead_of_ignored() {
        for directive in [
            "(#set! role \"declaration\")",
            "(#is? local)",
            "(#offset! @name 0 0 0 1)",
        ] {
            let source = format!("({QUERY} {directive})");
            let error =
                SemanticIndex::fixture("custom", tree_sitter_rust::LANGUAGE.into(), Some(&source))
                    .err()
                    .unwrap();
            assert!(
                error
                    .to_string()
                    .contains("Unsupported query predicate/directive")
            );
        }
    }

    #[test]
    fn missing_parser_is_a_local_diagnostic_while_malformed_config_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("semantic.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({"schema_version":1,"languages":[{
            "name":"missing","parser":"does-not-exist.so","extensions":["mine"]}]}))
            .unwrap(),
        )
        .unwrap();
        let mut index = SemanticIndex::from_config(Some(&path)).unwrap();
        assert_eq!(
            index
                .extract("one", "a.mine", "v", "")
                .unwrap()
                .index_status,
            "parser_unavailable"
        );
        assert_eq!(
            index
                .extract("two", "b.other", "v", "")
                .unwrap()
                .index_status,
            "unconfigured"
        );
        index.bind_document("two", Some("missing")).unwrap();
        assert_eq!(
            index
                .extract("two", "b.other", "v", "")
                .unwrap()
                .index_status,
            "parser_unavailable"
        );
        index.bind_document("two", None).unwrap();
        assert_eq!(
            index
                .extract("two", "b.other", "v", "")
                .unwrap()
                .index_status,
            "unconfigured"
        );
        std::fs::write(&path, "{\"schema_version\":99,\"languages\":[]}").unwrap();
        assert!(
            SemanticIndex::from_config(Some(&path))
                .err()
                .unwrap()
                .to_string()
                .starts_with("semantic_config:")
        );
    }

    #[test]
    fn older_persisted_selectors_without_added_occurrence_fields_still_decode() {
        let selected = selected("fn f(){}", "fn f(){}", "symbol");
        let mut encoded = serde_json::to_value(selected).unwrap();
        encoded["owner"]
            .as_object_mut()
            .unwrap()
            .remove("syntax_kind");
        let decoded: SemanticSelector = serde_json::from_value(encoded).unwrap();
        assert!(decoded.owner.syntax_kind.is_empty());
    }

    #[test]
    fn query_filtered_absence_does_not_claim_a_live_target_was_deleted() {
        let query = "((function_item name: (identifier) @name body: (block) @body) @definition.function (#eq? @name \"exposed\"))";
        let index =
            SemanticIndex::fixture("custom", tree_sitter_rust::LANGUAGE.into(), Some(query))
                .unwrap();
        let old = index
            .extract("d", "file.rs", "old", "fn exposed(){}")
            .unwrap();
        let selected = selector(&old, "intro", 0..old.text.len(), "symbol", "declaration")
            .unwrap()
            .unwrap();
        let current = index
            .extract("d", "file.rs", "new", "fn hidden(){}")
            .unwrap();
        assert!(current.occurrences.is_empty());
        let native = json!({"status":"partially_deleted","targets":[{"document_id":"d","start":0,"end":13,"quote":"fn hidden(){}"}]});
        let result = resolve(&selected, &[current], &native);
        assert_eq!(result["status"], "pending");
        assert_eq!(result["native_resolution"], native);
    }
}
