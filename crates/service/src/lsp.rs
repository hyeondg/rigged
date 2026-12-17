//! Opt-in language servers for the private owner. Only immutable document
//! mirrors cross the async boundary. The owner assembles any source evidence.

#[path = "lsp_coordinates.rs"]
mod coordinates;
#[path = "lsp_query.rs"]
mod query;
#[path = "lsp_transport.rs"]
mod transport;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use protocol::MAX_FRAME_BYTES;
use query::Report;
use semantic::ByteRange;
use serde::Deserialize;
use serde_json::{Value, json};
use text::Rope;
use tokio::sync::{Mutex, OwnedMutexGuard};
use transport::Server;
use url::Url;

use super::{Service, validate_source_path};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema_version: u32,
    servers: Vec<Config>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    language_id: String,
    extensions: Vec<String>,
    command: PathBuf,
    #[serde(default)]
    args: Vec<String>,
    timeout_ms: Option<u64>,
    #[serde(default)]
    references: bool,
}

struct Provider {
    config: Arc<Config>,
    session: Arc<Mutex<Option<Server>>>,
}

#[derive(Default)]
pub struct Manager {
    by_extension: BTreeMap<String, Arc<Provider>>,
}

struct Document {
    id: String,
    hash: String,
    path: String,
    rope: Rope,
}

struct Snapshot {
    root: PathBuf,
    version: String,
    documents: BTreeMap<String, Document>,
    uri: String,
    selection: ByteRange,
    positions: BTreeSet<usize>,
}

pub(super) struct Job {
    config: Arc<Config>,
    session: OwnedMutexGuard<Option<Server>>,
    snapshot: Snapshot,
}

pub(super) struct Completion {
    answer: Value,
    snapshot: Snapshot,
    report: std::result::Result<Report, &'static str>,
}

impl Manager {
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let mut manager = Self::default();
        let Some(path) = path else {
            return Ok(manager);
        };
        let manifest: Manifest =
            serde_json::from_slice(&std::fs::read(path).context("cannot read LSP configuration")?)
                .context("invalid LSP configuration")?;
        ensure!(
            manifest.schema_version == 1,
            "unsupported LSP manifest version"
        );
        for config in manifest.servers {
            ensure!(
                config.command.is_absolute(),
                "LSP command must be an absolute executable path"
            );
            ensure!(
                !config.language_id.is_empty() && !config.extensions.is_empty(),
                "missing LSP language or extensions"
            );
            ensure!(
                (1..=30000).contains(&config.timeout_ms.unwrap_or(1500)),
                "invalid LSP timeout"
            );
            let provider = Arc::new(Provider {
                config: Arc::new(config),
                session: Arc::default(),
            });
            for ext in &provider.config.extensions {
                ensure!(
                    !ext.is_empty() && !ext.contains(['.', '/', '\\']),
                    "invalid LSP extension"
                );
                ensure!(
                    manager
                        .by_extension
                        .insert(ext.clone(), provider.clone())
                        .is_none(),
                    "ambiguous LSP extension: {ext}"
                );
            }
        }
        Ok(manager)
    }

    fn provider(&self, path: &str) -> Option<&Arc<Provider>> {
        self.by_extension
            .get(Path::new(path).extension()?.to_str()?)
    }

    pub(super) fn advertise(&self, result: &mut Value) {
        if !self.by_extension.is_empty()
            && let Some(capabilities) = result.get_mut("capabilities").and_then(Value::as_array_mut)
        {
            capabilities.push("lsp_selection_context".into());
        }
    }

    pub(super) fn prepare(&self, service: &Service, page: &mut Value) -> Option<Job> {
        if self.by_extension.is_empty() || !page["root"].is_object() {
            return None;
        }
        let source = &page["root"];
        let Some(provider) = self.provider(source["path"].as_str()?) else {
            page["coverage"]["lsp"] = "unconfigured".into();
            return None;
        };
        let version = page["version"].as_str()?;
        if version != service.workspace.primary().head_version() {
            page["coverage"]["lsp"] = "historical".into();
            return None;
        }
        let Ok(session) = provider.session.clone().try_lock_owned() else {
            page["coverage"]["lsp"] = "busy".into();
            return None;
        };
        let mut documents = BTreeMap::new();
        let mut source_uri = None;
        let mut bytes = 0;
        for (id, path, hash, rope) in service.workspace.primary().unambiguous_documents() {
            let path = path.to_str()?;
            let id = id.to_string();
            if !self
                .provider(path)
                .is_some_and(|other| Arc::ptr_eq(other, provider))
                || validate_source_path(&service.root, path).is_err()
            {
                continue;
            }
            bytes += rope.len();
            if documents.len() >= 256 || bytes > 16 * 1024 * 1024 {
                page["coverage"]["lsp"] = "mirror_limit".into();
                return None;
            }
            let uri = Url::from_file_path(service.root.join(path))
                .ok()?
                .to_string();
            if source["document_id"] == id {
                source_uri = Some(uri.clone());
            }
            if documents.contains_key(&uri) {
                page["coverage"]["lsp"] = "unavailable_path".into();
                return None;
            }
            documents.insert(
                uri,
                Document {
                    id,
                    path: path.into(),
                    hash: hash.into(),
                    rope: rope.clone(),
                },
            );
        }
        let Some(uri) = source_uri else {
            page["coverage"]["lsp"] = "unavailable_path".into();
            return None;
        };
        let selection = ByteRange {
            start: source["start"].as_u64()? as usize,
            end: source["end"].as_u64()? as usize,
        };
        let mut positions = BTreeSet::new();
        if let Some(references) = page["semantic"]["references"].as_array() {
            for reference in references {
                if let Some(start) = reference["range"]["start"].as_u64() {
                    positions.insert(start as usize);
                }
            }
        }
        if let Some(regions) = page["semantic"]["regions"].as_array() {
            for region in regions {
                if let Some(start) = region["name_range"]["start"].as_u64().map(|n| n as usize)
                    && start >= selection.start
                    && start < selection.end
                {
                    positions.insert(start);
                }
            }
        }
        if positions.is_empty() {
            positions.insert(selection.start);
        }
        let snapshot = Snapshot {
            root: service.root.clone(),
            version: version.into(),
            documents,
            uri,
            selection,
            positions,
        };
        Some(Job {
            config: provider.config.clone(),
            session,
            snapshot,
        })
    }
}

