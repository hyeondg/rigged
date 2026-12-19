use anyhow::ensure;
use protocol::{ReadReceiptId, ReviewCandidateId, ReviewGrant, ReviewSourceId};
use rusqlite::Transaction;
use serde::{Deserialize, Serialize};

use super::*;

#[derive(Serialize, Deserialize)]
struct Source {
    source_id: ReviewSourceId,
    workspace_id: WorkspaceId,
    thread_id: ThreadId,
    document_id: DocumentId,
    #[serde(with = "protocol::frontiers")]
    frontiers: Frontiers,
    path: PathBuf,
    content_hash: String,
    actor: Actor,
}

#[derive(Serialize, Deserialize)]
struct Candidate {
    candidate_id: ReviewCandidateId,
    source: Source,
    read_receipt: ReadReceiptId,
    text: String,
}

struct StoredCandidate {
    state: String,
    encoded: String,
    digest: String,
    fingerprint: Option<String>,
    receipt: Option<String>,
    live: bool,
}

pub(super) struct Approval<'a> {
    id: ReviewCandidateId,
    digest: &'a str,
    fingerprint: String,
    approver: Actor,
}

impl Approval<'_> {
    pub fn record(&self, tx: &Transaction<'_>, operation: &str, result: &Value) -> Result<()> {
        let receipt = json!({"candidate_id":self.id,"digest":self.digest,"approver":self.approver,"document":result,"status":"committed"});
        let rows = tx.execute(
            "UPDATE workspace_reviews SET state='committed',operation=?,fingerprint=?,receipt=?
            WHERE candidate_id=? AND digest=? AND state='sealed' AND expires>unixepoch()",
            params![
                operation,
                self.fingerprint,
                serde_json::to_string(&receipt)?,
                self.id.to_string(),
                self.digest
            ],
        )?;
        ensure!(rows == 1, "permission_denied: approval expired or revoked");
        Ok(())
    }
}

