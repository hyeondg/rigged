use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use super::{ActorId, DocumentId, ThreadId, WorkspaceId};
use anyhow::{Context, Result, bail, ensure};
use loro::LoroDoc;
use protocol::{AnnotationId, ClaimId, DeltaId, Method, ReplyId, RootId, Version};
use rusqlite::{Connection, params};
use semantic::{ByteRange, SemanticIndex};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::thread_index::ThreadDirectory;
use super::{
    Workspace, checked, hash, parse_uuid, read_map, read_record, string, validate_path,
    validate_text,
};

const MAX_VIEWS: usize = 4;
const MAX_SEEDS: usize = 30;
const MAX_EXPANSION: usize = 100;
const MAX_SOURCES: usize = 16;
const MAX_SEARCH_BYTES: usize = 16 * 1024 * 1024;

enum MemoryQuery {
    File(DocumentId),
    Path(PathBuf),
    Thread,
    Related(String),
}

#[derive(Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum MemoryScope {
    #[default]
    Active,
    Selected,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRequest {
    workspace_id: Option<WorkspaceId>,
    root_id: Option<RootId>,
    thread_id: Option<ThreadId>,
    version: Option<Version>,
    #[serde(default)]
    scope: MemoryScope,
    #[serde(default)]
    threads: Vec<Value>,
    file_id: Option<DocumentId>,
    path: Option<PathBuf>,
    query: Option<String>,
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
    index_revision: Option<String>,
}

#[derive(Default)]
pub(super) struct Memory {
    views: VecDeque<View>,
}

impl Memory {
    fn take(&mut self, thread_id: ThreadId, version: &Version) -> Option<View> {
        let index = self
            .views
            .iter()
            .position(|view| view.thread_id == thread_id && view.version == *version)?;
        self.views.remove(index)
    }

    fn insert(&mut self, view: View) -> Result<&View> {
        if self.views.len() >= MAX_VIEWS {
            self.views.pop_front();
        }
        self.views.push_back(view);
        self.views.back().context("missing Memory view")
    }

    fn most_recent(&self, thread: ThreadId) -> Result<&View> {
        self.views
            .iter()
            .rev()
            .find(|view| view.thread_id == thread)
            .context("missing Memory view")
    }
}

struct View {
    thread_id: ThreadId,
    version: Version,
    through: i64,
    files: HashMap<DocumentId, File>,
    paths: HashMap<PathBuf, BTreeSet<DocumentId>>,
    names: HashMap<OsString, BTreeSet<PathBuf>>,
    discussions: HashMap<AnnotationId, BTreeSet<DocumentId>>,
    actors: HashMap<ActorId, BTreeMap<DocumentId, DeltaId>>,
    discussion_origins: HashMap<AnnotationId, DeltaId>,
    reply_origins: HashMap<ReplyId, DeltaId>,
    search: Option<Search>,
}

#[derive(Default)]
struct File {
    paths: Vec<PathBuf>,
    retired: bool,
    discussions: BTreeSet<AnnotationId>,
    renames: HashMap<PathBuf, DeltaId>,
    created: Option<DeltaId>,
    last_edit: Option<DeltaId>,
    last_integration: Option<DeltaId>,
    last_delta: Option<DeltaId>,
}

#[derive(Serialize)]
struct Excerpt {
    discussion_id: Option<AnnotationId>,
    reply_id: Option<ReplyId>,
    text: String,
}

#[derive(Serialize)]
#[serde(untagged)]
enum SymbolEvidence {
    Direct {
        name: String,
        range: ByteRange,
        definition: bool,
        confidence: &'static str,
    },
    Via {
        name: String,
        range: ByteRange,
        definition: bool,
        confidence: &'static str,
        via_file_id: DocumentId,
        via_range: ByteRange,
    },
}

#[derive(Default)]
struct Hit {
    score: f64,
    reasons: BTreeSet<&'static str>,
    excerpt: Option<Excerpt>,
    symbol: Option<SymbolEvidence>,
    delta: Option<DeltaId>,
}

type Hits = BTreeMap<DocumentId, Hit>;

