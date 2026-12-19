use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use loro::LoroDoc;
use protocol::{
    ActorId, AnnotationId, DeltaId, DocumentId, Frontiers, Method, ReplyId, RootId, ThreadId,
    WorkspaceId,
};
use rusqlite::{Connection, params};
use semantic::{ByteRange, SemanticIndex, Symbol, SymbolKind};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::history::History;
use super::{
    Delta, Workspace, checked, hash, maps, read_record, string, validate_path, validate_text,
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

fn active_scope() -> &'static str {
    "active"
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRequest<'a> {
    workspace_id: Option<WorkspaceId>,
    root_id: Option<RootId>,
    thread_id: Option<ThreadId>,
    #[serde(default, with = "protocol::frontiers::optional")]
    frontiers: Option<Frontiers>,
    #[serde(default = "active_scope")]
    scope: &'a str,
    #[serde(default)]
    threads: Vec<BTreeMap<&'a str, &'a str>>,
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
    views: HashMap<ThreadId, View>,
}

struct View {
    frontiers: Frontiers,
    history: Arc<History>,
    files: HashMap<DocumentId, File>,
    discussions: HashMap<AnnotationId, Discussion>,
    actors: HashMap<ActorId, BTreeMap<DocumentId, DeltaId>>,
    // FTS ranking depends on the exact corpus. Keep the lazy index with its
    // pinned view so changing threads or revisions cannot reuse stale evidence.
    search: Option<Search>,
}

#[derive(Default)]
struct Discussion {
    files: BTreeSet<DocumentId>,
    origin: Option<DeltaId>,
}

#[derive(Default)]
struct PathClaim {
    current: bool,
    rename: Option<DeltaId>,
}

