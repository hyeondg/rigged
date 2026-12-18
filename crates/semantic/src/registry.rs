//! Native parsers are executable code. Only trusted startup configuration can
//! load them; document bindings select an already configured registry entry.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use coordinates::syntax::range as node_range;
use libloading::Library;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tree_sitter::{
    Language, Node, ParseOptions, Parser, Query, QueryCursor, QueryCursorOptions, StreamingIterator,
};

use super::cache::{Lookup, SyntaxCache};
use super::index::SymbolIndex;
use super::{BufferSnapshot, ByteRange, Occurrence, ParsedDocument, Reference, hash};

const ADAPTER: &str = "teammates-semantic-v2;tree-sitter-0.27.2";
const MAX_NODES: usize = 200_000;
const MAX_MATCHES: usize = 50_000;
const ANALYSIS_BUDGET: Duration = Duration::from_secs(2);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    schema_version: u32,
    languages: Vec<LanguageConfig>,
    #[serde(default)]
    documents: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LanguageConfig {
    name: String,
    parser: PathBuf,
    symbol: Option<String>,
    #[serde(default)]
    extensions: Vec<String>,
    #[serde(default)]
    filenames: Vec<String>,
    query: Option<String>,
    query_path: Option<PathBuf>,
}

struct LoadedGrammar {
    // Rust drops fields in declaration order. Query and Language must be
    // destroyed before unloading the code/data to which they contain pointers.
    cache: Mutex<SyntaxCache>,
    query: Option<Query>,
    language: Language,
    fingerprint: String,
    artifact_hash: String,
    query_hash: Option<String>,
    symbol: String,
    mode: &'static str,
    _library: Option<Library>,
}

struct Entry {
    config: LanguageConfig,
    parser_path: PathBuf,
    grammar: Option<LoadedGrammar>,
    status: &'static str,
    diagnostic: Option<String>,
}

#[derive(Default)]
pub struct SemanticIndex {
    entries: BTreeMap<String, Entry>,
    paths: BTreeMap<String, String>,
    bindings: BTreeMap<String, String>,
    config_path: Option<PathBuf>,
}

