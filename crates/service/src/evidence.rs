//! Pinned workspace evidence shared by both local owners.
use coordinates::ByteRange;
use protocol::{DocumentId, Frontiers, Identifier};
use workspace::DocumentView;

use super::*;

pub fn prepare(
    workspace: &mut Workspace,
    semantics: &SemanticIndex,
    languages: &lsp::Manager,
    request: &Request,
) -> Result<Preparation> {
    let method = request.method;
    let input = &request.params;
    if matches!(
        method,
        Method::MemoryForFile | Method::MemoryForThread | Method::MemoryRelated
    ) {
        return workspace.memory(method, input, semantics).map(ready);
    }
    if matches!(method, Method::ContextPage | Method::ContextRead) {
        return workspace.request(method, input.clone()).map(ready);
    }
    let thread = if input.get("thread_id").is_some() {
        workspace.thread(string(input, "thread_id")?)?
    } else {
        workspace.primary()
    };
    let child = thread.parent().is_some();
    let mut fields = input
        .as_object()
        .context("invalid_params: expected object")?
        .clone();
    fields.remove("thread_id");
    fields.remove("workspace_id");
    let mut page = if method == Method::ContextSelection {
        let selection = Value::Object(fields);
        let direct = selection["max_depth"] == 0;
        let page = thread.selection_context(selection, semantics)?;
        if direct || !page["root"].is_object() {
            return Ok(ready(page));
        }
        page
    } else {
        ensure!(
            fields.values().all(|value| !value.is_null()),
            "invalid_params: omit unused language fields"
        );
        let query: LanguageQuery = serde_json::from_value(Value::Object(fields))
            .context("invalid_params: malformed language query")?;
        let document = thread.document_at(&Identifier {
            uuid: query.document_id,
            version: protocol::Version::new(thread.id(), query.frontiers.clone()),
        })?;
        ensure!(
            !document.retired,
            "retired: select a retained checkout before retirement"
        );
        let range = query.range(method, &document)?;
        if method.is_treesitter() {
            let mut result = syntax(method, &query, &document, range, semantics)?;
            result["thread_id"] = json!(thread.id());
            return Ok(ready(result));
        }
        ensure!(method.is_lsp(), "unknown_method: expected language request");
        json!({"frontiers":protocol::encode_frontiers(&document.version.frontiers), "thread_id":thread.id(),
            "root":{"document_id":document.id, "document_hash":document.content_hash, "path":document.path,
                    "start":range.start, "end":range.end}})
    };
    if child {
        page["coverage"]["lsp"] = "child_thread".into();
    } else if let Some(job) = languages.prepare(workspace, method, &mut page) {
        return Ok(Preparation::Waiting(Box::new(job), page));
    }
    Ok(ready(page))
}

