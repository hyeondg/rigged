use crate::ByteRange;
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use loro::cursor::{Cursor, PosType, Side};
use loro::{ContainerTrait, IdSpan};
use loro::{LoroDoc, LoroError, LoroText};
use serde::{Deserialize, Serialize};
use std::ops::Range;

/// A caret has only a fallback. A selection also has nonempty insertion evidence.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "StoredAnchors", into = "StoredAnchors")]
pub struct Anchors {
    fallback: Cursor,
    origins: Option<Origins>,
}

#[derive(Debug, Clone)]
struct Origins {
    spans: Vec<IdSpan>,
    count: usize,
}

impl Origins {
    fn from_stored(spans: Vec<IdSpan>) -> Result<Option<Self>> {
        if spans.is_empty() {
            return Ok(None);
        }
        // Document order may interleave peers or reverse their counter order.
        let mut sorted: Vec<_> = spans.iter().collect();
        sorted.sort_unstable_by_key(|span| (span.peer, span.counter.start));
        let mut previous = None;
        let mut count = 0usize;
        for span in sorted {
            ensure!(
                span.counter.start >= 0 && span.counter.start < span.counter.end,
                "invalid_params: invalid insertion identity span"
            );
            if let Some((peer, end)) = previous {
                ensure!(
                    peer != span.peer || end <= span.counter.start,
                    "invalid_params: duplicate insertion identity"
                );
            }
            previous = Some((span.peer, span.counter.end));
            count = count
                .checked_add((span.counter.end - span.counter.start) as usize)
                .context("invalid_params: oversized origin spans")?;
        }
        Ok(Some(Self { spans, count }))
    }

    fn ids(&self) -> impl Iterator<Item = loro::ID> + '_ {
        self.spans.iter().flat_map(|span| {
            (span.counter.start..span.counter.end).map(move |counter| loro::ID {
                peer: span.peer,
                counter,
            })
        })
    }

    fn capture(text: &LoroText, range: Range<usize>) -> Result<Option<Self>> {
        if range.is_empty() {
            return Ok(None);
        }
        let count = range.len();
        let mut origins: Vec<IdSpan> = Vec::new();
        for position in range {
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

        Ok(Some(Self {
            spans: origins,
            count,
        }))
    }
}

// Older readers expect both fields. They use the start for complete deletion
// and ignore the end when any original character survives.
#[derive(Serialize, Deserialize)]
struct StoredAnchors {
    #[serde(flatten, with = "CursorRange")]
    cursors: Range<Cursor>,
    #[serde(default, rename = "range_policy")]
    policy: RangePolicy,
    #[serde(with = "origin_encoding")]
    origins: Vec<IdSpan>,
}

impl From<Anchors> for StoredAnchors {
    fn from(anchor: Anchors) -> Self {
        Self {
            cursors: anchor.fallback.clone()..anchor.fallback,
            policy: RangePolicy::SurvivingOrigins,
            origins: anchor
                .origins
                .map_or_else(Vec::new, |origins| origins.spans),
        }
    }
}

impl TryFrom<StoredAnchors> for Anchors {
    type Error = anyhow::Error;

    fn try_from(stored: StoredAnchors) -> Result<Self> {
        ensure!(
            stored.cursors.start.container == stored.cursors.end.container,
            "invalid_params: inconsistent cursor containers"
        );
        // Legacy empty-document carets had opposing biases. Preserve the start.
        Ok(Self {
            fallback: stored.cursors.start,
            origins: Origins::from_stored(stored.origins)?,
        })
    }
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
    /// Required insertion or fallback history is unavailable.
    Unavailable,
    /// A valid span or caret, including a selection collapsed by deletion.
    Located(Projection),
}

/// A resolved selection. Counts refer to original Unicode scalars, excluding
/// subsequent insertions even when they lie inside the current byte range.
#[derive(Debug, PartialEq, Eq)]
pub struct Projection {
    /// Current half-open UTF-8 byte range.
    pub bytes: ByteRange,
    /// Number of originally selected Unicode scalars.
    pub original_count: usize,
    /// Number of original insertion identities still visible.
    pub surviving_count: usize,
}

impl Projection {
    /// All originally selected identities disappeared. An original caret is never deleted.
    pub fn is_deleted(&self) -> bool {
        self.original_count > 0 && self.surviving_count == 0
    }

    /// Some original identities survive and some were deleted.
    pub fn is_partially_deleted(&self) -> bool {
        self.surviving_count > 0 && self.surviving_count < self.original_count
    }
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
                Ok(IdSpan::new(peer, span.start, span.end))
            })
            .collect()
    }
}

