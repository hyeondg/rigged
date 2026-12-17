//! LSP columns count negotiated code units. Teammates uses UTF-8 byte offsets.
use crate::ByteRange;
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use text::{BufferSnapshot, Point, PointUtf16, Unclipped};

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

    /// Cover the entire mirrored document for incremental replacement.
    pub fn full_range(self, buffer: &BufferSnapshot) -> Result<Value> {
        Ok(json!({
            "start": self.point_to_lsp(buffer, 0)?,
            "end": self.point_to_lsp(buffer, buffer.len())?,
        }))
    }

    /// Convert a byte offset, rejecting split code points and CRLF pairs.
    pub fn point_to_lsp(self, buffer: &BufferSnapshot, offset: usize) -> Result<Value> {
        crate::validate(buffer.as_rope(), &(offset..offset))?;
        ensure!(!splits_crlf(buffer, offset), "split CRLF");
        let point = buffer.offset_to_point(offset);
        let column = match self {
            Encoding::Utf8 => point.column as usize,
            Encoding::Utf16 => buffer.offset_to_point_utf16(offset).column as usize,
            Encoding::Utf32 => buffer
                .as_rope()
                .chunks_in_range(offset - point.column as usize..offset)
                .map(|chunk| chunk.chars().count())
                .sum(),
        };
        Ok(json!({"line":point.row,"character":column}))
    }

    /// Decode one position without silently clipping invalid columns.
    fn offset(self, buffer: &BufferSnapshot, position: &Value) -> Option<usize> {
        let row = u32::try_from(position["line"].as_u64()?).ok()?;
        let column = u32::try_from(position["character"].as_u64()?).ok()?;
        if row > buffer.max_point().row || column > buffer.line_len(row) {
            return None;
        }
        let start = buffer.point_to_offset(Point::new(row, 0));
        let offset = match self {
            Encoding::Utf8 => start + column as usize,
            Encoding::Utf16 => {
                let point = PointUtf16::new(row, column);
                let offset = buffer.unclipped_point_utf16_to_offset(Unclipped(point));
                if buffer.offset_to_point_utf16(offset) != point {
                    return None;
                }
                offset
            }
            Encoding::Utf32 => {
                let mut chars = buffer.chars_at(start);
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
        (buffer.as_rope().is_char_boundary(offset) && !splits_crlf(buffer, offset))
            .then_some(offset)
    }

    /// Decode a selection, rejecting invalid or reversed endpoints.
    pub fn range_from_lsp(self, buffer: &BufferSnapshot, range: &Value) -> Option<ByteRange> {
        let start = self.offset(buffer, &range["start"])?;
        let end = self.offset(buffer, &range["end"])?;
        (start <= end).then_some(start..end)
    }
}

fn splits_crlf(buffer: &BufferSnapshot, offset: usize) -> bool {
    buffer.chars_at(offset).next() == Some('\n')
        && buffer.reversed_chars_at(offset).next() == Some('\r')
}

#[cfg(test)]
mod tests {
    use super::*;
    use text::{Buffer, BufferId, LineEnding, ReplicaId};

    fn snapshot(source: &str) -> Result<BufferSnapshot> {
        Ok(Buffer::new_normalized(
            ReplicaId::LOCAL,
            BufferId::new(1)?,
            LineEnding::Unix,
            source.into(),
        )
        .into_snapshot())
    }

    #[test]
    fn positions_round_trip_without_splitting_characters_or_newlines() -> Result<()> {
        let buffer = snapshot("한🙂e\u{301}\r\n\n")?;
        for encoding in [Encoding::Utf8, Encoding::Utf16, Encoding::Utf32] {
            for offset in [0, 3, 7, 8, 10, 12, 13] {
                let pos = encoding.point_to_lsp(&buffer, offset)?;
                assert_eq!(encoding.offset(&buffer, &pos), Some(offset));
            }
            assert!(encoding.point_to_lsp(&buffer, 11).is_err());
            assert!(
                encoding
                    .offset(&buffer, &json!({"line":1,"character":1}))
                    .is_none()
            );
        }
        assert!(
            Encoding::Utf16
                .offset(&buffer, &json!({"line":0,"character":2}))
                .is_none()
        );
        assert!(
            Encoding::Utf8
                .offset(&buffer, &json!({"line":0,"character":5}))
                .is_none()
        );
        assert!(Encoding::Utf8.point_to_lsp(&buffer, 1).is_err());
        Ok(())
    }

    #[test]
    fn positions_across_chunks_match_unicode_code_units() -> Result<()> {
        let line = "한🙂a\u{301}".repeat(300);
        let source = format!("{line}\n{line}");
        let buffer = snapshot(&source)?;
        for (offset, _) in line.char_indices().step_by(7) {
            let prefix = &line[..offset];
            let absolute = line.len() + 1 + offset;
            for (encoding, column) in [
                (Encoding::Utf8, offset),
                (Encoding::Utf16, prefix.encode_utf16().count()),
                (Encoding::Utf32, prefix.chars().count()),
            ] {
                let position = json!({"line":1,"character":column});
                assert_eq!(encoding.point_to_lsp(&buffer, absolute)?, position);
                assert_eq!(encoding.offset(&buffer, &position), Some(absolute));
            }
        }
        Ok(())
    }
}
