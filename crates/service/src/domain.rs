use super::*;

pub(super) struct Projection<'a> {
    pub workspace: &'a Workspace,
    pub semantics: &'a SemanticIndex,
}

pub(super) struct Domain<'a> {
    pub workspace: &'a mut Workspace,
    pub semantics: &'a SemanticIndex,
    pub local_root: Option<&'a PathBuf>,
}

pub(super) struct Outcome {
    pub value: Value,
    pub primary_change: bool,
    pub child_change: Option<Value>,
}

impl Domain<'_> {
    fn projection(&self) -> Projection<'_> {
        Projection {
            workspace: self.workspace,
            semantics: self.semantics,
        }
    }

    pub fn request(
        &mut self,
        request: &Request,
        remote_actor: Option<workspace::Actor>,
        remote_author: Option<&str>,
    ) -> Result<Outcome> {
        let method = request.method;
        let mut child_change = None;
        let mut primary_change = false;
        let value = if method.is_thread_query() {
            ensure!(
                remote_actor.is_none(),
                "permission_denied: thread metadata requires the owner"
            );
            self.workspace.request(method, request.params.clone())?
        } else if self.workspace.is_child_request(&request.params)? {
            ensure!(
                remote_actor.is_none(),
                "permission_denied: child access requires the owner"
            );
            let child = self
                .workspace
                .child(string(&request.params, "thread_id")?)?;
            let before = child.cursor()?;
            let name = child.local_name().to_owned();
            let result = child.request_child(method, request.params.clone(), Some(&name))?;
            let after = child.cursor()?;
            if before != after {
                child_change = Some(after);
            }
            result
        } else {
            self.workspace
                .primary()
                .check_thread_scope(&request.params)?;
            if matches!(method, Method::ThreadFork | Method::WorktreeList) {
                self.workspace.request(method, request.params.clone())?
            } else {
                let before = method
                    .is_workspace_mutation()
                    .then(|| self.workspace.primary().cursor())
                    .transpose()?;
                let value = self.document_request(request, remote_actor, remote_author)?;
                if let Some(cursor) = before {
                    primary_change = cursor != self.workspace.primary().cursor()?;
                }
                value
            }
        };
        Ok(Outcome {
            value,
            primary_change,
            child_change,
        })
    }

    fn document_request(
        &mut self,
        request: &Request,
        remote_actor: Option<workspace::Actor>,
        remote_author: Option<&str>,
    ) -> Result<Value> {
        let method = request.method;
        ensure!(
            method != Method::WorkspaceRecord,
            "permission_denied: service records are not a public mutation method"
        );
        let mut input = request.params.clone();
        if let Some(root) = self.local_root
            && matches!(method, Method::DocumentOpen | Method::DocumentRename)
        {
            validate_source_path(root, string(&input, "path")?)?;
        }
        if method == Method::AnnotationCreate {
            input
                .as_object_mut()
                .context("invalid_params: object expected")?
                .remove("semantic");
            if let Some(saved) = self.workspace.primary().retry_annotation(&input)? {
                return Ok(saved);
            }
            self.projection().attach_semantic_selector(&mut input)?;
        }
        let annotation_document_filter = if method == Method::AnnotationList {
            input["document_id"].as_str().map(str::to_owned)
        } else {
            None
        };
        if method == Method::AnnotationList
            && let Some(object) = input.as_object_mut()
        {
            object.remove("document_id");
        }
        let pinned = input["version"].as_str().map(str::to_owned);
        let local = match self.local_root {
            Some(_) => input["author"].is_null(),
            None => input["author"]
                .as_str()
                .is_some_and(|author| author.starts_with("uid:")),
        };
        let actor = remote_actor.unwrap_or_else(|| self.workspace.primary().local_actor());
        let local_name = local.then(|| actor.name.clone());
        let author = remote_author.or(local_name.as_deref());
        let mut result = if method == Method::AnnotationCreate {
            let mut documents = if input["semantic"].is_null() {
                Vec::new()
            } else {
                self.projection().parsed_documents(None)?
            };
            self.workspace.primary_mut().request_with_receipt(
                method,
                input,
                author,
                actor,
                |value| {
                    for d in &mut documents {
                        d.version = string(value, "version")?.to_owned();
                    }
                    Projection::enrich_with_documents(value, &documents)
                },
            )?
        } else {
            self.workspace.primary_mut().request_with_receipt(
                method,
                input,
                author,
                actor,
                |_| Ok(()),
            )?
        };
        if matches!(
            method,
            Method::AnnotationRead
                | Method::AnnotationResolve
                | Method::AnnotationReply
                | Method::AnnotationRebind
                | Method::AnnotationSetStatus
        ) {
            self.projection().enrich_annotation(&mut result)?;
        } else if method == Method::AnnotationList
            && let Some(items) = result["annotations"].as_array_mut()
        {
            let documents = self.projection().parsed_documents(pinned.as_deref())?;
            for item in items.iter_mut() {
                Projection::enrich_with_documents(item, &documents)?;
            }
            if let Some(document) = annotation_document_filter {
                items.retain(|a| {
                    a["original"]["document_id"].as_str() == Some(document.as_str())
                        || ["resolution", "semantic_resolution"].iter().any(|key| {
                            a[*key]["targets"].as_array().is_some_and(|targets| {
                                targets
                                    .iter()
                                    .any(|t| t["document_id"].as_str() == Some(document.as_str()))
                            })
                        })
                });
            }
        }
        Ok(result)
    }
}

