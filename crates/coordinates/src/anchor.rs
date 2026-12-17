use crate::ByteRange;
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use loro::cursor::{Cursor, PosType, Side};
use loro::{ContainerTrait, IdSpan};
use loro::{LoroDoc, LoroText};
use serde::{Deserialize, Serialize};
use std::ops::Range;

/// Endpoints and insertion identities captured at one Loro frontier.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Anchors {
    #[serde(flatten, with = "CursorRange")]
    cursors: Range<Cursor>,
    #[serde(default)]
    range_policy: RangePolicy,
    #[serde(with = "origin_encoding")]
    origins: Vec<IdSpan>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
enum RangePolicy {
    #[default]
    #[serde(rename = "surviving-origin-span-excluding-outer-insertions")]
    SurvivingOrigins,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Range<Cursor>")]
struct CursorRange {
    #[serde(rename = "start_cursor", with = "cursor_encoding")]
    start: Cursor,
    #[serde(rename = "end_cursor", with = "cursor_encoding")]
    end: Cursor,
}

/// Projected selection at the requested frontier.
#[derive(Debug, PartialEq, Eq)]
pub enum Resolution {
    /// History cannot resolve at least one endpoint.
    Unavailable,
    /// Endpoint ordering or bounds are inconsistent.
    Ambiguous,
    /// A resolved span may collapse to a caret after deletion.
    Located {
        /// Current UTF-8 byte range.
        bytes: ByteRange,
        /// Original Unicode scalar count.
        total: usize,
        /// Original insertions still visible.
        surviving: usize,
    },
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

impl Anchors {
    /// Capture inward-facing cursors and compressed original IDs. Input
    /// offsets must round-trip exactly through Loro's scalar coordinates.
    pub fn capture(text: &LoroText, range: ByteRange) -> Result<Self> {
        ensure!(
            range.start <= range.end && range.end <= text.len_utf8(),
            "invalid_params: invalid Loro range"
        );
        let scalar = |byte| {
            text.convert_pos(byte, PosType::Bytes, PosType::Unicode)
                .context("invalid_params: invalid Loro text offset")
        };
        let first = scalar(range.start)?;
        let last = scalar(range.end)?;
        ensure!(
            text.convert_pos(first, PosType::Unicode, PosType::Bytes) == Some(range.start)
                && text.convert_pos(last, PosType::Unicode, PosType::Bytes) == Some(range.end),
            "invalid_params: split UTF-8 code point"
        );
        let start_cursor = text
            .get_cursor(first, Side::Right)
            .context("invalid_params: cannot anchor selection start")?;
        let end_cursor = text
            .get_cursor(last, Side::Left)
            .context("invalid_params: cannot anchor selection end")?;
        let mut origins: Vec<IdSpan> = Vec::new();
        for position in first..last {
            let id = text
                .get_cursor(position, Side::Middle)
                .and_then(|c| c.id)
                .context("invalid_params: missing insertion identity")?;
            if let Some(previous) = origins.last_mut()
                && previous.peer == id.peer
                && previous.counter.end == id.counter
            {
                previous.counter.end += 1;
                continue;
            }
            origins.push(IdSpan::new(id.peer, id.counter, id.counter + 1));
        }

        Ok(Self {
            cursors: start_cursor..end_cursor,
            range_policy: RangePolicy::default(),
            origins,
        })
    }

    /// Check imported evidence against the owning text and original quote.
    pub fn validate(&self, text: &LoroText, quote: &str) -> Result<()> {
        let container = text.id();
        for cursor in [&self.cursors.start, &self.cursors.end] {
            if cursor.container != container {
                bail!("invalid_params: annotation cursor belongs to another document");
            }
        }
        let mut count = 0usize;
        for span in &self.origins {
            count = count
                .checked_add((span.counter.end - span.counter.start) as usize)
                .context("invalid_params: oversized origin span")?;
            if count > quote.len() {
                bail!("invalid_params: oversized origin spans");
            }
        }
        if count != quote.chars().count() {
            bail!("invalid_params: original insertion identities do not match quote length");
        }
        Ok(())
    }

    /// Resolve against the supplied document at its current checkout.
    pub fn resolve(&self, doc: &LoroDoc, root: &str) -> Result<Resolution> {
        let text = doc.get_text(root);
        ensure!(
            self.cursors.start.container == text.id() && self.cursors.end.container == text.id(),
            "invalid_params: cursor belongs to another document"
        );
        let positions = match (
            doc.try_get_cursor_pos(&self.cursors.start),
            doc.try_get_cursor_pos(&self.cursors.end),
        ) {
            (Ok(start), Ok(end)) => start.current.pos..end.current.pos,
            _ => return Ok(Resolution::Unavailable),
        };
        let mut surviving = 0usize;
        let mut total = 0usize;
        let mut first_surviving = usize::MAX;
        let mut last_surviving = 0usize;
        for span in &self.origins {
            let peer = span.peer;
            for counter in span.counter.start..span.counter.end {
                total += 1;
                let cursor =
                    Cursor::new(Some(loro::ID { peer, counter }), text.id(), Side::Middle, 0);
                let Ok(position) = doc.try_get_cursor_pos(&cursor) else {
                    return Ok(Resolution::Unavailable);
                };
                if position.update.is_none() {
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
            return Ok(Resolution::Ambiguous);
        }
        let byte = |position| {
            text.convert_pos(position, PosType::Unicode, PosType::Bytes)
                .context("invalid_params: invalid Loro cursor offset")
        };
        let bytes = byte(positions.start)?..byte(positions.end)?;
        Ok(Resolution::Located {
            bytes,
            total,
            surviving,
        })
    }
}