impl Workspace {
    /// Queries indexed history across threads using the requested scope.
    ///
    /// Use [`Method::MemoryForFile`] with a file ID or path, [`Method::MemoryForThread`]
    /// for thread history, or [`Method::MemoryRelated`] with a nonblank `query`.
    ///
    /// # Errors
    ///
    /// Fails if the query shape does not match the method, the requested scope
    /// or pagination cursor is invalid, or history cannot be loaded.
    pub fn memory(
        &mut self,
        method: Method,
        input: &Value,
        semantics: &SemanticIndex,
    ) -> Result<Value> {
        let input = if input.is_null() {
            json!({})
        } else {
            input.clone()
        };
        super::validate_ids(&input)?;
        let request: WireRequest =
            serde_json::from_value(input).context("invalid_params: malformed Memory request")?;
        ensure!(
            request
                .workspace_id
                .as_ref()
                .is_none_or(|id| *id == self.primary.context.workspace_id),
            "workspace_mismatch: wrong Workspace"
        );
        ensure!(
            request
                .root_id
                .as_ref()
                .is_none_or(|id| *id == self.primary.root_id()),
            "root_mismatch: unknown root"
        );
        let scope = request.scope;
        ensure!(
            (scope == MemoryScope::Active && request.threads.is_empty())
                || (scope == MemoryScope::Selected
                    && (1..MAX_VIEWS).contains(&request.threads.len())),
            "invalid_params: select active or supply 1-3 additional pinned Threads with selected"
        );
        let query = match (method, request.file_id, request.path, request.query) {
            (Method::MemoryForFile, Some(id), None, None) => MemoryQuery::File(id),
            (Method::MemoryForFile, None, Some(path), None) => {
                validate_path(&path)?;
                MemoryQuery::Path(path)
            }
            (Method::MemoryForThread, None, None, None) => MemoryQuery::Thread,
            (Method::MemoryRelated, None, None, Some(text)) if !text.trim().is_empty() => {
                validate_text(&text, 4096, "query")?;
                MemoryQuery::Related(text)
            }
            _ => bail!(
                "invalid_params: expected file_id or path for file lookup, query for related search"
            ),
        };
        ensure!(
            request.offset == 0 || request.version.is_some(),
            "invalid_params: pin the version before paging"
        );
        let active = request
            .thread_id
            .unwrap_or_else(|| self.primary.primary_thread_id());
        let version = match request.version {
            Some(version) => version,
            None => self.thread_by_id(active)?.snapshot.version().clone(),
        };
        let revision = hash(&serde_json::to_vec(&semantics.status())?);
        ensure!(
            request.index_revision.is_none_or(|value| value == revision),
            "resnapshot: parser configuration changed"
        );
        let mut threads = Vec::with_capacity(1 + request.threads.len());
        threads.push((active, version.clone()));
        for entry in request.threads {
            ensure!(
                entry.as_object().is_some_and(|fields| fields.len() == 2),
                "invalid_params: expected only thread_id and version"
            );
            let thread_id = ThreadId::parse(string(&entry, "thread_id")?, "thread_id")?;
            let version = Version::parse(string(&entry, "version")?)?;
            threads.push((thread_id, version));
        }
        let mut selected = BTreeSet::new();
        let mut results = Vec::new();
        let mut coverage = Vec::new();
        let mut ambiguous = false;
        for (thread_id, version) in threads {
            ensure!(
                selected.insert(thread_id),
                "invalid_params: duplicate Thread"
            );
            let view = self.memory_view(
                thread_id,
                version,
                matches!(query, MemoryQuery::Related(_)).then_some((semantics, &revision)),
            )?;
            let mut report =
                json!({"thread_id":view.thread_id, "version":view.version,"through":view.through});
            let hits = match &query {
                MemoryQuery::Thread => view
                    .files
                    .keys()
                    .map(|id| (*id, Hit::exact("binding")))
                    .collect(),
                MemoryQuery::File(id) => view.exact(Some(*id), None),
                MemoryQuery::Path(path) => view.exact(None, Some(path)),
                MemoryQuery::Related(text) => view.related(text.trim(), &mut report)?,
            };
            if matches!(query, MemoryQuery::File(_) | MemoryQuery::Path(_)) {
                ambiguous |= hits.len() > 1
                    || hits
                        .keys()
                        .any(|id| view.files.get(id).is_some_and(|file| file.paths.len() > 1));
            }
            coverage.push(report);
            for (id, hit) in hits {
                results.push((view.thread_id, id, hit));
            }
        }
        if matches!(query, MemoryQuery::Path(_))
            && let Some((_, first, _)) = results.first()
        {
            ambiguous |= results.iter().any(|(_, id, _)| id != first);
        }
        results.sort_by(|(left, a, first), (right, b, second)| {
            second
                .score
                .total_cmp(&first.score)
                .then_with(|| (left != &active).cmp(&(right != &active)))
                .then_with(|| (left, a).cmp(&(right, b)))
        });
        let count = results.len();
        ensure!(
            request.offset <= count,
            "invalid_params: invalid Memory offset"
        );
        let mut items = Vec::new();
        for (thread, id, hit) in results
            .into_iter()
            .skip(request.offset)
            .take(request.limit.unwrap_or(10).clamp(1, 30))
        {
            items.push(self.memory_item(thread, id, hit)?);
        }
        let next = request.offset + items.len();
        checked(
            json!({"workspace_id":self.primary.context.workspace_id,"root_id":self.primary.root_id(),"thread_id":active,
            "version":version,"scope":scope,"coverage":coverage,"index_revision":revision,"ambiguous":ambiguous,
            "items":items,"next":next,"done":next == count}),
        )
    }

    fn memory_item(&mut self, thread: ThreadId, id: DocumentId, hit: Hit) -> Result<Value> {
        let view = self.memory.most_recent(thread)?;
        let file = view.files.get(&id).context("missing Memory file")?;
        let mut item = json!({"thread_id":thread,"version":view.version,"file_id":id,
                "path":file.paths.first(),"path_candidates":file.paths,"retired":file.retired,
                "match":hit.reasons,"score":hit.score,"excerpt":hit.excerpt,"symbol":hit.symbol,
                "discussion_ids":file.discussions.iter().take(MAX_SOURCES).collect::<Vec<_>>(),
                "more_discussions":file.discussions.len()>MAX_SOURCES});
        let version = view.version.clone();
        let message = hit.excerpt.as_ref().and_then(|excerpt| {
            if let Some(reply) = excerpt.reply_id {
                view.reply_origins.get(&reply)
            } else {
                view.discussion_origins.get(&excerpt.discussion_id?)
            }
        });
        let through = view.through;
        let citations = [
            hit.delta,
            message.copied(),
            file.last_delta,
            file.last_edit,
            file.last_integration,
            file.created,
        ];
        let branch = self.thread_by_id(thread)?;
        let doc = branch.checkout(&version)?;
        let document = branch.projected(&doc, &id.to_string())?;
        item["content_hash"] = document.content_hash.clone().into();
        let mut spans = branch.threads_in(&id.to_string(), &version, 0..document.rope().len())?;
        item["more_spans"] = (spans.len() > MAX_SOURCES).into();
        spans.truncate(MAX_SOURCES);
        item["spans"] = serde_json::to_value(spans)?;
        let mut evidence = Vec::new();
        let mut seen = BTreeSet::new();
        for delta in citations.into_iter().flatten() {
            if seen.insert(delta) {
                evidence.push(branch.memory_citation(&delta.to_string(), &doc, through)?);
            }
        }
        item["evidence"] = evidence.into();
        Ok(item)
    }

    fn memory_view(
        &mut self,
        thread_id: ThreadId,
        version: Version,
        search: Option<(&SemanticIndex, &str)>,
    ) -> Result<&View> {
        let mut view = match self.memory.take(thread_id, &version) {
            Some(view) => view,
            None => {
                let branch = self.thread_by_id(thread_id)?;
                let through = branch.history_bound(&version)?;
                View::replay(branch, version, through)?
            }
        };
        if let Some((semantics, revision)) = search
            && view
                .search
                .as_ref()
                .is_none_or(|index| index.revision != revision)
        {
            let branch = self.thread_by_id(view.thread_id)?;
            view.search = Some(Search::build(branch, &view, semantics, revision)?);
        }
        self.memory.insert(view)
    }
}

