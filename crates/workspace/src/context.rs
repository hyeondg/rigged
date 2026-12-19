//! Stateless local context. Continuations carry the exact frontier so the same
//! request can be replayed after an edit or a service restart.

use std::collections::BTreeMap;
use std::ops::Range;

use anyhow::{Context, Result, bail, ensure};
use loro::LoroDoc;
use protocol::{AnnotationId, ContextId, DocumentId, Frontiers, Method};
use semantic::{ByteRange, SemanticIndex};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::annotation::AnnotationIndex;
use super::{AnnotationSpan, DocumentView, ThreadView, checked, integer, require_record, string};

const PAGE_BYTES: usize = 128 * 1024;
const PAGE_SIZE: usize = 64;

#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
enum Seed {
    Selection {
        #[serde(with = "protocol::frontiers")]
        frontiers: Frontiers,
        document_id: DocumentId,
        #[serde(flatten)]
        range: Range<usize>,
    },
    Thread {
        #[serde(with = "protocol::frontiers")]
        frontiers: Frontiers,
        annotation_id: AnnotationId,
    },
}

impl Seed {
    fn frontiers(&self) -> &Frontiers {
        match self {
            Self::Selection { frontiers, .. } | Self::Thread { frontiers, .. } => frontiers,
        }
    }

