use std::collections::BTreeMap;

use serde::Serialize;
use sum_tree::{Bias, ContextLessSummary, Dimension, Item, SumTree};

use super::{ByteRange, Occurrence, ParsedDocument};

const MAX_REGIONS: usize = 48;
const MAX_REFERENCES: usize = 24;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Symbol {
    Definition(usize),
    Reference(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Span {
    range: ByteRange,
    symbol: Symbol,
}

#[derive(Debug, Clone)]
struct Bounds {
    count: usize,
    start: usize,
    end: usize,
}

impl ContextLessSummary for Bounds {
    fn zero() -> Self {
        Self {
            count: 0,
            start: usize::MAX,
            end: 0,
        }
    }

    fn add_summary(&mut self, other: &Self) {
        self.count += other.count;
        self.start = self.start.min(other.start);
        self.end = self.end.max(other.end);
    }
}

impl Item for Span {
    type Summary = Bounds;

    fn summary(&self, (): ()) -> Bounds {
        Bounds {
            count: 1,
            start: self.range.start,
            end: self.range.end,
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
                range: symbol.range.clone(),
                symbol: Symbol::Definition(index),
            });
            names.entry(symbol.name.clone()).or_default().push(index);
        }
        for (index, reference) in doc.references.iter().enumerate() {
            spans.push(Span {
                range: reference.range.clone(),
                symbol: Symbol::Reference(index),
            });
        }
        spans.sort_by_key(|span| (span.range.start, span.range.end));
        let spans = match previous {
            Some(index) => index.splice(spans),
            None => SumTree::from_iter(spans, ()),
        };
        Self { spans, names }
    }
}

impl ParsedDocument {
    pub fn declaration_at(&self, range: &ByteRange) -> Option<ByteRange> {
        self.selection(range)
            .regions
            .into_iter()
            .filter(|symbol| {
                symbol
                    .name_range
                    .as_ref()
                    .is_some_and(|name| name.contains(range) && range.start < name.end)
            })
            .min_by_key(|symbol| symbol.range.end - symbol.range.start)
            .map(|symbol| symbol.range.clone())
    }

    pub fn selection(&self, range: &ByteRange) -> Selection<'_> {
        let start = range.start;
        let end = range.end.max(start.saturating_add(1));
        let intersects = |item: &ByteRange| item.start < end && item.end > start;
        let mut output = Selection::default();
        let mut enclosing: Option<&Occurrence> = None;
        let mut references = Vec::new();
        for span in self
            .symbols
            .spans
            .filter::<_, ()>((), |bounds| bounds.start < end && bounds.end > start)
        {
            if !intersects(&span.range) {
                continue;
            }
            match span.symbol {
                Symbol::Definition(index) => {
                    let Some(symbol) = self.occurrences.get(index) else {
                        continue;
                    };
                    if symbol.range.contains(range)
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
                Symbol::Reference(index) => {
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
            let Some(reference) = self.references.get(index) else {
                continue;
            };
            let Some(name) = self.text.get(reference.range.start..reference.range.end) else {
                continue;
            };
            let mut targets = Vec::new();
            // An incomplete parse can hide another declaration with the same name.
            let candidates = self
                .symbols
                .names
                .get(name)
                .filter(|_| self.coverage["complete"] == true);
            if let Some(matches) = candidates {
                for symbol in matches
                    .iter()
                    .filter_map(|index| self.occurrences.get(*index))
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

    #[test]
    fn incremental_span_splices_match_a_fresh_tree() {
        let spans = (0..128)
            .map(|start| Span {
                range: ByteRange {
                    start,
                    end: start + 2,
                },
                symbol: Symbol::Reference(start),
            })
            .collect::<Vec<_>>();
        let index = SymbolIndex {
            spans: SumTree::from_iter(spans.clone(), ()),
            ..Default::default()
        };
        for (start, end) in [
            (0, 0),
            (0, 128),
            (1, 4),
            (42, 42),
            (70, 112),
            (127, 128),
            (128, 128),
        ] {
            for length in [0, 1, 30] {
                let mut next = spans.clone();
                next.splice(
                    start..end,
                    (0..length).map(|i| Span {
                        range: ByteRange {
                            start,
                            end: start + 1,
                        },
                        symbol: Symbol::Definition(i),
                    }),
                );
                let updated = index.splice(next.clone());
                assert_eq!(updated.summary().count, next.len());
                assert!(
                    updated.iter().eq(next.iter()),
                    "splice {start}..{end} inserting {length}"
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
            let parsed = index.extract("id", "test.rs", "v", source)?;
            assert_eq!(parsed.references.len(), 1);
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
        let parsed = calls.extract("id", "test.rs", "v", source)?;
        assert_eq!(parsed.index_status, "parse_error");
        assert_eq!(
            parsed
                .selection(&range)
                .references
                .first()
                .context("missing reference")?
                .confidence,
            "unresolved"
        );
        let parsed = declarations.extract("id", "test.rs", "v", source)?;
        assert_eq!(parsed.coverage["references_configured"], false);
        assert!(parsed.selection(&range).references.is_empty());
        Ok(())
    }
}
