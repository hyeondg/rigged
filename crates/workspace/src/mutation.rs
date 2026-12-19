use super::*;

pub(super) enum MutationOrigin<'a> {
    System,
    Actor {
        actor: Actor,
        display_author: Option<&'a str>,
    },
    Agent {
        actor: Actor,
        run_id: RunId,
    },
    Review {
        actor: Actor,
        approval: &'a review::Approval<'a>,
    },
    Integration {
        actor: Actor,
        run_id: Option<RunId>,
        approval: &'a integration::Approval<'a>,
    },
}

pub(super) struct AppliedMutation {
    pub result: Value,
    pub authored: Transition<Version>,
}

impl WorkspaceSession<'_> {
    pub(super) fn commit_operation(
        &self,
        method: Method,
        input: &Value,
        origin: MutationOrigin<'_>,
        request_hash: &str,
        applied: &AppliedMutation,
    ) -> Result<(Delta, Value)> {
        let op_id = string(input, "op_id")?;
        let (actor, mut run_id, mut task_id) = match origin {
            MutationOrigin::System => (None, None, None),
            MutationOrigin::Actor { actor, .. } | MutationOrigin::Review { actor, .. } => {
                (Some(actor), None, None)
            }
            MutationOrigin::Agent { actor, run_id } => (Some(actor), Some(run_id), None),
            MutationOrigin::Integration {
                actor,
                run_id,
                approval,
            } => {
                let task_id = approval.candidate["draft"]["task_id"]
                    .as_str()
                    .map(|id| TaskId::parse(id, "task_id"))
                    .transpose()?;
                (Some(actor), run_id, task_id)
            }
        };
        let result = &applied.result;
        let record = &input["value"];
        let (file, annotation) = match method {
            Method::WorkspaceRecord if input["namespace"] == "assignments" => {
                task_id = Some(TaskId::parse(string(input, "record_id")?, "record_id")?);
                (
                    record["document_id"].as_str(),
                    record["annotation_id"].as_str(),
                )
            }
            Method::WorkspaceRecord => {
                task_id = record["task_id"]
                    .as_str()
                    .map(|id| TaskId::parse(id, "task_id"))
                    .transpose()?;
                run_id = record["run_id"]
                    .as_str()
                    .map(|id| RunId::parse(id, "run_id"))
                    .transpose()?;
                (None, None)
            }
            Method::AnnotationRebind => (
                input["document_id"].as_str(),
                result["annotation_id"].as_str(),
            ),
            _ => (
                result["document_id"]
                    .as_str()
                    .or_else(|| result["original"]["document_id"].as_str()),
                result["annotation_id"].as_str(),
            ),
        };
        let file_id = file
            .map(|id| DocumentId::parse(id, "file_id"))
            .transpose()?;
        let annotation_id = annotation
            .map(|id| AnnotationId::parse(id, "annotation_id"))
            .transpose()?;
        let delta_id = thread::delta_id(self.id(), op_id);
        // The operation cannot include the frontiers of its own commit.
        let record = json!({
            "delta_id": delta_id,
            "method": method,
            "actor": actor,
            "run_id": run_id,
            "task_id": task_id,
            "file_id": file_id,
            "annotation_id": annotation_id,
            "authored":applied.authored,
        });
        insert_record(
            &self.doc,
            "operations",
            op_id,
            &json!({
                "method": method,
                "request_hash": request_hash,
                "replica_id": self.store.replica_id,
                "thread_id": self.id(),
                "delta": record,
                "document_id": input.get("document_id"),
                "origin": optional_string(input, "origin")?.unwrap_or("editor/unknown"),
            }),
        )?;
        self.doc
            .commit_with(CommitOptions::new().origin("teammates/meta"));
        let delta = Delta {
            delta_id,
            method,
            actor,
            run_id,
            task_id,
            file_id,
            annotation_id,
            transition: Transition {
                before: self.last_publication().clone(),
                after: Identifier::publication(
                    Version::new(self.id(), self.current_frontiers()),
                    self.last_publication()
                        .revision()
                        .checked_add(1)
                        .context("storage: revision overflow")?,
                ),
            },
        };
        delta.validate_transitions(&self.doc, self.origin().frontiers(), &applied.authored)?;
        Ok((delta, record))
    }
}

