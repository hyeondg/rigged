use super::{DocumentId, Frontiers, MAX_BUFFER_BYTES, SessionId, SnapshotId, ThreadId};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize, Serializer};
use sha2::{Digest, Sha256};

/// A lexical project-relative path. The store separately checks filesystem symlinks.
#[derive(Debug, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct ProjectPath(String);

impl TryFrom<String> for ProjectPath {
    type Error = anyhow::Error;
    fn try_from(value: String) -> Result<Self> {
        ensure!(
            value.len() <= 4096
                && !value.contains(['\\', '\0'])
                && !std::path::Path::new(&value).is_absolute()
                && !value.split('/').any(|part| matches!(part, "" | "." | "..")),
            "invalid_params: path must be a clean, relative, forward-slash path"
        );
        Ok(Self(value))
    }
}

impl ProjectPath {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// SHA-256 of the complete document, including the final newline if present.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct BlobHash(String);

impl BlobHash {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Durable run input. Text and its provenance are immutable after construction.
#[derive(Debug)]
pub struct Snapshot {
    pub id: SnapshotId,
    pub session_id: SessionId,
    pub path: ProjectPath,
    pub document_id: DocumentId,
    pub thread_id: ThreadId,
    pub frontiers: Frontiers,
    text: Box<str>,
    blob_hash: BlobHash,
}

impl Snapshot {
    /// Reconstructs a capture from its stored UTF-8 body and source metadata.
    pub fn from_blob(
        id: SnapshotId,
        session_id: SessionId,
        path: ProjectPath,
        body: String,
        document_id: DocumentId,
        thread_id: ThreadId,
        frontiers: Frontiers,
    ) -> Result<Self> {
        ensure!(
            body.len() <= MAX_BUFFER_BYTES && !body.contains('\0'),
            "invalid_params: invalid snapshot body"
        );
        let blob_hash = BlobHash(format!("{:x}", Sha256::digest(body.as_bytes())));
        Ok(Self {
            id,
            session_id,
            path,
            document_id,
            thread_id,
            frontiers,
            text: body.into_boxed_str(),
            blob_hash,
        })
    }

    /// Full LF text including any final newline.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Digest used by the `content_hash` wire field.
    pub fn blob_hash(&self) -> &BlobHash {
        &self.blob_hash
    }
}

impl Serialize for Snapshot {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut wire = serializer.serialize_struct("Snapshot", 8)?;
        wire.serialize_field("id", &self.id)?;
        wire.serialize_field("session_id", &self.session_id)?;
        wire.serialize_field("path", &self.path)?;
        wire.serialize_field("lines", &self.text().split('\n').collect::<Vec<_>>())?;
        wire.serialize_field("content_hash", self.blob_hash())?;
        wire.serialize_field("document_id", &self.document_id)?;
        wire.serialize_field("thread_id", &self.thread_id)?;
        wire.serialize_field("frontiers", &super::encode_frontiers(&self.frontiers))?;
        wire.end()
    }
}
