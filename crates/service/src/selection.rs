use protocol::Method;

use super::*;

pub(super) enum Preparation {
    Ready(Option<Value>),
    Waiting(Box<lsp::Job>, Value),
}

impl Service {
    pub(super) fn prepare(
        &mut self,
        request: &Request,
        languages: &lsp::Manager,
    ) -> Result<Preparation> {
        ensure!(
            request.v == PROTOCOL_VERSION,
            "unsupported_protocol: expected protocol version 1"
        );
        if self.workspace.is_child_request(&request.params)? {
            // The default LSP process and execution grants belong to the user's checkout.
            return Ok(Preparation::Ready(None));
        }
        let mut page = match request.method {
            Method::ContextSelection => self
                .workspace
                .primary_mut()
                .selection_context(request.params.clone(), &self.semantics)?,
            Method::RunStart => {
                let input: StartParams = params(&request.params)?;
                let (_, profile) = self.agents.resolve(&input.agent_id)?;
                let Some(seed) = self.run_seed(&input, &profile.grants())? else {
                    return Ok(Preparation::Ready(None));
                };
                self.workspace
                    .primary_mut()
                    .selection_context(seed, &self.semantics)?
            }
            Method::AnnotationAssign => {
                if self
                    .assignments
                    .previous(string(&request.params, "op_id")?, &request.params)?
                    .is_some()
                {
                    return Ok(Preparation::Ready(None));
                }
                self.thread_page(&request.params)?
            }
            _ => return Ok(Preparation::Ready(None)),
        };
        if !(request.method == Method::ContextSelection && request.params["max_depth"] == 0)
            && let Some(job) = languages.prepare(self, &mut page)
        {
            return Ok(Preparation::Waiting(Box::new(job), page));
        }
        Ok(Preparation::Ready(Some(page)))
    }

    pub(super) fn thread_page(&mut self, input: &Value) -> Result<Value> {
        let seed = json!({"annotation_id":string(input,"annotation_id")?,"version":self.workspace.primary().current_version()});
        self.workspace
            .primary_mut()
            .selection_context(seed, &self.semantics)
    }

    fn run_seed(&self, input: &StartParams, grants: &protocol::Grants) -> Result<Option<Value>> {
        let snapshot = self.store.snapshot(&input.snapshot_id)?;
        if grants.decision(Permission::ReadContext, snapshot.path.as_str())
            == protocol::ToolPermissionMode::Deny
        {
            return Ok(None);
        }
        ensure!(
            snapshot.session_id == input.session_id,
            "invalid_params: snapshot belongs to another session"
        );
        let text = snapshot.text();
        let binding = snapshot.binding();
        if let Some(selection) = &input.selection {
            if let Some((document, version)) = &binding {
                ensure!(
                    document.to_string() == selection.document_id
                        && version.to_string() == selection.version,
                    "source_mismatch: selection disagrees with canonical capture"
                );
            }
            let document = self
                .workspace
                .primary()
                .document(&selection.document_id, Some(&selection.version))?;
            ensure!(
                document.path_str()? == snapshot.path.as_str()
                    && coordinates::matches_text(document.rope(), text),
                "source_mismatch: selection does not match captured buffer"
            );
            coordinates::validate(document.rope(), &selection.range)?;
            return Ok(Some(serde_json::to_value(selection)?));
        }
        let (id, version) = if let Some((id, version)) = binding {
            let id = id.to_string();
            let version = version.to_string();
            let document = self.workspace.primary().document(&id, Some(&version))?;
            ensure!(
                document.path_str()? == snapshot.path.as_str()
                    && coordinates::matches_text(document.rope(), text),
                "source_mismatch: snapshot does not match retained document"
            );
            (id, version)
        } else {
            let Some(document) = self
                .workspace
                .primary()
                .head()
                .unambiguous_documents()
                .find(|document| {
                    document.path.to_str() == Some(snapshot.path.as_str())
                        && coordinates::matches_text(document.rope(), text)
                })
            else {
                return Ok(None);
            };
            (
                document.id.to_string(),
                self.workspace.primary().current_version().to_string(),
            )
        };
        Ok(Some(
            json!({"version":version,"document_id":id,"start":0,"end":text.len()}),
        ))
    }

