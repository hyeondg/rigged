use anyhow::{Context, Result, ensure};
use protocol::{DeltaId, ThreadId, Version};
use rusqlite::{Connection, Transaction, params};
use serde_json::Value;

use super::{
    WorkspaceStore,
    thread::{Delta, DeltaMetadata, delta_id},
};

pub(super) fn append_delta(
    transaction: &Transaction<'_>,
    thread_id: ThreadId,
    position: usize,
    change: i64,
    delta: &Delta,
) -> Result<()> {
    transaction.execute(
        "INSERT INTO thread_deltas(thread_id,position,delta_id,change_sequence,content_changed,metadata)
         VALUES (?,?,?,?,?,?)",
        params![thread_id.to_string(), i64::try_from(position)?, delta.id().to_string(), change,
            delta.content_changed, serde_json::to_string(&delta.metadata)?],
    )?;
    Ok(())
}

impl WorkspaceStore {
    pub(super) fn load_deltas(&self, initial: &Version, head: &Version) -> Result<Vec<Delta>> {
        let id = initial.thread_id();
        let mut query = self.connection.prepare_cached(
            "SELECT d.position,d.delta_id,d.metadata,d.content_changed,
                    c.op_id,c.method,c.before_version,c.after_version
             FROM thread_deltas d JOIN workspace_changes c ON c.sequence=d.change_sequence
             WHERE d.thread_id=? ORDER BY d.position",
        )?;
        let mut rows = query.query([id.to_string()])?;
        let mut deltas: Vec<Delta> = Vec::new();
        while let Some(row) = rows.next()? {
            let metadata: DeltaMetadata = serde_json::from_str(row.get_ref(2)?.as_str()?)?;
            let before = deltas.last().map_or(initial, Delta::version);
            let version = Version::parse_for_thread(row.get_ref(7)?.as_str()?, id)?;
            ensure!(
                row.get::<_, i64>(0)? == i64::try_from(deltas.len())? + 1
                    && row.get_ref(1)?.as_str()? == metadata.delta_id.to_string()
                    && delta_id(id, row.get_ref(4)?.as_str()?) == metadata.delta_id
                    && row.get_ref(5)?.as_str()? == metadata.method.as_str()
                    && row.get_ref(6)?.as_str()? == before.to_string()
                    && metadata
                        .base_version
                        .as_ref()
                        .is_some_and(|base| base.thread_id() == id)
                    && metadata
                        .authored_version
                        .as_ref()
                        .is_some_and(|authored| authored.thread_id() == id),
                "storage: inconsistent Delta history"
            );
            deltas.push(Delta {
                metadata,
                version,
                content_changed: row.get(3)?,
            });
        }
        ensure!(
            deltas.last().map_or(initial, Delta::version) == head,
            "storage: Delta history differs from Thread head"
        );
        Ok(deltas)
    }

    pub(super) fn initial_version(&self, id: ThreadId) -> Result<Version> {
        let token: String = if id == self.workspace_id.primary_thread_id() {
            self.connection.query_row(
                "SELECT initial_version FROM workspace_state WHERE singleton=1",
                [],
                |row| row.get(0),
            )?
        } else {
            self.connection.query_row(
                "SELECT initial_version FROM thread_forks WHERE thread_id=?",
                [id.to_string()],
                |row| row.get(0),
            )?
        };
        Version::parse_for_thread(&token, id)
    }

    pub(super) fn parent_checkout(&self, id: ThreadId, delta: Option<DeltaId>) -> Result<Version> {
        let Some(delta) = delta else {
            return self.initial_version(id);
        };
        let token: String = self.connection.query_row(
            "SELECT c.after_version FROM thread_deltas d JOIN workspace_changes c ON c.sequence=d.change_sequence
             WHERE d.thread_id=? AND d.delta_id=?",
            params![id.to_string(),delta.to_string()],|row| row.get(0),
        ).context("storage: unknown parent Delta")?;
        Version::parse_for_thread(&token, id)
    }

    pub(super) fn history_at(&self, version: &Version) -> Result<History> {
        let mut id = version.thread_id();
        let mut length = if *version == self.initial_version(id)? {
            0
        } else {
            self.connection.query_row(
                "SELECT d.position FROM thread_deltas d JOIN workspace_changes c ON c.sequence=d.change_sequence
                 WHERE d.thread_id=? AND c.after_version=?",
                params![id.to_string(),version.to_string()], |row|row.get(0),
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
            "SELECT d.position,d.metadata,c.before_version,c.after_version,i.candidate_id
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
                let mut item: Value = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
                next += 1;
                ensure!(
                    row.get::<_, i64>(0)? == next - segment.offset,
                    "storage: noncontiguous Delta log"
                );
                if let Some(candidate) = row.get_ref(4)?.as_str_or_null()? {
                    item["candidate_id"] = candidate.into();
                }
                item["sequence"] = next.into();
                item["before_version"] = row.get::<_, String>(2)?.into();
                item["after_version"] = row.get::<_, String>(3)?.into();
                item["inherited"] = (origin != selected).into();
                item["origin_thread_id"] = origin.to_string().into();
                items.push(item);
            }
        }
        ensure!(next == end, "storage: incomplete Delta log");
        Ok((next, items))
    }
}
