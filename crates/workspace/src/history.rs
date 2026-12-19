use std::cmp::Ordering;

use anyhow::{Context, Result, bail, ensure};
use loro::LoroDoc;
use protocol::{DeltaId, Frontiers, ThreadId, decode_frontiers};
use rusqlite::{Connection, Transaction, params};
use serde_json::{Map, Value, json};

use super::{
    Thread, Transition, WorkspaceStore,
    thread::{Delta, delta_id},
};

pub(super) fn append_delta(
    transaction: &Transaction<'_>,
    position: usize,
    change: i64,
    delta: &Delta,
    record: &Value,
) -> Result<()> {
    transaction.execute(
        "INSERT INTO thread_deltas(thread_id,position,delta_id,change_sequence,metadata)
         VALUES (?,?,?,?,?)",
        params![
            delta.thread_id().to_string(),
            i64::try_from(position)?,
            delta.id().to_string(),
            change,
            serde_json::to_string(record)?
        ],
    )?;
    Ok(())
}

fn at_or_before(doc: &LoroDoc, start: &Frontiers, end: &Frontiers) -> bool {
    matches!(
        doc.cmp_frontiers(start, end),
        Ok(Some(Ordering::Less | Ordering::Equal))
    )
}

fn delta_fields(
    record: &str,
    thread_id: ThreadId,
    parent_delta_id: Option<DeltaId>,
) -> Result<Map<String, Value>> {
    let mut fields: Map<String, Value> = serde_json::from_str(record)?;
    ensure!(
        !fields.contains_key("discussion_id"),
        "storage: invalid Delta record, expected annotation_id"
    );
    ensure!(
        ["thread_id", "parent_delta_id", "frontiers", "transition"]
            .iter()
            .all(|key| !fields.contains_key(*key)),
        "storage: publication fields in operation record"
    );
    fields.insert("thread_id".into(), json!(thread_id));
    fields.insert("parent_delta_id".into(), json!(parent_delta_id));
    Ok(fields)
}

impl Delta {
    pub(super) fn from_storage(
        doc: &LoroDoc,
        origin: &Frontiers,
        thread_id: ThreadId,
        parent_delta_id: Option<DeltaId>,
        record: &str,
        before: &str,
        after: &str,
    ) -> Result<Self> {
        let mut fields = delta_fields(record, thread_id, parent_delta_id)?;
        let mut take_checkout = |key: &str| {
            let Some(Value::String(token)) = fields.remove(key) else {
                bail!("storage: invalid Delta record, expected {key}");
            };
            decode_frontiers(&token)
                .with_context(|| format!("storage: invalid Delta record, malformed {key}"))
        };
        let authored = Transition {
            before: take_checkout("base_frontiers")?,
            after: take_checkout("authored_frontiers")?,
        };
        fields.insert(
            "transition".into(),
            json!({ "before": before, "after": after }),
        );
        let delta: Self = serde_json::from_value(Value::Object(fields))
            .context("storage: invalid Delta record")?;
        delta.validate_transitions(doc, origin, &authored)?;
        Ok(delta)
    }

    pub(super) fn validate_transitions(
        &self,
        doc: &LoroDoc,
        origin: &Frontiers,
        authored: &Transition,
    ) -> Result<()> {
        let publication = self.transition();
        // A detached author's result can be concurrent with the previous
        // publication. Both histories must be included in the new head.
        ensure!(
            at_or_before(doc, origin, &authored.before)
                && at_or_before(doc, &authored.before, &authored.after)
                && at_or_before(doc, &authored.after, &publication.after)
                && at_or_before(doc, origin, &publication.before)
                && matches!(
                    doc.cmp_frontiers(&publication.before, &publication.after),
                    Ok(Some(Ordering::Less))
                ),
            "storage: invalid Delta frontiers"
        );
        Ok(())
    }
}

impl WorkspaceStore {
    pub(super) fn publication_parent(&self, thread: &Thread) -> Result<Option<DeltaId>> {
        if let Some(last) = thread.deltas().last() {
            return Ok(Some(last.id()));
        }
        // A fork at its parent's origin still inherits that parent's pinned prefix.
        let mut edge = thread.parent();
        while let Some((parent, pinned)) = edge {
            if pinned.is_some() {
                return Ok(pinned);
            }
            edge = self.parent_of(parent)?;
        }
        Ok(None)
    }

