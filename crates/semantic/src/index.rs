use std::borrow::Cow;
use std::collections::BTreeMap;

use serde::Serialize;
use sum_tree::{Bias, ContextLessSummary, Dimension, Item, SumTree};

use super::{BufferSnapshot, ByteRange, Occurrence, ParsedDocument};

const MAX_REGIONS: usize = 48;
const MAX_REFERENCES: usize = 24;

/// A syntax capture describes a potential reference without claiming LSP resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymbolKind {
    Definition,
    Reference,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Symbol {
    pub range: ByteRange,
    pub kind: SymbolKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Span {
    symbol: Symbol,
    index: usize,
}

#[derive(Debug, Clone)]
struct Bounds {
    count: usize,
    range: ByteRange,
}

impl ContextLessSummary for Bounds {
    fn zero() -> Self {
        Self {
            count: 0,
            range: ByteRange {
                start: usize::MAX,
                end: 0,
            },
        }
    }

    fn add_summary(&mut self, other: &Self) {
        self.count += other.count;
        self.range.start = self.range.start.min(other.range.start);
        self.range.end = self.range.end.max(other.range.end);
    }
}

impl Item for Span {
    type Summary = Bounds;

    fn summary(&self, (): ()) -> Bounds {
        Bounds {
            count: 1,
            range: self.symbol.range.clone(),
        }
    }
}

#[derive(Default, Debug)]
pub(super) struct SymbolIndex {
    spans: SumTree<Span>,
    names: BTreeMap<String, Vec<usize>>,
}

#[derive(Default)]
pub struct Selection<'a> {
    pub regions: Vec<&'a Occurrence>,
    pub enclosing: Option<usize>,
    pub references: Vec<SelectedReference<'a>>,
    pub truncated: bool,
}

#[derive(Serialize)]
pub struct SelectedReference<'a> {
    pub kind: &'a str,
    pub name: &'a str,
    pub range: &'a ByteRange,
    pub targets: Vec<usize>,
    pub confidence: &'static str,
}

impl<'a> Selection<'a> {
    fn include(&mut self, symbol: &'a Occurrence) -> Option<usize> {
        if let Some(position) = self
            .regions
            .iter()
            .position(|item| item.range == symbol.range)
        {
            return Some(position);
        }
        if self.regions.len() >= MAX_REGIONS {
            self.truncated = true;
            return None;
        }
        let position = self.regions.len();
        self.regions.push(symbol);
        Some(position)
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Count(usize);

impl Dimension<'_, Bounds> for Count {
    fn zero(_: ()) -> Self {
        Self(0)
    }

    fn add_summary(&mut self, summary: &Bounds, _: ()) {
        self.0 += summary.count;
    }
}

impl SymbolIndex {
    // Configured predicates can depend on siblings well outside changed_ranges.
    // Re-evaluate the query, then splice only the interval whose ranges or
    // occurrence slots actually changed. Names always come from the new parse.
    fn splice(&self, spans: Vec<Span>) -> SumTree<Span> {
        let old_len = self.spans.summary().count;
        let new_len = spans.len();
        let prefix = self
            .spans
            .iter()
            .zip(&spans)
            .take_while(|(a, b)| a == b)
            .count();
        if prefix == old_len && prefix == new_len {
            return self.spans.clone();
        }
        let overlap = old_len.min(new_len) - prefix;
        let suffix = self
            .spans
            .iter()
            .skip(old_len - overlap)
            .zip(spans.iter().skip(new_len - overlap))
            .fold(0, |count, (a, b)| if a == b { count + 1 } else { 0 });
        let mut cursor = self.spans.cursor::<Count>(());
        let mut result = cursor.slice(&Count(prefix), Bias::Right);
        result.extend(
            spans
                .into_iter()
                .skip(prefix)
                .take(new_len - prefix - suffix),
            (),
        );
        if suffix > 0 {
            cursor.seek(&Count(old_len - suffix), Bias::Right);
            result.append(cursor.suffix(), ());
        }
        result
    }