    fn digest(&self) -> Result<ContextId> {
        Ok(ContextId::derive("context", serde_json::to_vec(self)?))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Handle {
    context_id: ContextId,
    seed: Seed,
}

struct Discussion {
    id: AnnotationId,
    matches: Vec<AnnotationSpan>,
}

impl Handle {
    fn from_request(method: Method, input: &Value) -> Result<Self> {
        if method == Method::ContextSelection {
            super::validate_ids(input)?;
            let seed: Seed = serde_json::from_value(input.clone())
                .context("invalid_params: expected frontiers and either document_id/start/end or annotation_id")?;
            Ok(Self {
                context_id: seed.digest()?,
                seed,
            })
        } else {
            super::validate_ids(&input["context"])?;
            super::validate_ids(&input["context"]["seed"])?;
            let handle: Handle = serde_json::from_value(input["context"].clone())
                .context("invalid_params: missing or invalid context handle")?;
            ensure!(
                handle.context_id == handle.seed.digest()?,
                "invalid_params: context seed mismatch"
            );
            Ok(handle)
        }
    }
}

#[derive(Default)]
struct Discussions {
    items: Vec<Discussion>,
    grouped: BTreeMap<AnnotationId, usize>,
}

impl Discussions {
    fn group(&mut self, id: AnnotationId) -> Result<&mut Discussion> {
        let index = *self.grouped.entry(id).or_insert_with(|| {
            self.items.push(Discussion {
                id,
                matches: Vec::new(),
            });
            self.items.len() - 1
        });
        self.items
            .get_mut(index)
            .context("invalid context thread index")
    }

    fn extend(&mut self, spans: Vec<AnnotationSpan>) -> Result<()> {
        self.items.reserve(spans.len());
        for span in spans {
            // Only concurrent claims can repeat an ID, apart from the
            // focal discussion already inserted by a thread seed.
            if span.attachment.ambiguous
                || self.grouped.contains_key(&span.attachment.annotation_id)
            {
                self.group(span.attachment.annotation_id)?
                    .matches
                    .push(span);
            } else {
                self.items.push(Discussion {
                    id: span.attachment.annotation_id,
                    matches: vec![span],
                });
            }
        }
        Ok(())
    }
}

impl ThreadView<'_> {
    /// Collects context for a versioned selection. Set `max_depth` to `0` to skip
    /// semantic lookup or `1` (the default) to use the supplied index.
    ///
    /// # Errors
    ///
    /// Fails for an unsupported depth, an invalid selection, unavailable history,
    /// or a failure while constructing the response.
    pub fn selection_context(&self, mut input: Value, index: &SemanticIndex) -> Result<Value> {
        let depth = input
            .as_object_mut()
            .and_then(|object| object.remove("max_depth"));
        let provider = match depth {
            None => Some(index),
            Some(value) if value == 1 => Some(index),
            Some(value) if value == 0 => None,
            _ => bail!("invalid_params: max_depth must be zero or one"),
        };
        self.context(Method::ContextSelection, &input, provider)
    }

    pub(super) fn context(
        &self,
        method: Method,
        input: &Value,
        provider: Option<&SemanticIndex>,
    ) -> Result<Value> {
        let handle = Handle::from_request(method, input)?;
        let frontiers = handle.seed.frontiers();
        let doc = self.checkout(frontiers)?;
        let mut focus = None;
        let mut discussions = Discussions::default();
        let mut semantic = None;
        let selection = match &handle.seed {
            Seed::Selection {
                document_id, range, ..
            } => Some((
                self.projected(&doc, &document_id.to_string())?,
                range.clone(),
            )),
            Seed::Thread { annotation_id, .. } => {
                let thread = self.annotation_view(&doc, &annotation_id.to_string())?;
                let resolution = &thread["resolution"];
                let status = string(resolution, "status")?;
                focus = Some(json!({"annotation_id":annotation_id, "status":status}));
                // Keep the original evidence even if no current target is safe to expand.
                discussions.group(*annotation_id)?;
                if matches!(
                    status,
                    "present_unchanged" | "present_modified" | "partially_deleted"
                ) {
                    let target = &resolution["targets"][0];
                    let id = string(target, "document_id")?;
                    let view = self.projected(&doc, id)?;
                    if view.retired {
                        focus = Some(json!({"annotation_id":annotation_id,"status":"retired"}));
                        None
                    } else {
                        Some((view, coordinates::selection(target)?))
                    }
                } else {
                    None
                }
            }
        };
        let root = if let Some((document, range)) = selection {
            let id = document.id;
            ensure!(
                !document.retired,
                "retired: select a retained checkout before retirement"
            );
            let text = document.text_in(range.clone())?;
            let threads = self.annotation_index(&doc, &document)?;
            discussions.extend(threads.intersecting(range.clone()))?;
            if let Some(provider) = provider {
                semantic = Some(expand_semantic(
                    &doc,
                    &document.view(protocol::Version::new(self.id(), frontiers.to_owned())),
                    &threads,
                    provider,
                    &range,
                )?);
            }
            if method == Method::ContextSelection {
                Some(
                    json!({"document_id":id,"path":document.path,"start":range.start,"end":range.end,
                    "text":text,"document_hash":document.content_hash}),
                )
            } else {
                None
            }
        } else {
            None
        };

        if method == Method::ContextRead {
            let id = string(input, "annotation_id")?;
            let annotation = AnnotationId::parse(id, "annotation_id")?;
            ensure!(
                discussions.items.iter().any(|item| item.id == annotation),
                "not_found: thread outside the pinned context"
            );
            return checked(self.annotation_view(&doc, id)?);
        }
        let offset = match method {
            Method::ContextSelection => 0,
            Method::ContextPage => integer(input, "offset")?,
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
        ensure!(
            offset <= self.items.len(),
            "invalid_params: context offset outside results"
        );
        let mut threads = Vec::new();
        let mut bytes = 0;
        for discussion in self.items.iter().skip(offset).take(PAGE_SIZE) {
            let note = require_record(doc, "annotations", &discussion.id.to_string())?;
            let original = &note["original"];
            let item = json!({
                "annotation_id":discussion.id,"author":note["author"],"body":note["body"],
                "matches":discussion.matches,
                "original":{"thread_id":original["thread_id"],"document_id":original["document_id"],"frontiers":original["frontiers"],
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
            "context":handle,"frontiers":protocol::encode_frontiers(handle.seed.frontiers()),
            "threads":threads,"total":self.items.len(),"next":next,
            "coverage":{"threads":"native_and_explicit","semantic":"not_requested"}
        }))
    }
}

fn expand_semantic(
    doc: &LoroDoc,
    view: &DocumentView,
    threads: &AnnotationIndex,
    provider: &SemanticIndex,
    range: &Range<usize>,
) -> Result<Value> {
    let id = view.id;
    let frontiers = &view.version.frontiers;
    let snapshot = view.language_snapshot(provider, &protocol::encode_frontiers(frontiers))?;
    let parsed = snapshot.syntax();
    let selection = snapshot.selection(range);
    let mut regions = Vec::new();
    let mut remaining = PAGE_BYTES;
    let mut truncated = selection.truncated;
    for symbol in selection.regions {
        let ByteRange { start, end } = symbol.range;
        let mut target = json!({
            "name":symbol.name,"kind":symbol.kind,"range":symbol.range,
            "name_range":symbol.name_range,"body_range":symbol.body_range,
            "seed":{"document_id":id,"frontiers":protocol::encode_frontiers(frontiers),"start":start,"end":end,"max_depth":0}
        });
        // The root page has priority. Deferred targets remain addressable
        // without recursively expanding the same declaration.
        if end - start <= remaining {
            let seed = Seed::Selection {
                document_id: id,
                frontiers: frontiers.clone(),
                range: symbol.range.clone(),
            };
            let handle = Handle {
                context_id: seed.digest()?,
                seed,
            };
            let mut discussions = Discussions::default();
            discussions.extend(threads.intersecting(symbol.range.clone()))?;
            let mut preview = discussions.page(doc, &handle, 0)?;
            preview["text"] =
                coordinates::text_in(snapshot.as_rope(), symbol.range.clone())?.into();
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

#[cfg(test)]
mod tests {
    use crate::test_support::TestWorkspace;
    use crate::*;

    #[test]
    fn selection_ranges_preserve_wire_fields_and_context_identity() -> Result<()> {
        let id = protocol::DocumentId::random();
        let frontiers = protocol::encode_frontiers(&Frontiers::new());
        let wire =
            format!(r#"{{"frontiers":"{frontiers}","document_id":"{id}","start":3,"end":3}}"#);
        let seed: super::Seed = serde_json::from_str(&wire)?;
        assert_eq!(serde_json::to_string(&seed)?, wire);
        assert_eq!(
            seed.digest()?,
            ContextId::derive("context", wire.as_bytes())
        );

        let selection: protocol::RunSelection = serde_json::from_str(&wire)?;
        assert_eq!(selection.range, 3..3);
        let mut fields: Value = serde_json::from_str(&wire)?;
        assert_eq!(serde_json::to_value(selection)?, fields);
        fields["extra"] = true.into();
        assert!(serde_json::from_value::<super::Seed>(fields.clone()).is_err());
        assert!(serde_json::from_value::<protocol::RunSelection>(fields).is_err());
        Ok(())
    }

    #[test]
    fn context_rejects_noncanonical_keys_even_inside_continuations() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let doc = instance.create("a", "code");
        let id = DocumentId::parse(string(&doc, "document_id")?, "document_id")?;
        let seed = json!({"frontiers":doc["frontiers"],"document_id":id,"start":0,"end":1});
        let page = instance.workspace.request(Method::ContextSelection, seed)?;
        let mut handle = page["context"].clone();
        ContextId::parse(string(&handle, "context_id")?, "context_id")?;
        handle["seed"]["document_id"] = id.to_string().replace('-', "").into();
        assert!(
            instance
                .workspace
                .request(Method::ContextPage, json!({"context":handle,"offset":0}))
                .is_err()
        );
        for invalid in [
            json!({"frontiers":doc["frontiers"],"annotation_id":"note"}),
            json!({"frontiers":doc["frontiers"],"document_id":"file","start":0,"end":1}),
        ] {
            assert!(
                instance
                    .workspace
                    .primary()
                    .selection_context(invalid, &semantic::SemanticIndex::default())
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn context_pages_and_detail_reads_survive_edits_and_restart() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let document = instance.create("example.rs", "abc한def");
        let id = string(&document, "document_id")?;
        let mut ids = Vec::new();
        for Range { start, end } in [0..9, 2..6, 3..7, 6..9] {
            let note = instance.request(
                Method::AnnotationCreate,
                json!({
                    "document_id":id,"frontiers":document["frontiers"],"start":start,"end":end,
                    "body":"x".repeat(50_000)
                }),
            );
            ids.push(note["annotation_id"].clone());
        }
        let frontiers = instance.workspace.primary.current_frontiers();
        let seed = json!({"frontiers":protocol::encode_frontiers(&frontiers),"document_id":id,"start":3,"end":6});
        let first = instance
            .workspace
            .request(Method::ContextSelection, seed.clone())?;
        assert_eq!(first["root"]["text"], "한");
        assert_eq!(first["total"], 3);
        assert_eq!(first["threads"][0]["annotation_id"], ids[0]);
        assert_eq!(first["threads"][1]["annotation_id"], ids[1]);
        assert_eq!(first["next"]["offset"], 2);
        instance.request(
            Method::AnnotationReply,
            json!({"annotation_id":ids[0],"body":"later"}),
        );
        instance.edit(id, 0..9, "new");
        instance.restart();
        let page = instance
            .workspace
            .request(Method::ContextPage, first["next"].clone())?;
        assert_eq!(page["threads"][0]["annotation_id"], ids[2]);
        assert!(page["next"].is_null());
        assert_eq!(page["context"], first["context"]);
        assert_eq!(
            instance.workspace.request(Method::ContextSelection, seed)?,
            first
        );
        let read = |id: &Value| json!({"context":first["context"],"annotation_id":id});
        let detail = instance
            .workspace
            .request(Method::ContextRead, read(&ids[0]))?;
        assert_eq!(
            detail["frontiers"],
            json!(protocol::encode_frontiers(&frontiers))
        );
        assert_eq!(detail["replies"], json!([]));
        assert!(
            instance
                .workspace
                .request(Method::ContextRead, read(&ids[3]))
                .is_err()
        );
        let mut bad = first["next"].clone();
        bad["context"]["seed"]["end"] = 9.into();
        assert!(
            instance
                .workspace
                .request(Method::ContextPage, bad)
                .is_err()
        );
        let focal = instance.workspace.request(
            Method::ContextSelection,
            json!({
                "frontiers":protocol::encode_frontiers(&instance.workspace.primary.current_frontiers()),"annotation_id":ids[0]
            }),
        )?;
        assert_eq!(focal["total"], 1);
        assert_eq!(focal["focus"]["status"], "deleted");
        assert!(focal["root"].is_null());
        assert_eq!(focal["threads"][0]["original"]["quote"], "abc한def");
        Ok(())
    }

    #[test]
    fn thread_context_is_focal_first_and_rejects_mixed_seeds() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let doc = instance.create("main.rs", "abc");
        let id = string(&doc, "document_id")?;
        let mut thread = Value::Null;
        for Range { start, end } in [0..3, 1..2] {
            thread = instance.request(
                Method::AnnotationCreate,
                json!({
                    "frontiers":doc["frontiers"],"document_id":id,"start":start,"end":end,"body":"hello"
                }),
            );
        }
        let seed = json!({"frontiers":thread["frontiers"],"annotation_id":thread["annotation_id"]});
        let result = instance
            .workspace
            .request(Method::ContextSelection, seed.clone())?;
        assert_eq!(result["total"], 2);
        assert_eq!(result["root"]["text"], "b");
        assert_eq!(
            result["threads"][0]["annotation_id"],
            thread["annotation_id"]
        );
        assert_eq!(result["threads"][0]["matches"][0]["start"], 1);
        let mut invalid = seed;
        invalid["document_id"] = id.into();
        assert!(
            instance
                .workspace
                .request(Method::ContextSelection, invalid)
                .is_err()
        );
        Ok(())
    }

    pub(super) fn symbol_provider() -> Result<semantic::SemanticIndex> {
        semantic::SemanticIndex::fixture(
            "rust",
            tree_sitter_rust::LANGUAGE.into(),
            Some(
                "(function_item name: (identifier) @name body: (block) @body) @definition.function
                  (call_expression function: (identifier) @name) @reference.call",
            ),
        )
    }

    #[test]
    fn local_symbol_context_pairs_each_target_with_its_own_pinned_discussion() -> Result<()> {
        let provider = symbol_provider()?;
        let mut instance = TestWorkspace::new();
        let code = "// 한🙂\nfn retry() { work(); }\nfn caller() { retry(); unrelated(); }\nfn unrelated() {}";
        let doc = instance.create("source.rs", code);
        let id = string(&doc, "document_id")?;
        let call = code.rfind("retry").context("missing call")?;
        let body = code.find("work").context("missing body")?;
        let mut notes = Vec::new();
        for (pos, label) in [(call, "selected"), (body, "implementation")] {
            let note = instance.request(
                Method::AnnotationCreate,
                json!({
                    "document_id":id,"frontiers":doc["frontiers"],"start":pos,"end":pos+4,"body":label
                }),
            );
            notes.push(note["annotation_id"].clone());
        }
        let frontiers = instance.workspace.primary.current_frontiers();
        let seed =
            json!({"annotation_id":notes[0],"frontiers":protocol::encode_frontiers(&frontiers)});
        let result = instance
            .workspace
            .primary()
            .selection_context(seed.clone(), &provider)?;
        assert_eq!(result["root"]["text"], "retr");
        assert_eq!(result["total"], 1);
        let semantic = &result["semantic"];
        assert_eq!(semantic["status"], "ready");
        assert_eq!(semantic["coverage"]["references_configured"], true);
        assert_eq!(semantic["regions"][0]["name"], "caller");
        assert_eq!(semantic["enclosing"], 0);
        assert_eq!(semantic["references"].as_array().map(Vec::len), Some(1));
        assert_eq!(semantic["references"][0]["name"], "retry");
        assert_eq!(semantic["references"][0]["confidence"], "inferred");
        assert_eq!(semantic["references"][0]["targets"], json!([1]));
        let target = &semantic["regions"][1];
        let preview = &target["preview"];
        assert_eq!(preview["text"], "fn retry() { work(); }");
        assert_eq!(preview["total"], 1);
        assert_eq!(preview["threads"][0]["annotation_id"], notes[1]);
        assert_eq!(preview["threads"][0]["original"]["quote"], "work");
        let direct = instance
            .workspace
            .primary()
            .selection_context(target["seed"].clone(), &provider)?;
        assert_eq!(direct["context"], preview["context"]);
        assert_eq!(direct["threads"], preview["threads"]);
        assert!(direct.get("semantic").is_none());
        instance.request(
            Method::AnnotationReply,
            json!({"annotation_id":notes[1],"body":"later"}),
        );
        instance.edit(id, 0..0, "fn retry() {}\n");
        let current = instance.workspace.primary().selection_context(
            json!({"frontiers":protocol::encode_frontiers(&instance.workspace.primary.current_frontiers()),"annotation_id":notes[0]}),
            &provider,
        )?;
        assert_eq!(
            current["semantic"]["references"][0]["confidence"],
            "ambiguous"
        );
        assert_eq!(
            current["semantic"]["references"][0]["targets"]
                .as_array()
                .map(Vec::len),
            Some(2)
        );
        let read = instance.workspace.request(
            Method::ContextRead,
            json!({"context":preview["context"],"annotation_id":notes[1]}),
        )?;
        assert_eq!(read["replies"], json!([]));
        assert_eq!(
            instance
                .workspace
                .primary()
                .selection_context(seed.clone(), &provider)?,
            result
        );
        instance.restart();
        assert_eq!(
            instance
                .workspace
                .primary()
                .selection_context(seed, &symbol_provider()?)?,
            result
        );
        Ok(())
    }

    #[test]
    fn local_symbol_context_is_bounded_and_keeps_direct_threads_without_a_parser() -> Result<()> {
        let provider = symbol_provider()?;
        let mut instance = TestWorkspace::new();
        let code = format!(
            "fn big() {{ /*{}*/ }}\nfn caller() {{ big(); }}",
            "x".repeat(140_000)
        );
        let doc = instance.create("large.rs", &code);
        let start = code.rfind("big").context("missing call")?;
        let note = instance.request(
            Method::AnnotationCreate,
            json!({"document_id":doc["document_id"],"frontiers":doc["frontiers"],
            "start":start,"end":start+3,"body":"why?"}),
        );
        let mut seed = json!({"frontiers":note["frontiers"],"document_id":doc["document_id"],"start":start,"end":start});
        let result = instance
            .workspace
            .primary()
            .selection_context(seed.clone(), &provider)?;
        let target = &result["semantic"]["regions"][1];
        assert_eq!(target["name"], "big");
        assert!(target.get("preview").is_none());
        assert_eq!(result["semantic"]["truncated"], true);
        let retrieved = instance
            .workspace
            .primary()
            .selection_context(target["seed"].clone(), &provider)?;
        assert!(string(&retrieved["root"], "text")?.len() > 140_000);
        assert_eq!(retrieved["total"], 0);
        let native = instance
            .workspace
            .primary()
            .selection_context(seed.clone(), &semantic::SemanticIndex::default())?;
        assert_eq!(native["coverage"]["semantic"], "unconfigured");
        assert_eq!(native["total"], 1);
        assert_eq!(native["threads"], result["threads"]);
        seed["max_depth"] = 2.into();
        assert!(
            instance
                .workspace
                .primary()
                .selection_context(seed, &provider)
                .is_err()
        );
        Ok(())
    }
}

#[cfg(test)]
mod benchmark {
    use std::hint::black_box;
    use std::time::Instant;

    use super::tests::symbol_provider;
    use crate::test_support::TestWorkspace;
    use crate::*;

    fn fixture_id(number: usize) -> String {
        DocumentId::derive("test-document", number.to_string()).to_string()
    }

    const SOURCE: &str = "fn retry() { work(); }\nfn caller() { retry(); }\n// ";
    const DOCUMENTS: usize = 1_000;
    const THREADS: usize = 100_000;
    const DENSE: usize = 10_000;

    fn project_fixture(workspace: &mut Workspace) -> Result<()> {
        let seed = &workspace.primary;
        workspace.primary = Thread::from_document(
            seed.workspace_id,
            seed.id(),
            seed.current_frontiers(),
            None,
            seed.doc.clone(),
        );
        workspace.evict_projections();
        workspace.primary().cached_snapshot()?;
        Ok(())
    }

    // Batch directly into Loro. Rewriting a full SQLite checkpoint per record
    // would measure fixture ingestion instead of selection lookup.
    fn populate(
        workspace: &mut Workspace,
        documents: usize,
        threads: usize,
        dense: usize,
    ) -> Result<()> {
        let source = format!("{SOURCE}{}\n", "abcdef".repeat(32));
        for number in 0..documents {
            let id = fixture_id(number);
            insert_record(
                &workspace.primary.doc,
                "documents",
                &id,
                &json!({
                    "document_id": id,"path":format!("src/file{number}.rs"),"created_at":"1"
                }),
            )?;
            workspace
                .primary
                .doc
                .get_text(text_root(&id))
                .insert_utf8(0, &source)?;
        }
        workspace.primary.doc.commit();
        project_fixture(workspace)?;
        let call = SOURCE.rfind("retry").context("missing call")?;
        let mut records = Vec::with_capacity(threads);
        for number in 0..documents {
            let id = fixture_id(number);
            let count = if number == 0 {
                dense
            } else {
                (threads - dense) / (documents - 1)
                    + usize::from(number <= (threads - dense) % (documents - 1))
            };
            let mut ranges = BTreeMap::new();
            for index in 0..count {
                let start = match index {
                    _ if number == 0 => call,
                    0 => call,
                    1 => 3,
                    _ => SOURCE.len() + index % 180,
                };
                if let std::collections::btree_map::Entry::Vacant(slot) = ranges.entry(start) {
                    slot.insert(workspace.primary().original_range(
                        &workspace.primary.doc,
                        &id,
                        start..start + 5,
                    )?);
                }
                let original = ranges.get(&start).context("missing fixture range")?;
                let annotation_id = format!("{number:08x}-0000-4000-8000-{index:012x}");
                records.push((
                    annotation_id.clone(),
                    serde_json::to_string(&json!({
                        "annotation_id":annotation_id,"author":"benchmark","created_at":"2",
                        "original":original,"semantic":null,"body":"Keep the original retry behavior."
                    }))?,
                ));
            }
        }
        assert_eq!(records.len(), threads);
        let annotations = workspace.primary.doc.get_map(map_root("annotations"));
        for (id, record) in records {
            annotations.insert(&id, record)?;
        }
        workspace.primary.doc.commit();
        let started = Instant::now();
        project_fixture(workspace)?;
        println!(
            "projection_ms={:.3}",
            started.elapsed().as_secs_f64() * 1000.
        );
        Ok(())
    }

    fn measure<T>(label: &str, samples: usize, mut query: impl FnMut() -> Result<T>) -> Result<()> {
        let mut times = Vec::with_capacity(samples);
        for _ in 0..samples {
            let started = Instant::now();
            black_box(query()?);
            times.push(started.elapsed());
        }
        times.sort_unstable();
        let percentile =
            |percent: usize| times[(samples * percent).div_ceil(100) - 1].as_secs_f64() * 1000.;
        println!(
            "{label} n={samples} p50_ms={:.4} p95_ms={:.4} p99_ms={:.4}",
            percentile(50),
            percentile(95),
            percentile(99)
        );
        Ok(())
    }

    fn exercise(documents: usize, threads: usize, dense: usize, samples: usize) -> Result<()> {
        let mut instance = TestWorkspace::new();
        let workspace = &mut instance.workspace;
        populate(workspace, documents, threads, dense)?;
        let frontiers = workspace.primary.current_frontiers();
        let start = SOURCE.rfind("retry").context("missing call")?;
        let end = start + 5;
        let provider = symbol_provider()?;
        for (number, expected) in [(1, 1), (0, dense)] {
            let id = fixture_id(number);
            let id = id.as_str();
            let seed = json!({"document_id":id,"frontiers":protocol::encode_frontiers(&frontiers),"start":start,"end":end});
            let mut native = seed.clone();
            native["max_depth"] = 0.into();
            let cold = Instant::now();
            let spans = workspace
                .primary()
                .annotations_in(id, &frontiers, start..end)?;
            println!(
                "{id} cold_interval_ms={:.3} hits={}",
                cold.elapsed().as_secs_f64() * 1000.,
                spans.len()
            );
            assert_eq!(spans.len(), expected);
            measure(&format!("{id} interval"), samples, || {
                workspace
                    .primary()
                    .annotations_in(id, &frontiers, start..end)
            })?;
            let mut page = workspace
                .primary()
                .selection_context(native.clone(), &provider)?;
            assert_eq!(page["total"], expected);
            assert_eq!(page["next"].is_object(), expected > 64);
            measure(&format!("{id} native_page"), samples, || {
                workspace
                    .primary()
                    .selection_context(native.clone(), &provider)
            })?;
            let mut seen = Vec::new();
            loop {
                let threads = page["threads"].as_array().context("missing page")?;
                for thread in threads {
                    seen.push(AnnotationId::parse(
                        string(thread, "annotation_id")?,
                        "annotation_id",
                    )?);
                }
                if page["next"].is_null() {
                    break;
                }
                assert!(!threads.is_empty());
                assert_eq!(page["next"]["offset"], seen.len());
                page = workspace.request(Method::ContextPage, page["next"].take())?;
            }
            assert!(
                seen.iter()
                    .eq(spans.iter().map(|span| &span.attachment.annotation_id))
            );
            let last = seen.last().context("missing final thread")?;
            let detail = workspace.request(
                Method::ContextRead,
                json!({"context":page["context"],"annotation_id":last}),
            )?;
            assert_eq!(detail["annotation_id"], last.to_string());
            let cold = Instant::now();
            let page = workspace
                .primary()
                .selection_context(seed.clone(), &provider)?;
            println!(
                "{id} cold_syntax_ms={:.3} bytes={}",
                cold.elapsed().as_secs_f64() * 1000.,
                serde_json::to_vec(&page)?.len()
            );
            assert_eq!(page["semantic"]["references"][0]["targets"], json!([1]));
            assert_eq!(
                page["semantic"]["regions"][1]["preview"]["total"],
                usize::from(number == 1)
            );
            measure(&format!("{id} syntax_page"), samples, || {
                workspace
                    .primary()
                    .selection_context(seed.clone(), &provider)
            })?;
            let target = page["semantic"]["regions"][1]["seed"].clone();
            measure(&format!("{id} cached_target"), samples, || {
                workspace
                    .primary()
                    .selection_context(target.clone(), &provider)
            })?;
        }
        Ok(())
    }

    #[test]
    fn benchmark_fixture_includes_dense_pagination_and_symbol_edges() -> Result<()> {
        exercise(4, 100, 70, 3)
    }

    #[test]
    #[ignore = "large in-memory workspace, run explicitly with --release"]
    fn selection_scale() -> Result<()> {
        exercise(DOCUMENTS, THREADS, DENSE, 200)
    }

    #[test]
    fn retained_forks_isolate_text_and_preserve_ancestry() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("demo.rs", "base");
        let id = string(&file, "document_id")?;
        let root = text_root(id);
        let base = instance.workspace.primary.doc.state_frontiers();
        instance.edit(id, 4..4, " parent");
        let parent = &instance.workspace.primary.doc;
        let child = parent.fork_at(&base)?;
        let sibling = parent.fork_at(&base)?;
        child.get_text(root.as_str()).insert_utf8(4, " child")?;
        child.commit();
        let grandchild = child.fork_at(&child.state_frontiers())?;
        child.get_text(root.as_str()).insert_utf8(10, " later")?;
        child.commit();
        grandchild
            .get_text(root.as_str())
            .insert_utf8(10, " trial")?;
        grandchild.commit();
        assert_eq!(parent.get_text(root.as_str()).to_string(), "base parent");
        assert_eq!(sibling.get_text(root.as_str()).to_string(), "base");
        assert_eq!(
            child.get_text(root.as_str()).to_string(),
            "base child later"
        );
        assert_eq!(
            grandchild.get_text(root.as_str()).to_string(),
            "base child trial"
        );
        let restored = LoroDoc::new();
        restored.import(&grandchild.export(ExportMode::Snapshot)?)?;
        assert_eq!(
            restored.fork_at(&base)?.get_text(root.as_str()).to_string(),
            "base"
        );
        assert_eq!(
            restored.get_text(root.as_str()).to_string(),
            "base child trial"
        );
        Ok(())
    }

    #[test]
    #[ignore = "measure retained history and fork costs on demand"]
    fn retained_fork_growth() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("demo.rs", "base");
        let id = string(&file, "document_id")?;
        let mut count = 0;
        for edits in [1, 10, 100, 500] {
            while count < edits {
                instance.edit(id, 0..0, "x");
                count += 1;
            }
            let parent = &instance.workspace.primary.doc;
            let head = parent.state_frontiers();
            let bytes = parent.export(ExportMode::Snapshot)?.len();
            println!("edits={edits} snapshot_bytes={bytes}");
            measure("fork_at", 20, || Ok(parent.fork_at(&head)?))?;
        }
        Ok(())
    }
}