impl SemanticIndex {
    pub fn from_config(path: Option<&Path>) -> Result<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let path = fs::canonicalize(path)
            .context("semantic_config: cannot locate startup configuration")?;
        let config: Config = serde_json::from_slice(
            &fs::read(&path).context("semantic_config: cannot read startup configuration")?,
        )
        .context("semantic_config: malformed startup JSON or configuration fields")?;
        ensure!(
            config.schema_version == 1,
            "semantic_config: unsupported schema_version"
        );
        let mut names = BTreeSet::new();
        for language in &config.languages {
            validate_name(&language.name).context("semantic_config: invalid language name")?;
            ensure!(
                names.insert(language.name.clone()),
                "semantic_config: duplicate language name {}",
                language.name
            );
            ensure!(
                !language.parser.as_os_str().is_empty(),
                "semantic_config: parser path must not be empty"
            );
            ensure!(
                language.query.is_none() || language.query_path.is_none(),
                "semantic_config: select query or query_path, not both"
            );
            if let Some(symbol) = &language.symbol {
                ensure!(
                    !symbol.is_empty() && !symbol.contains('\0'),
                    "semantic_config: invalid exported symbol"
                );
            }
            for extension in &language.extensions {
                ensure!(
                    !extension.trim_start_matches('.').is_empty()
                        && !extension.contains(['/', '\\'])
                        && !extension.chars().any(char::is_control),
                    "semantic_config: invalid extension selector"
                );
            }
            for filename in &language.filenames {
                ensure!(
                    !filename.is_empty()
                        && !filename.contains(['/', '\\'])
                        && !filename.chars().any(char::is_control),
                    "semantic_config: invalid filename selector"
                );
            }
        }
        for (document, language) in &config.documents {
            ensure!(
                !document.is_empty()
                    && !document.contains('\\')
                    && !document
                        .split('/')
                        .any(|part| matches!(part, "" | "." | "..")),
                "semantic_config: document selectors must be clean relative paths"
            );
            validate_name(language).context("semantic_config: invalid document language")?;
        }
        let base = path
            .parent()
            .context("semantic_config: missing configuration directory")?;
        let mut entries = BTreeMap::new();
        for config in config.languages {
            let parser_path = resolve_path(base, &config.parser);
            let (grammar, status, diagnostic) = match load_grammar(&config, base, &parser_path) {
                Ok(grammar) => (Some(grammar), "ready", None),
                Err(error) => {
                    let status = match error.downcast_ref::<GrammarContext>() {
                        Some(GrammarContext::ReadParser(_)) => "parser_unavailable",
                        Some(GrammarContext::Query(_)) => "query_error",
                        None => "parser_error",
                    };
                    (None, status, Some(format!("{error:#}")))
                }
            };
            entries.insert(
                config.name.clone(),
                Entry {
                    config,
                    parser_path,
                    grammar,
                    status,
                    diagnostic,
                },
            );
        }
        Ok(Self {
            entries,
            paths: config.documents,
            bindings: BTreeMap::new(),
            config_path: Some(path),
        })
    }

    pub fn bind_document(&mut self, document_id: &str, language: Option<&str>) -> Result<()> {
        ensure!(
            !document_id.is_empty() && document_id.len() <= 256,
            "invalid_params: invalid document identity"
        );
        if let Some(language) = language {
            validate_name(language)?;
            self.bindings.insert(document_id.into(), language.into());
        } else {
            self.bindings.remove(document_id);
        }
        Ok(())
    }

    pub fn status(&self) -> Value {
        let loaded = self
            .entries
            .values()
            .filter(|entry| entry.grammar.is_some())
            .count();
        let languages: Vec<Value> = self
            .entries
            .iter()
            .map(|(name, entry)| {
                json!({"name":name,"status":entry.status,"diagnostic":entry.diagnostic,
                "parser":entry.parser_path,"parser_fingerprint":entry.grammar.as_ref().map(|g|&g.fingerprint),
                "artifact_hash":entry.grammar.as_ref().map(|g|&g.artifact_hash),
                "query_hash":entry.grammar.as_ref().and_then(|g|g.query_hash.as_ref()),
                "symbol":entry.grammar.as_ref().map(|g|&g.symbol),
                "abi_version":entry.grammar.as_ref().map(|g|g.language.abi_version()),
                "extraction_mode":entry.grammar.as_ref().map(|g|g.mode),
                "extensions":entry.config.extensions,"filenames":entry.config.filenames})
            })
            .collect();
        json!({"schema_version":1,"config_path":self.config_path,
            "status":if self.entries.is_empty(){"disabled"}else if loaded==self.entries.len(){"ready"}else if loaded==0{"unavailable"}else{"partial"},
            "configured_languages":self.entries.len(),"loaded_languages":loaded,
            "languages":languages,"document_bindings":self.bindings,
            "native_loading":"trusted_startup_config_only"})
    }

    pub fn extract(
        &self,
        document_id: &str,
        path: &str,
        frontiers: &str,
        text: &str,
    ) -> Result<ParsedDocument> {
        let mut parsed = self.indexed(document_id, path, frontiers, text)?;
        Self::retag(&mut parsed, frontiers);
        Ok(Arc::unwrap_or_clone(parsed))
    }

    // A syntax cache hit can come from another checkout with identical bytes.
    pub(super) fn retag(parsed: &mut Arc<ParsedDocument>, frontiers: &str) {
        if parsed.frontiers != frontiers {
            let output = Arc::make_mut(parsed);
            output.frontiers = frontiers.into();
            for symbol in &mut output.occurrences {
                symbol.frontiers = frontiers.into();
                symbol.occurrence_id = occurrence_id(
                    &output.document_id,
                    frontiers,
                    output.parser_fingerprint.as_deref().unwrap_or_default(),
                    &symbol.kind,
                    &symbol.range,
                );
            }
        }
    }

    /// Bind syntax to the given text snapshot. Supply the SHA-256 digest of
    /// these exact bytes so a cache hit can avoid scanning the rope.
    pub fn snapshot<'a>(
        &self,
        id: &str,
        path: &str,
        frontiers: &str,
        text: &'a text::BufferSnapshot,
        content_hash: &str,
    ) -> Result<BufferSnapshot<'a>> {
        if let Ok(Some(language)) = self.selected_language(id, path)
            && let Some(grammar) = self
                .entries
                .get(&language)
                .and_then(|entry| entry.grammar.as_ref())
            && let Some(parsed) = grammar
                .cache
                .lock()
                .map_err(|_| anyhow::anyhow!("semantic_cache: lock poisoned"))?
                .hit(id, path, content_hash, frontiers)
        {
            return Ok(BufferSnapshot {
                text,
                syntax: parsed,
            });
        }
        let mut syntax = self.indexed(id, path, frontiers, &text.text())?;
        Self::retag(&mut syntax, frontiers);
        Ok(BufferSnapshot { text, syntax })
    }

    pub(super) fn indexed(
        &self,
        document_id: &str,
        path: &str,
        frontiers: &str,
        text: &str,
    ) -> Result<Arc<ParsedDocument>> {
        let blank = || ParsedDocument {
            document_id: document_id.into(),
            path: path.into(),
            frontiers: frontiers.into(),
            language: None,
            parser_fingerprint: None,
            content_hash: hash(text.as_bytes()),
            has_error: false,
            missing_nodes: 0,
            occurrences: Vec::new(),
            references: Vec::new(),
            symbols: Arc::default(),
            index_status: "unconfigured".into(),
            diagnostic: None,
            extraction_mode: None,
            coverage: json!({"complete":false,"identity_grade":false,"reason":"no_configured_parser"}),
            text: text.into(),
        };
        let language = match self.selected_language(document_id, path) {
            Ok(Some(language)) => language,
            Ok(None) => return Ok(Arc::new(blank())),
            Err(error) => {
                return Ok(Arc::new(ParsedDocument {
                    diagnostic: Some(error.to_string()),
                    ..blank()
                }));
            }
        };
        let Some(entry) = self.entries.get(&language) else {
            return Ok(Arc::new(ParsedDocument {
                diagnostic: Some(format!(
                    "Language {language} has no trusted startup parser entry"
                )),
                language: Some(language),
                ..blank()
            }));
        };
        let Some(grammar) = &entry.grammar else {
            return Ok(Arc::new(ParsedDocument {
                language: Some(language),
                index_status: entry.status.into(),
                diagnostic: entry.diagnostic.clone(),
                ..blank()
            }));
        };
        let (previous, previous_symbols) = match grammar
            .cache
            .lock()
            .map_err(|_| anyhow::anyhow!("semantic_cache: lock poisoned"))?
            .lookup(document_id, path, text)
        {
            Lookup::Hit(parsed) => return Ok(parsed),
            Lookup::Edited(tree, symbols) => (Some(tree), Some(symbols)),
            Lookup::Miss => (None, None),
        };
        let mut output = ParsedDocument {
            language: Some(language),
            parser_fingerprint: Some(grammar.fingerprint.clone()),
            extraction_mode: Some(grammar.mode.into()),
            ..blank()
        };
        let mut parser = Parser::new();
        if let Err(error) = parser.set_language(&grammar.language) {
            output.index_status = "parser_error".into();
            output.diagnostic = Some(error.to_string());
            return Ok(Arc::new(output));
        }
        let started = Instant::now();
        let mut progress = |_: &tree_sitter::ParseState| {
            if started.elapsed() > ANALYSIS_BUDGET {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        };
        let tree = parser.parse_with_options(
            &mut |offset, _| coordinates::syntax::input(text, offset),
            previous.as_ref(),
            Some(ParseOptions::new().progress_callback(&mut progress)),
        );
        let Some(tree) = tree else {
            output.index_status = "parse_error".into();
            output.diagnostic = Some("Parser cancelled or exceeded its analysis budget".into());
            return Ok(Arc::new(output));
        };
        output.has_error = tree.root_node().has_error();
        let (nodes, traversal_complete) = bounded_nodes(tree.root_node());
        output.missing_nodes = nodes.iter().filter(|node| node.is_missing()).count();
        let (candidates, extraction_complete, diagnostic) = if let Some(query) = &grammar.query {
            query_candidates(query, tree.root_node(), text, &mut output.references)
        } else {
            (
                nodes
                    .iter()
                    .filter_map(|node| {
                        // The fields are grammar metadata, not a language/kind table.
                        // Requiring a body avoids interpreting ordinary named calls as declarations.
                        let name = node.child_by_field_name("name")?;
                        let body = node.child_by_field_name("body")?;
                        (node.is_named() && contains(*node, name) && contains(*node, body)).then(
                            || Candidate {
                                node: *node,
                                name,
                                body: Some(body),
                                kind: node.kind().into(),
                            },
                        )
                    })
                    .collect(),
                true,
                None,
            )
        };
        let mut candidates: Vec<_> = candidates;
        candidates.sort_by_key(|candidate| {
            let range = node_range(candidate.node);
            (
                range.start,
                std::cmp::Reverse(range.end),
                candidate.kind.clone(),
            )
        });
        candidates.dedup_by(|a, b| {
            node_range(a.node) == node_range(b.node)
                && a.kind == b.kind
                && node_range(a.name) == node_range(b.name)
        });
        let mut ancestors: Vec<(ByteRange, String)> = Vec::new();
        let mut hash_budget = MAX_NODES * 5;
        for candidate in candidates {
            let range = node_range(candidate.node);
            while ancestors
                .last()
                .is_some_and(|(parent, _)| !super::encloses(parent, &range) || parent == &range)
            {
                ancestors.pop();
            }
            let parent = ancestors.last().map(|(_, name)| name.clone());
            if let Some(occurrence) =
                occurrence(&output, &candidate, parent.clone(), &mut hash_budget)
            {
                let qualified = parent
                    .map(|parent| format!("{parent}::{}", occurrence.name))
                    .unwrap_or_else(|| occurrence.name.clone());
                ancestors.push((range, qualified));
                output.occurrences.push(occurrence);
            }
        }
        output.references.sort_by(|a, b| {
            (a.range.start, a.range.end, &a.kind).cmp(&(b.range.start, b.range.end, &b.kind))
        });
        output
            .references
            .dedup_by(|a, b| a.range == b.range && a.kind == b.kind);
        output.symbols = Arc::new(SymbolIndex::build(&output, previous_symbols.as_deref()));
        let limited = !traversal_complete || !extraction_complete || hash_budget == 0;
        output.index_status = if output.has_error || output.missing_nodes > 0 {
            "parse_error"
        } else {
            "ready"
        }
        .into();
        output.diagnostic = diagnostic.or_else(|| {
            limited.then(|| "Extraction exceeded a bounded traversal/query budget".into())
        });
        if output.has_error && output.diagnostic.is_none() {
            output.diagnostic = Some("Syntax tree contains error recovery nodes".into());
        }
        output.coverage = json!({"complete":grammar.query.is_some() && !limited && !output.has_error && output.missing_nodes==0,
            "identity_grade":grammar.query.is_some(),"mode":grammar.mode,
            "references_configured":grammar.query.as_ref().is_some_and(|query|query.capture_names().iter().any(|name|name.starts_with("reference.") && name.len()>10)),
            "scope":if grammar.query.is_some(){"configured_definition_captures"}else{"grammar_name_and_body_fields"},
            "exhaustive_language_coverage":false,
            "traversal_complete":traversal_complete,"query_complete":extraction_complete,
            "generic_fields_require":["name","body"],"workspace_scan":false});
        let output = Arc::new(output);
        if !limited {
            grammar
                .cache
                .lock()
                .map_err(|_| anyhow::anyhow!("semantic_cache: lock poisoned"))?
                .insert(Arc::clone(&output), tree);
        }
        Ok(output)
    }

    fn selected_language(&self, id: &str, path: &str) -> Result<Option<String>> {
        if let Some(language) = self.bindings.get(id).or_else(|| self.paths.get(path)) {
            return Ok(Some(language.clone()));
        }
        let filename = Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(path);
        let exact: Vec<_> = self
            .entries
            .values()
            .filter(|entry| entry.config.filenames.iter().any(|name| name == filename))
            .collect();
        let matches: Vec<_> = if exact.is_empty() {
            self.entries
                .values()
                .filter(|entry| {
                    entry.config.extensions.iter().any(|extension| {
                        filename.ends_with(&format!(".{}", extension.trim_start_matches('.')))
                    })
                })
                .collect()
        } else {
            exact
        };
        match matches.as_slice() {
            [] => Ok(None),
            [entry] => Ok(Some(entry.config.name.clone())),
            _ => bail!("Several configured languages match this path; bind a language explicitly"),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture(name: &str, language: Language, query: Option<&str>) -> Result<Self> {
        let grammar = finish_grammar(language, None, "test-artifact", "test-symbol", query)?;
        let config = LanguageConfig {
            name: name.into(),
            parser: PathBuf::new(),
            symbol: None,
            extensions: vec!["rs".into()],
            filenames: vec![],
            query: query.map(str::to_owned),
            query_path: None,
        };
        let entry = Entry {
            config,
            parser_path: PathBuf::new(),
            grammar: Some(grammar),
            status: "ready",
            diagnostic: None,
        };
        Ok(Self {
            entries: BTreeMap::from([(name.into(), entry)]),
            ..Default::default()
        })
    }
}

#[derive(Debug)]
enum GrammarContext {
    ReadParser(PathBuf),
    Query(String),
}

impl std::fmt::Display for GrammarContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReadParser(path) => write!(formatter, "Cannot read parser {}", path.display()),
            Self::Query(message) => formatter.write_str(message),
        }
    }
}

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 128
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
        "invalid_params: language name must contain ASCII letters, digits, hyphens or underscores"
    );
    Ok(())
}

