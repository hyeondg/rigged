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
    Integration {
        actor: Actor,
        run_id: Option<RunId>,
        approval: &'a integration::Approval<'a>,
    },
}

pub(super) struct Capture<'a> {
    document: DocumentId,
    version: Version,
    range: Range<usize>,
    client: bool,
    hash: Option<&'a str>,
    quote: Option<&'a str>,
}

impl<'a> Capture<'a> {
    fn parse(input: &'a Value) -> Result<Self> {
        Ok(Self {
            document: DocumentId::parse(string(input, "document_id")?, "document_id")?,
            version: Version::parse(string(input, "version")?)?,
            range: coordinates::selection(input)?,
            client: input.get("_client").is_some(),
            hash: optional_string(input, "source_hash")?,
            quote: optional_string(input, "quote")?,
        })
    }

    pub(super) fn resolve(self, thread: &Thread) -> Result<AnchoredRange> {
        let historical = thread.checkout(&self.version)?;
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
    pub observed: Version,
    pub operation: &'a str,
    pub author: String,
}

pub(super) enum EditBase<'a> {
    Version(&'a str),
    Previous(&'a str),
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
        base: Version,
        operation: &'a str,
    },
    Edit {
        base: Version,
        edits: Vec<Edit<'a>>,
        agent: bool,
    },
    Replace {
        base: Version,
        text: &'a str,
        agent: bool,
    },
    Local(LocalEdit<'a>),
    Undo {
        client: Option<ClientId>,
        redo: bool,
    },
}

pub(super) struct Claim<'a> {
    pub annotation: AnnotationId,
    pub operation: &'a str,
    pub author: String,
    pub observed: Version,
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
        operation: &'a str,
        author: String,
        body: &'a str,
    },
    Rebind {
        claim: Claim<'a>,
        capture: Capture<'a>,
        supersedes: Vec<ClaimId>,
        evidence: Option<&'a Value>,
    },
    Status {
        claim: Claim<'a>,
        status: &'a str,
        supersedes: Option<Vec<ClaimId>>,
    },
    Record {
        namespace: &'a str,
        id: &'a str,
        value: &'a Value,
    },
    Import {
        envelope: &'a Value,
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
    pub(super) fn base(&self) -> Option<&Version> {
        match self {
            Self::Document {
                change:
                    TextChange::Retire { base, .. }
                    | TextChange::Edit { base, .. }
                    | TextChange::Replace { base, .. },
                ..
            } => Some(base),
            Self::Create { capture, .. } => Some(&capture.version),
            Self::Rename(rename) => Some(&rename.observed),
            Self::Rebind { claim, .. } | Self::Status { claim, .. } => Some(&claim.observed),
            // Local edits resolve their predecessor in the client's private chain.
            _ => None,
        }
    }

    pub(super) fn parse(method: Method, input: &'a Value, head: &Version) -> Result<Self> {
        let operation = string(input, "op_id")?;
        let document = || DocumentId::parse(string(input, "document_id")?, "document_id");
        let annotation = || AnnotationId::parse(string(input, "annotation_id")?, "annotation_id");
        let observed = || match optional_string(input, "observed_version")? {
            Some(token) => Version::parse(token),
            None => Ok(head.clone()),
        };
        let claim = || -> Result<_> {
            Ok(Claim {
                annotation: annotation()?,
                operation,
                author: author(input)?,
                observed: observed()?,
            })
        };
        let base = || Version::parse(string(input, "base_version")?);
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
                operation,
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
                operation,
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
            Method::WorkspaceImport => Self::Import {
                envelope: input
                    .get("envelope")
                    .context("invalid_params: missing sync envelope")?,
            },
            _ => Self::Document {
                id: document()?,
                change: match method {
                    Method::DocumentRetire => TextChange::Retire {
                        base: base()?,
                        operation,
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
                            optional_string(input, "base_version")?,
                        ) {
                            (Some(previous), None) => EditBase::Previous(previous),
                            (None, Some(version)) => EditBase::Version(version),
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
