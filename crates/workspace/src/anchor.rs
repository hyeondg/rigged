use super::*;
use loro::ContainerTrait;
use loro::cursor::{Cursor, PosType, Side};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct AnchoredRange {
    pub(super) document_id: DocumentId,
    path: PathBuf,
    version: Version,
    #[serde(flatten)]
    pub(super) bytes: Range<usize>,
    pub(super) quote: String,
    start_cursor: String,
    end_cursor: String,
    #[serde(default = "default_range_policy")]
    range_policy: String,
    // Compressed original insertion identities, not parser/rope node IDs.
    origins: Vec<OriginSpan>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OriginSpan {
    peer: String,
    start: i32,
    end: i32,
}

fn default_range_policy() -> String {
    "surviving-origin-span-excluding-outer-insertions".into()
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
        let mut origins: Vec<OriginSpan> = Vec::new();
        for position in first..last {
            if let Some(id) = text.get_cursor(position, Side::Middle).and_then(|c| c.id) {
                let peer = id.peer.to_string();
                if let Some(previous) = origins.last_mut()
                    && previous.peer == peer
                    && previous.end == id.counter
                {
                    previous.end += 1;
                    continue;
                }
                origins.push(OriginSpan {
                    peer,
                    start: id.counter,
                    end: id.counter + 1,
                });
            }
        }
        Ok(AnchoredRange {
            document_id: view.id.into(),
            path: view.path.clone(),
            version: Version::current(self.scope(), doc),
            bytes: range,
            quote,
            start_cursor: BASE64.encode(start_cursor.encode()),
            end_cursor: BASE64.encode(end_cursor.encode()),
            range_policy: default_range_policy(),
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
    if range.bytes.start > range.bytes.end
        || range.bytes.len() != range.quote.len()
        || range.range_policy != default_range_policy()
    {
        bail!("invalid_params: invalid original annotation range");
    }
    let id = range.version.scope().to_string();
    if id != workspace && !read_record(doc, "identity", &id)?.is_some_and(|v| v["thread_id"] == id)
    {
        bail!("workspace_mismatch: annotation version belongs to another workspace");
    }
    let container = doc.get_text(text_root(&range.document_id.to_string())).id();
    for encoded in [&range.start_cursor, &range.end_cursor] {
        let cursor = Cursor::decode(&BASE64.decode(encoded)?)?;
        if cursor.container != container {
            bail!("invalid_params: annotation cursor belongs to another document");
        }
    }
    let mut count = 0usize;
    for span in &range.origins {
        span.peer
            .parse::<u64>()
            .context("invalid_params: invalid insertion peer")?;
        if span.start < 0 || span.end < span.start {
            bail!("invalid_params: invalid insertion identity span");
        }
        count = count
            .checked_add((span.end - span.start) as usize)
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
        let start = Cursor::decode(&BASE64.decode(&range.start_cursor)?)?;
        let end = Cursor::decode(&BASE64.decode(&range.end_cursor)?)?;
        let positions = match (doc.get_cursor_pos(&start), doc.get_cursor_pos(&end)) {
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
            let peer = span
                .peer
                .parse::<u64>()
                .context("invalid_params: invalid origin peer")?;
            for counter in span.start..span.end {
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