fn resolve_path(base: &Path, path: &Path) -> PathBuf {
    let path = if path.is_absolute() {
        path.to_owned()
    } else {
        base.join(path)
    };
    fs::canonicalize(&path).unwrap_or(path)
}

fn load_grammar(config: &LanguageConfig, base: &Path, path: &Path) -> Result<LoadedGrammar> {
    let artifact = fs::read(path).with_context(|| GrammarContext::ReadParser(path.to_owned()))?;
    let symbol = config
        .symbol
        .clone()
        .unwrap_or_else(|| format!("tree_sitter_{}", config.name.replace('-', "_")));
    // SAFETY: this entry comes only from trusted local startup configuration.
    // Loading native code is intentionally never reachable through replication.
    let library = unsafe { Library::new(path) }.context("Cannot load native parser")?;
    let language = {
        let builder: libloading::Symbol<'_, unsafe extern "C" fn() -> *const ()> =
            unsafe { library.get(symbol.as_bytes()) }
                .with_context(|| format!("Missing grammar symbol {symbol}"))?;
        let pointer = unsafe { builder() };
        ensure!(
            !pointer.is_null(),
            "Grammar symbol {symbol} returned a null language"
        );
        // SAFETY: the configured export must be a Tree-sitter grammar function.
        // The owning Library remains live until after Query and Language drop.
        unsafe { Language::from_raw(pointer.cast()) }
    };
    let query = match (&config.query, &config.query_path) {
        (Some(source), _) => Some(source.clone()),
        (_, Some(path)) => Some(
            fs::read_to_string(resolve_path(base, path))
                .with_context(|| GrammarContext::Query("Cannot read extraction query".into()))?,
        ),
        _ => None,
    };
    finish_grammar(
        language,
        Some(library),
        &hash(&artifact),
        &symbol,
        query.as_deref(),
    )
}