#[derive(Default)]
struct File {
    paths: BTreeMap<PathBuf, PathClaim>,
    retired: bool,
    discussions: BTreeSet<AnnotationId>,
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
        let empty = json!({});
        let input = if input.is_null() { &empty } else { input };
        ensure!(
            input.is_object(),
            "invalid_params: expected Memory request object"
        );
        let request =
            WireRequest::deserialize(input).context("invalid_params: malformed Memory request")?;
        ensure!(
            request
                .workspace_id
                .as_ref()
                .is_none_or(|id| *id == self.store.workspace_id),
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
            (scope == "active" && request.threads.is_empty())
                || (scope == "selected" && (1..MAX_VIEWS).contains(&request.threads.len())),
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
            request.offset == 0 || request.frontiers.is_some(),
            "invalid_params: pin the frontiers before paging"
        );
        let active = request.thread_id.unwrap_or_else(|| self.primary.id());
        let frontiers = match request.frontiers {
            Some(frontiers) => frontiers,
            None => self.thread_by_id(active)?.current_frontiers(),
        };
        let revision = hash(&serde_json::to_vec(&semantics.status())?);
        ensure!(
            request.index_revision.is_none_or(|value| value == revision),
            "resnapshot: parser configuration changed"
        );
        let mut threads = Vec::with_capacity(1 + request.threads.len());
        threads.push((active, frontiers.clone()));
        for entry in request.threads {
            let (Some(thread), Some(frontiers)) = (entry.get("thread_id"), entry.get("frontiers"))
            else {
                bail!("invalid_params: selected threads require thread_id and frontiers");
            };
            ensure!(
                entry.len() == 2,
                "invalid_params: expected only thread_id and frontiers"
            );
            let thread_id = ThreadId::parse(thread, "thread_id")?;
            let frontiers = protocol::decode_frontiers(frontiers)?;
            threads.push((thread_id, frontiers));
        }
        let selected = threads.iter().map(|(id, _)| *id).collect::<BTreeSet<_>>();
        ensure!(
            selected.len() == threads.len(),
            "invalid_params: duplicate Thread"
        );
        // A request needs all its selected views until the final ranked page
        // has been materialized. Dropping unrelated views also bounds FTS storage.
        self.memory.views.retain(|id, _| selected.contains(id));
        let mut results = Vec::new();
        let mut coverage = Vec::new();
        let mut ambiguous = false;
        for (thread_id, selected_frontiers) in threads {
            let view = self.memory_view(
                thread_id,
                selected_frontiers,
                matches!(query, MemoryQuery::Related(_)).then_some((semantics, &revision)),
            )?;
            let mut report = json!({"thread_id":thread_id, "frontiers":protocol::encode_frontiers(&view.frontiers),"through":view.history.through});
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
                        .filter_map(|id| view.files.get(id))
                        .any(File::has_path_conflict);
            }
            coverage.push(report);
            for (id, hit) in hits {
                results.push((thread_id, id, hit));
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
            json!({"workspace_id":self.store.workspace_id,"root_id":self.primary.root_id(),"thread_id":active,
            "frontiers":protocol::encode_frontiers(&frontiers),"scope":scope,"coverage":coverage,"index_revision":revision,"ambiguous":ambiguous,
            "items":items,"next":next,"done":next == count}),
        )
    }

    fn memory_item(&mut self, thread: ThreadId, id: DocumentId, hit: Hit) -> Result<Value> {
        let view = self
            .memory
            .views
            .get(&thread)
            .context("missing Memory view")?;
        let file = view.files.get(&id).context("missing Memory file")?;
        let mut item = json!({"thread_id":thread,"frontiers":protocol::encode_frontiers(&view.frontiers),"file_id":id,
                "retired":file.retired,
                "match":hit.reasons,"score":hit.score,"excerpt":hit.excerpt,"symbol":hit.symbol,
                "discussion_ids":file.discussions.iter().take(MAX_SOURCES).collect::<Vec<_>>(),
                "more_discussions":file.discussions.len()>MAX_SOURCES});
        let frontiers = view.frontiers.clone();
        let discussion = hit
            .excerpt
            .as_ref()
            .and_then(|excerpt| excerpt.discussion_id);
        let origin = discussion.and_then(|id| view.discussions.get(&id)?.origin);
        let history = Arc::clone(&view.history);
        let file_citations = [
            file.last_delta,
            file.last_edit,
            file.last_integration,
            file.created,
        ];
        let branch = self.thread_by_id(thread)?;
        let doc = branch.checkout(&frontiers)?;
        // A reply is keyed by its operation ID. Resolve only the excerpt on
        // this page, using the same checkout as the quoted text.
        let message = match hit.excerpt.and_then(|excerpt| excerpt.reply_id) {
            Some(reply) => operation_delta(&doc, &reply.to_string(), discussion)?,
            None => origin,
        };
        let citations = [hit.delta, message].into_iter().chain(file_citations);
        let document = branch.projected(&doc, &id.to_string())?;
        item["path"] = json!(document.path);
        item["path_candidates"] = json!(document.path_candidates);
        item["content_hash"] = document.content_hash.clone().into();
        let mut spans =
            branch.annotations_in(&id.to_string(), &frontiers, 0..document.rope().len())?;
        item["more_spans"] = (spans.len() > MAX_SOURCES).into();
        spans.truncate(MAX_SOURCES);
        item["spans"] = serde_json::to_value(spans)?;
        let mut evidence = Vec::new();
        let mut seen = BTreeSet::new();
        for delta in citations.flatten() {
            if seen.insert(delta) {
                evidence.push(
                    self.store
                        .memory_citation(&delta.to_string(), &doc, &history)?,
                );
            }
        }
        item["evidence"] = evidence.into();
        Ok(item)
    }

    fn memory_view(
        &mut self,
        thread_id: ThreadId,
        frontiers: Frontiers,
        search: Option<(&SemanticIndex, &str)>,
    ) -> Result<&View> {
        let mut view = match self
            .memory
            .views
            .remove(&thread_id)
            .filter(|view| view.frontiers == frontiers)
        {
            Some(view) => view,
            None => {
                let branch = self.thread_by_id(thread_id)?;
                branch.require_published(&frontiers)?;
                let session = self.select_id(thread_id)?;
                View::replay(&session, frontiers)?
            }
        };
        if let Some((semantics, revision)) = search
            && view
                .search
                .as_ref()
                .is_none_or(|index| index.revision != revision)
        {
            let branch = self.thread_by_id(thread_id)?;
            view.search = Some(Search::build(&branch, &view, semantics, revision)?);
        }
        Ok(self.memory.views.entry(thread_id).or_insert(view))
    }
}

