use std::fmt;
use std::ops::{Deref, Range};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use protocol::{DocumentId, MAX_BUFFER_BYTES};
use serde::ser::{SerializeStruct, Serializer};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use text::{Buffer, BufferId, BufferSnapshot, LineEnding, ReplicaId, Rope};
use uuid::Uuid;

use super::{hash, validate_text};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct DocumentRecord {
    pub(super) document_id: DocumentId,
    pub(super) path: PathBuf,
    pub(super) created_at: String,
}

/// A UTF-8 byte range in the original document and the text that replaces it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit<'a> {
    /// Half-open byte offsets before any edits in the batch. An empty range inserts text.
    pub range: Range<usize>,
    /// Text to insert in place of the range. An empty string deletes the selection.
    pub replacement: &'a str,
}

/// A shared [`Document`] paired with the thread version at which it was read.
///
/// Dereferences to the document. Cloning the view shares its buffer.
/// A document can be shared by multiple workspace versions.
#[derive(Clone)]
pub struct DocumentView {
    /// Snapshot shared with other readers.
    pub document: Arc<Document>,
    /// Opaque thread version for interpreting selections against this snapshot.
    pub version: String,
}

impl Deref for DocumentView {
    type Target = Document;

    fn deref(&self) -> &Document {
        &self.document
    }
}

impl fmt::Debug for DocumentView {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DocumentView")
            .field("id", &self.id)
            .field("version", &self.version)
            .finish()
    }
}

impl Serialize for DocumentView {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut view = serializer.serialize_struct("DocumentView", 9)?;
        view.serialize_field("document_id", &self.id)?;
        view.serialize_field("path", &self.path)?;
        view.serialize_field("text", &format_args!("{}", self.rope()))?;
        view.serialize_field("version", &self.version)?;
        view.serialize_field("content_hash", &self.content_hash)?;
        view.serialize_field("byte_length", &self.byte_length())?;
        view.serialize_field("line_count", &self.line_count())?;
        view.serialize_field("path_candidates", &self.path_candidates)?;
        view.serialize_field("retired", &self.retired)?;
        view.end()
    }
}

/// An immutable text snapshot keyed by UUID across renames.
///
/// Use [`Self::rope`] to avoid copying the entire buffer and [`Self::text_in`]
/// for a validated selection. Use [`DocumentView`] to retain the thread version.
#[derive(Clone)]
pub struct Document {
    /// Stable document identity, independent of the path and text.
    pub id: Uuid,
    /// Projected project-relative path. Check [`Self::path_candidates`] for conflicts.
    pub path: PathBuf,
    /// Competing path claims for this document. Other documents can claim the same path.
    pub path_candidates: Vec<PathBuf>,
    /// Whether the document has been withdrawn from the active file set.
    pub retired: bool,
    /// Lowercase hexadecimal SHA-256 digest of the text bytes.
    pub content_hash: String,
    buffer: BufferSnapshot,
}

impl Document {
    pub(super) fn new(
        id: Uuid,
        path: PathBuf,
        paths: Vec<PathBuf>,
        retired: bool,
        text: &str,
    ) -> Result<Self> {
        validate_text(text, MAX_BUFFER_BYTES, "document text")?;
        // Zed requires a nonzero u64 for local anchors. The full UUID remains
        // the only key used for persistence, replication and external requests.
        let local_id = BufferId::new(id.as_u64_pair().1.max(1))?;
        let buffer = Buffer::new_normalized(
            ReplicaId::LOCAL,
            local_id,
            LineEnding::Unix,
            Rope::from(text),
        );
        Ok(Self {
            id,
            path,
            path_candidates: paths,
            retired,
            content_hash: hash(text.as_bytes()),
            buffer: buffer.into_snapshot(),
        })
    }

    pub(crate) fn snapshot(&self) -> &BufferSnapshot {
        &self.buffer
    }

    /// Borrows the projected path as UTF-8.
    ///
    /// # Errors
    ///
    /// Fails if the path cannot be represented as UTF-8.
    pub fn path_str(&self) -> Result<&str> {
        self.path
            .to_str()
            .context("invalid_params: document path must be UTF-8")
    }

    /// Borrows the underlying rope without allocating a contiguous string.
    pub fn rope(&self) -> &Rope {
        self.buffer.as_rope()
    }

    /// Returns the UTF-8 byte length, also the largest valid selection endpoint.
    pub fn byte_length(&self) -> usize {
        self.buffer.len()
    }

    /// Counts lines, including the empty line after a final newline. Empty text has one line.
    pub fn line_count(&self) -> usize {
        self.buffer.max_point().row as usize + 1
    }

    /// Copies the entire snapshot into a contiguous string.
    pub fn text(&self) -> String {
        self.buffer.text()
    }

    pub(super) fn validate_range(&self, range: &Range<usize>) -> Result<()> {
        let Range { start, end } = *range;
        ensure!(
            start <= end
                && end <= self.buffer.len()
                && self.rope().is_char_boundary(start)
                && self.rope().is_char_boundary(end),
            "invalid_params: range must be ordered UTF-8 byte boundaries within the document"
        );
        Ok(())
    }

    /// Copies a half-open UTF-8 byte range. An empty range returns an empty string.
    ///
    /// # Errors
    ///
    /// Fails if the range is reversed, exceeds the buffer, or splits a UTF-8 code point.
    pub fn text_in(&self, range: Range<usize>) -> Result<String> {
        self.validate_range(&range)?;
        Ok(self.buffer.text_for_range(range).collect())
    }

