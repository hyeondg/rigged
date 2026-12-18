use super::*;
use coordinates::{Anchors, Resolution};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct AnchoredRange {
    pub(super) document_id: DocumentId,
    path: PathBuf,
    version: Version,
    #[serde(flatten)]
    pub(super) bytes: Range<usize>,
    pub(super) quote: String,
    #[serde(flatten)]
    anchors: Anchors,
}

impl AnchoredRange {
    pub(super) fn verify_import(&self, history: &LoroDoc) -> Result<()> {
        let frontier = self.version.frontiers();
        // A replica may lack the authored checkout. Structural validation
        // still applies, and resolution can report unavailable history.
        if history.try_frontiers_to_vv(frontier)?.is_none() {
            return Ok(());
        }
        match history.checkout(frontier) {
            Ok(()) => {}
            Err(loro::LoroError::SwitchToVersionBeforeShallowRoot) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
        let text = history.get_text(text_root(&self.document_id.to_string()));
        self.anchors
            .verify_at_origin(&text, self.bytes.clone(), &self.quote)
    }
}

impl Thread {
    pub(super) fn original_range(
        &self,
        doc: &LoroDoc,
        id: &str,
        range: Range<usize>,
    ) -> Result<AnchoredRange> {
        let view = self.projected(doc, id)?;
        if range.len() > MAX_SELECTION {
            bail!("invalid_params: annotation selection exceeds 64 KiB");
        }
        let quote = view.text_in(range.clone())?;
        let text = doc.get_text(text_root(id));
        let anchors = Anchors::capture(&text, range.clone())?;
        Ok(AnchoredRange {
            document_id: view.id,
            path: view.path.clone(),
            version: Version::current(self.id(), doc),
            bytes: range,
            quote,
            anchors,
        })
    }
}

pub(super) fn validate_anchored_range(
    doc: &LoroDoc,
    workspace: WorkspaceId,
    range: &AnchoredRange,
) -> Result<()> {
    require_record(doc, "documents", &range.document_id.to_string())?;
    validate_text(&range.quote, MAX_SELECTION, "original quote")?;
    if range.bytes.start > range.bytes.end || range.bytes.len() != range.quote.len() {
        bail!("invalid_params: invalid original annotation range");
    }
    let id = range.version.thread_id().to_string();
    if range.version.thread_id() != workspace.primary_thread_id()
        && !read_record(doc, "identity", &id)?.is_some_and(|v| v["thread_id"] == id)
    {
        bail!("workspace_mismatch: annotation version is outside this thread lineage");
    }
    range.anchors.validate(
        &doc.get_text(text_root(&range.document_id.to_string())),
        &range.quote,
    )
}

impl Thread {
    pub(super) fn resolve_range(&self, doc: &LoroDoc, range: &AnchoredRange) -> Result<Value> {
        let view = self.projected(doc, &range.document_id.to_string())?;
        self.resolve_in(doc, range, &view)
    }

    pub(super) fn resolve_in(
        &self,
        doc: &LoroDoc,
        range: &AnchoredRange,
        view: &Document,
    ) -> Result<Value> {
        let root = text_root(&range.document_id.to_string());
        let projection = match range.anchors.resolve(doc, &root)? {
            Resolution::Located(projection) => projection,
            Resolution::Unavailable => {
                return Ok(
                    json!({"status":"unavailable_history","document_id":range.document_id,"path":view.path}),
                );
            }
        };
        let bytes = &projection.bytes;
        let quote = view.text_in(bytes.clone())?;
        let status = if projection.is_deleted() {
            "deleted"
        } else if projection.is_partially_deleted() {
            "partially_deleted"
        } else if quote == range.quote {
            "present_unchanged"
        } else {
            "present_modified"
        };
        Ok(
            json!({"status":status,"document_id":range.document_id,"path":view.path,
        "version":Version::current(self.id(),doc),"start":bytes.start,"end":bytes.end,"quote":quote,
        "original_characters":projection.original_count,"surviving_original_characters":projection.surviving_count}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestWorkspace;

    #[test]
    fn import_rejects_a_different_occurrence_of_the_same_quote() -> Result<()> {
        let mut source = TestWorkspace::new();
        let file = source.create("notes.txt", "abcabc");
        let document = string(&file, "document_id")?;
        let annotation = source.request(Method::AnnotationCreate, json!({
            "document_id":document, "version":file["version"], "start":0, "end":3, "body":"First"
        }));
        let id = string(&annotation, "annotation_id")?;
        let thread = source.workspace.primary();
        let second = serde_json::to_value(thread.original_range(&thread.doc, document, 3..6)?)?;
        let forged = thread.doc.fork();
        let mut record = require_record(&forged, "annotations", id)?;
        record["original"]["origins"] = second["origins"].clone();
        forged
            .get_map(map_root("annotations"))
            .insert(id, serde_json::to_string(&record)?)?;
        forged.commit();
        let version = Version::current(thread.id(), &forged);
        let mut envelope = source.export();
        envelope["version"] = json!(version);
        envelope["data"] = BASE64.encode(forged.export(ExportMode::Snapshot)?).into();

        let mut receiver = TestWorkspace::new();
        let before = receiver.workspace.primary.current_version();
        let error = receiver
            .workspace
            .request(
                Method::WorkspaceImport,
                json!({"op_id":uuid(), "envelope":envelope}),
            )
            .expect_err("forged origins");
        assert!(error.to_string().contains("anchor differs"), "{error:#}");
        assert_eq!(receiver.workspace.primary.current_version(), before);
        Ok(())
    }

    #[test]
    fn historical_anchor_preserves_wire_shape_and_validates_native_ids() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("notes.txt", "aλb");
        let thread = instance.workspace.primary();
        let mut encoded = serde_json::to_value(thread.original_range(
            &thread.doc,
            string(&file, "document_id")?,
            1..3,
        )?)?;
        assert_eq!(encoded["start"], 1);
        assert_eq!(encoded["end"], 3);
        assert_eq!(encoded["quote"], "λ");
        assert!(encoded["origins"][0]["peer"].is_string());
        assert!(encoded["start_cursor"].is_string());
        let mut incomplete = encoded.clone();
        incomplete
            .as_object_mut()
            .context("expected anchor object")?
            .remove("range_policy");
        assert!(serde_json::from_value::<AnchoredRange>(incomplete).is_err());
        let restored: AnchoredRange = serde_json::from_value(encoded.clone())?;
        assert_eq!(serde_json::to_value(&restored)?, encoded);
        assert_eq!(
            thread.resolve_range(&thread.doc, &restored)?["status"],
            "present_unchanged"
        );
        encoded["origins"][0] = json!({"peer": u64::MAX.to_string(), "start": 1, "end": 2});
        let large_peer: AnchoredRange = serde_json::from_value(encoded.clone())?;
        assert_eq!(serde_json::to_value(large_peer)?, encoded);
        encoded["origins"][0]["end"] = json!(0);
        assert!(serde_json::from_value::<AnchoredRange>(encoded).is_err());
        Ok(())
    }
}
