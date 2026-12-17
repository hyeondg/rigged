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
            document_id: view.id.into(),
            path: view.path.clone(),
            version: Version::current(self.scope(), doc),
            bytes: range,
            quote,
            anchors,
        })
    }
}

pub(super) fn validate_anchored_range(
    doc: &LoroDoc,
    workspace: &str,
    range: &AnchoredRange,
) -> Result<()> {
    require_record(doc, "documents", &range.document_id.to_string())?;
    validate_text(&range.quote, MAX_SELECTION, "original quote")?;
    if range.bytes.start > range.bytes.end || range.bytes.len() != range.quote.len() {
        bail!("invalid_params: invalid original annotation range");
    }
    let id = range.version.scope().to_string();
    if id != workspace && !read_record(doc, "identity", &id)?.is_some_and(|v| v["thread_id"] == id)
    {
        bail!("workspace_mismatch: annotation version belongs to another workspace");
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
        let (bytes, total, surviving) = match range.anchors.resolve(doc, &root)? {
            Resolution::Located {
                bytes,
                total,
                surviving,
            } => (bytes, total, surviving),
            Resolution::Unavailable => {
                return Ok(
                    json!({"status":"unavailable_history","document_id":range.document_id,"path":view.path}),
                );
            }
            Resolution::Ambiguous => {
                return Ok(
                    json!({"status":"ambiguous","document_id":range.document_id,"path":view.path}),
                );
            }
        };
        let quote = view.text_in(bytes.clone())?;
        let status = if total > 0 && surviving == 0 {
            "deleted"
        } else if surviving < total {
            "partially_deleted"
        } else if quote == range.quote {
            "present_unchanged"
        } else {
            "present_modified"
        };
        Ok(
            json!({"status":status,"document_id":range.document_id,"path":view.path,
        "version":version_of(self.scope(),doc),"start":bytes.start,"end":bytes.end,"quote":quote,
        "original_characters":total,"surviving_original_characters":surviving}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestWorkspace;

    #[test]
    fn historical_anchor_preserves_wire_shape_and_validates_native_ids() -> Result<()> {
        let mut instance = TestWorkspace::new();
        let file = instance.create("notes.txt", "aλb");
        let thread = instance.workspace.primary();
        let mut encoded =
            thread.capture_range(string(&file, "document_id")?, thread.head_version(), 1..3)?;
        assert_eq!(encoded["start"], 1);
        assert_eq!(encoded["end"], 3);
        assert_eq!(encoded["quote"], "λ");
        assert!(encoded["origins"][0]["peer"].is_string());
        assert!(encoded["start_cursor"].is_string());
        let mut legacy = encoded.clone();
        legacy
            .as_object_mut()
            .context("expected anchor object")?
            .remove("range_policy");
        let restored: AnchoredRange = serde_json::from_value(legacy)?;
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