    pub fn build(doc: &ParsedDocument, previous: Option<&Self>) -> Self {
        let mut spans = Vec::new();
        let mut names = BTreeMap::<String, Vec<usize>>::new();
        for (index, symbol) in doc.occurrences.iter().enumerate() {
            if symbol.parse_quality != "complete" || symbol.range.start >= symbol.range.end {
                continue;
            }
            spans.push(Span {
                symbol: Symbol {
                    range: symbol.range.clone(),
                    kind: SymbolKind::Definition,
                },
                index,
            });
            names.entry(symbol.name.clone()).or_default().push(index);
        }
        for (index, reference) in doc.references.iter().enumerate() {
            spans.push(Span {
                symbol: Symbol {
                    range: reference.range.clone(),
                    kind: SymbolKind::Reference,
                },
                index,
            });
        }
        spans.sort_by_key(|span| (span.symbol.range.start, span.symbol.range.end));
        let spans = match previous {
            Some(index) => index.splice(spans),
            None => SumTree::from_iter(spans, ()),
        };
        Self { spans, names }
    }
}

impl BufferSnapshot<'_> {
    /// Complete definitions precede references so a name lookup can retain the
    /// first match in a file even when a call precedes its declaration.
    /// Returns `None` when the parse is incomplete.
    pub fn symbols(&self) -> Option<impl Iterator<Item = (Cow<'_, str>, Symbol)>> {
        let syntax = self.syntax();
        if syntax.coverage["complete"] != true {
            return None;
        }
        let definitions = syntax
            .occurrences
            .iter()
            .filter_map(|item| {
                let range = item.name_range.as_ref()?;
                (item.parse_quality == "complete").then_some((item, range))
            })
            .flat_map(|(item, range)| {
                let name = Cow::Borrowed(item.name.as_str());
                let qualified = item
                    .parent_name
                    .as_ref()
                    .map(|parent| Cow::Owned(format!("{parent}::{}", item.name)));
                std::iter::once(name).chain(qualified).map(move |name| {
                    (
                        name,
                        Symbol {
                            kind: SymbolKind::Definition,
                            range: range.clone(),
                        },
                    )
                })
            });
        let references = syntax.references.iter().filter_map(|reference| {
            let name = coordinates::slice(&syntax.text, &reference.range)?;
            Some((
                Cow::Borrowed(name),
                Symbol {
                    kind: SymbolKind::Reference,
                    range: reference.range.clone(),
                },
            ))
        });
        Some(definitions.chain(references))
    }

    /// Expands a name range to its smallest enclosing declaration.
    pub fn declaration_at(&self, range: &ByteRange) -> Option<ByteRange> {
        self.selection(range)
            .regions
            .into_iter()
            .filter(|symbol| {
                symbol
                    .name_range
                    .as_ref()
                    .is_some_and(|name| super::encloses(name, range) && range.start < name.end)
            })
            .min_by_key(|symbol| symbol.range.end - symbol.range.start)
            .map(|symbol| symbol.range.clone())
    }