impl super::WorkspaceStore {
    fn memory_citation(&self, id: &str, doc: &LoroDoc, history: &History) -> Result<Value> {
        let mut query = self
            .connection
            .prepare_cached("SELECT * FROM thread_transitions WHERE delta_id=?")?;
        let mut rows = query.query([id])?;
        let row = rows.next()?.context("storage: missing evidence Delta")?;
        // Inherited checkpoints keep the originating Thread ID. Only use
        // frontiers present in this pinned descendant, never the parent's head.
        let transition = super::history::stored_transition(row)?;
        let origin = transition.after.thread_id();
        history
            .sequence(origin, row.get("position")?)
            .context("storage: evidence outside pinned history")?;
        let delta = Delta::from_storage(
            doc,
            &self.thread_origin(origin)?,
            transition,
            row.get_ref("metadata")?.as_str()?,
        )?;
        ensure!(
            delta.id().to_string() == id,
            "storage: mismatched evidence Delta"
        );
        let checkpoint = doc.fork_at(delta.transition().after.frontiers())?;
        let file = delta.file_id().context("storage: missing evidence file")?;
        let document = super::Document::project(&checkpoint, &file.to_string(), None)?;
        Ok(json!({
            "thread_id": origin,
            "frontiers": protocol::encode_frontiers(delta.transition().after.frontiers()),
            "path": document.path,
            "file_id": file,
            "delta_id": delta.id(),
            "candidate_id": self.integration_id(id)?,
            "method": delta.method(),
            "discussion_id": delta.annotation_id(),
            "actor": delta.actor(),
            "actor_id": delta.actor().map(|actor| actor.id),
        }))
    }
}

impl View {
    fn replay(workspace: &super::WorkspaceSession<'_>, frontiers: Frontiers) -> Result<Self> {
        let doc = workspace.checkout(&frontiers)?;
        let snapshot = workspace.view().snapshot_for_checkout(&doc)?;
        let mut view = Self {
            history: Arc::new(workspace.store.history_at(workspace.id(), &frontiers)?),
            frontiers,
            files: HashMap::new(),
            discussions: HashMap::new(),
            actors: HashMap::new(),
            search: None,
        };
        for (id, record) in maps::DOCUMENTS.read(&doc)? {
            let document = snapshot
                .documents
                .get(&id)
                .context("storage: missing file in snapshot")?;
            let mut file = File {
                retired: document.retired,
                ..File::default()
            };
            file.paths
                .entry(string(&record, "path")?.into())
                .or_default();
            for path in &document.path_candidates {
                file.paths.entry(path.clone()).or_default().current = true;
            }
            view.files.insert(id, file);
        }
        let mut renames = HashMap::new();
        for (operation, rename) in maps::RENAMES.read(&doc)? {
            let id = DocumentId::parse(string(&rename, "document_id")?, "document_id")?;
            let path = PathBuf::from(string(&rename, "path")?);
            if let Some(file) = view.files.get_mut(&id) {
                file.paths.entry(path.clone()).or_default();
                if let Some(delta) = operation_delta(&doc, &operation.to_string(), None)? {
                    renames.insert(delta, (id, path));
                }
            }
        }
        for (id, note) in maps::ANNOTATIONS.read(&doc)? {
            view.link_discussion(
                DocumentId::parse(string(&note["original"], "document_id")?, "document_id")?,
                id,
            )?;
        }
        for (file, discussion) in snapshot.annotation_bindings() {
            view.link_discussion(file, discussion)?;
        }
        let mut statement = workspace.store.connection.prepare(
            "SELECT d.delta_id,json_extract(d.metadata,'$.method'),json_extract(d.metadata,'$.file_id'),
                    json_extract(d.metadata,'$.actor'),
                    coalesce(json_extract(d.metadata,'$.annotation_id'),json_extract(d.metadata,'$.discussion_id')),
                    i.candidate_id
             FROM thread_deltas d LEFT JOIN integrations i USING(delta_id)
             WHERE d.thread_id=? AND d.position<=? ORDER BY d.position",
        )?;
        for segment in &view.history.segments {
            let mut rows =
                statement.query(params![segment.thread_id.to_string(), segment.length])?;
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
                    file.paths.entry(path).or_default().rename = Some(delta);
                }
                if method == Method::AnnotationCreate
                    && let Some(discussion) = row.get::<_, Option<String>>(4)?
                {
                    let discussion = AnnotationId::parse(&discussion, "annotation_id")?;
                    view.discussions.entry(discussion).or_default().origin = Some(delta);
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
        }
        Ok(view)
    }