    pub(super) fn pinned_context(
        &self,
        snapshot: &protocol::Snapshot,
        page: Option<Value>,
    ) -> Result<Value> {
        let Some(page) = page else {
            return Ok(
                json!({"available":false,"version":self.workspace.primary().current_version(),"scope":"captured_buffer_only",
                "annotations":[],"symbols":[],"reason":"captured buffer does not match a registered document at this frontier"}),
            );
        };
        let binding = snapshot.binding();
        let document_id = binding
            .map(|(id, _)| json!(id))
            .unwrap_or_else(|| page["root"]["document_id"].clone());
        let mut context = json!({"available":true,"version":page["version"],"scope":"selection",
            "document_id":document_id,"annotations":page["threads"],"text_snapshot_id":snapshot.id,
            "text_hash":snapshot.text_hash()});
        context["selection"] = page;
        Ok(context)
    }

    pub(super) fn lookup(
        &mut self,
        run_id: &str,
        generation: &str,
        query: agent::ContextRead,
    ) -> Result<Value> {
        use agent::ContextRead;
        let run = self.store.get_run(run_id)?;
        ensure!(
            run.status == "running" && run.generation == generation,
            "fenced: run is no longer active"
        );
        let context = self.store.run_context(run_id)?;
        ensure!(
            context["available"] == true,
            "context_unavailable: captured buffer only"
        );
        let version = string(&context, "version")?;
        let result = match query {
            ContextRead::Region {
                provider,
                index,
                offset,
            } => {
                let page = &context["selection"];
                let mut region = match (provider.as_deref(), index) {
                    (None, None) => page.clone(),
                    (Some(provider @ ("semantic" | "lsp")), Some(index)) => {
                        let seed = &page[provider]["regions"][index]["seed"];
                        ensure!(
                            seed["version"] == version && seed["max_depth"] == 0,
                            "not_found: unknown pinned symbol"
                        );
                        self.workspace
                            .primary_mut()
                            .selection_context(seed.clone(), &self.semantics)?
                    }
                    _ => bail!("invalid_params: expected a provider and region index"),
                };
                if offset > 0 {
                    region = self.workspace.request(
                        Method::ContextPage,
                        json!({"context":region["context"],"offset":offset}),
                    )?;
                }
                region
            }
            ContextRead::Thread(id) => {
                let mut thread = self.workspace.primary().annotation(&id, Some(version))?;
                self.projection().enrich_annotation(&mut thread)?;
                thread
            }
            ContextRead::Threads(args) => {
                let mut search = Search::new(args);
                let mut documents = None;
                self.workspace
                    .primary()
                    .visit_annotations(version, |mut item| {
                        if !item["semantic"].is_null() {
                            if documents.is_none() {
                                documents =
                                    Some(self.projection().parsed_documents(Some(version))?);
                            }
                            if let Some(parsed) = documents.as_deref() {
                                Projection::enrich_with_documents(&mut item, parsed)?;
                            }
                        }
                        if (search.query.is_empty()
                            || item.to_string().to_lowercase().contains(&search.query))
                            && search.document.as_deref().is_none_or(|id| {
                                item["original"]["document_id"] == id
                                    || ["resolution", "semantic_resolution"].iter().any(|field| {
                                        item[*field]["targets"].as_array().is_some_and(|list| {
                                            list.iter().any(|target| target["document_id"] == id)
                                        })
                                    })
                            })
                        {
                            search.push(item)?;
                        }
                        Ok(())
                    })?;
                search.page(version, "annotations")
            }
            ContextRead::Symbols(args) => {
                let mut search = Search::new(args);
                for document in self.workspace.primary().documents(Some(version))? {
                    if search
                        .document
                        .as_ref()
                        .is_some_and(|id| *id != document.id.to_string())
                    {
                        continue;
                    }
                    let parsed = self.projection().parse_document(&document)?;
                    for item in parsed.occurrences {
                        if item.name.to_lowercase().contains(&search.query) {
                            search.push(serde_json::to_value(item)?)?;
                        }
                    }
                }
                search.page(version, "symbols")
            }
        };
        ensure!(
            serde_json::to_vec(&result)?.len() <= 2 * 1024 * 1024,
            "context_too_large: tool result exceeds 2 MiB"
        );
        Ok(result)
    }
}

struct Search {
    document: Option<String>,
    query: String,
    offset: usize,
    limit: usize,
    total: usize,
    bytes: usize,
    items: Vec<Value>,
}

