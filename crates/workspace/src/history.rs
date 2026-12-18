use anyhow::{Context, Result, ensure};
use protocol::{DeltaId, DocumentId, ThreadId, Version};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::Value;

use super::thread::{Delta, ForkPoint};

/// A Thread owns a single append-only sequence. SQLite assigns a separate
/// workspace-wide sequence for consumers such as the responsibility scheduler.
#[derive(Clone, Copy)]
pub(super) struct DeltaLog {
    pub thread_id: ThreadId,
}

impl DeltaLog {
    pub fn new(thread_id: ThreadId) -> Self {
        Self { thread_id }
    }

    pub fn append(
        self,
        transaction: &Transaction<'_>,
        change: i64,
        source: &str,
        deltas: &[Delta],
    ) -> Result<()> {
        if deltas.is_empty() {
            return Ok(());
        }
        let id = self.thread_id.to_string();
        let mut position: i64 = transaction.query_row(
            "SELECT coalesce(max(position),0) FROM thread_deltas WHERE thread_id=?",
            [&id],
            |row| row.get(0),
        )?;
        let mut insert = transaction.prepare_cached(
            "INSERT INTO thread_deltas(thread_id,position,delta_id,change_sequence,source,metadata)
             VALUES (?,?,?,?,?,?)",
        )?;
        for delta in deltas {
            position = position
                .checked_add(1)
                .context("storage: Delta log overflow")?;
            insert.execute(params![
                id,
                position,
                delta.delta_id.to_string(),
                change,
                source,
                serde_json::to_string(delta)?
            ])?;
        }
        Ok(())
    }

    /// Integration includes only edits admitted on the source Thread.
    pub fn document_edits(
        self,
        connection: &Connection,
        file: DocumentId,
        limit: i64,
    ) -> Result<Vec<DeltaId>> {
        let mut query = connection.prepare_cached(
            "SELECT delta_id FROM thread_deltas
             WHERE thread_id=? AND json_extract(metadata,'$.file_id')=?
               AND json_extract(metadata,'$.method') GLOB 'document.*'
             ORDER BY position LIMIT ?",
        )?;
        let mut rows = query.query(params![self.thread_id.to_string(), file.to_string(), limit])?;
        let mut edits = Vec::new();
        while let Some(row) = rows.next()? {
            edits.push(DeltaId::parse(row.get_ref(0)?.as_str()?, "delta_id")?);
        }
        Ok(edits)
    }

    /// One import can admit multiple Deltas. Replaying it can admit none.
    pub fn through(
        self,
        connection: &Connection,
        version: &Version,
        initial: Option<&Version>,
    ) -> Result<i64> {
        version.checked_frontiers(self.thread_id)?;
        if initial == Some(version) {
            return Ok(0);
        }
        let id = self.thread_id.to_string();
        let branch = initial.map(|_| &id);
        let token = version.to_string();
        let change: Option<i64> = connection.query_row(
            "SELECT max(sequence) FROM workspace_changes WHERE branch_id IS ? AND after_version=?",
            params![branch, token],
            |row| row.get(0),
        )?;
        let Some(change) = change else {
            // The primary has no fork marker. Its first before_version
            // remains addressable after the first write.
            ensure!(initial.is_none(), "storage: unknown child checkpoint");
            let origin: bool = connection.query_row(
                "SELECT coalesce(
                    (SELECT before_version FROM workspace_changes WHERE branch_id IS NULL
                     ORDER BY sequence LIMIT 1),
                    (SELECT version FROM workspace_state WHERE singleton=1)
                 ) IS ?",
                [token],
                |row| row.get(0),
            )?;
            ensure!(origin, "storage: unknown Thread checkpoint");
            return Ok(0);
        };
        Ok(connection
            .query_row(
                "SELECT position FROM thread_deltas WHERE thread_id=? AND change_sequence<=?
             ORDER BY change_sequence DESC,position DESC LIMIT 1",
                params![id, change],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0))
    }
}

/// A transient view of local logs, oldest ancestor first. Each segment ends
/// at the exact checkout selected by the next fork, or at the requested tip.
pub(super) struct History {
    pub segments: Vec<Segment>,
    pub through: i64,
}

pub(super) struct Segment {
    pub log: DeltaLog,
    pub fork: Option<ForkPoint>,
    pub length: i64,
    pub offset: i64,
}

impl History {
    pub fn contains(&self, origin: ThreadId, position: i64) -> bool {
        self.segments.iter().any(|segment| {
            segment.log.thread_id == origin && (1..=segment.length).contains(&position)
        })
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
            .log
            .thread_id;
        let mut query = connection.prepare_cached(
            "SELECT d.position,d.source,d.metadata,c.before_version,c.after_version,i.candidate_id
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
            let origin = segment.log.thread_id;
            let mut rows = query.query(params![origin.to_string(), lower, upper])?;
            while let Some(row) = rows.next()? {
                let mut item: Value = serde_json::from_str(row.get_ref(2)?.as_str()?)?;
                next += 1;
                ensure!(
                    row.get::<_, i64>(0)? == next - segment.offset,
                    "storage: noncontiguous Delta log"
                );
                if let Some(candidate) = row.get_ref(5)?.as_str_or_null()? {
                    item["candidate_id"] = candidate.into();
                }
                item["sequence"] = next.into();
                item["source"] = row.get::<_, String>(1)?.into();
                item["before_version"] = row.get::<_, String>(3)?.into();
                item["after_version"] = row.get::<_, String>(4)?.into();
                item["inherited"] = (origin != selected).into();
                item["origin_thread_id"] = origin.to_string().into();
                items.push(item);
            }
        }
        ensure!(next == end, "storage: incomplete Delta log");
        Ok((next, items))
    }
}
