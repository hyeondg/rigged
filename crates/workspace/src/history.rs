use std::cmp::Ordering;

use anyhow::{Context, Result, ensure};
use loro::LoroDoc;
use protocol::{Frontiers, Identifier, Publication, ThreadId, Version, decode_frontiers};
use rusqlite::{Transaction, params};
use serde_json::{Map, Value, json};

use super::{Delta, DeltaId, OperationId, Thread, Transition, WorkspaceStore};

pub(super) fn append_delta(
    transaction: &Transaction<'_>,
    change: i64,
    delta: &Delta,
    record: &Value,
) -> Result<()> {
    let pin = &delta.transition().after;
    store::insert_publication(transaction, pin)?;
    transaction.execute(
        "INSERT INTO thread_deltas(thread_id,position,delta_id,change_sequence,metadata)
         VALUES (?,?,?,?,?)",
        params![
            pin.thread_id().to_string(),
            i64::try_from(pin.revision())?,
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

impl Delta {
    fn decode_record(
        transition: Transition<Identifier<Publication>>,
        record: &str,
    ) -> Result<(Self, Transition<Version>)> {
        let mut fields: Map<String, Value> = serde_json::from_str(record)?;
        let authored: Transition<Version> = serde_json::from_value(
            fields
                .remove("authored")
                .context("storage: invalid Delta record, missing authorship")?,
        )
        .context("storage: invalid Delta record, malformed authorship")?;
        ensure!(
            authored.before.thread_id == transition.before.thread_id()
                && authored.after.thread_id == transition.after.thread_id(),
            "storage: inconsistent Delta scope"
        );
        // A Loro operation cannot know the publication created by its own commit.
        ensure!(
            fields
                .insert("transition".into(), json!(transition))
                .is_none(),
            "storage: invalid Delta record"
        );
        let delta: Self = serde_json::from_value(Value::Object(fields))
            .context("storage: invalid Delta record")?;
        Ok((delta, authored))
    }

    pub(super) fn from_storage(
        doc: &LoroDoc,
        origin: &Frontiers,
        transition: Transition<Identifier<Publication>>,
        record: &str,
    ) -> Result<Self> {
        let (delta, authored) = Self::decode_record(transition, record)?;
        delta.validate_transitions(doc, origin, &authored)?;
        Ok(delta)
    }

    pub(super) fn validate_transitions(
        &self,
        doc: &LoroDoc,
        origin: &Frontiers,
        authored: &Transition<Version>,
    ) -> Result<()> {
        let Transition { before, after } = self.transition();
        let thread = before.thread_id();
        ensure!(
            after.thread_id() == thread
                && authored.before.thread_id == thread
                && authored.after.thread_id == thread
                && before.revision().checked_add(1) == Some(after.revision()),
            "storage: inconsistent Delta scope or revision"
        );
        // Detached authorship may be concurrent with the previous publication.
        // The new head must contain both histories.
        ensure!(
            at_or_before(doc, origin, &authored.before.frontiers)
                && at_or_before(doc, &authored.before.frontiers, &authored.after.frontiers)
                && at_or_before(doc, &authored.after.frontiers, after.frontiers())
                && at_or_before(doc, origin, before.frontiers())
                && matches!(
                    doc.cmp_frontiers(before.frontiers(), after.frontiers()),
                    Ok(Some(Ordering::Less))
                ),
            "storage: invalid Delta frontiers"
        );
        Ok(())
    }
}

/// The SQL view joins both endpoints on Thread, revision and exact frontiers.
/// A null key means the change disagrees with the immutable publication log.
pub(super) fn stored_transition(
    row: &rusqlite::Row<'_>,
) -> Result<Transition<Identifier<Publication>>> {
    let thread = ThreadId::parse(row.get_ref("thread_id")?.as_str()?, "thread_id")?;
    let revision = u64::try_from(row.get::<_, i64>("position")?)?;
    let previous = revision
        .checked_sub(1)
        .context("storage: invalid Delta position")?;
    let checkout = |column: &str| -> Result<Version> {
        Ok(Version::new(
            thread,
            decode_frontiers(row.get_ref(column)?.as_str()?)
                .context("storage: invalid Delta record")?,
        ))
    };
    let before = Identifier::publication(checkout("before_frontiers")?, previous);
    let after = Identifier::publication(checkout("after_frontiers")?, revision);
    ensure!(
        before.frontiers() != after.frontiers(),
        "storage: invalid Delta frontiers"
    );
    ensure!(
        row.get_ref("before_id")?.as_str_or_null()? == Some(before.uuid.to_string().as_str())
            && row.get_ref("after_id")?.as_str_or_null()? == Some(after.uuid.to_string().as_str()),
        "storage: inconsistent Delta history"
    );
    Ok(Transition { before, after })
}

impl WorkspaceStore {
    pub(super) fn publication_at(
        &self,
        thread: ThreadId,
        revision: u64,
    ) -> Result<Identifier<Publication>> {
        let mut query = self.connection.prepare_cached(
            "SELECT publication_id,frontiers FROM thread_publications WHERE thread_id=? AND revision=?")?;
        let (uuid, token): (String, String) = query
            .query_row(
                params![thread.to_string(), i64::try_from(revision)?],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .context("storage: missing publication")?;
        let pin =
            Identifier::publication(Version::new(thread, decode_frontiers(&token)?), revision);
        ensure!(
            pin.uuid.to_string() == uuid,
            "storage: inconsistent publication UUID"
        );
        Ok(pin)
    }

    pub(super) fn restore_deltas(&self, thread: &mut Thread) -> Result<()> {
        let id = thread.id();
        let mut query = self.connection.prepare_cached(
            "SELECT * FROM thread_transitions WHERE thread_id=? ORDER BY position",
        )?;
        let branch = (id != self.workspace_id.primary_thread_id()).then(|| id.to_string());
        let mut rows = query.query([id.to_string()])?;
        while let Some(row) = rows.next()? {
            let transition = stored_transition(row)?;
            let delta = Delta::from_storage(
                &thread.doc,
                thread.origin().frontiers(),
                transition,
                row.get_ref("metadata")?.as_str()?,
            )?;
            let transition = delta.transition();
            ensure!(
                row.get::<_, i64>("position")? == i64::try_from(thread.deltas().len())? + 1
                    && row.get_ref("delta_id")?.as_str()? == delta.id().to_string()
                    && DeltaId::from_operation(
                        id,
                        OperationId::parse(row.get_ref("op_id")?.as_str()?, "op_id")?
                    ) == delta.id()
                    && row.get_ref("method")?.as_str()? == delta.method().as_str()
                    && &transition.before == thread.last_publication()
                    && row.get_ref("branch_id")?.as_str_or_null()? == branch.as_deref(),
                "storage: inconsistent Delta history"
            );
            let advances = super::projection::advances(&thread.doc, transition)?;
            thread.append_publication(delta, advances);
        }
        ensure!(
            thread.last_publication().frontiers() == &thread.current_frontiers()
                && self.connection.query_row(
                    "SELECT count(*) FROM thread_publications WHERE thread_id=?",
                    [id.to_string()],
                    |row| row.get::<_, i64>(0)
                )? == i64::try_from(thread.deltas().len())? + 1,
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
        let pin = self.publication_at(id, 0)?;
        ensure!(
            protocol::decode_frontiers(&token)? == *pin.frontiers(),
            "storage: invalid fork checkpoint or primary origin"
        );
        Ok(pin.version.checkout.frontiers)
    }

    pub(super) fn history_at(&self, mut id: ThreadId, frontiers: &Frontiers) -> Result<History> {
        let mut length: i64 = self
            .connection
            .query_row(
                "SELECT revision FROM thread_publications WHERE thread_id=? AND frontiers=?",
                params![id.to_string(), protocol::encode_frontiers(frontiers)],
                |row| row.get(0),
            )
            .context("storage: unknown Thread checkpoint")?;
        let mut segments = Vec::new();
        loop {
            let parent = self.parent_of(id)?;
            segments.push(Segment {
                thread_id: id,
                parent: parent.clone(),
                length,
                offset: 0,
            });
            let Some(pin) = parent else { break };
            id = pin.thread_id();
            length = i64::try_from(pin.revision())?;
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
    pub parent: Option<Identifier<Publication>>,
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

    pub fn page(
        &self,
        connection: &rusqlite::Connection,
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
            "SELECT d.*,i.candidate_id FROM thread_transitions d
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
                let (delta, authored) = Delta::decode_record(
                    stored_transition(row)?,
                    row.get_ref("metadata")?.as_str()?,
                )?;
                ensure!(
                    delta.id().to_string() == row.get_ref("delta_id")?.as_str()?
                        && DeltaId::from_operation(
                            origin,
                            OperationId::parse(row.get_ref("op_id")?.as_str()?, "op_id")?
                        ) == delta.id()
                        && delta.method().as_str() == row.get_ref("method")?.as_str()?,
                    "storage: inconsistent Delta identity"
                );
                let mut item = serde_json::to_value(delta)?;
                item["authored"] = json!(authored);
                next += 1;
                ensure!(
                    row.get::<_, i64>("position")? == next - segment.offset,
                    "storage: noncontiguous Delta log"
                );
                if let Some(candidate) = row.get_ref("candidate_id")?.as_str_or_null()? {
                    item["candidate_id"] = candidate.into();
                }
                item["sequence"] = next.into();
                item["inherited"] = (origin != selected).into();
                items.push(item);
            }
        }
        ensure!(next == end, "storage: incomplete Delta log");
        Ok((next, items))
    }
}