    /// Queries syntax spans in the byte coordinates of this snapshot.
    pub fn selection(&self, range: &ByteRange) -> Selection<'_> {
        let syntax = self.syntax();
        let start = range.start;
        let end = coordinates::search_end(range);
        let intersects = |item: &ByteRange| item.start < end && item.end > start;
        let mut output = Selection::default();
        let mut enclosing: Option<&Occurrence> = None;
        let mut references = Vec::new();
        for span in syntax.symbols.spans.filter::<_, ()>((), |bounds| {
            bounds.range.start < end && bounds.range.end > start
        }) {
            if !intersects(&span.symbol.range) {
                continue;
            }
            let index = span.index;
            match span.symbol.kind {
                SymbolKind::Definition => {
                    let Some(symbol) = syntax.occurrences.get(index) else {
                        continue;
                    };
                    if super::encloses(&symbol.range, range)
                        && enclosing.is_none_or(|other| {
                            symbol.range.end - symbol.range.start
                                < other.range.end - other.range.start
                        })
                    {
                        enclosing = Some(symbol);
                    }
                    if symbol.name_range.as_ref().is_some_and(intersects) {
                        output.include(symbol);
                    }
                }
                SymbolKind::Reference => {
                    if references.len() < MAX_REFERENCES {
                        references.push(index);
                    } else {
                        output.truncated = true;
                    }
                }
            }
        }
        if let Some(symbol) = enclosing {
            output.enclosing = output.include(symbol);
        }
        for index in references {
            let Some(reference) = syntax.references.get(index) else {
                continue;
            };
            let Some(name) = coordinates::slice(&syntax.text, &reference.range) else {
                continue;
            };
            let mut targets = Vec::new();
            // An incomplete parse can hide another declaration with the same name.
            let candidates = syntax
                .symbols
                .names
                .get(name)
                .filter(|_| syntax.coverage["complete"] == true);
            if let Some(matches) = candidates {
                for symbol in matches
                    .iter()
                    .filter_map(|index| syntax.occurrences.get(*index))
                {
                    let Some(position) = output.include(symbol) else {
                        break;
                    };
                    if !targets.contains(&position) {
                        targets.push(position);
                    }
                }
            }
            let confidence = match candidates.map_or(0, Vec::len) {
                0 => "unresolved",
                1 => "inferred",
                _ => "ambiguous",
            };
            output.references.push(SelectedReference {
                kind: &reference.kind,
                name,
                range: &reference.range,
                targets,
                confidence,
            });
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, Result};

    use super::*;
    use crate::SemanticIndex;
    use text::{Buffer, BufferId, ReplicaId};

    #[test]
    fn incremental_span_splices_match_a_fresh_tree() {
        let spans = (0..128)
            .map(|start| Span {
                symbol: Symbol {
                    range: start..start + 2,
                    kind: SymbolKind::Reference,
                },
                index: start,
            })
            .collect::<Vec<_>>();
        let index = SymbolIndex {
            spans: SumTree::from_iter(spans.clone(), ()),
            ..Default::default()
        };
        for range in [0..0, 0..128, 1..4, 42..42, 70..112, 127..128, 128..128] {
            let start = range.start;
            for length in [0, 1, 30] {
                let mut next = spans.clone();
                next.splice(
                    range.clone(),
                    (0..length).map(|i| Span {
                        symbol: Symbol {
                            range: start..start + 1,
                            kind: SymbolKind::Definition,
                        },
                        index: i,
                    }),
                );
                let updated = index.splice(next.clone());
                assert_eq!(updated.summary().count, next.len());
                assert!(
                    updated.iter().eq(next.iter()),
                    "splice {range:?} inserting {length}"
                );
            }
        }
    }

    #[test]
    fn direct_reference_captures_are_deduplicated_and_follow_incremental_edits() -> Result<()> {
        let query = "(function_item name: (identifier) @name) @definition.function
            (call_expression function: (identifier) @reference.call)
            (call_expression function: (identifier) @name) @reference.call";
        let index = SemanticIndex::fixture("rust", tree_sitter_rust::LANGUAGE.into(), Some(query))?;
        for source in [
            "fn a(){} fn b() { a(); }",
            "// α\nfn x(){} fn b() { a(); }",
            "fn b() { a(); } fn a(){}",
        ] {
            let buffer = Buffer::new(ReplicaId::LOCAL, BufferId::new(1)?, source).into_snapshot();
            let parsed = index.snapshot(
                "id",
                "test.rs",
                "v",
                &buffer,
                &crate::hash(source.as_bytes()),
            )?;
            assert_eq!(parsed.syntax().references.len(), 1);
            let start = source.find("a();").context("missing reference")?;
            let hit = parsed.selection(&ByteRange {
                start,
                end: start + 1,
            });
            let reference = hit.references.first().context("missing match")?;
            assert_eq!(reference.name, "a");
            assert_eq!(
                reference.targets.len(),
                usize::from(source.contains("fn a()"))
            );
            assert!(
                parsed
                    .selection(&ByteRange {
                        start: start + 1,
                        end: start + 1
                    })
                    .references
                    .is_empty()
            );
        }
        Ok(())
    }