impl WorkspaceSession<'_> {
    pub fn bind_source(
        &self,
        grant: ReviewGrant,
        principal: &str,
        connection: &protocol::ConnectionId,
    ) -> Result<Value> {
        let encoded: Option<String> = self.store.connection.query_row(
            "UPDATE workspace_reviews SET connection=? WHERE token_hash=? AND principal=? AND thread_id=? AND
             connection IS NULL AND state='issued' AND expires>unixepoch() RETURNING source",
            params![connection.to_string(),grant.token_hash(),principal,self.id().to_string()],|row|row.get(0)).optional()?;
        let source: Source =
            serde_json::from_str(&encoded.context("permission_denied: invalid grant")?)?;
        Ok(json!(source.actor.id))
    }

    pub fn review(
        &mut self,
        method: Method,
        input: &Value,
        principal: &str,
        connection: &protocol::ConnectionId,
    ) -> Result<Value> {
        validate_ids(input)?;
        self.check_thread_scope(input)?;
        match method {
            Method::SourceCapture => self.issue_source(input, principal),
            Method::SourceRead => self.read_source(input, principal, connection),
            Method::SourceRevoke => {
                let source = ReviewSourceId::parse(string(input, "source_id")?, "source_id")?;
                let rows = self.store.connection.execute("UPDATE workspace_reviews SET state='revoked' WHERE source_id=? AND principal=? AND thread_id=? AND state IN ('issued','pending','sealed','revoked')",
                    params![source.to_string(),principal,self.id().to_string()])?;
                ensure!(
                    rows == 1,
                    "invalid_state: source unavailable or already decided"
                );
                Ok(json!({"source_id":source,"status":"revoked"}))
            }
            Method::CandidateStage => self.stage(input, principal, connection),
            Method::CandidateRead
            | Method::CandidateSeal
            | Method::CandidateReject
            | Method::CandidateCommit => self.decide(method, input, principal),
            _ => bail!("unknown_method: unsupported review request"),
        }
    }

    fn issue_source(&self, input: &Value, principal: &str) -> Result<Value> {
        let file = string(input, "document_id")?;
        let frontiers = string(input, "frontiers")?;
        let agent = string(input, "agent_id")?;
        let name = string(input, "name")?;
        ensure!(
            !agent.trim().is_empty() && agent.len() <= 256 && Actor::valid_name(name),
            "invalid_params: expected agent identity"
        );
        let ttl = match input.get("ttl_seconds") {
            None => 900,
            Some(value) => value
                .as_i64()
                .filter(|value| (1..=3600).contains(value))
                .context("invalid_params: ttl_seconds must be 1..3600")?,
        };
        let document = self.view().document(file, Some(frontiers))?;
        ensure!(
            !document.retired && document.path_candidates.len() == 1,
            "path_conflict: ambiguous or retired source"
        );
        let source = Source {
            source_id: ReviewSourceId::random(),
            workspace_id: self.store.workspace_id,
            thread_id: self.id(),
            document_id: document.id,
            frontiers: document.version.frontiers.clone(),
            path: document.path.clone(),
            content_hash: document.content_hash.clone(),
            actor: self.store.agent_actor(agent, Some(name)),
        };
        let grant = ReviewGrant::issue();
        let expires:i64 = self.store.connection.query_row(
            "INSERT INTO workspace_reviews(source_id,token_hash,principal,thread_id,source,expires,state)
             VALUES(?,?,?,?,?,unixepoch()+?,'issued') RETURNING expires",
            params![
                source.source_id.to_string(),
                grant.token_hash(),
                principal,
                self.id().to_string(),
                serde_json::to_string(&source)?,
                ttl,
            ],
            |row|row.get(0),
        )?;
        Ok(json!({"source":source,"grant":grant.into_wire(),"expires":expires}))
    }

    fn delegation(
        &self,
        principal: &str,
        connection: &protocol::ConnectionId,
    ) -> Result<(Source, Option<ReadReceiptId>)> {
        let (source, receipt): (String, Option<String>) = self
            .store
            .connection
            .query_row(
                "SELECT source,read_receipt FROM workspace_reviews
                 WHERE principal=? AND thread_id=? AND connection=?
                 AND state='issued' AND expires>unixepoch()",
                params![principal, self.id().to_string(), connection.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .context("permission_denied: inactive delegation")?;
        let source: Source = serde_json::from_str(&source)?;
        ensure!(
            source.workspace_id == self.store.workspace_id && source.thread_id == self.id(),
            "permission_denied: workspace changed"
        );
        Ok((
            source,
            receipt
                .map(|value| ReadReceiptId::parse(&value, "read_receipt"))
                .transpose()?,
        ))
    }

    fn read_source(
        &self,
        input: &Value,
        principal: &str,
        connection: &protocol::ConnectionId,
    ) -> Result<Value> {
        let (source, receipt) = self.delegation(principal, connection)?;
        ensure!(
            string(input, "document_id")? == source.document_id.to_string()
                && string(input, "frontiers")? == protocol::encode_frontiers(&source.frontiers),
            "permission_denied: wrong source"
        );
        let document = self.view().document(
            &source.document_id.to_string(),
            Some(&protocol::encode_frontiers(&source.frontiers)),
        )?;
        ensure!(
            document.path == source.path && document.content_hash == source.content_hash,
            "source_mismatch: changed source"
        );
        let receipt = receipt.unwrap_or_else(ReadReceiptId::random);
        let result =
            checked(json!({"source":source,"text":document.text(),"read_receipt":receipt}))?;
        self.store.connection.execute(
            "UPDATE workspace_reviews SET read_receipt=? WHERE connection=?",
            params![receipt.to_string(), connection.to_string()],
        )?;
        Ok(result)
    }

    fn stage(
        &self,
        input: &Value,
        principal: &str,
        connection: &protocol::ConnectionId,
    ) -> Result<Value> {
        let (source, receipt) = self.delegation(principal, connection)?;
        let read = ReadReceiptId::parse(string(input, "read_receipt")?, "read_receipt")?;
        ensure!(
            receipt == Some(read),
            "permission_denied: successful read required"
        );
        let text = string(input, "text")?;
        validate_text(text, MAX_BUFFER_BYTES, "candidate")?;
        ensure!(
            !text.contains('\r') && hash(text.as_bytes()) != source.content_hash,
            "invalid_params: expected changed LF text"
        );
        let candidate = Candidate {
            candidate_id: ReviewCandidateId::random(),
            source,
            read_receipt: read,
            text: text.to_owned(),
        };
        let encoded = serde_json::to_string(&candidate)?;
        let digest = hash(encoded.as_bytes());
        let rows = self.store.connection.execute(
            "UPDATE workspace_reviews SET state='pending', candidate_id=?, candidate=?, digest=?
             WHERE connection=? AND state='issued' AND expires>unixepoch()",
            params![
                candidate.candidate_id.to_string(),
                encoded,
                digest,
                connection.to_string()
            ],
        )?;
        ensure!(
            rows == 1,
            "permission_denied: delegation expired or consumed"
        );
        Ok(json!({"candidate_id":candidate.candidate_id,"digest":digest,"status":"pending"}))
    }

    fn decide(&mut self, method: Method, input: &Value, principal: &str) -> Result<Value> {
        let id = ReviewCandidateId::parse(string(input, "candidate_id")?, "candidate_id")?;
        let StoredCandidate {
            state,
            encoded,
            digest,
            fingerprint,
            receipt,
            live,
        } = self
            .store
            .connection
            .query_row(
                "SELECT state, candidate, digest, fingerprint, receipt, expires > unixepoch()
                 FROM workspace_reviews
                 WHERE candidate_id=? AND thread_id=? AND principal=?",
                params![id.to_string(), self.id().to_string(), principal],
                |row| {
                    Ok(StoredCandidate {
                        state: row.get(0)?,
                        encoded: row.get(1)?,
                        digest: row.get(2)?,
                        fingerprint: row.get(3)?,
                        receipt: row.get(4)?,
                        live: row.get(5)?,
                    })
                },
            )
            .optional()?
            .context("not_found: unavailable candidate")?;
        let candidate: Candidate = serde_json::from_str(&encoded)?;
        ensure!(
            digest == hash(encoded.as_bytes())
                && candidate.candidate_id == id
                && candidate.source.workspace_id == self.store.workspace_id
                && candidate.source.thread_id == self.id(),
            "source_mismatch: invalid candidate"
        );
        if method == Method::CandidateRead {
            return checked(
                json!({"candidate":candidate,"digest":digest,"status":state,"expired":!live}),
            );
        }
        ensure!(
            string(input, "digest")? == digest,
            "source_mismatch: incorrect digest"
        );
        if method == Method::CandidateReject {
            ensure!(
                matches!(state.as_str(), "pending" | "sealed" | "rejected"),
                "invalid_state: cannot reject"
            );
            self.store.connection.execute(
                "UPDATE workspace_reviews SET state='rejected' WHERE candidate_id=?",
                [id.to_string()],
            )?;
            return Ok(json!({"candidate_id":id,"status":"rejected"}));
        }
        if method == Method::CandidateSeal {
            ensure!(
                live && matches!(state.as_str(), "pending" | "sealed"),
                "permission_denied: draft ineligible"
            );
            self.store.connection.execute(
                "UPDATE workspace_reviews SET state='sealed' WHERE candidate_id=?",
                [id.to_string()],
            )?;
            return Ok(json!({"candidate_id":id,"digest":digest,"status":"sealed"}));
        }
        let approval = Approval {
            id,
            digest: &digest,
            fingerprint: hash(&serde_json::to_vec(input)?),
            approver: self.store.local_actor(),
        };
        if let Some(receipt) = receipt {
            ensure!(
                fingerprint.as_deref() == Some(&approval.fingerprint),
                "idempotency_conflict: changed approval"
            );
            return Ok(serde_json::from_str(&receipt)?);
        }
        ensure!(
            state == "sealed" && live,
            "permission_denied: draft is not eligible"
        );
        let source = candidate.source;
        let file = source.document_id.to_string();
        let frontiers = protocol::encode_frontiers(&source.frontiers);
        ensure!(
            string(input, "expected_frontiers")? == frontiers
                && self.current_frontiers() == source.frontiers,
            "stale_version: checkout changed"
        );
        let current = self.view().document(&file, None)?;
        ensure!(
            !current.retired
                && current.path_candidates.len() == 1
                && current.path == source.path
                && current.content_hash == source.content_hash,
            "source_mismatch: changed document"
        );
        self.view().check_destination(&file, &source.path)?;
        self.view().validate_text_base(&file, &frontiers)?;
        let edit = json!({
            "op_id":string(input,"op_id")?,
            "document_id":file,
            "base_frontiers":frontiers,
            "text":candidate.text,
            "origin":"agent",
            "candidate_id":id,
            "digest":digest,
        });
        self.admit(
            Method::DocumentReplace,
            edit,
            MutationOrigin::Review {
                actor: source.actor,
                approval: &approval,
            },
            |_| Ok(()),
        )?;
        let receipt: String = self.store.connection.query_row(
            "SELECT receipt FROM workspace_reviews WHERE candidate_id=?",
            [id.to_string()],
            |row| row.get(0),
        )?;
        Ok(serde_json::from_str(&receipt)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestWorkspace;
    use protocol::ConnectionId;

    #[test]
    fn grant_binds_once_to_its_principal_and_thread_before_expiry() -> Result<()> {
        let mut owner = TestWorkspace::new();
        let file = owner.create("source.rs", "fn run() {}");
        let child = owner.request(Method::ThreadFork, json!({}));
        let input = json!({"document_id":file["document_id"],"frontiers":file["frontiers"],
            "agent_id":"review","name":"Reviewer"});
        let connection = ConnectionId::random();
        let other = ConnectionId::random();
        let issued = owner
            .workspace
            .edit_primary()
            .issue_source(&input, "owner")?;
        let token = string(&issued, "grant")?;
        let stored: String = owner.workspace.store.connection.query_row(
            "SELECT token_hash FROM workspace_reviews",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(stored, hash(token.as_bytes()));
        let parse = || ReviewGrant::parse(token);
        assert!(
            owner
                .workspace
                .select(string(&child, "thread_id")?)?
                .bind_source(parse()?, "owner", &connection)
                .is_err()
        );
        let session = owner.workspace.edit_primary();
        assert!(session.bind_source(parse()?, "other", &connection).is_err());
        session.bind_source(parse()?, "owner", &connection)?;
        assert!(session.bind_source(parse()?, "owner", &other).is_err());
        assert!(session.read_source(&input, "owner", &other).is_err());
        assert_eq!(
            session.read_source(&input, "owner", &connection)?["text"],
            "fn run() {}"
        );
        let expiring = session.issue_source(&input, "owner")?;
        session.store.connection.execute(
            "UPDATE workspace_reviews SET expires=0 WHERE connection IS NULL",
            [],
        )?;
        let expired = ReviewGrant::parse(string(&expiring, "grant")?)?;
        assert!(session.bind_source(expired, "owner", &other).is_err());
        Ok(())
    }
}