pub(super) struct Capture<'a> {
    document: DocumentId,
    frontiers: Frontiers,
    range: Range<usize>,
    client: bool,
    hash: Option<&'a str>,
    quote: Option<&'a str>,
}

impl<'a> Capture<'a> {
    fn parse(input: &'a Value) -> Result<Self> {
        Ok(Self {
            document: DocumentId::parse(string(input, "document_id")?, "document_id")?,
            frontiers: protocol::decode_frontiers(string(input, "frontiers")?)?,
            range: coordinates::selection(input)?,
            client: input.get("_client").is_some(),
            hash: optional_string(input, "source_hash")?,
            quote: optional_string(input, "quote")?,
        })
    }

    pub(super) fn resolve(self, thread: &ThreadView<'_>) -> Result<AnchoredRange> {
        let historical = thread.checkout(&self.frontiers)?;
        let id = self.document.to_string();
        let original = thread.original_range(&historical, &id, self.range)?;
        if self.client && original.bytes.is_empty() {
            bail!("invalid_params: empty selection")
        }
        if let Some(expected) = self.hash
            && thread.projected(&historical, &id)?.content_hash != expected
        {
            bail!("source_mismatch: captured text differs")
        }
        if self.quote.is_some_and(|q| q != original.quote) {
            bail!("source_mismatch: selected quotation differs")
        }
        Ok(original)
    }
}

pub(super) struct Rename<'a> {
    pub document: DocumentId,
    pub path: &'a Path,
    pub observed: Frontiers,
    pub claim_id: ClaimId,
    pub author: String,
}

pub(super) enum EditBase<'a> {
    Frontiers(&'a str),
    Previous(OperationId),
}

pub(super) struct LocalEdit<'a> {
    pub client: ClientId,
    pub sequence: usize,
    pub base: EditBase<'a>,
    pub before: &'a str,
    pub after: &'a str,
    pub edits: Vec<Edit<'a>>,
    pub agent: bool,
}

pub(super) enum TextChange<'a> {
    Retire {
        base: Frontiers,
        operation: OperationId,
    },
    Edit {
        base: Frontiers,
        edits: Vec<Edit<'a>>,
        agent: bool,
    },
    Replace {
        base: Frontiers,
        text: &'a str,
        agent: bool,
    },
    Local(LocalEdit<'a>),
    Undo {
        client: Option<ClientId>,
        redo: bool,
    },
}

pub(super) struct Claim {
    pub annotation: AnnotationId,
    pub claim_id: ClaimId,
    pub author: String,
    pub observed: Frontiers,
}

pub(super) enum Mutation<'a> {
    Open {
        path: &'a Path,
        seed: Option<&'a str>,
    },
    Document {
        id: DocumentId,
        change: TextChange<'a>,
    },
    Rename(Rename<'a>),
    Create {
        capture: Capture<'a>,
        body: &'a str,
        author: String,
        head: Option<&'a str>,
        index: Option<&'a str>,
        semantic: Option<&'a Value>,
    },
    Reply {
        annotation: AnnotationId,
        reply_id: ReplyId,
        author: String,
        body: &'a str,
    },
    Rebind {
        claim: Claim,
        capture: Capture<'a>,
        supersedes: Vec<ClaimId>,
        evidence: Option<&'a Value>,
    },
    Status {
        claim: Claim,
        status: &'a str,
        supersedes: Option<Vec<ClaimId>>,
    },
    Record {
        namespace: &'a str,
        id: &'a str,
        value: &'a Value,
    },
}

fn edits(input: &Value) -> Result<Vec<Edit<'_>>> {
    input
        .get("edits")
        .context("invalid_params: missing edits")?
        .as_array()
        .context("invalid_params: invalid edit list")?
        .iter()
        .map(|edit| {
            Ok(Edit {
                range: coordinates::selection(edit)?,
                replacement: string(edit, "text")?,
            })
        })
        .collect()
}

impl<'a> Mutation<'a> {
    pub(super) fn base(&self) -> Option<&Frontiers> {
        match self {
            Self::Document {
                change:
                    TextChange::Retire { base, .. }
                    | TextChange::Edit { base, .. }
                    | TextChange::Replace { base, .. },
                ..
            } => Some(base),
            Self::Create { capture, .. } => Some(&capture.frontiers),
            Self::Rename(rename) => Some(&rename.observed),
            Self::Rebind { claim, .. } | Self::Status { claim, .. } => Some(&claim.observed),
            // Local edits resolve their predecessor in the client's private chain.
            _ => None,
        }
    }

