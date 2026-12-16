use std::sync::Arc;

use anyhow::{Result, ensure};
use protocol::MAX_BUFFER_BYTES;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use text::{Buffer, BufferId, BufferSnapshot, LineEnding, ReplicaId, Rope};
use uuid::Uuid;

use super::{hash, validate_text};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentView {
    pub document_id: String,
    pub path: String,
    pub text: String,
    pub version: String,
    pub content_hash: String,
    pub byte_length: usize,
    pub line_count: usize,
    pub path_candidates: Vec<String>,
    #[serde(default)]
    pub retired: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct Edit {
    pub start: usize,
    pub end: usize,
    pub text: String,
}

#[derive(Clone)]
pub struct Document {
    pub id: Uuid,
    pub path: String,
    pub path_candidates: Vec<String>,
    pub retired: bool,
    pub content_hash: String,
    buffer: BufferSnapshot,
}

impl Document {
    pub(super) fn new(id: Uuid, path: String, paths: Vec<String>, retired: bool, text: &str) -> Result<Self> {
        validate_text(text, MAX_BUFFER_BYTES, "document text")?;
        // Zed requires a nonzero u64 for local anchors. The full UUID remains
        // the only key used for persistence, replication and external requests.
        let local_id = BufferId::new(id.as_u64_pair().1.max(1))?;
        let buffer = Buffer::new_normalized(ReplicaId::LOCAL, local_id, LineEnding::Unix, Rope::from(text));
        Ok(Self {
            id,
            path,
            path_candidates: paths,
            retired,
            content_hash: hash(text.as_bytes()),
            buffer: buffer.snapshot().clone(),
        })
    }

    pub(crate) fn snapshot(&self) -> &BufferSnapshot {
        &self.buffer
    }

    pub fn rope(&self) -> &Rope {
        self.buffer.as_rope()
    }

    pub(super) fn validate_range(&self, start: usize, end: usize) -> Result<()> {
        ensure!(
            start <= end
                && end <= self.buffer.len()
                && self.rope().is_char_boundary(start)
                && self.rope().is_char_boundary(end),
            "invalid_params: range must be ordered UTF-8 byte boundaries within the document"
        );
        Ok(())
    }

    pub fn text_in(&self, start: usize, end: usize) -> Result<String> {
        self.validate_range(start, end)?;
        Ok(self.buffer.text_for_range(start..end).collect())
    }

    pub(super) fn edited(&self, edits: &mut [Edit]) -> Result<Arc<Self>> {
        ensure!((1..=1024).contains(&edits.len()), "invalid_params: expected between 1 and 1024 edits");
        edits.sort_by_key(|edit| (edit.start, edit.end));
        let mut length = self.buffer.len();
        let mut previous = None;
        for edit in edits.iter() {
            self.validate_range(edit.start, edit.end)?;
            validate_text(&edit.text, MAX_BUFFER_BYTES, "edit text")?;
            if let Some((start, end)) = previous {
                ensure!(
                    edit.start >= end && edit.start != start,
                    "invalid_params: edit ranges overlap or share an ambiguous insertion position"
                );
            }
            length = length - (edit.end - edit.start) + edit.text.len();
            previous = Some((edit.start, edit.end));
        }
        ensure!(length <= MAX_BUFFER_BYTES, "invalid_params: resulting document exceeds 1 MiB");

        // Loro owns the history. Start each edit transaction from the shared
        // visible rope so Zed's local operation log never becomes a second replica.
        let mut rope = self.rope().clone();
        let local_id = self.buffer.remote_id();
        let buffer = if edits.iter().any(|edit| edit.text.contains('\r')) {
            // Buffer::edit normalizes lone CR characters, which would change
            // the byte offsets of an existing Rigged document.
            for edit in edits.iter().rev() {
                rope.replace(edit.start..edit.end, &edit.text);
            }
            Buffer::new_normalized(ReplicaId::LOCAL, local_id, LineEnding::Unix, rope)
        } else {
            let mut buffer = Buffer::new_normalized(ReplicaId::LOCAL, local_id, LineEnding::Unix, rope);
            buffer.edit(edits.iter().map(|edit| (edit.start..edit.end, edit.text.as_str())));
            buffer
        };
        ensure!(buffer.len() == length, "postimage: unexpected document length");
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
            buffer: buffer.snapshot().clone(),
            content_hash: format!("{:x}", digest.finalize()),
            ..self.clone()
        }))
    }

    pub(super) fn view(&self, version: String) -> DocumentView {
        DocumentView {
            document_id: self.id.to_string(),
            path: self.path.clone(),
            path_candidates: self.path_candidates.clone(),
            retired: self.retired,
            version,
            content_hash: self.content_hash.clone(),
            byte_length: self.buffer.len(),
            line_count: self.buffer.max_point().row as usize + 1,
            text: self.buffer.text(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use text::{Point, PointUtf16};

    use super::*;
    use crate::string;
    use crate::tests::TestWorkspace;

    #[test]
    fn staged_edits_keep_the_preimage_and_round_trip_through_loro() -> Result<()> {
        let mut replica = TestWorkspace::new();
        let prefix = "a한🙂".repeat(1000);
        let input = format!("{prefix}\nlast");
        let file = replica.create("demo.txt", &input);
        let id = string(&file, "document_id")?;
        let initial = replica.workspace.document_snapshot(id, None)?;
        assert_eq!(initial.id, Uuid::parse_str(id)?);
        assert!(initial.rope().chunks().count() > 1);
        assert_eq!(initial.rope().offset_to_point(prefix.len()), Point::new(0, 8000));
        assert_eq!(initial.rope().offset_to_point_utf16(prefix.len()), PointUtf16::new(0, 4000));
        let result = replica.workspace.request(
            "document.edit",
            json!({
                "op_id":Uuid::new_v4(),"document_id":id,"base_version":file["version"],
                "edits":[{"start":8001,"end":8005,"text":"마지막"},{"start":1,"end":8,"text":"🙂\n"}]
            }),
        )?;
        let expected = format!("a🙂\n{}\n마지막", "a한🙂".repeat(999));
        let head = replica.workspace.document_snapshot(id, None)?;
        assert_eq!(result["text"], expected);
        assert_eq!(result["line_count"], 3);
        assert_eq!(head.content_hash, hash(expected.as_bytes()));
        assert_eq!(head.id, initial.id);
        assert_eq!(initial.snapshot().text(), input);
        let mut peer = TestWorkspace::new();
        peer.import(replica.export());
        peer.restart();
        let restored = peer.workspace.document_snapshot(id, None)?;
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
        replica.edit(id, 5, 5, "\r");
        let before = replica.read(id);
        assert_eq!(before.text, "hello\r");
        let result = replica.workspace.request(
            "document.edit",
            json!({
                "op_id":Uuid::new_v4(), "document_id":id,"base_version":before.version,
                "edits":[{"start":6,"end":6,"text":"\n"}]
            }),
        );
        assert!(result.is_err());
        assert_eq!(replica.read(id).version, before.version);
        assert_eq!(replica.read(id).text, before.text);
        Ok(())
    }
}