impl super::Thread {
    fn memory_citation(&self, delta: &str, doc: &LoroDoc, through: i64) -> Result<Value> {
        let (origin, version, source, metadata): (String, String, String, String) =
            self.connection.query_row(
                "SELECT d.thread_id,c.after_version,d.source,d.metadata FROM thread_deltas d
             JOIN workspace_changes c ON c.sequence=d.change_sequence
             JOIN thread_history_entries e USING(delta_id)
             WHERE d.delta_id=? AND e.thread_id=? AND e.sequence<=?",
                params![delta, self.id().to_string(), through],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
        // Inherited checkpoints keep the origin's version namespace. Only use
        // frontiers present in this pinned descendant, never the parent's head.
        let origin = ThreadId::parse(&origin, "thread_id")?;
        let scope = self.scope_for_thread(origin);
        let checkpoint = doc.fork_at(&Version::parse(&version)?.into_checked_frontiers(scope)?)?;
        let mut metadata: Value = serde_json::from_str(&metadata)?;
        super::actor::upgrade(&mut metadata)?;
        let file = string(&metadata, "file_id")?;
        let document = super::Document::project(&checkpoint, file, None)?;
        let integration = self.integration_id(delta)?;
        Ok(
            json!({"thread_id":origin,"version":version,"path":document.path,"file_id":file,"delta_id":delta,"candidate_id":integration,
            "source":source,"method":metadata["method"],"discussion_id":metadata["discussion_id"],
            "actor":metadata["actor"],"actor_id":metadata["actor"]["id"]}),
        )
    }
}

impl View {
    fn replay(workspace: &super::Thread, version: Version, through: i64) -> Result<Self> {
        let doc = workspace.checkout(&version)?;
        let mut view = Self {
            thread_id: workspace.id(),
            version,
            through,
            files: HashMap::new(),
            paths: HashMap::new(),
            names: HashMap::new(),
            discussions: HashMap::new(),
            actors: HashMap::new(),
            discussion_origins: HashMap::new(),
            reply_origins: HashMap::new(),
            search: None,
        };
        for (id, record) in read_map::<DocumentId>(&doc, "documents")? {
            let document = workspace.projected(&doc, &id.to_string())?;
            view.paths
                .entry(string(&record, "path")?.into())
                .or_default()
                .insert(id);
            let file = File {
                paths: document.path_candidates.clone(),
                retired: document.retired,
                ..File::default()
            };
            view.files.insert(id, file);
        }
        let mut renames = HashMap::new();
        for (operation, rename) in read_map::<ClaimId>(&doc, "renames")? {
            let id = DocumentId::parse(string(&rename, "document_id")?, "document_id")?;
            let path = Path::new(string(&rename, "path")?);
            if view.files.contains_key(&id) {
                view.paths.entry(path.into()).or_default().insert(id);
                if let Some(delta) = operation_delta(&doc, &operation.to_string())? {
                    renames.insert(delta, (id, path.to_owned()));
                }
            }
        }
        let mut replies = HashMap::new();
        for (operation, reply) in read_map::<ReplyId>(&doc, "replies")? {
            if let Some(delta) = operation_delta(&doc, &operation.to_string())? {
                replies.insert(
                    delta,
                    (
                        operation,
                        AnnotationId::parse(string(&reply, "annotation_id")?, "annotation_id")?,
                    ),
                );
            }
        }
        for path in view.paths.keys() {
            if path.components().count() > 1
                && let Some(name) = path.file_name()
            {
                view.names
                    .entry(name.into())
                    .or_default()
                    .insert(path.clone());
            }
        }
        for (id, note) in read_map::<AnnotationId>(&doc, "annotations")? {
            view.link_discussion(
                DocumentId::parse(string(&note["original"], "document_id")?, "document_id")?,
                id,
            )?;
        }
        for (file, discussion) in ThreadDirectory::historical(&doc)?.associations() {
            view.link_discussion(file, discussion)?;
        }
        let mut statement = workspace.connection.prepare(
            "SELECT d.delta_id,json_extract(d.metadata,'$.method'),json_extract(d.metadata,'$.file_id'),
                    json_extract(d.metadata,'$.actor'),json_extract(d.metadata,'$.discussion_id'),i.candidate_id
             FROM thread_history_entries e JOIN thread_deltas d USING(delta_id) LEFT JOIN integrations i USING(delta_id)
             WHERE e.thread_id=? AND e.sequence<=? ORDER BY e.sequence",
        )?;
        let mut rows = statement.query(params![view.thread_id.to_string(), through])?;
        while let Some(row) = rows.next()? {
            let Some(id) = row.get::<_, Option<String>>(2)? else {
                continue;
            };
            let id = DocumentId::parse(&id, "file_id")?;
            let Some(file) = view.files.get_mut(&id) else {
                continue;
            };
            let delta = DeltaId::parse(row.get_ref(0)?.as_str()?, "delta_id")?;
            let method = Method::from_wire(row.get_ref(1)?.as_str()?);
            if let Some((target, path)) = renames.remove(&delta)
                && target == id
            {
                file.renames.insert(path, delta);
            }
            if let Some(discussion) = row.get::<_, Option<String>>(4)? {
                let discussion = AnnotationId::parse(&discussion, "discussion_id")?;
                if method == Method::AnnotationCreate {
                    view.discussion_origins.insert(discussion, delta);
                } else if method == Method::AnnotationReply
                    && let Some((reply, target)) = replies.remove(&delta)
                    && target == discussion
                {
                    view.reply_origins.insert(reply, delta);
                }
            }
            if method == Method::DocumentOpen && file.created.is_none() {
                file.created = Some(delta);
            }
            if method.is_document() {
                file.last_edit = Some(delta);
            }
            if let Some(record) = row.get_ref(3)?.as_str_or_null()? {
                let actor: super::Actor = serde_json::from_str(record)?;
                view.actors.entry(actor.id).or_default().insert(id, delta);
            }
            if row.get_ref(5)?.as_str_or_null()?.is_some() {
                file.last_integration = Some(delta);
            }
            file.last_delta = Some(delta);
        }
        Ok(view)
    }

