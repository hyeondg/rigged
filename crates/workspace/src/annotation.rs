use super::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct AnnotationRecord {
    pub(super) annotation_id: AnnotationId,
    pub(super) body: String,
    pub(super) author: String,
    pub(super) original: AnchoredRange,
    pub(super) semantic: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) git_index: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) git_head: Option<String>,
    pub(super) created_at: String,
}

impl Thread {
    pub(super) fn create_annotation(&mut self, annotation: AnnotationRecord) -> Result<Value> {
        let id = annotation.annotation_id;
        let value = checked(serde_json::to_value(annotation)?)?;
        insert_record(&self.doc, "annotations", &id.to_string(), &value)?;
        self.doc
            .commit_with(CommitOptions::new().origin("teammates/meta"));
        self.annotation_view(&self.doc, &id.to_string())
    }

    pub(super) fn reply(
        &mut self,
        annotation: AnnotationId,
        operation: &str,
        author: String,
        body: &str,
    ) -> Result<Value> {
        let id = annotation.to_string();
        let id = id.as_str();
        require_record(&self.doc, "annotations", id)?;
        validate_text(body, MAX_BODY, "reply body")?;
        if body.trim().is_empty() {
            bail!("invalid_params: reply body must not be empty");
        }
        insert_record(
            &self.doc,
            "replies",
            operation,
            &json!({
                "reply_id":operation,"annotation_id":id,"body":body,
                "author":author,"created_at":now(),
            }),
        )?;
        self.doc
            .commit_with(CommitOptions::new().origin("teammates/meta"));
        self.annotation_view(&self.doc, id)
    }

    pub(super) fn rebind(
        &mut self,
        claim: Claim<'_>,
        capture: mutation::Capture<'_>,
        supersedes: Vec<ClaimId>,
        evidence: Option<&Value>,
    ) -> Result<Value> {
        let id = claim.annotation.to_string();
        let id = id.as_str();
        require_record(&self.doc, "annotations", id)?;
        let observed = self.observed_version(claim.observed)?;
        require_record(&observed, "annotations", id)?;
        validate_supersedes(&observed, "bindings", id, &supersedes)?;
        let target = capture.resolve(self)?;
        let Claim {
            operation, author, ..
        } = claim;
        insert_record(
            &self.doc,
            "bindings",
            operation,
            &json!({
                "claim_id":operation,"annotation_id":id,"target":target,
                "supersedes":supersedes,"evidence":evidence.cloned().unwrap_or(json!({"kind":"explicit"})),
                "author":author,"created_at":now(),
            }),
        )?;
        self.doc
            .commit_with(CommitOptions::new().origin("teammates/meta"));
        self.annotation_view(&self.doc, id)
    }

    pub(super) fn set_status(
        &mut self,
        claim: Claim<'_>,
        status: &str,
        supersedes: Option<Vec<ClaimId>>,
    ) -> Result<Value> {
        let id = claim.annotation.to_string();
        let id = id.as_str();
        let Claim {
            operation, author, ..
        } = claim;
        require_record(&self.doc, "annotations", id)?;
        if !matches!(status, "open" | "resolved") {
            bail!("invalid_params: status must be open or resolved");
        }
        let observed = self.observed_version(claim.observed)?;
        require_record(&observed, "annotations", id)?;
        let supersedes = if let Some(ids) = supersedes {
            ids
        } else {
            active_claims(&observed, "statuses", id)?
                .into_iter()
                .map(|(id, _)| id)
                .collect()
        };
        validate_supersedes(&observed, "statuses", id, &supersedes)?;
        let observed_reply_ids: Vec<ReplyId> = read_map::<ReplyId>(&observed, "replies")?
            .into_iter()
            .filter(|(_, reply)| reply["annotation_id"].as_str() == Some(id))
            .map(|(id, _)| id)
            .collect();
        insert_record(
            &self.doc,
            "statuses",
            operation,
            &json!({
                "claim_id":operation,"annotation_id":id,"status":status,
                "supersedes":supersedes,"observed_reply_ids":observed_reply_ids,
                "author":author,"created_at":now(),
            }),
        )?;
        self.doc
            .commit_with(CommitOptions::new().origin("teammates/meta"));
        self.annotation_view(&self.doc, id)
    }

    pub(super) fn annotation_view(&self, doc: &LoroDoc, id: &str) -> Result<Value> {
        let annotation: AnnotationRecord =
            serde_json::from_value(require_record(doc, "annotations", id)?)?;
        let active = active_claims(doc, "bindings", id)?;
        let mut targets = Vec::new();
        if active.is_empty() {
            targets.push(self.resolve_range(doc, &annotation.original)?);
        } else {
            for (_, claim) in &active {
                let target: AnchoredRange = serde_json::from_value(claim["target"].clone())?;
                targets.push(self.resolve_range(doc, &target)?);
            }
        }
        let status = if active.len() > 1 {
            "ambiguous".to_owned()
        } else {
            targets
                .first()
                .and_then(|t| t["status"].as_str())
                .unwrap_or("unavailable_history")
                .to_owned()
        };
        let statuses = active_claims(doc, "statuses", id)?;
        let status_values: BTreeSet<_> = statuses
            .iter()
            .filter_map(|(_, v)| v["status"].as_str())
            .collect();
        let mut workflow = if status_values.len() > 1 {
            "conflicted"
        } else {
            status_values.first().copied().unwrap_or("open")
        };
        let claims: Vec<_> = read_map::<ClaimId>(doc, "bindings")?
            .into_values()
            .filter(|v| v["annotation_id"].as_str() == Some(id))
            .collect();
        let replies: Vec<_> = read_map::<ReplyId>(doc, "replies")?
            .into_values()
            .filter(|v| v["annotation_id"].as_str() == Some(id))
            .collect();
        let mut reopened_by_reply_ids = BTreeSet::new();
        if workflow == "resolved" {
            for (_, decision) in &statuses {
                let observed: BTreeSet<ReplyId> = record_ids(decision, "observed_reply_ids")?
                    .into_iter()
                    .collect();
                for reply in &replies {
                    let reply_id = ReplyId::parse(string(reply, "reply_id")?, "reply_id")?;
                    if !observed.contains(&reply_id) {
                        reopened_by_reply_ids.insert(reply_id);
                    }
                }
            }
            if !reopened_by_reply_ids.is_empty() {
                workflow = "open";
            }
        }
        let mut value = serde_json::to_value(annotation)?;
        value["claims"] = claims.into();
        value["replies"] = replies.into();
        value["status"] = workflow.into();
        value["reopened_by_reply_ids"] = serde_json::to_value(reopened_by_reply_ids)?;
        value["status_claims"] =
            serde_json::to_value(statuses.iter().map(|(_, v)| v).collect::<Vec<_>>())?;
        value["version"] = version_of(self.scope(), doc).into();
        value["resolution"] = json!({"status":status,"targets":targets,
        "claim_ids":active.iter().map(|(id,_)|id).collect::<Vec<_>>()});
        Ok(value)
    }
}
