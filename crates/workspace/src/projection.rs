use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result, bail};
use loro::LoroDoc;
use protocol::{ClaimId, DocumentId, MAX_BUFFER_BYTES, Version};

use super::{
    Document, DocumentRecord, read_map, read_record, require_record, string, text_root,
    unsuperseded, validate_path, validate_text,
};

pub(super) struct ThreadSnapshot {
    version: Version,
    token: OnceLock<String>,
    pub thread_indexes: BTreeMap<DocumentId, super::thread_index::ThreadIndex>,
    pub attachments: super::thread_index::ThreadDirectory,
    pub documents: BTreeMap<DocumentId, Arc<Document>>,
}

impl ThreadSnapshot {
    pub(super) fn new(version: Version) -> Self {
        Self {
            version,
            token: OnceLock::new(),
            thread_indexes: BTreeMap::new(),
            attachments: Default::default(),
            documents: BTreeMap::new(),
        }
    }

    pub(super) fn version(&self) -> &Version {
        &self.version
    }

    pub(super) fn token(&self) -> &str {
        self.token.get_or_init(|| self.version.to_string())
    }
}

impl Document {
    pub(super) fn project(
        doc: &LoroDoc,
        id: &str,
        previous: Option<&Arc<Self>>,
    ) -> Result<Arc<Self>> {
        let record: DocumentRecord = serde_json::from_value(require_record(doc, "documents", id)?)?;
        if record.document_id.to_string() != id {
            bail!("invalid_params: document identity mismatch");
        }
        let renames: Vec<_> = read_map::<ClaimId>(doc, "renames")?
            .into_iter()
            .filter(|(_, r)| r["document_id"].as_str() == Some(id))
            .collect();
        let mut paths: Vec<PathBuf> = unsuperseded(renames)?
            .iter()
            .map(|(_, v)| string(v, "path").map(PathBuf::from))
            .collect::<Result<_>>()?;
        if paths.is_empty() {
            paths.push(record.path);
        }
        for candidate in &paths {
            validate_path(candidate)?;
        }
        // Keep the wire protocol's lexical ordering across concurrent renames.
        paths.sort_by(|left, right| left.as_os_str().cmp(right.as_os_str()));
        paths.dedup();

        let path = paths
            .first()
            .context("invalid_params: missing document path")?
            .clone();
        let retired = read_record(doc, "retired", id)?.is_some();
        let text = doc.get_text(text_root(id)).to_string();
        validate_text(&text, MAX_BUFFER_BYTES, "replicated document")?;

        // Sharing text is safe across identical replacements. Attachment survival
        // must still be checked against the origin IDs at the requested frontier.
        if let Some(old) = previous.filter(|old| coordinates::matches_text(old.rope(), &text)) {
            if old.path_candidates == paths && old.retired == retired {
                return Ok(Arc::clone(old));
            }
            let mut document = (**old).clone();
            document.path = path;
            document.path_candidates = paths;
            document.retired = retired;
            return Ok(Arc::new(document));
        }
        Ok(Arc::new(Self::new(
            record.document_id,
            path,
            paths,
            retired,
            &text,
        )?))
    }
}

#[cfg(test)]
mod tests {
    use protocol::Method;

    use crate::test_support::TestWorkspace;
    use crate::*;

    #[test]
    fn projections_share_unchanged_documents_and_keep_historical_unicode_ranges() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let first = instance.create("first.rs", "a한🙂\r\n");
        let second = instance.create("second.rs", "b");
        let id = string(&first, "document_id")?;
        let other = string(&second, "document_id")?;
        let version = instance.workspace.primary.head_version().to_owned();
        let original = instance
            .workspace
            .primary
            .projected(&instance.workspace.primary.doc, id)?;
        let unrelated = instance
            .workspace
            .primary
            .projected(&instance.workspace.primary.doc, other)?;

        assert_eq!(original.text_in(1..8)?, "한🙂");
        assert!(original.text_in(2..8).is_err());
        assert!(original.text_in(0..10).is_err());
        assert_eq!(instance.read(id).line_count(), 2);
        let thread = instance.request(
            Method::AnnotationCreate,
            json!({
                "document_id":id,"version":version,"start":1,"end":8,"body":"unicode"
            }),
        );
        instance.request(
            Method::AnnotationReply,
            json!({"annotation_id":thread["annotation_id"],"body":"reply"}),
        );
        assert!(Arc::ptr_eq(
            &original,
            &instance
                .workspace
                .primary
                .projected(&instance.workspace.primary.doc, id)?
        ));
        instance.edit(id, 1..8, "c");
        assert!(Arc::ptr_eq(
            &unrelated,
            &instance
                .workspace
                .primary
                .projected(&instance.workspace.primary.doc, other)?
        ));
        assert_eq!(instance.read(id).text(), "ac\n");
        assert_eq!(original.text_in(1..8)?, "한🙂");
        let thread = instance.workspace.primary();
        let historical = thread.at_version(&version)?;
        assert_eq!(thread.original_range(&historical, id, 1..8)?.quote, "한🙂");
        instance.restart();
        assert_eq!(
            instance
                .workspace
                .primary
                .document(id, Some(&version))?
                .text(),
            "a한🙂\n"
        );
        assert_eq!(instance.read(id).text(), "ac\n");
        Ok(())
    }

    #[test]
    fn failed_checkpoint_keeps_the_published_projection() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let document = instance.create("rollback.rs", "before");
        let id = string(&document, "document_id")?;
        let before = instance
            .workspace
            .primary
            .projected(&instance.workspace.primary.doc, id)?;
        instance.workspace.primary.connection.execute_batch(
            "CREATE TEMP TRIGGER fail_receipt BEFORE INSERT ON workspace_receipts
             BEGIN SELECT RAISE(ABORT, 'injected receipt failure'); END;",
        )?;
        let error = instance
            .workspace
            .request(
                Method::DocumentEdit,
                json!({
                    "op_id":protocol::stable_uuid("test","failed-edit"), "document_id":id, "base_version":document["version"],
                    "edits":[{"start":0,"end":6,"text":"after"}]
                }),
            )
            .expect_err("receipt should fail");
        assert!(error.to_string().contains("injected receipt failure"));
        assert_eq!(
            instance.workspace.primary.head_version(),
            document["version"]
        );
        assert_eq!(
            instance.workspace.primary.current_version().to_string(),
            instance.workspace.primary.head_version()
        );
        assert!(Arc::ptr_eq(
            &before,
            &instance
                .workspace
                .primary
                .projected(&instance.workspace.primary.doc, id)?
        ));
        assert_eq!(instance.read(id).text(), "before");
        instance.restart();
        assert_eq!(instance.read(id).text(), "before");
        Ok(())
    }
}