fn ready(value: Value) -> Preparation {
    Preparation::Ready(Some(value))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LanguageQuery {
    document_id: DocumentId,
    #[serde(with = "protocol::frontiers")]
    frontiers: Frontiers,
    position: Option<usize>,
    start: Option<usize>,
    end: Option<usize>,
    offset: Option<usize>,
    limit: Option<usize>,
    parser_fingerprint: Option<String>,
}

impl LanguageQuery {
    fn range(&self, method: Method, document: &DocumentView) -> Result<ByteRange> {
        let paged = matches!(
            method,
            Method::TreesitterSymbols | Method::TreesitterReferences
        );
        ensure!(
            paged || (self.offset.is_none() && self.limit.is_none()),
            "invalid_params: unexpected pagination"
        );
        ensure!(
            method.is_treesitter() || self.parser_fingerprint.is_none(),
            "invalid_params: unexpected parser fingerprint"
        );
        let range = match (self.position, self.start, self.end) {
            (Some(position), None, None) => position..position,
            (None, Some(start), Some(end)) => start..end,
            (None, None, None)
                if paged
                    || matches!(
                        method,
                        Method::TreesitterStatus
                            | Method::LspStatus
                            | Method::LspSymbols
                            | Method::LspCodeLenses
                    ) =>
            {
                0..document.byte_length()
            }
            _ => bail!("invalid_params: expected position or start and end"),
        };
        coordinates::validate(document.rope(), &range)?;
        if method.is_lsp() {
            for offset in [range.start, range.end] {
                coordinates::lsp::Encoding::Utf8
                    .point_to_lsp(document.snapshot(), offset)
                    .context("invalid_params: invalid LSP boundary")?;
            }
        }
        Ok(range)
    }
}

fn syntax(
    method: Method,
    query: &LanguageQuery,
    document: &DocumentView,
    range: ByteRange,
    semantics: &SemanticIndex,
) -> Result<Value> {
    let snapshot = document.language_snapshot(
        semantics,
        &protocol::encode_frontiers(&document.version.frontiers),
    )?;
    let parsed = snapshot.syntax();
    if query.offset.unwrap_or(0) > 0 || query.parser_fingerprint.is_some() {
        ensure!(
            parsed.parser_fingerprint.is_some()
                && query.parser_fingerprint == parsed.parser_fingerprint,
            "resnapshot: pin the original parser fingerprint"
        );
    }
    let mut result = json!({
        "document_id":document.id, "frontiers":protocol::encode_frontiers(&document.version.frontiers), "path":document.path,
        "content_hash":document.content_hash,"range":range,"language":parsed.language,
        "parser_fingerprint":parsed.parser_fingerprint, "index_status":parsed.index_status,
        "coverage":parsed.coverage, "has_error":parsed.has_error, "missing_nodes":parsed.missing_nodes,
        "extraction_mode":parsed.extraction_mode,
    });
    match method {
        Method::TreesitterStatus => (),
        Method::TreesitterEnclosing => {
            let selection = snapshot.selection(&range);
            result["enclosing"] = serde_json::to_value(
                selection
                    .enclosing
                    .and_then(|index| selection.regions.get(index)),
            )?;
            result["truncated"] = json!(selection.truncated);
        }
        Method::TreesitterSymbols => {
            let symbols = parsed
                .occurrences
                .iter()
                .filter(|item| coordinates::overlaps(&range, &item.range));
            page(&mut result, "symbols", query, symbols, |item| {
                Ok(serde_json::to_value(item)?)
            })?;
        }
        Method::TreesitterReferences => {
            let references = parsed
                .references
                .iter()
                .filter(|item| coordinates::overlaps(&range, &item.range));
            page(&mut result, "references", query, references, |reference| {
                syntax_reference(&snapshot, reference)
            })?;
        }
        _ => bail!("unknown_method: expected Tree-sitter request"),
    }
    Ok(result)
}

fn syntax_reference(
    snapshot: &semantic::BufferSnapshot<'_>,
    reference: &semantic::Reference,
) -> Result<Value> {
    let range = &reference.range;
    let name =
        coordinates::slice(&snapshot.syntax().text, range).context("invalid reference span")?;
    let selection = snapshot.selection(range);
    let matched = selection
        .references
        .iter()
        .find(|item| item.range == range && item.kind == reference.kind);
    let mut candidates = Vec::new();
    if let Some(item) = matched {
        for index in &item.targets {
            let target = selection
                .regions
                .get(*index)
                .context("invalid syntax target")?;
            candidates.push(json!({
                "occurrence_id": target.occurrence_id,
                "range":target.range, "name_range":target.name_range
            }));
        }
    }
    Ok(json!({
        "kind":reference.kind, "name":name, "range":range,
        "confidence":matched.map_or("unresolved", |item| item.confidence),
        "candidates":candidates, "truncated":selection.truncated,
    }))
}

fn page<T>(
    result: &mut Value,
    field: &str,
    query: &LanguageQuery,
    items: impl Iterator<Item = T>,
    project: impl Fn(T) -> Result<Value>,
) -> Result<()> {
    let limit = query.limit.unwrap_or(24);
    ensure!(
        (1..=48).contains(&limit),
        "invalid_params: expected limit from 1 to 48"
    );
    let offset = query.offset.unwrap_or(0);
    let mut page = Vec::new();
    let mut remaining = 128 * 1024;
    let mut total = 0;
    for item in items {
        total += 1;
        if total <= offset {
            continue;
        }
        if page.len() == limit {
            break;
        }
        let value = project(item)?;
        let size = serde_json::to_vec(&value)?.len();
        if size > remaining {
            ensure!(
                !page.is_empty(),
                "result_too_large: syntax item exceeds page budget"
            );
            break;
        }
        remaining -= size;
        page.push(value);
    }
    ensure!(offset <= total, "invalid_params: offset outside results");
    let next = offset + page.len();
    result["next_offset"] = json!((next < total).then_some(next));
    result[field] = Value::Array(page);
    Ok(())
}