    #[test]
    fn cached_symbols_and_lsp_positions_share_the_pinned_text() -> Result<()> {
        use coordinates::lsp::Encoding;
        use serde_json::json;

        let query = "(function_item name: (identifier) @name) @definition.function
            (call_expression function: (identifier) @reference.call)";
        let index = SemanticIndex::fixture("rust", tree_sitter_rust::LANGUAGE.into(), Some(query))?;
        let source = "/*🙂*/ fn f(){ café(); } fn café(){}";
        let buffer = Buffer::new(ReplicaId::LOCAL, BufferId::new(1)?, source).into_snapshot();
        let hash = crate::hash(source.as_bytes());
        let first = index.snapshot("id", "test.rs", "v1", &buffer, &hash)?;
        let next = index.snapshot("id", "test.rs", "v2", &buffer, &hash)?;
        let repeated = index.snapshot("id", "test.rs", "v2", &buffer, &hash)?;
        assert!(std::ptr::eq(next.syntax(), repeated.syntax()));
        let symbols = next
            .symbols()
            .context("incomplete syntax")?
            .filter(|(name, _)| name == "café")
            .map(|(_, symbol)| symbol)
            .collect::<Vec<_>>();
        let [definition, reference] = symbols.as_slice() else {
            anyhow::bail!("expected definition and reference")
        };
        assert_eq!(definition.kind, SymbolKind::Definition);
        assert_eq!(reference.kind, SymbolKind::Reference);
        assert!(reference.range.start < definition.range.start);
        let wire = json!({"start": {"line":0,"character":15}, "end":{"line":0,"character":19}});
        assert_eq!(
            Encoding::Utf16.range_from_lsp(&next, &wire),
            Some(reference.range.clone())
        );
        let declaration = next
            .declaration_at(&definition.range)
            .context("declaration")?;
        assert_eq!(
            coordinates::text_in(next.as_rope(), declaration)?,
            "fn café(){}"
        );
        let before = first.syntax().occurrences.first().context("old syntax")?;
        let after = next.syntax().occurrences.first().context("new syntax")?;
        assert_eq!(before.frontiers, "v1");
        assert_eq!(after.frontiers, "v2");
        assert_ne!(before.occurrence_id, after.occurrence_id);
        Ok(())
    }

    #[test]
    fn malformed_syntax_and_missing_reference_queries_never_imply_resolution() -> Result<()> {
        let query = "(function_item name: (identifier) @name) @definition.function";
        let declarations =
            SemanticIndex::fixture("rust", tree_sitter_rust::LANGUAGE.into(), Some(query))?;
        let calls = SemanticIndex::fixture(
            "rust",
            tree_sitter_rust::LANGUAGE.into(),
            Some(&format!(
                "{query}\n(call_expression function: (identifier) @reference.call)"
            )),
        )?;
        let source = "fn a() {} fn caller() { a(); } fn broken( {";
        let start = source.find("a();").context("missing call")?;
        let range = ByteRange {
            start,
            end: start + 1,
        };
        let buffer = Buffer::new(ReplicaId::LOCAL, BufferId::new(1)?, source).into_snapshot();
        let parsed = calls.snapshot(
            "id",
            "test.rs",
            "v",
            &buffer,
            &crate::hash(source.as_bytes()),
        )?;
        assert_eq!(parsed.syntax().index_status, "parse_error");
        assert_eq!(
            parsed
                .selection(&range)
                .references
                .first()
                .context("missing reference")?
                .confidence,
            "unresolved"
        );
        assert!(parsed.symbols().is_none());
        let parsed = declarations.snapshot(
            "id",
            "test.rs",
            "v",
            &buffer,
            &crate::hash(source.as_bytes()),
        )?;
        assert_eq!(parsed.syntax().coverage["references_configured"], false);
        assert!(parsed.selection(&range).references.is_empty());
        Ok(())
    }
}
