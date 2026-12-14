use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use loro::LoroDoc;
use ropey::{Rope, RopeSlice};

use super::{
    DocumentRecord, DocumentView, claim_ids, hash, read_map, read_record, require_record, string, text_root,
    validate_path, validate_text,
};
use crate::protocol::MAX_BUFFER_BYTES;

#[derive(Default)]
pub(super) struct WorkspaceSnapshot {
    pub version: String,
    pub attachments: super::thread_index::ThreadDirectory,
    pub documents: BTreeMap<String, Arc<DocumentSnapshot>>,
}

pub(super) struct DocumentSnapshot {
    pub text: Rope,
    pub path: String,
    pub path_candidates: Vec<String>,
    pub retired: bool,
    pub content_hash: String,
}

impl DocumentSnapshot {
    pub fn project(doc: &LoroDoc, id: &str, previous: Option<&Arc<Self>>) -> Result<Arc<Self>> {
        let record: DocumentRecord = serde_json::from_value(require_record(doc, "documents", id)?)?;
        if record.document_id != id {
            bail!("invalid_params: document identity mismatch");
        }
        let renames: Vec<_> =
            read_map(doc, "renames")?.into_iter().filter(|(_, r)| r["document_id"].as_str() == Some(id)).collect();
        let superseded: BTreeSet<String> = renames
            .iter()
            .map(|(_, v)| claim_ids(v, "supersedes"))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect();
        let mut paths: Vec<String> = renames
            .iter()
            .filter(|(id, _)| !superseded.contains(id))
            .map(|(_, v)| string(v, "path").map(str::to_owned))
            .collect::<Result<_>>()?;
        if paths.is_empty() {
            paths.push(record.path);
        }
        paths.sort();
        paths.dedup();

        let path = paths.first().context("invalid_params: missing document path")?.clone();
        let retired = read_record(doc, "retired", id)?.is_some();
        let text = doc.get_text(text_root(id)).to_string();
        validate_path(&path)?;
        validate_text(&text, MAX_BUFFER_BYTES, "replicated document")?;

        // Sharing text is safe across identical replacements. Attachment survival
        // must still be checked against the origin IDs at the requested frontier.
        let (text, content_hash) = if let Some(old) = previous.filter(|old| old.text == text.as_str()) {
            if old.path_candidates == paths && old.retired == retired {
                return Ok(Arc::clone(old));
            }
            (old.text.clone(), old.content_hash.clone())
        } else {
            (Rope::from_str(&text), hash(text.as_bytes()))
        };
        Ok(Arc::new(Self { text, content_hash, path, path_candidates: paths, retired }))
    }

    pub fn text_in(&self, start: usize, end: usize) -> Result<RopeSlice<'_>> {
        self.text
            .get_byte_slice(start..end)
            .context("invalid_params: range must be ordered UTF-8 byte boundaries within the document")
    }

    pub fn view(&self, id: &str, version: String) -> DocumentView {
        DocumentView {
            document_id: id.into(),
            path: self.path.clone(),
            path_candidates: self.path_candidates.clone(),
            retired: self.retired,
            version,
            content_hash: self.content_hash.clone(),
            byte_length: self.text.len_bytes(),
            line_count: self.text.len_lines(),
            text: self.text.to_string(),
        }
    }
}
