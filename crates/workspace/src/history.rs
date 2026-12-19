use std::cmp::Ordering;

use anyhow::{Context, Result, bail, ensure};
use loro::LoroDoc;
use protocol::{DeltaId, Frontiers, ThreadId, decode_frontiers};
use rusqlite::{Connection, Transaction, params};
use serde_json::{Map, Value};

use super::{
    Thread, WorkspaceStore,
    thread::{Delta, delta_id},
};

pub(super) fn append_delta(
    transaction: &Transaction<'_>,
    thread_id: ThreadId,
    position: usize,
    change: i64,
    delta: &Delta,
    record: &Value,
) -> Result<()> {
    transaction.execute(
        "INSERT INTO thread_deltas(thread_id,position,delta_id,change_sequence,metadata)
         VALUES (?,?,?,?,?)",
        params![
            thread_id.to_string(),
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

fn delta_fields(record: &str) -> Result<Map<String, Value>> {
    let mut fields: Map<String, Value> = serde_json::from_str(record)?;
    // Older entries are immutable. Normalize their link for both restoration and history pages.
    if let Some(id) = fields.remove("discussion_id") {
        ensure!(
            !fields.contains_key("annotation_id"),
            "storage: invalid Delta record, duplicate annotation link"
        );
        fields.insert("annotation_id".into(), id);
    }
    Ok(fields)
}

impl Delta {
    pub(super) fn from_storage(
        doc: &LoroDoc,
        origin: &Frontiers,
        record: &str,
        frontiers: &str,
    ) -> Result<Self> {
        let mut fields = delta_fields(record)?;
        ensure!(
            !fields.contains_key("frontiers"),
            "storage: publication fields in operation record"
        );
        let mut take_checkout = |key: &str| {
            let Some(Value::String(token)) = fields.remove(key) else {
                bail!("storage: invalid Delta record, expected {key}");
            };
            decode_frontiers(&token)
                .with_context(|| format!("storage: invalid Delta record, malformed {key}"))
        };
        let base = take_checkout("base_frontiers")?;
        let authored = take_checkout("authored_frontiers")?;
        fields.insert("frontiers".into(), frontiers.into());
        let delta: Self = serde_json::from_value(Value::Object(fields))
            .context("storage: invalid Delta record")?;
        // An offline edit may be concurrent with the previous publication.
        // Its own causal chain must still fit between the origin and this publication.
        ensure!(
            at_or_before(doc, origin, &base)
                && at_or_before(doc, &base, &authored)
                && at_or_before(doc, &authored, delta.frontiers()),
            "storage: invalid Delta frontiers"
        );
        Ok(delta)
    }
}

impl WorkspaceStore {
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
                row.get_ref(2)?.as_str()?,
                row.get_ref(6)?.as_str()?,
            )?;
            let before = thread.last_publication();
            ensure!(
                row.get::<_, i64>(0)? == i64::try_from(thread.deltas().len())? + 1
                    && row.get_ref(1)?.as_str()? == delta.id().to_string()
                    && delta_id(id, row.get_ref(3)?.as_str()?) == delta.id()
                    && row.get_ref(4)?.as_str()? == delta.method().as_str()
                    && row.get_ref(5)?.as_str()? == protocol::encode_frontiers(before)
                    && row.get_ref(7)?.as_str_or_null()? == branch.as_deref(),
                "storage: inconsistent Delta history"
            );
            ensure!(
                matches!(
                    thread.doc.cmp_frontiers(before, delta.frontiers()),
                    Ok(Some(Ordering::Less))
                ),
                "storage: invalid Delta frontiers"
            );
            let advances = super::projection::advances(&thread.doc, before, delta.frontiers())?;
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
    pub fn contains(&self, origin: ThreadId, position: i64) -> bool {
        self.segments
            .iter()
            .any(|segment| segment.thread_id == origin && (1..=segment.length).contains(&position))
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
            "SELECT d.position,d.metadata,c.before_frontiers,c.after_frontiers,i.candidate_id
             FROM thread_deltas d JOIN workspace_changes c ON c.sequence=d.change_sequence
             LEFT JOIN integrations i USING(delta_id)
             WHERE d.thread_id=? AND d.position>? AND d.position<=? ORDER BY d.position",
        )?;
        let mut items = Vec::new();
        let mut next = after;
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
                let mut item = Value::Object(delta_fields(row.get_ref(1)?.as_str()?)?);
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
