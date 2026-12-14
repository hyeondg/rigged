//! Stateless local context. Continuations carry the exact frontier so the same
//! request can be replayed after an edit or a service restart.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{ThreadSpan, Workspace, checked, hash, integer, require_record, string};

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

impl Workspace {
    pub(super) fn context(&mut self, method: &str, input: &Value) -> Result<Value> {
        let handle = Handle::from_request(method, input)?;
        let version = handle.seed.version();
        let doc = self.at_version(version)?;
        let mut focus = None;
        let mut discussions = Vec::new();
        let mut positions = BTreeMap::new();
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
                positions.insert(annotation_id.clone(), 0);
                discussions.push(Discussion { id: annotation_id.clone(), matches: Vec::new() });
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
            for span in self.thread_matches(&doc, id, &view, region.start, region.end)? {
                let position = *positions.entry(span.annotation_id.clone()).or_insert_with(|| {
                    let position = discussions.len();
                    discussions.push(Discussion { id: span.annotation_id.clone(), matches: Vec::new() });
                    position
                });
                discussions.get_mut(position).context("invalid context thread index")?.matches.push(span);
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
            ensure!(positions.contains_key(id), "not_found: thread outside the pinned context");
            return checked(self.annotation_view(&doc, id)?);
        }
        let offset = match method {
            "context.selection" => 0,
            "context.page" => integer(input, "offset")?,
            _ => bail!("unknown_method: {method}"),
        };
        ensure!(offset <= discussions.len(), "invalid_params: context offset outside results");
        let mut threads = Vec::new();
        let mut bytes = 0;
        for discussion in discussions.iter().skip(offset).take(PAGE_SIZE) {
            let note = require_record(&doc, "annotations", &discussion.id)?;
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
        let next = (end < discussions.len()).then(|| json!({"context":handle,"offset":end}));
        checked(json!({
            "context":handle,"version":version,"root":root,"focus":focus,
            "threads":threads,"total":discussions.len(),"next":next,
            "coverage":{"threads":"native_and_explicit","semantic":"not_requested"}
        }))
    }
}
