use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use coordinates::{ByteRange, encloses as contains, overlaps};
use protocol::Method;
use semantic::SemanticIndex;
use serde_json::{Value, json};
use workspace::Workspace;

use super::transport::Server;
use super::{Config, Snapshot};

const MAX_LINKS: usize = 96;
const MAX_REGIONS: usize = 48;
const MAX_DOCUMENTS: usize = 8;
const MAX_POSITIONS: usize = 24;
const MAX_LENSES: usize = 16;
const PREVIEW_BYTES: usize = 128 * 1024;

struct Link {
    method: &'static str,
    position: usize,
    uri: String,
    range: ByteRange,
    selection: ByteRange,
    origin: Option<ByteRange>,
    version: i32,
}

struct Symbol {
    name: String,
    range: ByteRange,
    selection: ByteRange,
}

pub(super) struct Report {
    pub(super) unsupported: bool,
    provider: Value,
    links: Vec<Link>,
    symbols: BTreeMap<String, Vec<Symbol>>,
    hover: Vec<Value>,
    lenses: Vec<Value>,
    partial: bool,
}

fn text(value: &Value) -> Option<String> {
    let text = value.as_str().or_else(|| value["value"].as_str())?;
    Some(text.chars().take(2048).collect())
}

impl Server {
    pub(super) fn methods(&self, config: &Config) -> Vec<Method> {
        let mut methods = Vec::new();
        if self.supports("definitionProvider") {
            methods.push(Method::LspDefinition);
        }
        if self.supports("declarationProvider") {
            methods.push(Method::LspDeclaration);
        }
        if self.supports("typeDefinitionProvider") {
            methods.push(Method::LspTypeDefinition);
        }
        if self.supports("implementationProvider") {
            methods.push(Method::LspImplementation);
        }
        if config.references && self.supports("referencesProvider") {
            methods.push(Method::LspReferences);
        }
        if self.supports("hoverProvider") {
            methods.push(Method::LspHover);
        }
        if self.supports("documentSymbolProvider") {
            methods.push(Method::LspSymbols);
        }
        if self.supports("codeLensProvider") {
            methods.push(Method::LspCodeLenses);
        }
        methods
    }

    fn link(
        &self,
        source: &str,
        method: &'static str,
        position: usize,
        item: &Value,
    ) -> Option<Link> {
        let linked = item.get("targetUri").is_some();
        let (uri, range) = if linked {
            (item["targetUri"].as_str()?, &item["targetRange"])
        } else {
            (item["uri"].as_str()?, &item["range"])
        };
        // Returned URIs are opaque keys. Never resolve a provider's path on disk.
        let mirror = self.mirrors.get(uri)?;
        let range = self
            .encoding
            .range_from_lsp(mirror.document.snapshot(), range)?;
        let selection = if linked {
            self.encoding
                .range_from_lsp(mirror.document.snapshot(), &item["targetSelectionRange"])?
        } else {
            range.clone()
        };
        if !contains(&range, &selection) {
            return None;
        }
        let origin = match item.get("originSelectionRange") {
            Some(value) if !value.is_null() => Some(
                self.encoding
                    .range_from_lsp(self.mirrors.get(source)?.document.snapshot(), value)?,
            ),
            _ => None,
        };
        if origin
            .as_ref()
            .is_some_and(|range| !contains(range, &(position..position)))
        {
            return None;
        }
        Some(Link {
            method,
            position,
            uri: uri.into(),
            range,
            selection,
            origin,
            version: mirror.version,
        })
    }

    async fn symbols(&mut self, uri: &str, report: &mut Report) -> Result<()> {
        let Some(response) = self
            .request(
                "textDocument/documentSymbol",
                json!({"textDocument":{"uri":uri}}),
            )
            .await?
        else {
            report.partial = true;
            return Ok(());
        };
        let mirror = self.mirrors.get(uri).context("unmirrored document")?;
        let mut stack = Vec::new();
        if let Some(items) = response.as_array() {
            stack.extend(items.iter().rev());
        }
        let mut symbols = Vec::new();
        let mut visited = 0;
        while let Some(item) = stack.pop() {
            visited += 1;
            if visited > 4096 {
                report.partial = true;
                break;
            }
            if let Some(children) = item["children"].as_array() {
                stack.extend(children.iter().rev());
            }
            let range = if let Some(location) = item.get("location") {
                if location["uri"] != uri {
                    report.partial = true;
                    continue;
                }
                &location["range"]
            } else {
                &item["range"]
            };
            let Some(range) = self
                .encoding
                .range_from_lsp(mirror.document.snapshot(), range)
            else {
                report.partial = true;
                continue;
            };
            let selection = if let Some(value) = item.get("selectionRange") {
                let Some(selection) = self
                    .encoding
                    .range_from_lsp(mirror.document.snapshot(), value)
                else {
                    report.partial = true;
                    continue;
                };
                selection
            } else {
                range.clone()
            };
            if contains(&range, &selection)
                && let Some(name) = text(&item["name"])
            {
                symbols.push(Symbol {
                    name,
                    range,
                    selection,
                });
            } else {
                report.partial = true;
            }
        }
        report.symbols.insert(uri.into(), symbols);
        Ok(())
    }