fn cursor_position(doc: &LoroDoc, cursor: &Cursor) -> Result<Option<loro::cursor::PosQueryResult>> {
    match doc.try_get_cursor_pos(cursor) {
        Ok(position) => Ok(Some(position)),
        Err(
            LoroError::NotFoundError(_)
            | LoroError::FrontiersNotFound(_)
            | LoroError::SwitchToVersionBeforeShallowRoot,
        ) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

impl Anchors {
    /// Capture a right-biased fallback and compressed original IDs. Input
    /// offsets must round-trip exactly through Loro's scalar coordinates.
    pub fn capture(text: &LoroText, range: ByteRange) -> Result<Self> {
        let positions = Self::scalar_range(text, range)?;
        Self::capture_scalars(text, positions)
    }

    fn scalar_range(text: &LoroText, range: ByteRange) -> Result<Range<usize>> {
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
        Ok(first..last)
    }

    fn capture_scalars(text: &LoroText, positions: Range<usize>) -> Result<Self> {
        let fallback = text
            .get_cursor(positions.start, Side::Right)
            .context("invalid_params: cannot anchor selection start")?;
        Ok(Self {
            fallback,
            origins: Origins::capture(text, positions)?,
        })
    }

    fn original_count(&self) -> usize {
        self.origins.as_ref().map_or(0, |origins| origins.count)
    }

    fn validate_container(&self, text: &LoroText) -> Result<()> {
        ensure!(
            self.fallback.container == text.id(),
            "invalid_params: cursor belongs to another document"
        );
        Ok(())
    }

    /// Validate structure without requiring the original checkout.
    pub fn validate(&self, text: &LoroText, quote: &str) -> Result<()> {
        self.validate_container(text)?;
        ensure!(
            self.original_count() == quote.chars().count(),
            "invalid_params: original insertion identities do not match quote length"
        );
        Ok(())
    }

    /// Compare the quote, fallback and ordered insertion identities at the
    /// authored frontier. The caller must supply that exact checkout.
    pub fn verify_at_origin(&self, text: &LoroText, range: ByteRange, quote: &str) -> Result<()> {
        self.validate(text, quote)?;
        let positions = Self::scalar_range(text, range)?;
        ensure!(
            text.slice(positions.start, positions.end)? == quote,
            "invalid_params: quote differs from original text"
        );
        let original = Self::capture_scalars(text, positions)?;
        ensure!(
            self.fallback.encode() == original.fallback.encode()
                && self
                    .origins
                    .iter()
                    .flat_map(Origins::ids)
                    .eq(original.origins.iter().flat_map(Origins::ids)),
            "invalid_params: anchor differs from original selection"
        );
        Ok(())
    }

    /// Project onto the supplied checkout. Missing history yields
    /// [Resolution::Unavailable]. Invalid evidence or bounds return an error.
    /// Validate imported evidence before calling this method.
    pub fn resolve(&self, doc: &LoroDoc, root: &str) -> Result<Resolution> {
        let text = doc.get_text(root);
        self.validate_container(&text)?;
        let mut bounds: Option<Range<usize>> = None;
        let mut surviving_count = 0;
        for id in self.origins.iter().flat_map(Origins::ids) {
            let cursor = Cursor::new(Some(id), text.id(), Side::Middle, 0);
            let Some(position) = cursor_position(doc, &cursor)? else {
                return Ok(Resolution::Unavailable);
            };
            // Loro supplies a replacement cursor when it traces a deleted ID.
            if position.update.is_some() {
                continue;
            }
            let start = position.current.pos;
            let end = start.checked_add(1).context("invalid anchor position")?;
            let span = bounds.get_or_insert(start..end);
            span.start = span.start.min(start);
            span.end = span.end.max(end);
            surviving_count += 1;
        }

        let positions = if let Some(bounds) = bounds {
            bounds
        } else {
            let Some(position) = cursor_position(doc, &self.fallback)? else {
                return Ok(Resolution::Unavailable);
            };
            position.current.pos..position.current.pos
        };
        ensure!(
            positions.start <= positions.end && positions.end <= text.len_unicode(),
            "invalid anchor projection"
        );
        let byte = |position| {
            text.convert_pos(position, PosType::Unicode, PosType::Bytes)
                .context("invalid_params: invalid Loro cursor offset")
        };
        let bytes = byte(positions.start)?..byte(positions.end)?;
        Ok(Resolution::Located(Projection {
            bytes,
            original_count: self.original_count(),
            surviving_count,
        }))
    }
}
