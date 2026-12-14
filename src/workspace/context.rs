//! Stateless local context. Continuations carry the exact frontier so the same
//! request can be replayed after an edit or a service restart.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail, ensure};
use loro::LoroDoc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::thread_index::ThreadIndex;
use super::{DocumentSnapshot, ThreadSpan, Workspace, checked, hash, integer, require_record, string};
use crate::semantic::{ByteRange, SemanticIndex};

const PAGE_BYTES: usize = 128 * 1024;
const PAGE_SIZE: usize = 64;

#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
enum Seed {
    Selection { version: String, document_id: String, start: usize, end: usize },
    Thread { version: String, annotation_id: String },
}

impl Seed {
    fn version(&self) -> &str {
        match self {
            Self::Selection { version, .. } | Self::Thread { version, .. } => version,
        }
    }

    fn digest(&self) -> Result<String> {
        Ok(hash(&serde_json::to_vec(&("native-v1", self))?))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Handle {
    context_id: String,
    seed: Seed,
}

struct Region {
    document_id: String,
    start: usize,
    end: usize,
}

struct Discussion {
    id: String,
    matches: Vec<ThreadSpan>,
}

impl Handle {
    fn from_request(method: &str, input: &Value) -> Result<Self> {
        if method == "context.selection" {
            let seed: Seed = serde_json::from_value(input.clone())
                .context("invalid_params: expected version and either document_id/start/end or annotation_id")?;
            Ok(Self { context_id: seed.digest()?, seed })
        } else {
            let handle: Handle = serde_json::from_value(input["context"].clone())
                .context("invalid_params: missing or invalid context handle")?;
            ensure!(handle.context_id == handle.seed.digest()?, "invalid_params: context seed mismatch");
            Ok(handle)
        }
    }
}

#[derive(Default)]
struct Discussions {
    items: Vec<Discussion>,
    grouped: BTreeMap<String, usize>,
}

impl Discussions {
    fn group(&mut self, id: &str) -> Result<&mut Discussion> {
        let index = *self.grouped.entry(id.to_owned()).or_insert_with(|| {
            self.items.push(Discussion { id: id.into(), matches: Vec::new() });
            self.items.len() - 1
        });
        self.items.get_mut(index).context("invalid context thread index")
    }

    fn extend(&mut self, spans: Vec<ThreadSpan>) -> Result<()> {
        self.items.reserve(spans.len());
        for span in spans {
            // Only concurrent claims can repeat an ID, apart from the
            // focal discussion already inserted by a thread seed.
            if span.ambiguous || self.grouped.contains_key(&span.annotation_id) {
                self.group(&span.annotation_id)?.matches.push(span);
            } else {
                self.items.push(Discussion { id: span.annotation_id.clone(), matches: vec![span] });
            }
        }
        Ok(())
    }
}

impl Workspace {
    pub(crate) fn selection_context(&mut self, mut input: Value, index: &SemanticIndex) -> Result<Value> {
        let depth = input.as_object_mut().and_then(|object| object.remove("max_depth"));
        let provider = match depth {
            None => Some(index),
            Some(value) if value == 1 => Some(index),
            Some(value) if value == 0 => None,
            _ => bail!("invalid_params: max_depth must be zero or one"),
        };
        self.context("context.selection", &input, provider)
    }

    pub(super) fn context(&mut self, method: &str, input: &Value, provider: Option<&SemanticIndex>) -> Result<Value> {
        let handle = Handle::from_request(method, input)?;
        let version = handle.seed.version();
        let doc = self.at_version(version)?;
        let mut focus = None;
        let mut discussions = Discussions::default();
        let mut semantic = None;
        let region = match &handle.seed {
            Seed::Selection { document_id, start, end, .. } => {
                Some(Region { document_id: document_id.clone(), start: *start, end: *end })
            }
            Seed::Thread { annotation_id, .. } => {
                let thread = self.annotation_view(&doc, annotation_id)?;
                let resolution = &thread["resolution"];
                let status = string(resolution, "status")?;
                focus = Some(json!({"annotation_id":annotation_id, "status":status}));
                // Keep the original evidence even if no current target is safe to expand.
                discussions.group(annotation_id)?;
                if matches!(status, "present_unchanged" | "present_modified" | "partially_deleted") {
                    let target = &resolution["targets"][0];
                    let id = string(target, "document_id")?;
                    let view = self.projected(&doc, id)?;
                    if view.retired {
                        focus = Some(json!({"annotation_id":annotation_id,"status":"retired"}));
                        None
                    } else {
                        Some(Region {
                            document_id: id.into(),
                            start: integer(target, "start")?,
                            end: integer(target, "end")?,
                        })
                    }
                } else {
                    None
                }
            }
        };
        let root = if let Some(region) = region {
            let id = &region.document_id;
            let view = self.projected(&doc, id)?;
            ensure!(!view.retired, "retired: select a retained version before retirement");
            let text = view.text_in(region.start, region.end)?;
            let threads = self.thread_index(&doc, id, &view)?;
            discussions.extend(threads.intersecting(region.start, region.end))?;
            if let Some(provider) = provider {
                let scope = Scope { doc: &doc, version, view: &view, threads: &threads };
                semantic = Some(scope.expand(provider, &region)?);
            }
            if method == "context.selection" {
                Some(json!({"document_id":id,"path":view.path,"start":region.start,"end":region.end,
                    "text":text.to_string(),"document_hash":view.content_hash}))
            } else {
                None
            }
        } else {
            None
        };

        if method == "context.read" {
            let id = string(input, "annotation_id")?;
            ensure!(discussions.items.iter().any(|item| item.id == id), "not_found: thread outside the pinned context");
            return checked(self.annotation_view(&doc, id)?);
        }
        let offset = match method {
            "context.selection" => 0,
            "context.page" => integer(input, "offset")?,
            _ => bail!("unknown_method: {method}"),
        };
        let mut page = discussions.page(&doc, &handle, offset)?;
        page["root"] = root.unwrap_or(Value::Null);
        page["focus"] = focus.unwrap_or(Value::Null);
        if let Some(semantic) = semantic {
            page["coverage"]["semantic"] = semantic["status"].clone();
            page["semantic"] = semantic;
            if serde_json::to_vec(&page)?.len() > super::MAX_RESULT {
                page["semantic"] = Value::Null;
                page["coverage"]["semantic"] = "frame_limit".into();
            }
        }
        checked(page)
    }
}

impl Discussions {
    fn page(&self, doc: &LoroDoc, handle: &Handle, offset: usize) -> Result<Value> {
        ensure!(offset <= self.items.len(), "invalid_params: context offset outside results");
        let mut threads = Vec::new();
        let mut bytes = 0;
        for discussion in self.items.iter().skip(offset).take(PAGE_SIZE) {
            let note = require_record(doc, "annotations", &discussion.id)?;
            let original = &note["original"];
            let item = json!({
                "annotation_id":discussion.id,"author":note["author"],"body":note["body"],
                "matches":discussion.matches,
                "original":{"document_id":original["document_id"],"version":original["version"],
                    "start":original["start"],"end":original["end"],"quote":original["quote"]}
            });
            bytes += serde_json::to_vec(&item)?.len();
            // Allow a single large item to make progress, subject to the frame limit.
            if bytes > PAGE_BYTES && !threads.is_empty() {
                break;
            }
            threads.push(item);
        }
        let end = offset + threads.len();
        let next = (end < self.items.len()).then(|| json!({"context":handle,"offset":end}));
        Ok(json!({
            "context":handle,"version":handle.seed.version(),
            "threads":threads,"total":self.items.len(),"next":next,
            "coverage":{"threads":"native_and_explicit","semantic":"not_requested"}
        }))
    }
}

struct Scope<'a> {
    doc: &'a LoroDoc,
    version: &'a str,
    view: &'a DocumentSnapshot,
    threads: &'a ThreadIndex,
}

impl Scope<'_> {
    fn expand(&self, provider: &SemanticIndex, region: &Region) -> Result<Value> {
        let id = &region.document_id;
        let parsed =
            provider.for_selection(id, &self.view.path, self.version, &self.view.text, &self.view.content_hash)?;
        let selection = parsed.selection(&ByteRange { start: region.start, end: region.end });
        let mut regions = Vec::new();
        let mut remaining = PAGE_BYTES;
        let mut truncated = selection.truncated;
        for symbol in selection.regions {
            let ByteRange { start, end } = symbol.range;
            let mut target = json!({
                "name":symbol.name,"kind":symbol.kind,"range":symbol.range,
                "name_range":symbol.name_range,"body_range":symbol.body_range,
                "seed":{"document_id":id,"version":self.version,"start":start,"end":end,"max_depth":0}
            });
            // The root page has priority. Deferred targets remain addressable
            // without recursively expanding the same declaration.
            if end - start <= remaining {
                let seed = Seed::Selection { document_id: id.clone(), version: self.version.into(), start, end };
                let handle = Handle { context_id: seed.digest()?, seed };
                let mut discussions = Discussions::default();
                discussions.extend(self.threads.intersecting(start, end))?;
                let mut preview = discussions.page(self.doc, &handle, 0)?;
                preview["text"] = self.view.text_in(start, end)?.to_string().into();
                let size = serde_json::to_vec(&preview)?.len();
                if size <= remaining {
                    remaining -= size;
                    target["preview"] = preview;
                }
            }
            if target.get("preview").is_none() {
                truncated = true;
            }
            regions.push(target);
        }
        Ok(json!({
            "provider":"tree_sitter","scope":"same_document","language":parsed.language,
            "parser_fingerprint":parsed.parser_fingerprint,"status":parsed.index_status,
            "diagnostic":parsed.diagnostic,"coverage":parsed.coverage,
            "references":selection.references,"enclosing":selection.enclosing,
            "regions":regions,"truncated":truncated
        }))
    }
}