    async fn lenses(&mut self, snapshot: &Snapshot, report: &mut Report) -> Result<()> {
        let uri = &snapshot.uri;
        let Some(response) = self
            .request("textDocument/codeLens", json!({"textDocument":{"uri":uri}}))
            .await?
        else {
            report.partial = true;
            return Ok(());
        };
        let Some(lenses) = response.as_array() else {
            return Ok(());
        };
        let enclosing = report.symbols.get(uri).and_then(|symbols| {
            symbols
                .iter()
                .filter(|symbol| contains(&symbol.range, &snapshot.selection))
                .min_by_key(|symbol| symbol.range.end - symbol.range.start)
        });
        for lens in lenses {
            let Some(range) = self.mirrors.get(uri).and_then(|mirror| {
                self.encoding
                    .range_from_lsp(mirror.document.snapshot(), &lens["range"])
            }) else {
                report.partial = true;
                continue;
            };
            if !overlaps(&snapshot.selection, &range)
                && !enclosing.is_some_and(|symbol| overlaps(&symbol.selection, &range))
            {
                continue;
            }
            if report.lenses.len() >= MAX_LENSES {
                report.partial = true;
                break;
            }
            let mut title = text(&lens["command"]["title"]);
            if title.is_none() && self.capabilities["codeLensProvider"]["resolveProvider"] == true {
                if let Some(resolved) = self.request("codeLens/resolve", lens.clone()).await?
                    && resolved["range"] == lens["range"]
                {
                    title = text(&resolved["command"]["title"]);
                } else {
                    report.partial = true;
                }
            }
            // Commands and opaque arguments are never returned or executed.
            report.lenses.push(json!({"range":range,"title":title}));
        }
        Ok(())
    }

    pub async fn query(&mut self, snapshot: &Snapshot, config: &Config) -> Result<Report> {
        let uri = &snapshot.uri;
        let source = self.mirrors.get(uri).context("source not mirrored")?;
        let operation = snapshot.operation;
        let combined = operation == Method::ContextSelection;
        let supported = self.methods(config);
        let mut report = Report {
            unsupported: !combined && !supported.contains(&operation),
            provider: json!({"language_id":config.language_id,"generation":self.generation,"encoding":self.encoding.name(),
                "server_version":self.server_version, "source_document_id":source.document.id,"source_hash":source.document.content_hash,"source_version":source.version}),
            links: Vec::new(),
            symbols: BTreeMap::new(),
            hover: Vec::new(),
            lenses: Vec::new(),
            partial: snapshot.positions.len() > MAX_POSITIONS,
        };
        if report.unsupported {
            return Ok(report);
        }
        let source = Arc::clone(&source.document);
        for &position in snapshot.positions.iter().take(MAX_POSITIONS) {
            let point = self.encoding.point_to_lsp(source.snapshot(), position)?;
            let params = json!({"textDocument":{"uri":uri},"position":point});
            for &lookup in &supported {
                if !combined && operation != lookup {
                    continue;
                }
                let mut request = params.clone();
                let method = match lookup {
                    Method::LspDefinition => "textDocument/definition",
                    Method::LspDeclaration => "textDocument/declaration",
                    Method::LspTypeDefinition => "textDocument/typeDefinition",
                    Method::LspImplementation => "textDocument/implementation",
                    Method::LspReferences => {
                        request["context"] = json!({"includeDeclaration":false});
                        "textDocument/references"
                    }
                    _ => continue,
                };
                let Some(value) = self.request(method, request).await? else {
                    report.partial = true;
                    continue;
                };
                if value.is_null() {
                    continue;
                }
                let items = value
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_else(|| std::slice::from_ref(&value));
                for item in items {
                    if report.links.len() >= MAX_LINKS {
                        report.partial = true;
                        break;
                    }
                    if let Some(link) = self.link(uri, method, position, item) {
                        report.links.push(link);
                    } else {
                        report.partial = true;
                    }
                }
            }
            if (combined || operation == Method::LspHover) && supported.contains(&Method::LspHover)
            {
                let Some(value) = self.request("textDocument/hover", params).await? else {
                    report.partial = true;
                    continue;
                };
                let contents = &value["contents"];
                let items = contents
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_else(|| std::slice::from_ref(contents));
                let parts = items.iter().filter_map(text).take(4).collect::<Vec<_>>();
                if !parts.is_empty() {
                    report
                        .hover
                        .push(json!({"position":position,"contents":parts}));
                }
            }
        }
        if (combined || operation == Method::LspSymbols) && supported.contains(&Method::LspSymbols)
        {
            self.symbols(uri, &mut report).await?;
            let targets = report
                .links
                .iter()
                .map(|link| link.uri.clone())
                .collect::<BTreeSet<_>>();
            for (index, target) in targets
                .into_iter()
                .filter(|target| target != uri)
                .enumerate()
            {
                if index >= MAX_DOCUMENTS - 1 {
                    report.partial = true;
                    break;
                }
                self.symbols(&target, &mut report).await?;
            }
        }
        if (combined || operation == Method::LspCodeLenses)
            && supported.contains(&Method::LspCodeLenses)
        {
            self.lenses(snapshot, &mut report).await?;
        }
        Ok(report)
    }
}

