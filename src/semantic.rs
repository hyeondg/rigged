//! Tree-sitter evidence for durable annotations. Parser node IDs and content
//! hashes are deliberately never used as logical symbol identities.
//!
//! Every parse is tied to immutable text and a workspace frontier. Full parsing
//! is intentional in this first adapter: an old tree without its exact splice
//! history is not a valid incremental parse input.

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tree_sitter::{Node, Parser};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ByteRange {
    pub start: usize,
    pub end: usize,
}

impl ByteRange {
    fn contains(&self, other: &Self) -> bool {
        self.start <= other.start && other.end <= self.end
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Occurrence {
    pub occurrence_id: String,
    pub document_id: String,
    pub path: String,
    pub version: String,
    pub language: String,
    pub kind: String,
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
pub struct ParsedDocument {
    pub document_id: String,
    pub path: String,
    pub version: String,
    pub language: Option<String>,
    pub parser_fingerprint: Option<String>,
    pub content_hash: String,
    pub has_error: bool,
    pub missing_nodes: usize,
    pub occurrences: Vec<Occurrence>,
    #[serde(skip)]
    pub text: String,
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

pub fn extract(document_id: &str, path: &str, version: &str, text: &str) -> Result<ParsedDocument> {
    let extension = std::path::Path::new(path)
        .extension()
        .and_then(|s| s.to_str());
    let grammar = match extension {
        Some("rs") => Some((
            "rust",
            tree_sitter_rust::LANGUAGE.into(),
            "tree-sitter-rust@0.24.2",
            tree_sitter_rust::NODE_TYPES,
        )),
        Some("py" | "pyi") => Some((
            "python",
            tree_sitter_python::LANGUAGE.into(),
            "tree-sitter-python@0.25.0",
            tree_sitter_python::NODE_TYPES,
        )),
        Some("js" | "jsx" | "mjs" | "cjs") => Some((
            "javascript",
            tree_sitter_javascript::LANGUAGE.into(),
            "tree-sitter-javascript@0.25.0",
            tree_sitter_javascript::NODE_TYPES,
        )),
        _ => None,
    };
    let mut result = ParsedDocument {
        document_id: document_id.into(),
        path: path.into(),
        version: version.into(),
        language: None,
        parser_fingerprint: None,
        content_hash: hash(text.as_bytes()),
        has_error: false,
        missing_nodes: 0,
        occurrences: Vec::new(),
        text: text.into(),
    };
    let Some((language, grammar, artifact, node_types)) = grammar else {
        return Ok(result);
    };
    let mut parser = Parser::new();
    parser.set_language(&grammar)?;
    let tree = parser
        .parse(text, None)
        .ok_or_else(|| anyhow::anyhow!("parse_cancelled: parser returned no tree"))?;
    result.language = Some(language.into());
    result.parser_fingerprint = Some(hash(
        format!("tree-sitter@0.27.2;rigged-symbols-v1;{artifact};{node_types}").as_bytes(),
    ));
    result.has_error = tree.root_node().has_error();
    walk(tree.root_node(), None, language, &mut result);
    Ok(result)
}

fn walk(node: Node<'_>, parent: Option<String>, language: &str, output: &mut ParsedDocument) {
    if node.is_missing() {
        output.missing_nodes += 1;
    }
    let mut child_parent = parent.clone();
    if is_symbol(language, node.kind()) {
        let name_node = node.child_by_field_name("name");
        let name = name_node
            .and_then(|n| output.text.get(n.byte_range()))
            .unwrap_or("<anonymous>")
            .to_owned();
        let body = node.child_by_field_name("body");
        let range = ByteRange {
            start: node.start_byte(),
            end: node.end_byte(),
        };
        let name_range = name_node.map(|n| ByteRange {
            start: n.start_byte(),
            end: n.end_byte(),
        });
        let signature_end = body.map(|n| n.start_byte()).unwrap_or(node.end_byte());
        let mut signature = output.text[node.start_byte()..signature_end].to_owned();
        // Exclude only the declaration's own name, preserving operators,
        // literals, parameter names/types, and all other source evidence.
        if let Some(name_range) = &name_range
            && name_range.end <= signature_end
        {
            signature.replace_range(
                name_range.start - range.start..name_range.end - range.start,
                "$SELF",
            );
        }
        let occurrence_id = hash(
            format!(
                "{}\0{}\0{}\0{}\0{}",
                output.document_id,
                output.version,
                node.kind(),
                range.start,
                range.end
            )
            .as_bytes(),
        );
        output.occurrences.push(Occurrence {
            occurrence_id,
            document_id: output.document_id.clone(),
            path: output.path.clone(),
            version: output.version.clone(),
            language: language.into(),
            kind: node.kind().into(),
            name: name.clone(),
            parent_name: parent,
            range,
            name_range,
            body_range: body.map(|n| ByteRange {
                start: n.start_byte(),
                end: n.end_byte(),
            }),
            signature_hash: hash(signature.as_bytes()),
            body_hash: body.map(|n| token_hash(n, &output.text)),
            tokens_hash: token_hash(node, &output.text),
            parse_quality: if node.has_error() {
                "provisional"
            } else {
                "complete"
            }
            .into(),
        });
        child_parent = Some(match child_parent {
            Some(p) => format!("{p}::{name}"),
            None => name,
        });
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk(child, child_parent.clone(), language, output);
    }
}

fn is_symbol(language: &str, kind: &str) -> bool {
    match language {
        "rust" => matches!(
            kind,
            "function_item"
                | "struct_item"
                | "enum_item"
                | "trait_item"
                | "mod_item"
                | "type_item"
                | "const_item"
                | "static_item"
        ),
        "python" => matches!(kind, "function_definition" | "class_definition"),
        "javascript" => matches!(
            kind,
            "function_declaration"
                | "generator_function_declaration"
                | "method_definition"
                | "class_declaration"
        ),
        _ => false,
    }
}

fn token_hash(node: Node<'_>, text: &str) -> String {
    fn leaves(node: Node<'_>, text: &str, hasher: &mut Sha256) {
        if node.kind().contains("comment") {
            return;
        }
        if node.child_count() == 0 {
            let token = &text[node.byte_range()];
            hasher.update(node.kind().as_bytes());
            hasher.update([0]);
            hasher.update(token.len().to_le_bytes());
            hasher.update(token.as_bytes());
        } else {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                leaves(child, text, hasher);
            }
        }
    }
    let mut hasher = Sha256::new();
    leaves(node, text, &mut hasher);
    format!("{:x}", hasher.finalize())
}

pub fn selector(
    parsed: &ParsedDocument,
    operation_id: &str,
    start: usize,
    end: usize,
    intent: &str,
    part: &str,
) -> Result<Option<SemanticSelector>> {
    ensure!(
        start <= end
            && end <= parsed.text.len()
            && parsed.text.is_char_boundary(start)
            && parsed.text.is_char_boundary(end),
        "invalid_range: semantic range is not on UTF-8 boundaries"
    );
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
    let requested = ByteRange { start, end };
    let Some(owner) = parsed
        .occurrences
        .iter()
        .filter(|o| o.range.contains(&requested))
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
        quote: parsed.text[start..end].into(),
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
        "parsed_documents": documents.iter().filter(|d| d.language.is_some()).count(),
        "provisional_documents": documents.iter().filter(|d| d.has_error).count(),
        "workspace_scan": false,
    });
    let result =
        |status: &str, method: &str, confidence: &str, targets: Vec<Value>, evidence: &str| {
            json!({
                "status": status, "method": method, "confidence": confidence,
                "symbol_id": selector.symbol_id, "targets": targets,
                "evidence_status": evidence, "coverage": coverage,
                "semantic_equivalence_proven": false,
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
    if let (Some(doc), Some(target)) = (original_doc, anchored)
        && !matches!(
            anchors["status"].as_str(),
            Some("deleted" | "ambiguous" | "unavailable_history")
        )
        && target["document_id"].as_str() == Some(doc.document_id.as_str())
        && let (Some(start), Some(end)) = (target["start"].as_u64(), target["end"].as_u64())
        && start < end
    {
        let range = ByteRange {
            start: start as usize,
            end: end as usize,
        };
        let owners = doc
            .occurrences
            .iter()
            .filter(|o| o.kind == selector.owner.kind && o.range.contains(&range))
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
                doc.text.get(range.start..range.end) == Some(selector.quote.as_str());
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
                doc.text.get(range.start..range.end) == Some(selector.quote.as_str());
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
        for doc in documents.iter().filter(|d| {
            d.language.as_deref() == Some(selector.owner.language.as_str()) && !d.has_error
        }) {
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
                    .filter(|o| o.range.contains(&range))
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
    if documents
        .iter()
        .any(|d| d.has_error || d.language.is_none())
    {
        result(
            "pending",
            "incomplete_index",
            "unavailable",
            vec![],
            "unavailable",
        )
    } else {
        result(
            "deleted",
            "no_candidate_in_registered_documents",
            "unavailable",
            vec![],
            "changed",
        )
    }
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
    json!({ "document_id": doc.document_id, "path": doc.path, "version": doc.version,
        "start": range.start, "end": range.end, "quote": doc.text.get(range.start..range.end).unwrap_or(""),
        "occurrence_id": owner.occurrence_id, "owner_name": owner.name })
}

fn quote_ranges(text: &str, scope: &ByteRange, quote: &str) -> Vec<ByteRange> {
    if quote.is_empty() {
        return vec![];
    }
    text.get(scope.start..scope.end)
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
    fn parse(id: &str, path: &str, text: &str) -> ParsedDocument {
        extract(id, path, "view-1", text).unwrap()
    }
    fn selected(text: &str, quote: &str, intent: &str) -> SemanticSelector {
        let doc = parse("old", "src/old.rs", text);
        let start = text.find(quote).unwrap();
        selector(
            &doc,
            "op-1",
            start,
            start + quote.len(),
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
    fn python_and_javascript_extract_named_symbols_with_byte_coordinates() {
        let py = parse("py", "x.py", "def greet():\n    return '한글'\n");
        let js = parse("js", "x.js", "function greet() { return '한글'; }");
        for doc in [py, js] {
            assert_eq!(doc.occurrences[0].name, "greet");
            assert!(doc.text.is_char_boundary(doc.occurrences[0].range.end));
        }
    }
}