fn finish_grammar(
    language: Language,
    library: Option<Library>,
    artifact_hash: &str,
    symbol: &str,
    source: Option<&str>,
) -> Result<LoadedGrammar> {
    // Establish the owning drop order immediately, including all early errors.
    // Independent function parameters would otherwise drop in reverse order.
    let mut grammar = LoadedGrammar {
        cache: Mutex::default(),
        query: None,
        language,
        fingerprint: String::new(),
        artifact_hash: artifact_hash.into(),
        query_hash: source.map(|source| hash(source.as_bytes())),
        symbol: symbol.into(),
        mode: if source.is_some() {
            "tags_query"
        } else {
            "generic_fields"
        },
        _library: library,
    };
    let abi = grammar.language.abi_version();
    ensure!(
        (tree_sitter::MIN_COMPATIBLE_LANGUAGE_VERSION..=tree_sitter::LANGUAGE_VERSION)
            .contains(&abi),
        "Parser ABI {abi} is unsupported; supported {}..={}",
        tree_sitter::MIN_COMPATIBLE_LANGUAGE_VERSION,
        tree_sitter::LANGUAGE_VERSION
    );
    Parser::new().set_language(&grammar.language)?;
    grammar.query = source
        .map(|source| compile_query(&grammar.language, source))
        .transpose()?;
    grammar.fingerprint = hash(
        serde_json::to_string(&json!({"adapter":ADAPTER,"artifact":artifact_hash,
        "symbol":symbol,"query":grammar.query_hash,"mode":grammar.mode}))?
        .as_bytes(),
    );
    Ok(grammar)
}

