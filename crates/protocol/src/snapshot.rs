use super::{DocumentId, MAX_BUFFER_BYTES, SessionId, SnapshotId, Version};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize, Serializer};
use sha2::{Digest, Sha256};

/// Preconditions for applying a proposal to a live editor buffer.
#[derive(Debug, Serialize, Deserialize)]
pub struct BufferLease {
    /// Editor instance that owns the attachment.
    pub editor_id: String,
    /// Positive buffer number local to that instance.
    pub bufnr: u64,
    /// Decimal attachment epoch, changed on reattachment.
    pub generation: String,
    /// Decimal editor change counter at capture time.
    pub changedtick: String,
}

/// Unvalidated input to `buffer.capture`. See [`Snapshot`] for field semantics.
/// The store computes the content hash and assigns a fresh capture ID.
#[derive(Debug, Serialize, Deserialize)]
pub struct CaptureParams {
    pub session_id: SessionId,
    pub path: ProjectPath,
    pub lines: Vec<String>,
    pub endofline: bool,
    pub fileformat: FileFormat,
    pub lease: BufferLease,
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileFormat {
    Unix,
    Dos,
}

impl FileFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unix => "unix",
            Self::Dos => "dos",
        }
    }
}

/// SHA-256 of the stored line body. Used for editor and ACP preconditions.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct BlobHash(String);

impl BlobHash {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// SHA-256 of the complete LF text, including the final newline if present.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct TextHash(String);

/// A workspace version pins a document independently of any editor attachment.
#[derive(Debug)]
pub enum SnapshotSource {
    Editor {
        lease: BufferLease,
        fileformat: FileFormat,
        endofline: bool,
    },
    Workspace {
        document_id: DocumentId,
        version: Version,
    },
}

/// Durable run input. Text and its provenance are immutable after construction.
#[derive(Debug)]
pub struct Snapshot {
    pub id: SnapshotId,
    pub session_id: SessionId,
    pub path: ProjectPath,
    source: SnapshotSource,
    text: Box<str>,
    blob_hash: BlobHash,
}

impl Snapshot {
    /// Reconstructs a capture from its stored UTF-8 body and source metadata.
    pub fn from_blob(
        id: SnapshotId,
        session_id: SessionId,
        path: ProjectPath,
        mut body: String,
        source: SnapshotSource,
    ) -> Result<Self> {
        ensure!(
            body.len() <= MAX_BUFFER_BYTES && !body.contains('\0'),
            "invalid_params: invalid snapshot body"
        );
        let blob_hash = BlobHash(format!("{:x}", Sha256::digest(body.as_bytes())));
        if matches!(
            source,
            SnapshotSource::Editor {
                endofline: true,
                ..
            }
        ) {
            body.push('\n');
        }
        Ok(Self {
            id,
            session_id,
            path,
            source,
            text: body.into_boxed_str(),
            blob_hash,
        })
    }

    /// Full LF text including the editor's optional final newline.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Persisted bytes before the editor's final newline is applied.
    pub fn body(&self) -> &str {
        if self.endofline() {
            self.text.strip_suffix('\n').unwrap_or(&self.text)
        } else {
            &self.text
        }
    }

    /// Digest used by the legacy `content_hash` wire field.
    pub fn blob_hash(&self) -> &BlobHash {
        &self.blob_hash
    }

    /// Digest for comparisons with the full workspace document.
    pub fn text_hash(&self) -> TextHash {
        TextHash(format!("{:x}", Sha256::digest(self.text.as_bytes())))
    }

    pub fn source(&self) -> &SnapshotSource {
        &self.source
    }

    pub fn binding(&self) -> Option<(DocumentId, &Version)> {
        match &self.source {
            SnapshotSource::Workspace {
                document_id,
                version,
            } => Some((*document_id, version)),
            SnapshotSource::Editor { .. } => None,
        }
    }

    pub fn lease(&self) -> Option<&BufferLease> {
        match &self.source {
            SnapshotSource::Editor { lease, .. } => Some(lease),
            SnapshotSource::Workspace { .. } => None,
        }
    }

    /// Workspace bodies already contain all line separators.
    pub fn endofline(&self) -> bool {
        matches!(
            self.source,
            SnapshotSource::Editor {
                endofline: true,
                ..
            }
        )
    }

    pub fn fileformat(&self) -> FileFormat {
        match self.source {
            SnapshotSource::Editor { fileformat, .. } => fileformat,
            SnapshotSource::Workspace { .. } => FileFormat::Unix,
        }
    }
}

impl Serialize for Snapshot {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut wire = serializer
            .serialize_struct("Snapshot", if self.binding().is_some() { 9 } else { 8 })?;
        wire.serialize_field("id", &self.id)?;
        wire.serialize_field("session_id", &self.session_id)?;
        wire.serialize_field("path", &self.path)?;
        wire.serialize_field("lines", &self.body().split('\n').collect::<Vec<_>>())?;
        wire.serialize_field("content_hash", self.blob_hash())?;
        wire.serialize_field("endofline", &self.endofline())?;
        wire.serialize_field("fileformat", &self.fileformat())?;
        match self.source() {
            SnapshotSource::Editor { lease, .. } => wire.serialize_field("lease", lease)?,
            SnapshotSource::Workspace {
                document_id,
                version,
            } => {
                wire.serialize_field("document_id", document_id)?;
                wire.serialize_field("version", version)?;
            }
        }
        wire.end()
    }
}