impl Job {
    pub(super) async fn run(mut self, answer: Value) -> Completion {
        let duration = Duration::from_millis(self.config.timeout_ms.unwrap_or(1500));
        let result = tokio::time::timeout(duration, async {
            if self.session.as_mut().is_none_or(Server::exited) {
                *self.session = Some(Server::start(&self.config, &self.snapshot.root).await?);
            }
            let server = self.session.as_mut().context("missing LSP session")?;
            server.sync(&self.config, &self.snapshot).await?;
            server.query(&self.snapshot, &self.config).await
        })
        .await;
        let report = match result {
            Ok(Ok(report)) => Ok(report),
            Ok(Err(error)) => {
                *self.session = None;
                Err(if error.to_string() == "content modified" {
                    "stale"
                } else {
                    "unavailable"
                })
            }
            Err(_) => {
                // Cancellation can leave a partial frame on either pipe.
                *self.session = None;
                Err("timeout")
            }
        };
        Completion {
            answer,
            snapshot: self.snapshot,
            report,
        }
    }
}

impl Completion {
    pub(super) fn finish(mut self, service: &mut Service) -> Value {
        let snapshot = &self.snapshot;
        let status = if snapshot.version != service.workspace.primary().head_version()
            || snapshot
                .documents
                .values()
                .any(|doc| validate_source_path(&service.root, &doc.path).is_err())
        {
            "stale"
        } else {
            match self.report {
                Err(status) => status,
                Ok(report) => match report.expand(service, snapshot) {
                    Ok(value) => {
                        let status = if value["partial"] == true {
                            "partial"
                        } else {
                            "ready"
                        };
                        self.answer["lsp"] = value;
                        if serde_json::to_vec(&self.answer)
                            .is_ok_and(|bytes| bytes.len() <= MAX_FRAME_BYTES - 1024)
                        {
                            status
                        } else {
                            self.answer["lsp"] = Value::Null;
                            "frame_limit"
                        }
                    }
                    Err(_) => "unavailable",
                },
            }
        };
        self.answer["coverage"]["lsp"] = json!(status);
        self.answer
    }
}