    fn link_discussion(&mut self, file: DocumentId, discussion: AnnotationId) -> Result<()> {
        self.files
            .get_mut(&file)
            .context("missing discussion file")?
            .discussions
            .insert(discussion);
        self.discussions.entry(discussion).or_default().insert(file);
        Ok(())
    }

    fn exact(&self, file_id: Option<DocumentId>, path: Option<&Path>) -> Hits {
        let mut hits = Hits::new();
        if let Some(id) = file_id
            && self.files.contains_key(&id)
        {
            hits.insert(id, Hit::exact("file_id"));
        }
        if let Some(path) = path
            && let Some(ids) = self.paths.get(path)
        {
            for id in ids {
                if let Some(file) = self.files.get(id) {
                    let reason = if file.retired {
                        "retired_path"
                    } else if file.paths.iter().any(|candidate| candidate == path) {
                        "current_path"
                    } else {
                        "historical_path"
                    };
                    hits.insert(
                        *id,
                        Hit {
                            delta: file.renames.get(path).cloned(),
                            ..Hit::exact(reason)
                        },
                    );
                }
            }
        }
        hits
    }
}

fn operation_delta(doc: &LoroDoc, operation: &str) -> Result<Option<DeltaId>> {
    read_record(doc, "operations", operation)?
        .and_then(|record| {
            record["delta"]["delta_id"]
                .as_str()
                .map(|id| DeltaId::parse(id, "delta_id"))
        })
        .transpose()
}

impl Hit {
    fn exact(reason: &'static str) -> Self {
        Self {
            score: 3.0 / 61.0,
            reasons: BTreeSet::from([reason]),
            ..Self::default()
        }
    }
}

struct Search {
    revision: String,
    corpus: Connection,
    symbols: BTreeMap<String, BTreeMap<DocumentId, SymbolOccurrence>>,
    by_file: BTreeMap<DocumentId, BTreeSet<String>>,
    indexed: usize,
    definitions: usize,
    references: usize,
    truncated: bool,
}

enum SymbolOccurrence {
    Definition(ByteRange),
    Reference(ByteRange),
}

impl SymbolOccurrence {
    fn range(&self) -> &ByteRange {
        match self {
            Self::Definition(range) | Self::Reference(range) => range,
        }
    }

    fn is_definition(&self) -> bool {
        matches!(self, Self::Definition(_))
    }
}

impl Search {
    fn build(
        workspace: &super::Thread,
        view: &View,
        semantics: &SemanticIndex,
        revision: &str,
    ) -> Result<Self> {
        // FTS5's BM25 statistics are corpus-wide. A WHERE clause on a shared
        // index would still let another branch influence the ranking.
        let mut search = Self {
            revision: revision.into(),
            corpus: Connection::open_in_memory()?,
            symbols: BTreeMap::new(),
            by_file: BTreeMap::new(),
            indexed: 0,
            definitions: 0,
            references: 0,
            truncated: false,
        };
        search.corpus.execute_batch(
            "CREATE VIRTUAL TABLE evidence USING fts5(file_id UNINDEXED, discussion_id UNINDEXED,
                reply_id UNINDEXED, path, body, tokenize='unicode61');",
        )?;
        let version = view.version.to_string();
        let doc = workspace.checkout(&view.version)?;
        let mut budget = MAX_SEARCH_BYTES;
        let transaction = search.corpus.transaction()?;
        {
            let mut insert = transaction.prepare("INSERT INTO evidence VALUES(?,?,?,?,?)")?;
            let mut ids = view.files.keys().collect::<Vec<_>>();
            ids.sort();
            for id in ids {
                let file = workspace.projected(&doc, &id.to_string())?;
                if file.retired {
                    continue;
                }
                let path = file.path_str()?;
                let size = file.rope().len() + path.len();
                if size > budget {
                    search.truncated = true;
                    continue;
                }
                budget -= size;
                let text = file.snapshot().text();
                insert.execute(params![
                    id.to_string(),
                    None::<String>,
                    None::<String>,
                    path,
                    text
                ])?;
                search.indexed += 1;
                if file.path_candidates.len() != 1 {
                    continue;
                }
                // Child syntax uses startup grammar rules without inheriting a
                // live editor's per-document language override or LSP state.
                let key = if workspace.child_id().is_some() {
                    protocol::stable_uuid("semantic-file", format!("{}/{}", view.thread_id, id))
                        .to_string()
                } else {
                    id.to_string()
                };
                let parsed = semantics.extract(&key, path, &version, &text)?;
                if parsed.coverage["complete"] != true {
                    continue;
                }
                search.definitions += 1;
                search.references += usize::from(parsed.coverage["references_configured"] == true);
                let mut record = |name: &str, occurrence: SymbolOccurrence| {
                    if name.is_empty() || name.len() > 512 {
                        return;
                    }
                    search.by_file.entry(*id).or_default().insert(name.into());
                    search
                        .symbols
                        .entry(name.into())
                        .or_default()
                        .entry(*id)
                        .or_insert(occurrence);
                };
                for symbol in &parsed.occurrences {
                    if symbol.parse_quality == "complete"
                        && let Some(range) = &symbol.name_range
                    {
                        record(&symbol.name, SymbolOccurrence::Definition(range.clone()));
                        if let Some(parent) = &symbol.parent_name {
                            record(
                                &format!("{parent}::{}", symbol.name),
                                SymbolOccurrence::Definition(range.clone()),
                            );
                        }
                    }
                }
                for reference in &parsed.references {
                    let range = &reference.range;
                    if let Some(name) = coordinates::slice(&text, range) {
                        record(name, SymbolOccurrence::Reference(range.clone()));
                    }
                }
            }
            for namespace in ["annotations", "replies"] {
                for (key, message) in super::read_wire_map(&doc, namespace)? {
                    let discussion = string(&message, "annotation_id")?;
                    let body = string(&message, "body")?;
                    let reply = (namespace == "replies").then_some(key);
                    for id in view
                        .discussions
                        .get(&AnnotationId::parse(discussion, "annotation_id")?)
                        .into_iter()
                        .flatten()
                    {
                        if view.files.get(id).is_none_or(|file| file.retired) {
                            continue;
                        }
                        if body.len() > budget {
                            search.truncated = true;
                            continue;
                        }
                        budget -= body.len();
                        insert.execute(params![
                            id.to_string(),
                            discussion,
                            reply,
                            None::<String>,
                            body
                        ])?;
                    }
                }
            }
        }
        transaction.commit()?;
        Ok(search)
    }