impl Report {
    pub(super) fn current(&self, server: &Server, snapshot: &Snapshot) -> bool {
        self.provider["generation"] == server.generation.to_string()
            && server
                .mirrors
                .get(&snapshot.uri)
                .is_some_and(|source| self.provider["source_version"] == source.version)
            && self.links.iter().all(|link| {
                server
                    .mirrors
                    .get(&link.uri)
                    .is_some_and(|target| target.version == link.version)
            })
    }

    pub(super) fn expand(
        mut self,
        workspace: &mut Workspace,
        semantics: &SemanticIndex,
        snapshot: &Snapshot,
    ) -> Result<Value> {
        let mut regions = Vec::new();
        let mut links = Vec::new();
        let mut indexed = BTreeMap::new();
        let mut remaining = PREVIEW_BYTES;
        let mut targets = BTreeSet::new();
        for link in self.links {
            if !targets.contains(&link.uri) && targets.len() >= MAX_DOCUMENTS {
                self.partial = true;
                continue;
            }
            targets.insert(link.uri.clone());
            let document = snapshot
                .documents
                .get(&link.uri)
                .context("unmirrored target")?;
            let mut range = link.range.clone();
            if link.method != "textDocument/references" && link.range == link.selection {
                if let Some(symbol) = self.symbols.get(&link.uri).and_then(|symbols| {
                    symbols
                        .iter()
                        .filter(|symbol| contains(&symbol.selection, &link.selection))
                        .min_by_key(|symbol| symbol.range.end - symbol.range.start)
                }) {
                    range = symbol.range.clone();
                } else if let Some(declaration) = document
                    .language_snapshot(semantics, &snapshot.frontiers)?
                    .declaration_at(&link.selection)
                {
                    range = declaration;
                }
            }
            let key = (&document.id, range.start, range.end);
            let position = if let Some(position) = indexed.get(&key) {
                *position
            } else {
                if regions.len() >= MAX_REGIONS {
                    self.partial = true;
                    break;
                }
                let seed = json!({"document_id":document.id,"frontiers":snapshot.frontiers,"start":range.start,"end":range.end,"max_depth":0});
                let mut region = json!({"document_id":document.id,"path":document.path,"document_hash":document.content_hash,
                    "document_version":link.version,"range":range,"seed":seed});
                if range.end - range.start <= remaining {
                    let mut preview = workspace.primary().selection_context(seed, semantics)?;
                    preview["text"] = preview["root"]["text"].take();
                    preview
                        .as_object_mut()
                        .context("invalid preview")?
                        .remove("root");
                    let size = serde_json::to_vec(&preview)?.len();
                    if size <= remaining {
                        remaining -= size;
                        region["preview"] = preview;
                    }
                }
                if region.get("preview").is_none() {
                    self.partial = true;
                }
                let position = regions.len();
                indexed.insert(key, position);
                regions.push(region);
                position
            };
            links.push(json!({"method":link.method,"position":link.position,"origin":link.origin,
                "target":position,"target_range":link.range,"target_selection_range":link.selection}));
        }
        let mut symbols = self
            .symbols
            .get(&snapshot.uri)
            .into_iter()
            .flatten()
            .filter(|symbol| overlaps(&symbol.range, &snapshot.selection))
            .take(MAX_REGIONS + 1)
            .map(|symbol| json!({"name":symbol.name,"range":symbol.range,"selection":symbol.selection}))
            .collect::<Vec<_>>();
        if symbols.len() > MAX_REGIONS {
            self.partial = true;
            symbols.truncate(MAX_REGIONS);
        }
        let positions = snapshot
            .positions
            .iter()
            .take(MAX_POSITIONS)
            .collect::<Vec<_>>();
        Ok(
            json!({"positions":positions,"provider":self.provider,"frontiers":snapshot.frontiers,"partial":self.partial,"links":links,
            "regions":regions,"symbols":symbols,"hover":self.hover,"code_lenses":self.lenses}),
        )
    }
}