    pub(super) fn restore_deltas(&self, thread: &mut Thread) -> Result<()> {
        let id = thread.id();
        let mut query = self.connection.prepare_cached(
            "SELECT d.position,d.delta_id,d.metadata,c.op_id,c.method,
                    c.before_frontiers,c.after_frontiers,c.branch_id
             FROM thread_deltas d JOIN workspace_changes c ON c.sequence=d.change_sequence
             WHERE d.thread_id=? ORDER BY d.position",
        )?;
        let branch = (id != self.workspace_id.primary_thread_id()).then(|| id.to_string());
        let mut rows = query.query([id.to_string()])?;
        while let Some(row) = rows.next()? {
            let delta = Delta::from_storage(
                &thread.doc,
                thread.origin(),
                id,
                self.publication_parent(thread)?,
                row.get_ref(2)?.as_str()?,
                row.get_ref(5)?.as_str()?,
                row.get_ref(6)?.as_str()?,
            )?;
            let transition = delta.transition();
            ensure!(
                row.get::<_, i64>(0)? == i64::try_from(thread.deltas().len())? + 1
                    && row.get_ref(1)?.as_str()? == delta.id().to_string()
                    && delta_id(id, row.get_ref(3)?.as_str()?) == delta.id()
                    && row.get_ref(4)?.as_str()? == delta.method().as_str()
                    && &transition.before == thread.last_publication()
                    && row.get_ref(7)?.as_str_or_null()? == branch.as_deref(),
                "storage: inconsistent Delta history"
            );
            let advances = super::projection::advances(&thread.doc, transition)?;
            thread.append_publication(delta, advances);
        }
        ensure!(
            thread.last_publication() == &thread.current_frontiers(),
            "storage: Delta history differs from Thread head"
        );
        Ok(())
    }

    pub(super) fn thread_origin(&self, id: ThreadId) -> Result<Frontiers> {
        let token: String = if id == self.workspace_id.primary_thread_id() {
            self.connection.query_row(
                "SELECT origin FROM workspace_state WHERE singleton=1",
                [],
                |row| row.get(0),
            )?
        } else {
            self.connection.query_row(
                "SELECT origin FROM thread_forks WHERE thread_id=?",
                [id.to_string()],
                |row| row.get(0),
            )?
        };
        protocol::decode_frontiers(&token)
    }

    pub(super) fn parent_checkout(
        &self,
        id: ThreadId,
        delta: Option<DeltaId>,
    ) -> Result<Frontiers> {
        let Some(delta) = delta else {
            return self.thread_origin(id);
        };
        let token: String = self.connection.query_row(
            "SELECT c.after_frontiers FROM thread_deltas d JOIN workspace_changes c ON c.sequence=d.change_sequence
             WHERE d.thread_id=? AND d.delta_id=?",
            params![id.to_string(),delta.to_string()],|row| row.get(0),
        ).context("storage: unknown parent Delta")?;
        protocol::decode_frontiers(&token)
    }

    pub(super) fn history_at(&self, mut id: ThreadId, frontiers: &Frontiers) -> Result<History> {
        let mut length = if *frontiers == self.thread_origin(id)? {
            0
        } else {
            self.connection.query_row(
                "SELECT d.position FROM thread_deltas d JOIN workspace_changes c ON c.sequence=d.change_sequence
                 WHERE d.thread_id=? AND c.after_frontiers=?",
                params![id.to_string(),protocol::encode_frontiers(frontiers)], |row|row.get(0),
            ).context("storage: unknown Thread checkpoint")?
        };
        let mut segments = Vec::new();
        loop {
            let parent = self.parent_of(id)?;
            segments.push(Segment {
                thread_id: id,
                parent,
                length,
                offset: 0,
            });
            let Some((parent_id, delta)) = parent else {
                break;
            };
            id = parent_id;
            length = match delta {
                Some(delta) => self
                    .connection
                    .query_row(
                        "SELECT position FROM thread_deltas WHERE thread_id=? AND delta_id=?",
                        params![id.to_string(), delta.to_string()],
                        |row| row.get(0),
                    )
                    .context("storage: unknown parent Delta")?,
                None => 0,
            };
        }
        segments.reverse();
        let mut through = 0_i64;
        for segment in &mut segments {
            segment.offset = through;
            through = through
                .checked_add(segment.length)
                .context("storage: history overflow")?;
        }
        Ok(History { segments, through })
    }
}