    fn link_discussion(&mut self, file: DocumentId, discussion: AnnotationId) -> Result<()> {
        self.files
            .get_mut(&file)
            .context("missing discussion file")?
            .discussions
            .insert(discussion);
        self.discussions
            .entry(discussion)
            .or_default()
            .files
            .insert(file);
        Ok(())
    }

    fn exact(&self, file_id: Option<DocumentId>, path: Option<&Path>) -> Hits {
        let mut hits = Hits::new();
        if let Some(id) = file_id
            && self.files.contains_key(&id)
        {
            hits.insert(id, Hit::exact("file_id"));
        }
        if let Some(path) = path {
            for (id, file) in &self.files {
                if let Some(claim) = file.paths.get(path) {
                    hits.insert(*id, file.path_hit(claim));
                }
            }
        }
        hits
    }
}

impl File {
    fn has_path_conflict(&self) -> bool {
        self.paths
            .values()
            .filter(|claim| claim.current)
            .nth(1)
            .is_some()
    }

    fn path_hit(&self, claim: &PathClaim) -> Hit {
        let reason = if self.retired {
            "retired_path"
        } else if claim.current {
            "current_path"
        } else {
            "historical_path"
        };
        Hit {
            delta: claim.rename,
            ..Hit::exact(reason)
        }
    }
}

fn operation_delta(
    doc: &LoroDoc,
    operation: &str,
    reply_to: Option<AnnotationId>,
) -> Result<Option<DeltaId>> {
    let Some(record) = read_record(doc, "operations", operation)? else {
        return Ok(None);
    };
    let delta = &record["delta"];
    if let Some(annotation) = reply_to {
        let id = delta
            .get("annotation_id")
            .unwrap_or_else(|| &delta["discussion_id"]);
        if delta["method"] != Method::AnnotationReply.as_str() || *id != annotation.to_string() {
            return Ok(None);
        }
    }
    delta["delta_id"]
        .as_str()
        .map(|id| DeltaId::parse(id, "delta_id"))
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
    symbols: BTreeMap<String, BTreeMap<DocumentId, Symbol>>,
    by_file: BTreeMap<DocumentId, BTreeSet<String>>,
    indexed: usize,
    definitions: usize,
    references: usize,
    truncated: bool,
}

/// Per-checkout in-memory search index. Its statistics must not span Threads.
pub const EVIDENCE_SCHEMA: &str = "
CREATE VIRTUAL TABLE evidence USING fts5(
    file_id UNINDEXED,
    discussion_id UNINDEXED,
    reply_id UNINDEXED,
    path,
    body,
    tokenize='unicode61'
);";

