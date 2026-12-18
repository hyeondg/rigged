//! Compatibility records used by archived executions and the v1 chat adapter.
use super::*;
use std::ops::Range;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    pub title: String,
    pub root: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub session_id: SessionId,
    pub snapshot_id: SnapshotId,
    pub prompt: String,
    pub agent_id: String,
    #[serde(flatten, with = "run_actor")]
    pub actor: Option<Actor>,
    pub status: String,
    pub generation: String,
    pub answer: Option<String>,
}

impl Run {
    /// Missing historical attribution and human identities cannot authorize agent tools.
    pub fn agent(&self) -> Result<&Actor> {
        self.actor
            .as_ref()
            .filter(|actor| matches!(actor.kind, ActorKind::Agent { .. }))
            .ok_or_else(|| anyhow::anyhow!("permission_denied: missing agent identity"))
    }
}

// Keep the v1 access projection at the wire boundary. A second role is never authoritative.
mod run_actor {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        actor: &Option<Actor>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut fields = serializer.serialize_map(None)?;
        if let Some(actor) = actor {
            fields.serialize_entry("actor", actor)?;
            fields.serialize_entry("access", &actor.access_metadata())?;
        }
        fields.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Actor>, D::Error> {
        #[derive(Deserialize)]
        struct Fields {
            actor: Option<Actor>,
        }
        Ok(Fields::deserialize(deserializer)?.actor)
    }
}

#[derive(Debug, Serialize)]
pub struct Proposal {
    pub id: String,
    pub session_id: SessionId,
    pub run_id: String,
    pub run_generation: String,
    /// Exact capture against which the edit was proposed.
    pub base: Snapshot,
    /// Complete replacement using the base capture's line representation.
    pub replacement_lines: Vec<String>,
    pub reason: String,
    pub status: String,
    pub apply_token: Option<String>,
}

impl Proposal {
    /// Reconstructs the proposed LF text using the base capture's final newline flag.
    pub fn replacement_text(&self) -> String {
        let mut text = self.replacement_lines.join("\n");
        if self.base.endofline() {
            text.push('\n');
        }
        text
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub sequence: String,
    pub id: String,
    pub session_id: SessionId,
    pub run_id: Option<String>,
    pub kind: String,
    pub payload: Value,
    pub created_at: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartParams {
    pub acp_prompt_key: Option<String>,
    pub selection: Option<RunSelection>,
    pub session_id: SessionId,
    pub snapshot_id: SnapshotId,
    pub prompt: String,
    #[serde(default)]
    pub agent_id: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunSelection {
    pub document_id: String,
    pub version: String,
    #[serde(flatten)]
    pub range: Range<usize>,
}