impl Search {
    fn new(args: agent::QueryArgs) -> Self {
        Self {
            document: args.document_id,
            query: args.query.to_lowercase(),
            offset: args.offset,
            limit: args.limit.unwrap_or(20).clamp(1, 100),
            total: 0,
            bytes: 0,
            items: Vec::new(),
        }
    }

    fn push(&mut self, item: Value) -> Result<()> {
        self.total += 1;
        if self.total > self.offset && self.items.len() < self.limit {
            self.bytes += serde_json::to_vec(&item)?.len();
            if self.bytes <= 128 * 1024 || self.items.is_empty() {
                self.items.push(item);
            }
        }
        Ok(())
    }

    fn page(self, version: &str, field: &str) -> Value {
        let next = self.offset.saturating_add(self.items.len());
        json!({(field):self.items,"total":self.total,"version":version,"scope":"registered_documents",
            "context_available":true,"next_offset":(next<self.total).then_some(next)})
    }
}

#[cfg(test)]
mod tests {
    use agent::ContextRead;

    use super::*;

    #[test]
    fn tools_use_retained_ranges_and_search_the_original_frontier() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = root.path().join("state.sqlite3");
        let (output, _receiver) = mpsc::channel(8);
        let (runtime_tx, _runtime) = mpsc::channel(8);
        let mut service = Service {
            confirmations: Default::default(),
            waiting_peers: Default::default(),
            agents: agent::Registry::fixture(),
            store: Store::open(&db, root.path())?,
            workspace: Workspace::open(&db, root.path())?,
            assignments: Assignments::open(&db)?,
            semantics: SemanticIndex::default(),
            root: root.path().into(),
            tasks: HashMap::new(),
            runtime_tx,
            output: Output::Single(output),
        };
        let doc = service.workspace.request(
            Method::DocumentOpen,
            json!({"op_id":protocol::stable_uuid("test","open"),"path":"source.rs","text":"call()"}),
        )?;
        let note = service.workspace.request(
            Method::AnnotationCreate,
            json!({"op_id":protocol::stable_uuid("test","first"),"document_id":doc["document_id"],
            "version":doc["version"],"start":0,"end":4,"body":"original decision"}),
        )?;
        let seed = json!({"version":note["version"],"document_id":doc["document_id"],"start":0,"end":4,"max_depth":0});
        let mut page = service
            .workspace
            .primary_mut()
            .selection_context(seed.clone(), &service.semantics)?;
        page["lsp"] = json!({"regions":[{"seed":seed}]});
        let session = service.store.create_session("pinned")?;
        let document = service
            .workspace
            .primary()
            .document(string(&doc, "document_id")?, None)?;
        let snapshot = service.capture_document(session.id, &document)?;
        let pinned = service.pinned_context(&snapshot, Some(page))?;
        let input: StartParams = params(
            &json!({"session_id":session.id,"snapshot_id":snapshot.id,"prompt":"why","agent_id":"teammates"}),
        )?;
        let run = service.store.start_with_context(&input, &pinned)?;
        service.workspace.request(
            Method::AnnotationReply,
            json!({"op_id":protocol::stable_uuid("test","later"),"annotation_id":note["annotation_id"],"body":"new reply"}),
        )?;
        service.workspace.request(
            Method::DocumentEdit,
            json!({"op_id":protocol::stable_uuid("test","edit"),"document_id":doc["document_id"],
            "base_version":note["version"],"edits":[{"start":0,"end":4,"text":"changed"}]}),
        )?;
        let region = |index| ContextRead::Region {
            provider: Some("lsp".into()),
            index: Some(index),
            offset: 0,
        };
        let result = service.lookup(&run.id, &run.generation, region(0))?;
        assert_eq!(result["root"]["text"], "call");
        assert_eq!(result["threads"][0]["annotation_id"], note["annotation_id"]);
        assert!(service.lookup(&run.id, &run.generation, region(1)).is_err());
        let thread = ContextRead::Thread(string(&note, "annotation_id")?.into());
        assert_eq!(
            service.lookup(&run.id, &run.generation, thread)?["replies"],
            json!([])
        );
        let query = ContextRead::Threads(agent::QueryArgs {
            query: "new reply".into(),
            ..Default::default()
        });
        assert_eq!(service.lookup(&run.id, &run.generation, query)?["total"], 0);
        service.store.cancel_run(&run.id)?;
        assert!(service.lookup(&run.id, &run.generation, region(0)).is_err());
        assert_eq!(service.store.run_context(&run.id)?, pinned);
        Ok(())
    }
}