    fn lexical(&self, query: &str, hits: &mut Hits) -> Result<bool> {
        // Treat user input as text, including quotes, operators and Rust paths.
        let terms = query
            .split(|character: char| !character.is_alphanumeric())
            .filter(|part| !part.is_empty())
            .take(33)
            .collect::<Vec<_>>();
        if terms.is_empty() {
            return Ok(false);
        }
        let expression = terms
            .iter()
            .take(32)
            .map(|part| format!("\"{part}\""))
            .collect::<Vec<_>>()
            .join(" OR ");
        let mut statement = self.corpus.prepare(
            "SELECT file_id,discussion_id,reply_id,snippet(evidence,-1,'','',' … ',18)
             FROM evidence WHERE evidence MATCH ? ORDER BY rank,file_id,rowid LIMIT ?",
        )?;
        let mut rows = statement.query(params![expression, i64::try_from(MAX_EXPANSION + 1)?])?;
        let mut rank = 0;
        let mut scanned = 0;
        while let Some(row) = rows.next()? {
            scanned += 1;
            if scanned > MAX_EXPANSION {
                return Ok(true);
            }
            let id = DocumentId::parse(row.get_ref(0)?.as_str()?, "file_id")?;
            if hits.get(&id).is_some_and(|hit| hit.excerpt.is_some()) {
                continue;
            }
            rank += 1;
            if rank > MAX_SEEDS {
                return Ok(true);
            }
            let hit = hits.entry(id).or_default();
            let discussion: Option<String> = row.get(1)?;
            let reply: Option<String> = row.get(2)?;
            let body = row
                .get_ref(3)?
                .as_str()?
                .chars()
                .take(320)
                .collect::<String>();
            hit.score += 1.0 / (60 + rank) as f64;
            hit.reasons.insert(if reply.is_some() {
                "reply"
            } else if discussion.is_some() {
                "discussion"
            } else {
                "text"
            });
            hit.excerpt = Some(Excerpt {
                discussion_id: discussion.map(AnnotationId::try_from).transpose()?,
                reply_id: reply.map(ReplyId::try_from).transpose()?,
                text: body,
            });
        }
        Ok(terms.len() > 32)
    }

    fn expand(&self, hits: &mut Hits) -> bool {
        let mut seeds = hits
            .iter()
            .map(|(file, hit)| (*file, hit.score))
            .collect::<Vec<_>>();
        seeds.sort_by(|(a, first), (b, second)| second.total_cmp(first).then_with(|| a.cmp(b)));
        let mut visited = 0;
        for (seed, score) in seeds.iter().take(MAX_SEEDS) {
            for name in self.by_file.get(seed).into_iter().flatten() {
                let Some(edges) = self.symbols.get(name) else {
                    continue;
                };
                let Some(source) = edges.get(seed) else {
                    continue;
                };
                for (id, target) in edges {
                    visited += 1;
                    if visited > MAX_EXPANSION {
                        return true;
                    }
                    if target.is_definition() == source.is_definition() || hits.contains_key(id) {
                        continue;
                    }
                    let candidate = Hit {
                        score: score * 0.5,
                        reasons: BTreeSet::from(["symbol_candidate"]),
                        symbol: Some(SymbolEvidence::Via {
                            name: name.clone(),
                            via_file_id: *seed,
                            via_range: source.range().clone(),
                            range: target.range().clone(),
                            confidence: "name_only",
                            definition: target.is_definition(),
                        }),
                        ..Hit::default()
                    };
                    hits.insert(*id, candidate);
                }
            }
        }
        seeds.len() > MAX_SEEDS
    }
}

impl View {
    fn related(&self, query: &str, report: &mut Value) -> Result<Hits> {
        let search = self.search.as_ref().context("missing search index")?;
        let path = Path::new(query);
        let query_id = parse_uuid(query, "id").ok();
        let annotation = query_id.map(AnnotationId::from);
        let mut hits = self.exact(
            query_id.map(DocumentId::from),
            validate_path(path).is_ok().then_some(path),
        );
        for path in self.names.get(OsStr::new(query)).into_iter().flatten() {
            for (id, mut hit) in self.exact(None, Some(path)) {
                hit.reasons.insert("filename");
                hits.entry(id).or_insert(hit);
            }
        }
        for id in annotation
            .and_then(|id| self.discussions.get(&id))
            .into_iter()
            .flatten()
        {
            let hit = Hit {
                delta: annotation
                    .and_then(|id| self.discussion_origins.get(&id))
                    .cloned(),
                ..Hit::exact("discussion_id")
            };
            hits.insert(*id, hit);
        }
        if let Some(files) = query_id
            .map(ActorId::from)
            .and_then(|id| self.actors.get(&id))
        {
            for (id, delta) in files {
                hits.insert(
                    *id,
                    Hit {
                        delta: Some(*delta),
                        ..Hit::exact("actor_id")
                    },
                );
            }
        }
        let mut limited = search.lexical(query, &mut hits)?;
        if let Some(symbols) = search.symbols.get(query) {
            limited |= symbols.len() > MAX_SEEDS;
            for (rank, (id, symbol)) in symbols.iter().take(MAX_SEEDS).enumerate() {
                let hit = hits.entry(*id).or_default();
                hit.score += 2.0 / (61 + rank) as f64;
                hit.reasons.insert(if symbol.is_definition() {
                    "definition"
                } else {
                    "reference_candidate"
                });
                hit.symbol = Some(SymbolEvidence::Direct {
                    name: query.to_owned(),
                    range: symbol.range().clone(),
                    definition: symbol.is_definition(),
                    confidence: if symbol.is_definition() {
                        "syntax"
                    } else {
                        "name_only"
                    },
                });
            }
        }
        limited |= search.expand(&mut hits);
        report["search"] = json!({"active_files":self.files.values().filter(|file| !file.retired).count(),
            "indexed_files":search.indexed,"definition_coverage":search.definitions,
            "reference_coverage":search.references,"index_truncated":search.truncated,"results_truncated":limited});
        Ok(hits)
    }
}

