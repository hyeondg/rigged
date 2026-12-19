//! Durable automation records and review evidence.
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
    pub id: RunId,
    pub session_id: SessionId,
    pub snapshot_id: SnapshotId,
    pub prompt: String,
    pub agent_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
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

#[derive(Debug, Serialize)]
pub struct Proposal {
    pub id: ProposalId,
    pub session_id: SessionId,
    pub run_id: RunId,
    pub run_generation: String,
    /// Exact capture against which the edit was proposed.
    pub base: Snapshot,
    /// Complete replacement using the base capture's line representation.
    pub replacement_lines: Vec<String>,
    pub reason: String,
    pub status: String,
    pub apply_token: Option<ApplyToken>,
}

impl Proposal {
    /// A trailing empty line preserves a final newline.
    pub fn replacement_text(&self) -> String {
        self.replacement_lines.join("\n")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub sequence: String,
    pub id: EventId,
    pub session_id: SessionId,
    pub run_id: Option<RunId>,
    pub kind: String,
    pub payload: Value,
    pub created_at: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunSelection {
    pub document_id: DocumentId,
    pub frontiers: String,
    #[serde(flatten)]
    pub range: Range<usize>,
}