fn compile_query(language: &Language, source: &str) -> Result<Query> {
    for line in source.lines().map(str::trim) {
        if line.starts_with(';')
            && (line.trim_start_matches(';').trim().starts_with("inherits:")
                || line.trim_start_matches(';').trim() == "extends")
        {
            bail!(GrammarContext::Query(
                "Editor query inheritance must be resolved into the startup manifest before loading".into()
            ));
        }
    }
    let query = Query::new(language, source)
        .with_context(|| GrammarContext::Query("Invalid extraction query".into()))?;
    ensure!(
        query
            .capture_names()
            .iter()
            .any(|name| name.starts_with("definition.") && name.len() > 11)
            && query.capture_names().contains(&"name"),
        GrammarContext::Query(
            "Extraction query requires @definition.<kind> and @name captures".into()
        )
    );
    for pattern in 0..query.pattern_count() {
        ensure!(
            query.general_predicates(pattern).is_empty()
                && query.property_predicates(pattern).is_empty()
                && query.property_settings(pattern).is_empty(),
            GrammarContext::Query(format!(
                "Unsupported query predicate/directive in pattern {pattern}; only standard text predicates are supported"
            ))
        );
    }
    Ok(query)
}

struct Candidate<'tree> {
    node: Node<'tree>,
    name: Node<'tree>,
    body: Option<Node<'tree>>,
    kind: String,
}
fn contains(parent: Node<'_>, child: Node<'_>) -> bool {
    coordinates::encloses(&node_range(parent), &node_range(child))
}
fn bounded_nodes(root: Node<'_>) -> (Vec<Node<'_>>, bool) {
    let mut nodes = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if nodes.len() >= MAX_NODES {
            return (nodes, false);
        }
        nodes.push(node);
        for index in (0..node.child_count()).rev() {
            if let Some(child) = node.child(index) {
                stack.push(child);
            }
        }
    }
    (nodes, true)
}
fn query_candidates<'tree>(
    query: &Query,
    root: Node<'tree>,
    text: &str,
    references: &mut Vec<Reference>,
) -> (Vec<Candidate<'tree>>, bool, Option<String>) {
    let mut cursor = QueryCursor::new();
    cursor.set_match_limit(MAX_MATCHES as u32);
    let started = Instant::now();
    let mut cancelled = false;
    let mut progress = |_: &tree_sitter::QueryCursorState| {
        if started.elapsed() > ANALYSIS_BUDGET {
            cancelled = true;
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    let mut output = Vec::new();
    let mut incomplete = false;
    let mut skipped = 0usize;
    let mut count = 0usize;
    {
        let mut matches = cursor.matches_with_options(
            query,
            root,
            text.as_bytes(),
            QueryCursorOptions::new().progress_callback(&mut progress),
        );
        while let Some(found) = matches.next() {
            count += 1;
            if count > MAX_MATCHES {
                incomplete = true;
                break;
            }
            for capture in found.captures() {
                let Some(kind) =
                    query.capture_names()[capture.index as usize].strip_prefix("reference.")
                else {
                    continue;
                };
                if references.len() >= MAX_MATCHES {
                    incomplete = true;
                    break;
                }
                let mut names = found.captures().iter().filter(|other| {
                    query.capture_names()[other.index as usize] == "name"
                        && contains(capture.node, other.node)
                });
                let node = names.next().map_or(capture.node, |name| name.node);
                let range = node_range(node);
                if names.next().is_some()
                    || kind.is_empty()
                    || node.has_error()
                    || node.is_missing()
                    || range.is_empty()
                    || range.len() > 1024
                {
                    skipped += 1;
                    continue;
                }
                references.push(Reference {
                    kind: kind.into(),
                    range,
                });
            }
            for definition in found.captures().iter().filter(|capture| {
                query.capture_names()[capture.index as usize].starts_with("definition.")
            }) {
                let names: Vec<_> = found
                    .captures()
                    .iter()
                    .filter(|capture| {
                        query.capture_names()[capture.index as usize] == "name"
                            && contains(definition.node, capture.node)
                    })
                    .collect();
                let bodies: Vec<_> = found
                    .captures()
                    .iter()
                    .filter(|capture| {
                        query.capture_names()[capture.index as usize] == "body"
                            && contains(definition.node, capture.node)
                    })
                    .collect();
                if names.len() != 1 || bodies.len() > 1 {
                    skipped += 1;
                    continue;
                }
                output.push(Candidate {
                    node: definition.node,
                    name: names[0].node,
                    body: bodies
                        .first()
                        .map(|capture| capture.node)
                        .or_else(|| definition.node.child_by_field_name("body")),
                    kind: query.capture_names()[definition.index as usize]
                        .trim_start_matches("definition.")
                        .into(),
                });
            }
        }
    }
    let complete = !incomplete && !cancelled && !cursor.did_exceed_match_limit() && skipped == 0;
    let diagnostic = if skipped > 0 {
        Some(format!(
            "Skipped {skipped} invalid or ambiguous definition/reference captures"
        ))
    } else if !complete {
        Some("Query exceeded its match/time budget".into())
    } else {
        None
    };
    (output, complete, diagnostic)
}
fn occurrence_id(
    document_id: &str,
    frontiers: &str,
    fingerprint: &str,
    kind: &str,
    range: &ByteRange,
) -> String {
    hash(
        format!(
            "{}\0{}\0{}\0{}\0{}\0{}",
            document_id, frontiers, fingerprint, kind, range.start, range.end
        )
        .as_bytes(),
    )
}

fn occurrence(
    output: &ParsedDocument,
    candidate: &Candidate<'_>,
    parent: Option<String>,
    budget: &mut usize,
) -> Option<Occurrence> {
    let node = candidate.node;
    let range = node_range(node);
    let name_range = node_range(candidate.name);
    let name = coordinates::slice(&output.text, &name_range)?.to_owned();
    let signature_end = candidate
        .body
        .map(|body| node_range(body).start)
        .unwrap_or(range.end);
    let mut signature = coordinates::slice(&output.text, &(range.start..signature_end))?.to_owned();
    if name_range.start >= range.start && name_range.end <= signature_end {
        signature.replace_range(
            name_range.start - range.start..name_range.end - range.start,
            "$SELF",
        );
    }
    let tokens_hash = token_hash(node, &output.text, budget);
    let body_hash = candidate
        .body
        .and_then(|body| token_hash(body, &output.text, budget));
    let complete = !node.has_error()
        && tokens_hash.is_some()
        && (candidate.body.is_none() || body_hash.is_some());
    Some(Occurrence {
        occurrence_id: occurrence_id(
            &output.document_id,
            &output.frontiers,
            output.parser_fingerprint.as_deref().unwrap_or_default(),
            &candidate.kind,
            &range,
        ),
        document_id: output.document_id.clone(),
        path: output.path.clone(),
        frontiers: output.frontiers.clone(),
        language: output.language.clone().unwrap_or_default(),
        kind: candidate.kind.clone(),
        syntax_kind: node.kind().into(),
        name,
        parent_name: parent,
        range,
        name_range: Some(name_range),
        body_range: candidate.body.map(node_range),
        signature_hash: hash(signature.as_bytes()),
        body_hash,
        tokens_hash: tokens_hash.unwrap_or_default(),
        parse_quality: if complete { "complete" } else { "provisional" }.into(),
    })
}
fn token_hash(root: Node<'_>, text: &str, budget: &mut usize) -> Option<String> {
    let mut hasher = Sha256::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if *budget == 0 {
            return None;
        }
        *budget -= 1;
        if node.is_extra() {
            continue;
        }
        if node.child_count() == 0 {
            let token = coordinates::slice(text, &node_range(node))?;
            hasher.update(node.kind().as_bytes());
            hasher.update([0]);
            hasher.update((token.len() as u64).to_le_bytes());
            hasher.update(token.as_bytes());
        } else {
            for index in (0..node.child_count()).rev() {
                if let Some(child) = node.child(index) {
                    stack.push(child);
                }
            }
        }
    }
    Some(format!("{:x}", hasher.finalize()))
}