impl Projection<'_> {
    pub(super) fn parse_document(
        &self,
        document: &workspace::DocumentView,
    ) -> Result<ParsedDocument> {
        self.semantics.extract(
            &document.id.to_string(),
            document.path_str()?,
            &document.version.to_string(),
            &document.text(),
        )
    }

    pub(super) fn parsed_documents(&self, version: Option<&str>) -> Result<Vec<ParsedDocument>> {
        self.workspace
            .primary()
            .documents(version)?
            .into_iter()
            .map(|d| self.parse_document(&d))
            .collect()
    }

    pub(super) fn attach_semantic_selector(&self, input: &mut Value) -> Result<()> {
        let document = self.workspace.primary().document(
            string(input, "document_id")?,
            Some(string(input, "version")?),
        )?;
        let parsed = self.parse_document(&document)?;
        let selector = semantic::selector(
            &parsed,
            string(input, "op_id")?,
            coordinates::selection(input)?,
            input["intent"].as_str().unwrap_or("fragment"),
            input["part"].as_str().unwrap_or("declaration"),
        )?;
        // Semantic evidence is extracted by this host, never trusted from
        // agent/client-supplied hashes or parser node identities.
        input["semantic"] = serde_json::to_value(selector)?;
        Ok(())
    }

    pub(super) fn enrich_annotation(&self, annotation: &mut Value) -> Result<()> {
        if annotation["semantic"].is_null() {
            return Ok(());
        }
        let documents = self.parsed_documents(Some(string(annotation, "version")?))?;
        Self::enrich_with_documents(annotation, &documents)
    }

    pub(super) fn enrich_with_documents(
        annotation: &mut Value,
        documents: &[ParsedDocument],
    ) -> Result<()> {
        if annotation["semantic"].is_null() {
            return Ok(());
        }
        let selector: SemanticSelector = serde_json::from_value(annotation["semantic"].clone())
            .context("invalid_semantic_record: unsupported annotation selector")?;
        let explicit = annotation["resolution"]["claim_ids"]
            .as_array()
            .is_some_and(|v| !v.is_empty());
        if explicit {
            annotation["semantic_resolution"] = json!({"status":annotation["resolution"]["status"],
                "targets":annotation["resolution"]["targets"],"method":"explicit_binding_claim",
                "confidence":if annotation["resolution"]["status"]=="ambiguous"{"ambiguous"}else{"confirmed"},
                "symbol_id":selector.symbol_id,"semantic_equivalence_proven":false});
        } else {
            annotation["semantic_resolution"] =
                semantic::resolve(&selector, documents, &annotation["resolution"]);
        }
        Ok(())
    }
}
