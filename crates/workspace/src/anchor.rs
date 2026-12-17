use super::*;
use loro::cursor::{Cursor, PosType, Side};
use loro::{ContainerTrait, IdSpan};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct AnchoredRange {
    pub(super) document_id: DocumentId,
    path: PathBuf,
    version: Version,
    #[serde(flatten)]
    pub(super) bytes: Range<usize>,
    pub(super) quote: String,
    #[serde(with = "cursor_encoding")]
    start_cursor: Cursor,
    #[serde(with = "cursor_encoding")]
    end_cursor: Cursor,
    #[serde(default)]
    range_policy: RangePolicy,
    // Compressed original insertion identities, not parser/rope node IDs.
    #[serde(with = "origin_encoding")]
    origins: Vec<IdSpan>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
enum RangePolicy {
    #[default]
    #[serde(rename = "surviving-origin-span-excluding-outer-insertions")]
    SurvivingOrigins,
}

mod cursor_encoding {
    use super::*;
    use serde::{Deserializer, Serializer, de::Error};

    pub(super) fn serialize<S: Serializer>(
        cursor: &Cursor,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&BASE64.encode(cursor.encode()))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(source: D) -> Result<Cursor, D::Error> {
        let bytes = BASE64
            .decode(String::deserialize(source)?)
            .map_err(D::Error::custom)?;
        Cursor::decode(&bytes).map_err(D::Error::custom)
    }
}

mod origin_encoding {
    use super::*;
    use serde::{Deserializer, Serializer, de::Error};

    // The persisted format uses decimal strings for peer IDs beyond JavaScript's safe integer range.
    #[derive(Serialize, Deserialize)]
    struct OriginSpan {
        peer: String,
        start: loro::Counter,
        end: loro::Counter,
    }

    pub(super) fn serialize<S: Serializer>(
        spans: &[IdSpan],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(spans.iter().map(|span| OriginSpan {
            peer: span.peer.to_string(),
            start: span.counter.start,
            end: span.counter.end,
        }))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        source: D,
    ) -> Result<Vec<IdSpan>, D::Error> {
        Vec::<OriginSpan>::deserialize(source)?
            .into_iter()
            .map(|span| {
                let peer = span.peer.parse().map_err(D::Error::custom)?;
                if span.start < 0 || span.end < span.start {
                    return Err(D::Error::custom(
                        "invalid_params: invalid insertion identity span",
                    ));
                }
                Ok(IdSpan::new(peer, span.start, span.end))
            })
            .collect()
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
        let scalar = |byte| {
            text.convert_pos(byte, PosType::Bytes, PosType::Unicode)
                .context("invalid_params: invalid Loro text offset")
        };
        let first = scalar(range.start)?;
        let last = scalar(range.end)?;
        let start_cursor = text
            .get_cursor(first, Side::Right)
            .context("invalid_params: cannot anchor selection start")?;
        let end_cursor = text
            .get_cursor(last, Side::Left)
            .context("invalid_params: cannot anchor selection end")?;
        let mut origins: Vec<IdSpan> = Vec::new();
        for position in first..last {
            if let Some(id) = text.get_cursor(position, Side::Middle).and_then(|c| c.id) {
                if let Some(previous) = origins.last_mut()
                    && previous.peer == id.peer
                    && previous.counter.end == id.counter
                {
                    previous.counter.end += 1;
                    continue;
                }
                origins.push(IdSpan::new(id.peer, id.counter, id.counter + 1));
            }
        }
        Ok(AnchoredRange {
            document_id: view.id.into(),
            path: view.path.clone(),
            version: Version::current(self.scope(), doc),
            bytes: range,
            quote,
            start_cursor,
            end_cursor,
            range_policy: RangePolicy::default(),
            origins,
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
    let container = doc.get_text(text_root(&range.document_id.to_string())).id();
    for cursor in [&range.start_cursor, &range.end_cursor] {
        if cursor.container != container {
            bail!("invalid_params: annotation cursor belongs to another document");
        }
    }
    let mut count = 0usize;
    for span in &range.origins {
        count = count
            .checked_add((span.counter.end - span.counter.start) as usize)
            .context("invalid_params: oversized origin span")?;
        if count > MAX_SELECTION {
            bail!("invalid_params: oversized origin spans");
        }
    }
    if count != range.quote.chars().count() {
        bail!("invalid_params: original insertion identities do not match quote length");
    }
    Ok(())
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
        let positions = match (
            doc.get_cursor_pos(&range.start_cursor),
            doc.get_cursor_pos(&range.end_cursor),
        ) {
            (Ok(start), Ok(end)) => start.current.pos..end.current.pos,
            _ => {
                return Ok(
                    json!({"status":"unavailable_history","document_id":range.document_id,"path":view.path}),
                );
            }
        };
        let text = doc.get_text(text_root(&range.document_id.to_string()));
        let mut surviving = 0usize;
        let mut total = 0usize;
        let mut first_surviving = usize::MAX;
        let mut last_surviving = 0usize;
        for span in &range.origins {
            let peer = span.peer;
            for counter in span.counter.start..span.counter.end {
                total += 1;
                let cursor =
                    Cursor::new(Some(loro::ID { peer, counter }), text.id(), Side::Middle, 0);
                if let Ok(position) = doc.get_cursor_pos(&cursor)
                    && position.update.is_none()
                {
                    surviving += 1;
                    first_surviving = first_surviving.min(position.current.pos);
                    last_surviving = last_surviving.max(position.current.pos);
                }
            }
        }
        // Native cursors refer to characters, not universal left/right boundary
        // affinities. Bound a nonempty selection by its surviving origin IDs so an
        // insertion immediately after its last character does not enter the span.
        let positions = if surviving > 0 {
            first_surviving..last_surviving + 1
        } else if total > 0 {
            positions.start..positions.start
        } else {
            positions
        };
        if positions.start > positions.end || positions.end > text.len_unicode() {
            return Ok(
                json!({"status":"ambiguous","document_id":range.document_id,"path":view.path}),
            );
        }
        let byte = |position| {
            text.convert_pos(position, PosType::Unicode, PosType::Bytes)
                .context("invalid_params: invalid Loro cursor offset")
        };
        let bytes = byte(positions.start)?..byte(positions.end)?;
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