#[cfg(test)]
mod tests {
    use semantic::SemanticIndex;

    use crate::test_support::TestWorkspace;
    use crate::*;

    fn lookup(instance: &mut TestWorkspace, method: Method, params: Value) -> Result<Value> {
        instance
            .workspace
            .memory(method, &params, &SemanticIndex::default())
    }

    fn item<'a>(page: &'a Value, file: &Value) -> Result<&'a Value> {
        page["items"]
            .as_array()
            .context("items")?
            .iter()
            .find(|entry| entry["file_id"] == file["document_id"])
            .context("missing File ID")
    }

    #[test]
    fn selected_threads_require_exact_fields_and_their_own_version() -> Result<()> {
        let mut instance = TestWorkspace::new();
        instance.create("a.rs", "base");
        let root = instance.request(Method::ThreadRead, json!({}));
        let child = instance.request(Method::ThreadFork, json!({}));
        let id = &child["thread_id"];
        let version = &child["version"];
        let mut query = |entry: Value| {
            lookup(
                &mut instance,
                Method::MemoryForThread,
                json!({"scope":"selected","threads":[entry]}),
            )
        };
        let valid = json!({"thread_id":id,"version":version});
        let result = query(valid.clone())?;
        assert_eq!(result["coverage"][1]["thread_id"], *id);
        assert_eq!(result["coverage"][1]["version"], *version);
        for malformed in [
            json!({"thread_id":id}),
            json!({"version":version}),
            json!({"thread_id":id,"version":version,"extra":true}),
            json!({"thread_id":id,"version":root["version"]}),
            json!({"thread_id":id,"version":"invalid"}),
            json!([id, version]),
        ] {
            assert!(query(malformed).is_err());
        }
        assert_eq!(query(valid)?, result);
        Ok(())
    }

    #[test]
    fn revisiting_a_pin_refreshes_its_eviction_order() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("a.rs", "abc");
        let id = string(&file, "document_id")?;
        let mut versions = vec![instance.workspace.primary.head_version().to_owned()];
        for _ in 0..super::MAX_VIEWS {
            instance.edit(id, 0..0, "x");
            versions.push(instance.workspace.primary.head_version().to_owned());
        }
        let mut visit = |version: &str| -> Result<()> {
            let page = lookup(
                &mut instance,
                Method::MemoryForThread,
                json!({"version":version}),
            )?;
            assert_eq!(item(&page, &file)?["version"], version);
            Ok(())
        };
        for version in versions.iter().take(super::MAX_VIEWS) {
            visit(version)?;
        }
        visit(&versions[0])?;
        visit(&versions[super::MAX_VIEWS])?;
        let views = &instance.workspace.memory.views;
        assert_eq!(views.len(), super::MAX_VIEWS);
        assert!(
            views
                .iter()
                .any(|view| view.version.to_string() == versions[0])
        );
        assert!(
            !views
                .iter()
                .any(|view| view.version.to_string() == versions[1])
        );
        Ok(())
    }

    #[test]
    fn reject_aliases_before_matching_paths() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("src/main.rs", "code");
        for path in [
            "src//main.rs",
            "src/./main.rs",
            "src/main.rs/",
            "../src/main.rs",
            "/src/main.rs",
        ] {
            let result = instance.workspace.request(
                Method::DocumentOpen,
                json!({"op_id":Uuid::new_v4(), "path":path, "text":"code"}),
            );
            assert!(result.is_err(), "{path}");
            assert!(
                lookup(&mut instance, Method::MemoryForFile, json!({"path":path})).is_err(),
                "{path}"
            );
        }
        let page = lookup(
            &mut instance,
            Method::MemoryRelated,
            json!({"query":"main.rs"}),
        )?;
        assert!(
            item(&page, &file)?["match"]
                .as_array()
                .context("match reasons")?
                .iter()
                .any(|reason| reason == "filename")
        );
        Ok(())
    }

    #[test]
    fn renamed_and_replaced_paths_survive_index_replay_without_aliasing() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("src/client.rs", "café λ");
        let old = json!({"path":"src/client.rs"});
        let original = lookup(&mut instance, Method::MemoryForFile, old.clone())?;
        let renamed = instance.request(
            Method::DocumentRename,
            json!({"document_id":file["document_id"],"path":"src/transport.rs"}),
        );
        let by_old = lookup(&mut instance, Method::MemoryForFile, old.clone())?;
        assert_eq!(item(&by_old, &file)?["match"], json!(["historical_path"]));
        assert_eq!(item(&by_old, &file)?["path"], "src/transport.rs");
        let by_new = lookup(
            &mut instance,
            Method::MemoryForFile,
            json!({"path":"src/transport.rs"}),
        )?;
        let result = item(&by_new, &file)?;
        assert_eq!(result["match"], json!(["current_path"]));
        assert_eq!(result["evidence"][0]["delta_id"], renamed["delta_id"]);
        assert_eq!(result["evidence"][1]["path"], "src/client.rs");
        assert_eq!(result["evidence"][1]["version"], file["version"]);
        let other = instance.create("src/client.rs", "another file");
        let both = lookup(&mut instance, Method::MemoryForFile, old.clone())?;
        assert_eq!(both["ambiguous"], true);
        assert_eq!(item(&both, &other)?["match"], json!(["current_path"]));
        assert_eq!(item(&both, &file)?["match"], json!(["historical_path"]));
        let query = json!({"query":"café"});
        let hit = lookup(&mut instance, Method::MemoryRelated, query.clone())?;
        assert_eq!(hit["items"].as_array().context("items")?.len(), 1);
        assert_eq!(item(&hit, &file)?["path"], "src/transport.rs");
        for _ in 0..2 {
            instance.restart();
            assert_eq!(
                lookup(&mut instance, Method::MemoryForFile, old.clone())?,
                both
            );
            assert_eq!(
                lookup(&mut instance, Method::MemoryRelated, query.clone())?,
                hit
            );
            assert_eq!(
                lookup(
                    &mut instance,
                    Method::MemoryForFile,
                    json!({"path":"src/client.rs","version":file["version"]})
                )?,
                original
            );
        }
        instance.request(
            Method::DocumentRetire,
            json!({"document_id":other["document_id"],"base_version":other["version"]}),
        );
        let fresh = instance.create("src/client.rs", "new incarnation");
        let all = lookup(&mut instance, Method::MemoryForFile, old)?;
        assert_eq!(item(&all, &fresh)?["retired"], false);
        assert_eq!(item(&all, &other)?["match"], json!(["retired_path"]));
        assert_eq!(
            lookup(
                &mut instance,
                Method::MemoryRelated,
                json!({"query":"another"})
            )?["items"],
            json!([])
        );
        Ok(())
    }

    #[test]
    fn search_is_pinned_to_the_explicit_branch_set_and_never_uses_future_discussions() -> Result<()>
    {
        let mut instance = TestWorkspace::new();
        let file = instance.create("a.txt", "🙂 구문");
        let note = instance.request(
            Method::AnnotationCreate,
            json!({"document_id":file["document_id"],"version":file["version"],
            "start":0,"end":4,"body":"cancel watchdog"}),
        );
        let root = instance.request(Method::ThreadRead, json!({}));
        let child = instance.request(Method::ThreadFork, json!({"version":root["version"]}));
        let other = instance.request(Method::ThreadFork, json!({"version":root["version"]}));
        let search = json!({"query":"watchdog"});
        let before = lookup(&mut instance, Method::MemoryRelated, search.clone())?;
        let inherited = lookup(
            &mut instance,
            Method::MemoryForFile,
            json!({"thread_id":child["thread_id"],"file_id":file["document_id"]}),
        )?;
        let hit = item(&inherited, &file)?;
        assert_eq!(hit["thread_id"], child["thread_id"]);
        assert_eq!(hit["evidence"][0]["thread_id"], root["thread_id"]);
        assert_eq!(hit["evidence"][0]["delta_id"], note["delta_id"]);
        assert_eq!(hit["spans"][0]["end"], 4);
        let reply = instance.request(
            Method::AnnotationReply,
            json!({"thread_id":child["thread_id"],"annotation_id":note["annotation_id"],
            "body":"재시도 guardrail"}),
        );
        instance.request(
            Method::DocumentReplace,
            json!({"thread_id":other["thread_id"],"document_id":file["document_id"],
            "base_version":other["version"],"text":"siblingprivate"}),
        );
        assert_eq!(
            lookup(&mut instance, Method::MemoryRelated, search.clone())?,
            before
        );
        let mut query = json!({"query":"재시도"});
        assert_eq!(
            lookup(&mut instance, Method::MemoryRelated, query.clone())?["items"],
            json!([])
        );
        query["scope"] = "selected".into();
        query["threads"] = json!([{"thread_id":child["thread_id"],"version":reply["version"]}]);
        let page = lookup(&mut instance, Method::MemoryRelated, query.clone())?;
        let hit = item(&page, &file)?;
        assert_eq!(hit["thread_id"], child["thread_id"]);
        assert_eq!(hit["excerpt"]["discussion_id"], note["annotation_id"]);
        assert_eq!(hit["excerpt"]["reply_id"], reply["replies"][0]["reply_id"]);
        assert_eq!(hit["evidence"][0]["delta_id"], reply["delta_id"]);
        assert!(!page.to_string().contains(string(&other, "thread_id")?));
        let later = instance.request(
            Method::AnnotationReply,
            json!({"thread_id":child["thread_id"],
            "annotation_id":note["annotation_id"],"body":"something else"}),
        );
        let current = lookup(
            &mut instance,
            Method::MemoryRelated,
            json!({"thread_id":child["thread_id"],"query":"guardrail"}),
        )?;
        let evidence = &item(&current, &file)?["evidence"];
        assert_eq!(evidence[0]["delta_id"], reply["delta_id"]);
        assert_eq!(evidence[1]["delta_id"], later["delta_id"]);
        let actor = hit["evidence"][0]["actor_id"].clone();
        let actors = lookup(
            &mut instance,
            Method::MemoryRelated,
            json!({"query":actor,"thread_id":child["thread_id"]}),
        )?;
        assert_eq!(item(&actors, &file)?["match"], json!(["actor_id"]));
        assert_eq!(actor, hit["evidence"][0]["actor"]["id"]);
        assert!(hit["evidence"][0]["actor"].get("uuid").is_none());
        instance.restart();
        assert_eq!(
            lookup(&mut instance, Method::MemoryRelated, query.clone())?,
            page
        );
        query["threads"][0]["version"] = child["version"].clone();
        assert_eq!(
            lookup(&mut instance, Method::MemoryRelated, query.clone())?["items"],
            json!([])
        );
        query["threads"][0]["version"] = root["version"].clone();
        assert!(lookup(&mut instance, Method::MemoryRelated, query).is_err());
        assert_eq!(
            lookup(
                &mut instance,
                Method::MemoryRelated,
                json!({"query":"watchdog","version":file["version"]})
            )?["items"],
            json!([])
        );
        Ok(())
    }

    #[test]
    fn syntax_expands_a_discussion_to_candidate_callers_with_versioned_byte_ranges() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("api.rs", "fn retry() {}");
        let caller = instance.create("consumer.rs", "fn work() { retry(); }");
        let note = instance.request(
            Method::AnnotationCreate,
            json!({"document_id":file["document_id"],"version":file["version"],
            "start":3,"end":8,"body":"backpressure"}),
        );
        let params = json!({"query":"backpressure"});
        let lexical = lookup(&mut instance, Method::MemoryRelated, params.clone())?;
        assert_eq!(lexical["coverage"][0]["search"]["definition_coverage"], 0);
        assert_eq!(lexical["items"].as_array().context("items")?.len(), 1);
        let syntax = SemanticIndex::fixture(
            "rust",
            tree_sitter_rust::LANGUAGE.into(),
            Some(
                "(function_item name: (identifier) @name) @definition.function
            (call_expression function: (identifier) @reference.call)",
            ),
        )?;
        let results = instance
            .workspace
            .memory(Method::MemoryRelated, &params, &syntax)?;
        assert_eq!(results["coverage"][0]["search"]["reference_coverage"], 2);
        assert_eq!(
            results["items"][0]["excerpt"]["discussion_id"],
            note["annotation_id"]
        );
        let via = item(&results, &caller)?;
        assert_eq!(via["match"], json!(["symbol_candidate"]));
        assert_eq!(via["symbol"]["confidence"], "name_only");
        assert_eq!(via["symbol"]["via_file_id"], file["document_id"]);
        assert_eq!(via["symbol"]["range"], json!({"start":12,"end":17}));
        assert_eq!(via["version"], note["version"]);
        let symbols =
            instance
                .workspace
                .memory(Method::MemoryRelated, &json!({"query":"retry"}), &syntax)?;
        assert_eq!(item(&symbols, &file)?["symbol"]["confidence"], "syntax");
        assert_eq!(item(&symbols, &file)?["symbol"]["definition"], true);
        assert_eq!(item(&symbols, &caller)?["symbol"]["definition"], false);
        assert_eq!(
            item(&symbols, &caller)?["symbol"]["confidence"],
            "name_only"
        );
        assert_eq!(
            lookup(&mut instance, Method::MemoryRelated, params)?,
            lexical
        );
        Ok(())
    }

    #[test]
    fn reverse_lookup_pages_remain_stable_and_reject_malformed_or_unpinned_requests() -> Result<()>
    {
        let mut instance = TestWorkspace::new();
        let first = instance.create("a", "one");
        instance.create("b", "two");
        let page = lookup(&mut instance, Method::MemoryForThread, json!({"limit":1}))?;
        instance.create("c", "three");
        let next = lookup(
            &mut instance,
            Method::MemoryForThread,
            json!({"offset":page["next"],"version":page["version"]}),
        )?;
        assert_eq!(next["done"], true);
        assert_eq!(next["next"], 2);
        assert_ne!(next["items"][0]["file_id"], page["items"][0]["file_id"]);
        for params in [
            json!({"offset":1}),
            json!({"workspace_id":"other"}),
            json!({"root_id":"other"}),
            json!({"scope":"all"}),
            json!({"threads":[{"thread_id":page["thread_id"],"version":page["version"]}]}),
            json!({"scope":"selected","threads":[{"thread_id":page["thread_id"],"version":page["version"]}]}),
            json!({"index_revision":"changed"}),
            json!({"version":"bad"}),
            json!({"thread_id":"unknown"}),
        ] {
            assert!(lookup(&mut instance, Method::MemoryForThread, params).is_err());
        }
        assert!(
            lookup(
                &mut instance,
                Method::MemoryForFile,
                json!({"file_id":first["document_id"],"path":"b"})
            )
            .is_err()
        );
        assert!(lookup(&mut instance, Method::MemoryRelated, json!({"query":" "})).is_err());
        assert_eq!(
            lookup(
                &mut instance,
                Method::MemoryRelated,
                json!({"query":"\"* -:()"})
            )?["items"],
            json!([])
        );
        Ok(())
    }

    #[test]
    fn imports_and_rebindings_preserve_source_identity_across_multiple_renames() -> Result<()> {
        let mut peer = TestWorkspace::new();
        let file = peer.create("old", "initial");
        let target = peer.create("other", "new");
        let note = peer.request(
            Method::AnnotationCreate,
            json!({"document_id":file["document_id"],"version":file["version"],
            "start":0,"end":3,"body":"reconsider"}),
        );
        let mut instance = TestWorkspace::new();
        instance.import(peer.export());
        let rebound = instance.request(
            Method::AnnotationRebind,
            json!({"annotation_id":note["annotation_id"],"document_id":target["document_id"],
            "version":target["version"],"start":0,"end":2,"supersedes":[]}),
        );
        let alias = instance.request(
            Method::DocumentRename,
            json!({"document_id":file["document_id"],"path":"middle"}),
        );
        instance.request(
            Method::DocumentRename,
            json!({"document_id":file["document_id"],"path":"new"}),
        );
        instance.edit(string(&file, "document_id")?, 0..0, "!");
        let hit = lookup(
            &mut instance,
            Method::MemoryForFile,
            json!({"path":"middle"}),
        )?;
        let proof = &item(&hit, &file)?["evidence"][0];
        assert_eq!(proof["delta_id"], alias["delta_id"]);
        assert_eq!(proof["path"], "middle");
        let results = lookup(
            &mut instance,
            Method::MemoryRelated,
            json!({"query":"reconsider"}),
        )?;
        assert_eq!(item(&results, &file)?["spans"], json!([]));
        let moved = item(&results, &target)?;
        assert_eq!(moved["spans"][0]["annotation_id"], note["annotation_id"]);
        assert_eq!(moved["evidence"][0]["file_id"], file["document_id"]);
        assert_eq!(moved["evidence"][0]["source"], "imported");
        assert_eq!(moved["evidence"][0]["delta_id"], note["delta_id"]);
        assert_eq!(moved["evidence"][1]["delta_id"], rebound["delta_id"]);
        instance.restart();
        assert_eq!(
            lookup(
                &mut instance,
                Method::MemoryRelated,
                json!({"query":"reconsider"})
            )?,
            results
        );
        Ok(())
    }
}