impl Search {
    fn build(
        workspace: &super::ThreadView<'_>,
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
        search.corpus.execute_batch(EVIDENCE_SCHEMA)?;
        let frontiers = protocol::encode_frontiers(&view.frontiers);
        let doc = workspace.checkout(&view.frontiers)?;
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
                search.indexed += 1;
                let mut index_text = |text: &str| {
                    insert.execute(params![
                        id.to_string(),
                        None::<String>,
                        None::<String>,
                        path,
                        text
                    ])
                };
                if file.path_candidates.len() != 1 {
                    index_text(&file.text())?;
                    continue;
                }
                let key = id.semantic_key(workspace.child_id());
                let snapshot = semantics.snapshot(
                    &key,
                    path,
                    &frontiers,
                    file.snapshot(),
                    &file.content_hash,
                )?;
                let parsed = snapshot.syntax();
                index_text(&parsed.text)?;
                let Some(symbols) = snapshot.symbols() else {
                    continue;
                };
                search.definitions += 1;
                search.references += usize::from(parsed.coverage["references_configured"] == true);
                for (name, symbol) in symbols {
                    if name.is_empty() || name.len() > 512 {
                        continue;
                    }
                    let name = name.into_owned();
                    search.by_file.entry(*id).or_default().insert(name.clone());
                    search
                        .symbols
                        .entry(name)
                        .or_default()
                        .entry(*id)
                        .or_insert(symbol);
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
                        .flat_map(|discussion| &discussion.files)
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
                    if target.kind == source.kind || hits.contains_key(id) {
                        continue;
                    }
                    let candidate = Hit {
                        score: score * 0.5,
                        reasons: BTreeSet::from(["symbol_candidate"]),
                        symbol: Some(SymbolEvidence::Via {
                            name: name.clone(),
                            via_file_id: *seed,
                            via_range: source.range.clone(),
                            range: target.range.clone(),
                            confidence: "name_only",
                            definition: target.kind == SymbolKind::Definition,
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

        let annotation = AnnotationId::parse(query, "id").ok();
        let mut hits = self.exact(
            DocumentId::parse(query, "id").ok(),
            validate_path(path).is_ok().then_some(path),
        );
        for (id, file) in &self.files {
            if !hits.contains_key(id)
                && let Some((_, claim)) = file
                    .paths
                    .iter()
                    .find(|(path, _)| path.file_name() == Some(OsStr::new(query)))
            {
                let mut hit = file.path_hit(claim);
                hit.reasons.insert("filename");
                hits.insert(*id, hit);
            }
        }
        if let Some(discussion) = annotation.and_then(|id| self.discussions.get(&id)) {
            for id in &discussion.files {
                hits.insert(
                    *id,
                    Hit {
                        delta: discussion.origin,
                        ..Hit::exact("discussion_id")
                    },
                );
            }
        }
        if let Some(files) = ActorId::parse(query, "id")
            .ok()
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
                let (reason, confidence) = match symbol.kind {
                    SymbolKind::Definition => ("definition", "syntax"),
                    SymbolKind::Reference => ("reference_candidate", "name_only"),
                };
                hit.reasons.insert(reason);
                hit.symbol = Some(SymbolEvidence::Direct {
                    name: query.to_owned(),
                    range: symbol.range.clone(),
                    definition: symbol.kind == SymbolKind::Definition,
                    confidence,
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
    fn nested_memory_replays_only_the_pinned_ancestor_logs() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("base", "base");
        let root = instance.request(Method::ThreadRead, json!({}));
        let child = instance.request(Method::ThreadFork, json!({}));
        let pinned = instance.request(
            Method::DocumentReplace,
            json!({
                "thread_id":child["thread_id"],"document_id":file["document_id"],
                "base_frontiers":child["frontiers"],"text":"pinned"
            }),
        );
        instance.edit(string(&file, "document_id")?, 0..4, "future root");
        instance.request(
            Method::DocumentReplace,
            json!({
                "thread_id":child["thread_id"],"document_id":file["document_id"],
                "base_frontiers":pinned["frontiers"],"text":"future child"
            }),
        );
        let leaf = instance.request(
            Method::ThreadFork,
            json!({
                "thread_id":child["thread_id"],"frontiers":pinned["frontiers"]
            }),
        );
        instance.restart();
        let result = lookup(
            &mut instance,
            Method::MemoryForFile,
            json!({"thread_id":leaf["thread_id"],"file_id":file["document_id"]}),
        )?;
        let evidence = item(&result, &file)?["evidence"]
            .as_array()
            .context("evidence")?;
        assert_eq!(evidence.len(), 2);
        assert_eq!(evidence[0]["thread_id"], child["thread_id"]);
        assert_eq!(evidence[0]["delta_id"], pinned["delta_id"]);
        assert_eq!(evidence[1]["thread_id"], root["thread_id"]);
        assert_eq!(evidence[1]["delta_id"], file["delta_id"]);
        Ok(())
    }

    #[test]
    fn selected_threads_require_exact_fields_and_their_own_version() -> Result<()> {
        let mut instance = TestWorkspace::new();
        instance.create("a.rs", "base");
        let root = instance.request(Method::ThreadRead, json!({}));
        let child = instance.request(Method::ThreadFork, json!({}));
        let id = &child["thread_id"];
        let frontiers = &child["frontiers"];
        let mut query = |entry: Value| {
            lookup(
                &mut instance,
                Method::MemoryForThread,
                json!({"scope":"selected","threads":[entry]}),
            )
        };
        let valid = json!({"thread_id":id,"frontiers":frontiers});
        let result = query(valid.clone())?;
        assert_eq!(result["coverage"][1]["thread_id"], *id);
        assert_eq!(result["coverage"][1]["frontiers"], *frontiers);
        for malformed in [
            json!({"thread_id":id}),
            json!({"frontiers":frontiers}),
            json!({"thread_id":id,"frontiers":frontiers,"extra":true}),
            json!({"thread_id":id,"frontiers":root["frontiers"]}),
            json!({"thread_id":id,"frontiers":"invalid"}),
            json!([id, frontiers]),
        ] {
            assert!(query(malformed).is_err());
        }
        assert_eq!(query(valid)?, result);
        Ok(())
    }

    #[test]
    fn replies_keep_distinct_receipts_and_citations_at_pinned_versions() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let file = owner.create("file", "text");
        let note = owner.request(Method::AnnotationCreate,
            json!({"document_id":file["document_id"], "frontiers":file["frontiers"], "start":0, "end":1, "body":"note"}));
        let first = protocol::OperationId::random();
        let second = protocol::OperationId::random();
        let reply = |operation: OperationId, body: &str| {
            json!({"op_id": operation,
            "annotation_id": note["annotation_id"], "body":body})
        };
        let earlier = owner
            .workspace
            .request(Method::AnnotationReply, reply(first, "orchard"))?;
        let later = owner
            .workspace
            .request(Method::AnnotationReply, reply(second, "marsh"))?;
        assert_ne!(earlier["delta_id"], later["delta_id"]);
        owner.restart();
        assert_eq!(
            owner
                .workspace
                .request(Method::AnnotationReply, reply(first, "orchard"))?,
            earlier
        );
        {
            let instance = &mut owner;
            for (operation, query, result) in
                [(first, "orchard", &earlier), (second, "marsh", &later)]
            {
                let page = lookup(instance, Method::MemoryRelated, json!({"query":query}))?;
                let hit = item(&page, &file)?;
                assert_eq!(hit["excerpt"]["reply_id"], operation.to_string());
                let citation = &hit["evidence"][0];
                assert_eq!(citation["delta_id"], result["delta_id"]);
                assert_eq!(citation["frontiers"], result["frontiers"]);
                assert_eq!(citation["file_id"], file["document_id"]);
                assert_eq!(citation["discussion_id"], note["annotation_id"]);
                assert_eq!(citation["method"], Method::AnnotationReply.as_str());
                assert_eq!(citation["actor_id"], citation["actor"]["id"]);
                assert!(citation["actor_id"].is_string());
            }
        }
        Ok(())
    }

    #[test]
    fn switching_pins_replaces_the_view_and_its_search_index() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("a.rs", "before");
        let edited = instance.edit(string(&file, "document_id")?, 0..6, "after");
        let thread = instance.workspace.primary().id();
        for (pin, matches) in [(&file, true), (&edited, false), (&file, true)] {
            instance.workspace.evict_projections();
            let result = lookup(
                &mut instance,
                Method::MemoryRelated,
                json!({"frontiers":pin["frontiers"],"query":"before"}),
            )?;
            assert_eq!(
                result["items"].as_array().context("items")?.len(),
                usize::from(matches)
            );
            assert_eq!(instance.read(string(&file, "document_id")?).text(), "after");
            let views = &instance.workspace.memory.views;
            assert_eq!(views.len(), 1);
            assert_eq!(
                protocol::encode_frontiers(&views.get(&thread).context("view")?.frontiers),
                pin["frontiers"]
            );
        }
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
                json!({"op_id":protocol::OperationId::random(), "path":path, "text":"code"}),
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
        assert_eq!(result["evidence"][1]["frontiers"], file["frontiers"]);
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
                    json!({"path":"src/client.rs","frontiers":file["frontiers"]})
                )?,
                original
            );
        }
        instance.request(
            Method::DocumentRetire,
            json!({"document_id":other["document_id"],"base_frontiers":other["frontiers"]}),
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
            json!({"document_id":file["document_id"],"frontiers":file["frontiers"],
            "start":0,"end":4,"body":"cancel watchdog"}),
        );
        let root = instance.request(Method::ThreadRead, json!({}));
        let child = instance.request(Method::ThreadFork, json!({"frontiers":root["frontiers"]}));
        let other = instance.request(Method::ThreadFork, json!({"frontiers":root["frontiers"]}));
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
            "base_frontiers":other["frontiers"],"text":"siblingprivate"}),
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
        query["threads"] = json!([{"thread_id":child["thread_id"],"frontiers":reply["frontiers"]}]);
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
        query["threads"][0]["frontiers"] = child["frontiers"].clone();
        assert_eq!(
            lookup(&mut instance, Method::MemoryRelated, query.clone())?["items"],
            json!([])
        );
        query["threads"][0]["frontiers"] = root["frontiers"].clone();
        assert!(lookup(&mut instance, Method::MemoryRelated, query).is_err());
        assert_eq!(
            lookup(
                &mut instance,
                Method::MemoryRelated,
                json!({"query":"watchdog","frontiers":file["frontiers"]})
            )?["items"],
            json!([])
        );
        Ok(())
    }

    #[test]
    fn child_index_ignores_the_live_language_override() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let file = owner.create("api.rs", "fn retry() {}");
        let child = owner.request(Method::ThreadFork, json!({}));
        let mut syntax = SemanticIndex::fixture(
            "rust",
            tree_sitter_rust::LANGUAGE.into(),
            Some("(function_item name: (identifier) @name) @definition.function"),
        )?;
        syntax.bind_document(string(&file, "document_id")?, Some("plaintext"))?;
        let primary =
            owner
                .workspace
                .memory(Method::MemoryRelated, &json!({"query":"retry"}), &syntax)?;
        let branch = owner.workspace.memory(
            Method::MemoryRelated,
            &json!({"query":"retry", "thread_id":child["thread_id"]}),
            &syntax,
        )?;
        assert_eq!(primary["coverage"][0]["search"]["definition_coverage"], 0);
        assert_eq!(branch["coverage"][0]["search"]["definition_coverage"], 1);
        assert_eq!(item(&branch, &file)?["symbol"]["definition"], true);
        Ok(())
    }

    #[test]
    fn syntax_expands_a_discussion_to_candidate_callers_with_versioned_byte_ranges() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("api.rs", "fn retry() {}");
        let caller = instance.create("consumer.rs", "fn work() { retry(); }");
        let note = instance.request(
            Method::AnnotationCreate,
            json!({"document_id":file["document_id"],"frontiers":file["frontiers"],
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
        assert_eq!(via["frontiers"], note["frontiers"]);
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
            json!({"offset":page["next"],"frontiers":page["frontiers"]}),
        )?;
        assert_eq!(next["done"], true);
        assert_eq!(next["next"], 2);
        assert_ne!(next["items"][0]["file_id"], page["items"][0]["file_id"]);
        for params in [
            json!({"offset":1}),
            json!({"workspace_id":"other"}),
            json!({"root_id":"other"}),
            json!({"scope":"all"}),
            json!({"scope":null}),
            json!({"unknown":true}),
            json!([]),
            json!({"threads":[{"thread_id":page["thread_id"],"frontiers":page["frontiers"]}]}),
            json!({"scope":"selected","threads":[{"thread_id":page["thread_id"],"frontiers":page["frontiers"]}]}),
            json!({"index_revision":"changed"}),
            json!({"frontiers":"bad"}),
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
    fn restarts_and_rebindings_preserve_source_identity_across_multiple_renames() -> Result<()> {
        let mut peer = TestWorkspace::new();
        let file = peer.create("old", "initial");
        let target = peer.create("other", "new");
        let note = peer.request(
            Method::AnnotationCreate,
            json!({"document_id":file["document_id"],"frontiers":file["frontiers"],
            "start":0,"end":3,"body":"reconsider"}),
        );
        let mut instance = peer;
        instance.restart();
        let rebound = instance.request(
            Method::AnnotationRebind,
            json!({"annotation_id":note["annotation_id"],"document_id":target["document_id"],
            "frontiers":target["frontiers"],"start":0,"end":2,"supersedes":[]}),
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
