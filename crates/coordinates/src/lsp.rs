//! LSP columns count negotiated code units. Teammates uses UTF-8 byte offsets.
use crate::ByteRange;
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use text::{Point, PointUtf16, Rope, Unclipped};

/// Negotiated LSP position encoding.
#[derive(Clone, Copy)]
pub enum Encoding {
    /// UTF-8 bytes.
    Utf8,
    /// UTF-16 code units (the LSP default).
    Utf16,
    /// Unicode scalar values.
    Utf32,
}

impl Encoding {
    /// Wire identifier sent during initialization.
    pub fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Utf16 => "utf-16",
            Self::Utf32 => "utf-32",
        }
    }

    /// Decode an advertised encoding, defaulting to UTF-16 when absent.
    pub fn parse(value: &Value) -> Result<Self> {
        match value.as_str() {
            Some("utf-8") => Ok(Self::Utf8),
            Some("utf-16") => Ok(Self::Utf16),
            None if value.is_null() => Ok(Self::Utf16),
            Some("utf-32") => Ok(Self::Utf32),
            _ => anyhow::bail!("unsupported position encoding"),
        }
    }
}

/// Immutable rope mirror for one LSP document version.
pub struct Lines {
    rope: Rope,
}

impl Lines {
    /// Bind conversion to one snapshot.
    pub fn new(rope: Rope) -> Self {
        Self { rope }
    }

    /// Encode byte endpoints in the negotiated units.
    pub fn encode_range(&self, range: ByteRange, encoding: Encoding) -> Result<Value> {
        crate::validate(&self.rope, &range)?;
        Ok(
            json!({"start":self.position(range.start,encoding)?, "end":self.position(range.end,encoding)?}),
        )
    }

    /// Cover the entire mirrored document for incremental replacement.
    pub fn full_range(&self, encoding: Encoding) -> Result<Value> {
        self.encode_range(0..self.rope.len(), encoding)
    }

    fn splits_crlf(&self, offset: usize) -> bool {
        self.rope.chars_at(offset).next() == Some('\n')
            && self.rope.reversed_chars_at(offset).next() == Some('\r')
    }

    /// Convert a byte offset, rejecting split code points and CRLF pairs.
    pub fn position(&self, offset: usize, encoding: Encoding) -> Result<Value> {
        crate::validate(&self.rope, &(offset..offset))?;
        ensure!(!self.splits_crlf(offset), "split CRLF");
        let point = self.rope.offset_to_point(offset);
        let column = match encoding {
            Encoding::Utf8 => point.column as usize,
            Encoding::Utf16 => self.rope.offset_to_point_utf16(offset).column as usize,
            Encoding::Utf32 => self
                .rope
                .chunks_in_range(offset - point.column as usize..offset)
                .map(|chunk| chunk.chars().count())
                .sum(),
        };
        Ok(json!({"line":point.row,"character":column}))
    }

    /// Decode one position without silently clipping invalid columns.
    pub fn offset(&self, position: &Value, encoding: Encoding) -> Option<usize> {
        let row = u32::try_from(position["line"].as_u64()?).ok()?;
        let column = u32::try_from(position["character"].as_u64()?).ok()?;
        if row > self.rope.max_point().row || column > self.rope.line_len(row) {
            return None;
        }
        let start = self.rope.point_to_offset(Point::new(row, 0));
        let offset = match encoding {
            Encoding::Utf8 => start + column as usize,
            Encoding::Utf16 => {
                let point = PointUtf16::new(row, column);
                let offset = self.rope.unclipped_point_utf16_to_offset(Unclipped(point));
                if self.rope.offset_to_point_utf16(offset) != point {
                    return None;
                }
                offset
            }
            Encoding::Utf32 => {
                let mut chars = self.rope.chars_at(start);
                let mut offset = start;
                for _ in 0..column {
                    let character = chars.next()?;
                    if character == '\n' {
                        return None;
                    }
                    offset += character.len_utf8();
                }
                offset
            }
        };
        (self.rope.is_char_boundary(offset) && !self.splits_crlf(offset)).then_some(offset)
    }

    /// Decode a selection, rejecting invalid or reversed endpoints.
    pub fn range(&self, range: &Value, encoding: Encoding) -> Option<ByteRange> {
        let start = self.offset(&range["start"], encoding)?;
        let end = self.offset(&range["end"], encoding)?;
        (start <= end).then_some(start..end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn positions_round_trip_without_splitting_characters_or_newlines() -> Result<()> {
        let lines = Lines::new("한🙂e\u{301}\r\n\n".into());
        for encoding in [Encoding::Utf8, Encoding::Utf16, Encoding::Utf32] {
            for offset in [0, 3, 7, 8, 10, 12, 13] {
                let pos = lines.position(offset, encoding)?;
                assert_eq!(lines.offset(&pos, encoding), Some(offset));
            }
            assert!(lines.position(11, encoding).is_err());
            assert!(
                lines
                    .offset(&json!({"line":1,"character":1}), encoding)
                    .is_none()
            );
        }
        assert!(
            lines
                .offset(&json!({"line":0,"character":2}), Encoding::Utf16)
                .is_none()
        );
        assert!(
            lines
                .offset(&json!({"line":0,"character":5}), Encoding::Utf8)
                .is_none()
        );
        assert!(lines.position(1, Encoding::Utf8).is_err());
        Ok(())
    }

    #[test]
    fn positions_across_chunks_match_unicode_code_units() -> Result<()> {
        let line = "한🙂a\u{301}".repeat(300);
        let source = format!("{line}\n{line}");
        let lines = Lines::new(Rope::from(&source));
        for (offset, _) in line.char_indices().step_by(7) {
            let prefix = &line[..offset];
            let absolute = line.len() + 1 + offset;
            for (encoding, column) in [
                (Encoding::Utf8, offset),
                (Encoding::Utf16, prefix.encode_utf16().count()),
                (Encoding::Utf32, prefix.chars().count()),
            ] {
                let position = json!({"line":1,"character":column});
                assert_eq!(lines.position(absolute, encoding)?, position);
                assert_eq!(lines.offset(&position, encoding), Some(absolute));
            }
        }
        Ok(())
    }
}