    pub(super) fn edited(&self, edits: &mut [Edit<'_>]) -> Result<Arc<Self>> {
        ensure!(
            (1..=1024).contains(&edits.len()),
            "invalid_params: expected between 1 and 1024 edits"
        );
        edits.sort_by_key(|Edit { range, .. }| (range.start, range.end));
        let mut length = self.buffer.len();
        let mut previous: Option<&Range<usize>> = None;
        for Edit { range, replacement } in edits.iter() {
            self.validate_range(range)?;
            validate_text(replacement, MAX_BUFFER_BYTES, "edit text")?;
            if let Some(previous) = previous {
                ensure!(
                    range.start >= previous.end && range.start != previous.start,
                    "invalid_params: edit ranges overlap or share an ambiguous insertion position"
                );
            }
            length = length - range.len() + replacement.len();
            previous = Some(range);
        }
        ensure!(
            length <= MAX_BUFFER_BYTES,
            "invalid_params: resulting document exceeds 1 MiB"
        );

        // Loro owns the history. Start each edit transaction from the shared
        // visible rope so Zed's local operation log never becomes a second replica.
        let mut rope = self.rope().clone();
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
        let mut digest = Sha256::new();
        let mut carriage_return = false;
        for chunk in buffer.as_rope().chunks() {
            ensure!(
                !(carriage_return && chunk.starts_with('\n')) && !chunk.contains("\r\n"),
                "postimage: invalid normalized result"
            );
            carriage_return = chunk.ends_with('\r');
            digest.update(chunk.as_bytes());
        }
        Ok(Arc::new(Self {
            buffer,
            content_hash: format!("{:x}", digest.finalize()),
            ..self.clone()
        }))
    }

    pub(super) fn view(self: &Arc<Self>, version: String) -> DocumentView {
        DocumentView {
            document: Arc::clone(self),
            version,
        }
    }
}

#[cfg(test)]
mod tests {
    use protocol::Method;
    use serde_json::json;
    use text::{Point, PointUtf16};

    use super::*;
    use crate::string;
    use crate::test_support::TestWorkspace;

    #[test]
    fn views_share_the_pinned_document_and_serialize_the_original_version() -> Result<()> {
        let mut replica = TestWorkspace::new();
        let file = replica.create("demo.txt", "a한🙂\n");
        let id = string(&file, "document_id")?;
        let view = replica.workspace.primary.document(id, None)?;
        let original = replica.workspace.primary.document_snapshot(id, None)?;
        assert!(Arc::ptr_eq(&view.document, &original));
        assert!(Arc::ptr_eq(&view.clone().document, &original));

        replica.edit(id, 1..8, "");
        let head = replica.workspace.primary.document(id, None)?;
        assert!(!Arc::ptr_eq(&view.document, &head.document));
        assert_ne!(head.version, view.version);
        assert_eq!(head.text(), "a\n");
        assert_eq!(
            serde_json::to_value(&view)?,
            json!({
                "document_id":id, "path":"demo.txt", "path_candidates":["demo.txt"], "retired":false,
                "text":"a한🙂\n", "version":file["version"], "content_hash":file["content_hash"],
                "byte_length":9, "line_count":2
            })
        );
        Ok(())
    }

    #[test]
    fn staged_edits_keep_the_preimage_and_round_trip_through_loro() -> Result<()> {
        let mut replica = TestWorkspace::new();
        let prefix = "a한🙂".repeat(1000);
        let input = format!("{prefix}\nlast");
        let file = replica.create("demo.txt", &input);
        let id = string(&file, "document_id")?;
        let initial = replica.workspace.primary.document_snapshot(id, None)?;
        assert_eq!(initial.id, Uuid::parse_str(id)?);
        assert!(initial.rope().chunks().count() > 1);
        assert_eq!(
            initial.rope().offset_to_point(prefix.len()),
            Point::new(0, 8000)
        );
        assert_eq!(
            initial.rope().offset_to_point_utf16(prefix.len()),
            PointUtf16::new(0, 4000)
        );
        let result = replica.workspace.request(
            Method::DocumentEdit,
            json!({
                "op_id":Uuid::new_v4(),"document_id":id,"base_version":file["version"],
                "edits":[{"start":8001,"end":8005,"text":"마지막"},{"start":1,"end":8,"text":"🙂\n"}]
            }),
        )?;
        let expected = format!("a🙂\n{}\n마지막", "a한🙂".repeat(999));
        let head = replica.workspace.primary.document_snapshot(id, None)?;
        assert_eq!(result["text"], expected);
        assert_eq!(result["line_count"], 3);
        assert_eq!(head.content_hash, hash(expected.as_bytes()));
        assert_eq!(head.id, initial.id);
        assert_eq!(initial.snapshot().text(), input);
        let mut peer = TestWorkspace::new();
        peer.import(replica.export());
        peer.restart();
        let restored = peer.workspace.primary.document_snapshot(id, None)?;
        assert_eq!(restored.id, head.id);
        assert_eq!(restored.snapshot().text(), expected);
        assert_eq!(restored.rope().max_point(), head.rope().max_point());
        Ok(())
    }

    #[test]
    fn standalone_carriage_return_is_preserved_and_crlf_splices_are_atomic() -> Result<()> {
        let mut replica = TestWorkspace::new();
        let file = replica.create("demo.txt", "hello");
        let id = string(&file, "document_id")?;
        replica.edit(id, 5..5, "\r");
        let before = replica.read(id);
        assert_eq!(before.text(), "hello\r");
        let result = replica.workspace.request(
            Method::DocumentEdit,
            json!({
                "op_id":Uuid::new_v4(), "document_id":id,"base_version":before.version,
                "edits":[{"start":6,"end":6,"text":"\n"}]
            }),
        );
        assert!(result.is_err());
        assert_eq!(replica.read(id).version, before.version);
        assert_eq!(replica.read(id).text(), before.text());
        Ok(())
    }
}