/// Transient ranges over pinned ancestor logs, oldest first.
pub(super) struct History {
    pub segments: Vec<Segment>,
    pub through: i64,
}

pub(super) struct Segment {
    pub thread_id: ThreadId,
    pub parent: Option<(ThreadId, Option<DeltaId>)>,
    pub length: i64,
    pub offset: i64,
}

impl History {
    pub fn sequence(&self, origin: ThreadId, position: i64) -> Option<i64> {
        self.segments
            .iter()
            .find(|segment| segment.thread_id == origin && (1..=segment.length).contains(&position))
            .map(|segment| segment.offset + position)
    }

    pub fn delta_at(&self, connection: &Connection, sequence: i64) -> Result<Option<DeltaId>> {
        if sequence == 0 {
            return Ok(None);
        }
        let segment = self
            .segments
            .iter()
            .find(|segment| {
                sequence > segment.offset && sequence <= segment.offset + segment.length
            })
            .context("storage: sequence outside pinned history")?;
        let id: String = connection
            .query_row(
                "SELECT delta_id FROM thread_deltas WHERE thread_id=? AND position=?",
                params![segment.thread_id.to_string(), sequence - segment.offset],
                |row| row.get(0),
            )
            .context("storage: missing preceding Delta")?;
        Ok(Some(DeltaId::parse(&id, "delta_id")?))
    }

    pub fn page(
        &self,
        connection: &Connection,
        after: i64,
        through: i64,
        limit: i64,
    ) -> Result<(i64, Vec<Value>)> {
        let end = through.min(after.saturating_add(limit));
        let selected = self
            .segments
            .last()
            .context("storage: missing Thread")?
            .thread_id;
        let mut query = connection.prepare_cached(
            "SELECT d.position,d.metadata,c.before_frontiers,c.after_frontiers,i.candidate_id,d.delta_id
             FROM thread_deltas d JOIN workspace_changes c ON c.sequence=d.change_sequence
             LEFT JOIN integrations i USING(delta_id)
             WHERE d.thread_id=? AND d.position>? AND d.position<=? ORDER BY d.position",
        )?;
        let mut items = Vec::new();
        let mut next = after;
        // Seed the page once, then carry the predecessor across segment boundaries.
        let mut parent = self.delta_at(connection, after)?;
        for segment in &self.segments {
            if segment.offset >= end {
                break;
            }
            let lower = (after - segment.offset).max(0);
            let upper = (end - segment.offset).min(segment.length);
            if lower >= upper {
                continue;
            }
            let origin = segment.thread_id;
            let mut rows = query.query(params![origin.to_string(), lower, upper])?;
            while let Some(row) = rows.next()? {
                let mut item =
                    Value::Object(delta_fields(row.get_ref(1)?.as_str()?, origin, parent)?);
                let id = row.get_ref(5)?.as_str()?;
                ensure!(
                    item["delta_id"] == id,
                    "storage: inconsistent Delta identity"
                );
                parent = Some(DeltaId::parse(id, "delta_id")?);
                next += 1;
                ensure!(
                    row.get::<_, i64>(0)? == next - segment.offset,
                    "storage: noncontiguous Delta log"
                );
                if let Some(candidate) = row.get_ref(4)?.as_str_or_null()? {
                    item["candidate_id"] = candidate.into();
                }
                item["sequence"] = next.into();
                item["before_frontiers"] = row.get::<_, String>(2)?.into();
                item["after_frontiers"] = row.get::<_, String>(3)?.into();
                item["inherited"] = (origin != selected).into();
                item["origin_thread_id"] = origin.to_string().into();
                items.push(item);
            }
        }
        ensure!(next == end, "storage: incomplete Delta log");
        Ok((next, items))
    }
}
