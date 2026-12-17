use crate::ByteRange;
use anyhow::{Result, anyhow, ensure};
use loro::LoroText;
use text::{Buffer, BufferSnapshot, LineEnding, ReplicaId};

/// A UTF-8 byte range in the original document and the text that replaces it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit<'a> {
    /// Half-open byte offsets before any edits in the batch. An empty range inserts text.
    pub range: ByteRange,
    /// Text to insert in place of the range. An empty string deletes the selection.
    pub replacement: &'a str,
}

/// An ordered, non-overlapping edit batch borrowing a single preimage.
/// Use the same batch for the projection and its matching Loro checkout.
pub struct EditBatch<'a, 'text> {
    buffer: &'a BufferSnapshot,
    edits: &'a [Edit<'text>],
    length: usize,
}

impl<'a, 'text> EditBatch<'a, 'text> {
    /// Sort 1–1024 edits in place. Reject invalid UTF-8 boundaries, overlap,
    /// equal starts, NUL in replacements and results above the byte limit.
    /// A failed validation may leave the input sorted.
    pub fn new(
        buffer: &'a BufferSnapshot,
        edits: &'a mut [Edit<'text>],
        limit: usize,
    ) -> Result<Self> {
        ensure!(
            (1..=1024).contains(&edits.len()),
            "invalid_params: expected between 1 and 1024 edits"
        );
        edits.sort_by_key(|Edit { range, .. }| (range.start, range.end));
        let mut length = buffer.len();
        let mut previous: Option<&ByteRange> = None;
        for Edit { range, replacement } in edits.iter() {
            crate::validate(buffer.as_rope(), range)?;
            ensure!(
                replacement.len() <= limit,
                "invalid_params: edit text exceeds {limit} bytes"
            );
            ensure!(
                !replacement.contains('\0'),
                "invalid_params: edit text contains NUL"
            );
            if let Some(previous) = previous {
                ensure!(
                    range.start >= previous.end && range.start != previous.start,
                    "invalid_params: edit ranges overlap or share an ambiguous insertion position"
                );
            }
            length = (length - range.len())
                .checked_add(replacement.len())
                .ok_or_else(|| anyhow!("invalid_params: edit length overflow"))?;
            previous = Some(range);
        }
        ensure!(
            length <= limit,
            "invalid_params: resulting document exceeds {limit} bytes"
        );

        Ok(Self {
            buffer,
            edits,
            length,
        })
    }

    /// Build a fresh local Zed projection without recording replicated history.
    pub fn snapshot(&self) -> Result<BufferSnapshot> {
        let edits = self.edits;
        let length = self.length;
        // Loro owns the history. Start each edit transaction from the shared
        // visible rope so Zed's local operation log never becomes a second replica.
        let mut rope = self.buffer.as_rope().clone();
        let local_id = self.buffer.remote_id();
        let buffer = if edits.iter().any(|edit| edit.replacement.contains('\r')) {
            // Zed normalizes lone CR characters, which would change
            // the byte offsets of an existing Teammates document.
            for Edit { range, replacement } in edits.iter().rev() {
                rope.replace(range.clone(), replacement);
            }
            Buffer::new_normalized(ReplicaId::LOCAL, local_id, LineEnding::Unix, rope)
                .into_snapshot()
        } else {
            let mut buffer =
                Buffer::new_normalized(ReplicaId::LOCAL, local_id, LineEnding::Unix, rope);
            buffer
                .snapshot_with_edits(
                    edits
                        .iter()
                        .map(|edit| (edit.range.clone(), edit.replacement)),
                )
                .snapshot
        };
        ensure!(
            buffer.len() == length,
            "postimage: unexpected document length"
        );
        Ok(buffer)
    }

    /// Apply in descending order so every offset addresses the original text.
    /// The caller must supply the same document and revision. Only the byte
    /// length is checked here. The caller owns commit and rollback on failure.
    pub fn apply(&self, text: &LoroText) -> Result<()> {
        ensure!(
            text.len_utf8() == self.buffer.len(),
            "preimage: unexpected document length"
        );
        for Edit { range, replacement } in self.edits.iter().rev() {
            text.delete_utf8(range.start, range.len())?;
            text.insert_utf8(range.start, replacement)?;
        }
        Ok(())
    }
}

/// Seed a newly opened text container.
pub fn initialize(text: &LoroText, initial: &str) -> Result<()> {
    ensure!(text.len_utf8() == 0, "preimage: expected empty document");
    text.insert_utf8(0, initial)?;
    Ok(())
}

/// Preserve unchanged insertion identities with a refined full-text diff.
pub fn replace(text: &LoroText, replacement: &str) -> Result<()> {
    text.update(
        replacement,
        loro::UpdateOptions {
            timeout_ms: Some(2000.0),
            use_refined_diff: true,
        },
    )
    .map_err(|error| anyhow!("invalid_params: replacement diff failed: {error:?}"))
}