    pub(super) fn parse(method: Method, input: &'a Value, head: &Frontiers) -> Result<Self> {
        let operation = string(input, "op_id")?;
        let document = || DocumentId::parse(string(input, "document_id")?, "document_id");
        let annotation = || AnnotationId::parse(string(input, "annotation_id")?, "annotation_id");
        let observed = || match optional_string(input, "observed_frontiers")? {
            Some(token) => protocol::decode_frontiers(token),
            None => Ok(head.clone()),
        };
        let claim = || -> Result<_> {
            Ok(Claim {
                annotation: annotation()?,
                claim_id: ClaimId::parse(operation, "op_id")?,
                author: author(input)?,
                observed: observed()?,
            })
        };
        let base = || protocol::decode_frontiers(string(input, "base_frontiers")?);
        let agent = || {
            optional_string(input, "origin")
                .map(|origin| origin.is_some_and(|s| s.starts_with("agent")))
        };
        Ok(match method {
            Method::DocumentOpen => Self::Open {
                path: Path::new(string(input, "path")?),
                seed: optional_string(input, "text")?,
            },
            Method::DocumentRename => Self::Rename(Rename {
                document: document()?,
                path: Path::new(string(input, "path")?),
                observed: observed()?,
                claim_id: ClaimId::parse(operation, "op_id")?,
                author: author(input)?,
            }),
            Method::AnnotationCreate => Self::Create {
                capture: Capture::parse(input)?,
                body: string(input, "body")?,
                author: author(input)?,
                head: optional_string(input, "git_head")?,
                index: optional_string(input, "index")?,
                semantic: input.get("semantic"),
            },
            Method::AnnotationReply => Self::Reply {
                annotation: annotation()?,
                reply_id: ReplyId::parse(operation, "op_id")?,
                author: author(input)?,
                body: string(input, "body")?,
            },
            Method::AnnotationRebind => Self::Rebind {
                claim: claim()?,
                capture: Capture::parse(input)?,
                supersedes: record_ids(input, "supersedes")?,
                evidence: input.get("evidence"),
            },
            Method::AnnotationSetStatus => Self::Status {
                claim: claim()?,
                status: string(input, "status")?,
                supersedes: input
                    .get("supersedes")
                    .map(|_| record_ids(input, "supersedes"))
                    .transpose()?,
            },
            Method::WorkspaceRecord => Self::Record {
                namespace: string(input, "namespace")?,
                id: string(input, "record_id")?,
                value: input
                    .get("value")
                    .context("invalid_params: missing record value")?,
            },
            _ => Self::Document {
                id: document()?,
                change: match method {
                    Method::DocumentRetire => TextChange::Retire {
                        base: base()?,
                        operation: OperationId::parse(operation, "op_id")?,
                    },
                    Method::DocumentEdit => TextChange::Edit {
                        base: base()?,
                        edits: edits(input)?,
                        agent: agent()?,
                    },
                    Method::DocumentReplace => TextChange::Replace {
                        base: base()?,
                        text: string(input, "text")?,
                        agent: agent()?,
                    },
                    Method::DocumentEditLocal => TextChange::Local(LocalEdit {
                        client: ClientId::parse(string(input, "_client")?, "client")?,
                        sequence: integer(input, "sequence")?,
                        base: match (
                            optional_string(input, "previous_op")?,
                            optional_string(input, "base_frontiers")?,
                        ) {
                            (Some(previous), None) => {
                                EditBase::Previous(OperationId::parse(previous, "previous_op")?)
                            }
                            (None, Some(frontiers)) => EditBase::Frontiers(frontiers),
                            _ => bail!("dependency: supply exactly one source"),
                        },
                        before: string(input, "before_hash")?,
                        after: string(input, "after_hash")?,
                        edits: edits(input)?,
                        agent: agent()?,
                    }),
                    Method::DocumentUndo | Method::DocumentRedo => TextChange::Undo {
                        client: input["_client"]
                            .as_str()
                            .map(|id| ClientId::parse(id, "client"))
                            .transpose()?,
                        redo: method == Method::DocumentRedo,
                    },
                    _ => bail!("method_not_found: unsupported workspace mutation {method}"),
                },
            },
        })
    }
}
