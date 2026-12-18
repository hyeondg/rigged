//! Workspace synchronization, review and versioned evidence. This owner
//! never constructs an agent registry or reconciles execution jobs.
pub mod domain;
pub mod evidence;
pub mod identity;
pub mod lsp;
pub mod shared;
mod standalone;
pub use standalone::{semantic_request, serve};

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use domain::{Domain, Projection};
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use protocol::string;
use protocol::{MAX_FRAME_BYTES, Method, PROTOCOL_VERSION, Request};
use semantic::{ParsedDocument, SemanticIndex, SemanticSelector};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use store::Store;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tokio_util::codec::{FramedRead, LinesCodec};
use workspace::Workspace;

pub struct LanguageServices {
    pub semantics: SemanticIndex,
    pub languages: lsp::Manager,
}

impl LanguageServices {
    pub fn new(semantics: SemanticIndex, path: Option<&std::path::Path>) -> Result<Self> {
        Ok(Self {
            semantics,
            languages: lsp::Manager::load(path)?,
        })
    }
}

impl From<SemanticIndex> for LanguageServices {
    fn from(semantics: SemanticIndex) -> Self {
        Self {
            semantics,
            languages: lsp::Manager::default(),
        }
    }
}

pub enum Preparation {
    Ready(Option<Value>),
    Waiting(Box<lsp::Job>, Value),
}

fn params<T: for<'de> Deserialize<'de>>(value: &Value) -> Result<T> {
    serde_json::from_value(value.clone()).context("invalid_params: malformed method parameters")
}

pub fn response(request: &Request, result: Result<Value>, languages: &lsp::Manager) -> Value {
    match result {
        Ok(mut value) => {
            if request.method == Method::Hello && value.get("thread_id").is_none() {
                languages.advertise(&mut value);
            }
            protocol::response(&request.id, value)
        }
        Err(error) => {
            let message = format!("{error:#}");
            let code = message
                .split(':')
                .next()
                .filter(|code| !code.contains(' '))
                .unwrap_or("internal_error");
            protocol::error(&request.id, code, &message)
        }
    }
}

pub fn validate_source_path(root: &std::path::Path, relative: &str) -> Result<()> {
    use std::path::Component;
    let path = std::path::Path::new(relative);
    ensure!(
        !relative.is_empty() && !relative.contains('\\') && !path.is_absolute(),
        "invalid_params: buffer path must be relative to the project root"
    );
    let mut current = root.to_path_buf();
    for component in path.components() {
        let Component::Normal(part) = component else {
            bail!("invalid_params: path traversal is not supported");
        };
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) => {
                ensure!(
                    !metadata.file_type().is_symlink(),
                    "invalid_params: symlink paths are not supported"
                )
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("cannot inspect buffer path"),
        }
    }
    if let Ok(metadata) = std::fs::metadata(&current) {
        ensure!(
            metadata.is_file(),
            "invalid_params: only regular files are supported"
        );
    }
    Ok(())
}
