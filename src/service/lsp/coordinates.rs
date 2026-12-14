//! LSP columns count negotiated code units. Rigged uses UTF-8 byte offsets.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use crate::semantic::ByteRange;

#[derive(Clone, Copy)]
pub(super) enum Encoding {
    Utf8,
    Utf16,
    Utf32,
}

impl Encoding {
    pub fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Utf16 => "utf-16",
            Self::Utf32 => "utf-32",
        }
    }

    pub fn parse(value: &Value) -> Result<Self> {
        match value.as_str() {
            Some("utf-8") => Ok(Self::Utf8),
            Some("utf-16") => Ok(Self::Utf16),
            None if value.is_null() => Ok(Self::Utf16),
            Some("utf-32") => Ok(Self::Utf32),
            _ => anyhow::bail!("unsupported position encoding"),
        }
    }

    fn units(self, c: char) -> usize {
        match self {
            Self::Utf8 => c.len_utf8(),
            Self::Utf16 => c.len_utf16(),
            Self::Utf32 => 1,
        }
    }
}

pub(super) struct Lines {
    text: String,
    starts: Vec<usize>,
}

impl Lines {
    pub fn new(text: String) -> Self {
        let starts = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect();
        Self { text, starts }
    }

    pub fn end(&self, encoding: Encoding) -> Result<Value> {
        self.position(self.text.len(), encoding)
    }

    pub fn position(&self, offset: usize, encoding: Encoding) -> Result<Value> {
        let row = self.starts.partition_point(|start| *start <= offset) - 1;
        let prefix = self.text.get(self.starts[row]..offset).context("invalid UTF-8 boundary")?;
        ensure!(!(prefix.ends_with('\r') && self.text.as_bytes().get(offset) == Some(&b'\n')), "split CRLF");
        let column: usize = prefix.chars().map(|c| encoding.units(c)).sum();
        Ok(json!({"line":row,"character":column}))
    }

    fn offset(&self, position: &Value, encoding: Encoding) -> Option<usize> {
        let row = usize::try_from(position["line"].as_u64()?).ok()?;
        let wanted = usize::try_from(position["character"].as_u64()?).ok()?;
        let start = *self.starts.get(row)?;
        let end = self.starts.get(row + 1).copied().unwrap_or(self.text.len());
        let line = self.text.get(start..end)?;
        let line = line.strip_suffix("\r\n").or_else(|| line.strip_suffix('\n')).unwrap_or(line);
        let mut units = 0;
        for (offset, c) in line.char_indices() {
            if units == wanted {
                return Some(start + offset);
            }
            units += encoding.units(c);
            if units > wanted {
                return None;
            }
        }
        (units == wanted).then_some(start + line.len())
    }

    pub fn range(&self, range: &Value, encoding: Encoding) -> Option<ByteRange> {
        let start = self.offset(&range["start"], encoding)?;
        let end = self.offset(&range["end"], encoding)?;
        (start <= end).then_some(ByteRange { start, end })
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
            assert!(lines.offset(&json!({"line":1,"character":1}), encoding).is_none());
        }
        assert!(lines.offset(&json!({"line":0,"character":2}), Encoding::Utf16).is_none());
        assert!(lines.offset(&json!({"line":0,"character":5}), Encoding::Utf8).is_none());
        assert!(lines.position(1, Encoding::Utf8).is_err());
        Ok(())
    }
}
