use crate::task::JobMethod;
use chrono::{DateTime, Datelike, Days, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

use super::task::{Command, TaskInput};
use super::*;

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Trigger {
    Manual,
    Interval {
        every_seconds: u32,
    },
    Weekly {
        timezone: String,
        weekday: u8,
        hour: u8,
        minute: u8,
    },
    OnChange {
        debounce_seconds: u32,
    },
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Plan {
    pub responsibility_id: protocol::ResponsibilityId,
    pub revision: i64,
    pub thread_id: ThreadId,
    pub file_id: DocumentId,
    pub actor_id: String,
    pub profile_revision: String,
    pub owner: Value,
    pub prompt: String,
    pub template_id: Option<String>,
    pub trigger: Trigger,
    pub allow_drafts: bool,
    pub active: bool,
    pub feedback_from: Option<protocol::OccurrenceId>,
}

pub struct Slot {
    pub key: String,
    pub at: i64,
    pub next: Option<i64>,
    pub frontiers: Option<String>,
    pub delta: Option<protocol::DeltaId>,
    pub cursor: Option<i64>,
    pub coalesced: i64,
}

impl Slot {
    pub fn manual(fingerprint: &str, at: i64) -> Self {
        Self {
            key: format!("manual:{fingerprint}"),
            at,
            next: None,
            frontiers: None,
            delta: None,
            cursor: None,
            coalesced: 0,
        }
    }
}

fn instant(seconds: i64) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp(seconds, 0).context("invalid_params: time outside calendar range")
}

impl Trigger {
    fn weekly(&self, date: NaiveDate, zone: Tz) -> Result<Option<i64>> {
        let Self::Weekly { hour, minute, .. } = self else {
            bail!("invalid_params: weekly rule required")
        };
        let local = date
            .and_hms_opt(u32::from(*hour), u32::from(*minute), 0)
            .context("invalid_params: invalid local time")?;
        // One local appointment per date. A spring gap has no instant, a fall fold uses its first instant.
        Ok(zone
            .from_local_datetime(&local)
            .earliest()
            .map(|time| time.timestamp()))
    }

    pub fn next(&self, now: i64) -> Result<Option<i64>> {
        match self {
            Self::Manual => Ok(None),
            Self::OnChange { debounce_seconds } => {
                ensure!(
                    *debounce_seconds <= 86400,
                    "invalid_params: debounce must be at most one day"
                );
                Ok(None)
            }
            Self::Interval { every_seconds } => {
                ensure!(
                    *every_seconds > 0,
                    "invalid_params: interval must be positive"
                );
                Ok(Some(
                    now.checked_add(i64::from(*every_seconds))
                        .context("invalid_params: interval overflow")?,
                ))
            }
            Self::Weekly {
                timezone, weekday, ..
            } => {
                ensure!(
                    (1..=7).contains(weekday),
                    "invalid_params: expected ISO weekday 1 to 7"
                );
                let zone: Tz = timezone
                    .parse()
                    .context("invalid_params: unknown IANA timezone")?;
                let date = instant(now)?.with_timezone(&zone).date_naive();
                let offset = (u32::from(*weekday) + 7 - date.weekday().number_from_monday()) % 7;
                for week in 0..=2 {
                    let day = date
                        .checked_add_days(Days::new(u64::from(offset) + week * 7))
                        .context("calendar overflow")?;
                    if let Some(at) = self.weekly(day, zone)?
                        && at > now
                    {
                        return Ok(Some(at));
                    }
                }
                bail!("invalid_params: no upcoming weekly occurrence")
            }
        }
    }

    fn due(&self, first: i64, now: i64) -> Result<Slot> {
        ensure!(now >= first, "invalid_state: occurrence is not due");
        let (at, next, coalesced) = match self {
            Self::Interval { every_seconds } => {
                let period = i64::from(*every_seconds);
                let count = now
                    .checked_sub(first)
                    .and_then(|delay| delay.checked_div(period))
                    .context("invalid interval")?;
                let at = first + count * period;
                (at, self.next(at)?, count)
            }
            Self::Weekly { .. } => {
                let mut at = first;
                let mut count = 0;
                loop {
                    let next = self.next(at)?.context("missing weekly slot")?;
                    if next > now {
                        break (at, Some(next), count);
                    }
                    at = next;
                    count += 1;
                }
            }
            _ => bail!("invalid_state: unexpected calendar trigger"),
        };
        Ok(Slot {
            key: format!("time:{at}"),
            at,
            next,
            frontiers: None,
            delta: None,
            cursor: None,
            coalesced,
        })
    }
}

fn active_run(db: &Connection, id: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT r.id FROM responsibility_occurrences o JOIN runs r ON r.id=o.run_id
        WHERE o.responsibility_id=? AND r.status='running'",
            [id],
            |row| row.get(0),
        )
        .optional()?)
}

fn view(db: &Connection, plan: &Plan) -> Result<Value> {
    let mut value = serde_json::to_value(plan)?;
    let id = &plan.responsibility_id.to_string();
    let (next, blocked): (Option<i64>, Option<String>) = db.query_row(
        "SELECT next_at,blocked FROM responsibilities WHERE id=?",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    value["next_at"] = json!(next);
    value["blocked"] = json!(blocked);
    value["running_run_id"] = json!(active_run(db, id)?);
    let last: Option<i64> = db.query_row(
        "SELECT max(n.sequence) FROM responsibility_notifications n
        JOIN responsibility_occurrences o ON o.id=n.occurrence_id WHERE o.responsibility_id=?",
        [id],
        |row| row.get(0),
    )?;
    if let Some(sequence) = last {
        value["last"] = notification(db, plan, sequence)?;
    }
    Ok(value)
}

impl Store {
    pub fn plan(&self, thread: &str, id: &str) -> Result<Plan> {
        let definition: String = self
            .connection
            .query_row(
                "SELECT v.definition FROM responsibilities h JOIN responsibility_revisions v USING(id,revision)
            WHERE v.thread_id=? AND h.id=?",
                params![thread, id],
                |row| row.get(0),
            )
            .optional()?
            .context("not_found: unknown responsibility in this Thread")?;
        Ok(serde_json::from_str(&definition)?)
    }

    pub fn plan_view(&self, plan: &Plan) -> Result<Value> {
        view(&self.connection, plan)
    }

    pub fn plans(&self, thread: &str, file: Option<&str>, after: i64) -> Result<Value> {
        let mut statement = self.connection.prepare(
            "SELECT h.rowid,v.definition FROM responsibilities h
            JOIN responsibility_revisions v USING(id,revision) WHERE v.thread_id=? AND h.rowid>?
            AND (?3 IS NULL OR json_extract(v.definition,'$.file_id')=?3) ORDER BY h.rowid LIMIT 17",
        )?;
        let mut rows = statement.query(params![thread, after, file])?;
        let mut items = Vec::new();
        let mut next = after;
        let mut done = true;
        while let Some(row) = rows.next()? {
            if items.len() == 16 {
                done = false;
                break;
            }
            next = row.get(0)?;
            let plan: Plan = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
            items.push(view(&self.connection, &plan)?);
        }
        Ok(json!({"items":items,"next":next,"done":done}))
    }

    pub fn save_plan(
        &mut self,
        command: &Command,
        plan: &Plan,
        action: JobMethod,
        now: i64,
    ) -> Result<(Value, Option<String>)> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = &plan.responsibility_id.to_string();
        let prior = plan.revision - 1;
        let current: Option<i64> = tx
            .query_row(
                "SELECT revision FROM responsibilities WHERE id=?",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        ensure!(
            current.unwrap_or_default() == prior,
            "stale_revision: responsibility changed"
        );
        let running = active_run(&tx, id)?;
        if let Some(run) = &running {
            ensure!(
                action == JobMethod::ResponsibilityPause,
                "busy: pause the active run before revising"
            );
            Self::cancel_run_in(&tx, run)?;
        }
        let next = plan.trigger.next(now)?.filter(|_| plan.active);
        let cursor: i64 = tx.query_row(
            "SELECT coalesce(max(sequence),0) FROM thread_deltas",
            [],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO responsibility_revisions VALUES (?,?,?,?,?,?)",
            params![
                id,
                plan.revision,
                plan.thread_id.to_string(),
                serde_json::to_string(plan)?,
                action.as_str(),
                now
            ],
        )?;
        if action == JobMethod::ResponsibilityApproveFeedback {
            let valid: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM responsibility_occurrences o LEFT JOIN runs r ON o.run_id=r.id
                 WHERE o.id=? AND o.responsibility_id=? AND o.revision=? AND (o.denial IS NOT NULL OR r.status<>'running'))",
                params![plan.feedback_from.map(|id| id.to_string()), id, prior],
                |row| row.get(0),
            )?;
            ensure!(
                valid,
                "stale_revision: feedback requires a finished occurrence of the current revision"
            );
            tx.execute(
                "UPDATE responsibilities SET revision=? WHERE id=?",
                params![plan.revision, id],
            )?;
        } else {
            tx.execute(
                "INSERT INTO responsibilities VALUES (?,?,?,?,NULL) ON CONFLICT(id) DO UPDATE
                SET revision=excluded.revision,next_at=excluded.next_at,after_delta=excluded.after_delta,blocked=NULL",
                params![id, plan.revision, next, cursor],
            )?;
        }
        let receipt = view(&tx, plan)?;
        command.save(&tx, &receipt)?;
        tx.commit()?;
        Ok((receipt, running))
    }

    pub fn due_plans(&self, now: i64) -> Result<Vec<(Plan, Slot)>> {
        let mut query = self.connection.prepare(
            "SELECT v.definition,h.next_at,h.after_delta FROM responsibilities h
            JOIN responsibility_revisions v USING(id,revision)
            WHERE h.blocked IS NULL AND json_extract(v.definition,'$.active')=1
            AND (h.next_at<=? OR json_extract(v.definition,'$.trigger.kind')='on_change')
            AND NOT EXISTS(SELECT 1 FROM responsibility_occurrences o JOIN runs r ON r.id=o.run_id
                WHERE o.responsibility_id=h.id AND r.status='running')
            ORDER BY h.rowid",
        )?;
        let mut rows = query.query([now])?;
        let mut due = Vec::new();
        while let Some(row) = rows.next()? {
            let plan: Plan = serde_json::from_str(row.get_ref(0)?.as_str()?)?;
            let slot = match &plan.trigger {
                Trigger::OnChange { debounce_seconds } => {
                    let after: i64 = row.get(2)?;
                    let mut events = self.connection.prepare_cached(
                        "SELECT d.sequence,d.delta_id,c.after_frontiers,CAST(c.created_at AS INTEGER),count(*) OVER()
                        FROM thread_deltas d JOIN workspace_changes c ON c.sequence=d.change_sequence
                        WHERE d.thread_id=? AND d.sequence>?
                        AND json_extract(d.metadata,'$.file_id')=? AND c.method IN (
                        'document.edit','document.edit_local','document.replace','document.rename',
                        'document.undo','document.redo','document.retire') ORDER BY d.sequence DESC LIMIT 1",
                    )?;
                    let mut events = events.query(params![
                        plan.thread_id.to_string(),
                        after,
                        plan.file_id.to_string()
                    ])?;
                    let Some(event) = events.next()? else {
                        continue;
                    };
                    let millis = event.get::<_, i64>(3)?;
                    // Round up a nonzero quiet period so a late edit cannot shorten it.
                    let adjustment =
                        i64::from(*debounce_seconds > 0 && millis.rem_euclid(1000) != 0);
                    let at = millis.div_euclid(1000) + adjustment + i64::from(*debounce_seconds);
                    if at > now {
                        continue;
                    }
                    let delta: String = event.get(1)?;
                    Slot {
                        key: format!("delta:{delta}"),
                        at,
                        next: None,
                        frontiers: Some(event.get(2)?),
                        delta: Some(protocol::DeltaId::parse(&delta, "delta_id")?),
                        cursor: Some(event.get(0)?),
                        coalesced: event.get::<_, i64>(4)? - 1,
                    }
                }
                _ => plan.trigger.due(row.get(1)?, now)?,
            };
            due.push((plan, slot));
        }
        due.sort_by_key(|(_, slot)| slot.at);
        Ok(due)
    }
}

pub struct Occurrence<'a> {
    pub id: protocol::OccurrenceId,
    pub task: protocol::TaskId,
    pub source_frontiers: String,
    pub plan: &'a Plan,
    pub slot: Slot,
    pub now: i64,
}

/// A denial is a durable scheduling outcome. An error rolls back the occurrence.
pub enum Admission<T> {
    Approved(T),
    Denied(&'static str),
}

impl Store {
    pub fn admit_occurrence(
        &mut self,
        occurrence: &Occurrence<'_>,
        command: Option<&Command>,
        execution: Admission<(TaskInput<'_>, Option<StagedFork>)>,
    ) -> Result<(Value, Option<Run>)> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let plan = occurrence.plan;
        let id = &plan.responsibility_id.to_string();
        let slot = &occurrence.slot;
        let valid: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM responsibilities
             WHERE id=? AND revision=? AND (? OR blocked IS NULL))",
            params![id, plan.revision, command.is_some()],
            |row| row.get(0),
        )?;
        ensure!(
            valid && (plan.active || command.is_some()),
            "stale_revision: schedule changed"
        );
        ensure!(
            active_run(&tx, id)?.is_none(),
            "busy: responsibility already running"
        );
        let (run, run_thread, denial) = match execution {
            Admission::Approved((input, fork)) => {
                if let Some(child) = fork {
                    child.persist(
                        &tx,
                        &format!("scheduled:{}", occurrence.id),
                        &occurrence.task.to_string(),
                    )?;
                }
                let thread = input.context["thread_id"]
                    .as_str()
                    .context("missing run thread")?;
                (
                    Some(Self::create_task_in(&tx, &self.root, input)?),
                    Some(thread),
                    None,
                )
            }
            Admission::Denied(code) => (None, None, Some(code)),
        };
        tx.execute("INSERT INTO responsibility_occurrences
            (id,responsibility_id,revision,slot,task_id,run_id,run_thread_id,source_frontiers,scheduled_at,admitted_at,delta_id,coalesced,denial)
            VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![occurrence.id.to_string(),id,plan.revision,slot.key,occurrence.task.to_string(),run.as_ref().map(|r|r.id.to_string()),
                    run_thread,occurrence.source_frontiers,slot.at,occurrence.now,slot.delta.map(|id| id.to_string()),slot.coalesced,denial])?;
        if command.is_none() {
            tx.execute(
                "UPDATE responsibilities SET next_at=?,after_delta=coalesce(?,after_delta),blocked=? WHERE id=?",
                params![slot.next, slot.cursor, denial, id],
            )?;
        }
        let receipt = notification(&tx, plan, notification_head(&tx)?)?;
        ensure!(
            receipt["occurrence_id"] == occurrence.id.to_string(),
            "storage: missing occurrence notification"
        );
        if let Some(command) = command {
            command.save(&tx, &receipt)?;
        }
        tx.commit()?;
        Ok((receipt, run))
    }

    pub fn schedule_capacity(&self) -> Result<usize> {
        let running: i64 = self.connection.query_row(
            "SELECT count(*) FROM runs r JOIN responsibility_occurrences o
            ON r.id=o.run_id WHERE r.status='running'",
            [],
            |row| row.get(0),
        )?;
        Ok(4_usize.saturating_sub(usize::try_from(running)?))
    }

    pub fn schedule_head(&self) -> Result<i64> {
        notification_head(&self.connection)
    }

    pub fn schedule_events(
        &self,
        thread: Option<&str>,
        id: Option<&str>,
        after: i64,
    ) -> Result<Value> {
        notifications(&self.connection, thread, id, after, 32)
    }

    pub fn plan_revision(&self, thread: &str, id: &str, revision: i64) -> Result<Value> {
        let (body, action, at): (String, String, i64) = self
            .connection
            .query_row(
                "SELECT definition,action,changed_at FROM responsibility_revisions
             WHERE thread_id=? AND id=? AND revision=?",
                params![thread, id, revision],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
            .context("not_found: unknown responsibility revision")?;
        let mut view: Value = serde_json::from_str(&body)?;
        view["action"] = action.into();
        view["changed_at"] = at.into();
        Ok(view)
    }
}

fn notification(db: &Connection, plan: &Plan, sequence: i64) -> Result<Value> {
    let mut page = notifications(
        db,
        Some(&plan.thread_id.to_string()),
        Some(&plan.responsibility_id.to_string()),
        sequence - 1,
        1,
    )?;
    page["items"]
        .as_array_mut()
        .and_then(Vec::pop)
        .context("storage: missing responsibility notification")
}

fn notification_head(db: &Connection) -> Result<i64> {
    Ok(db.query_row(
        "SELECT coalesce(max(sequence),0) FROM responsibility_notifications",
        [],
        |row| row.get(0),
    )?)
}

fn notifications(
    db: &Connection,
    thread: Option<&str>,
    id: Option<&str>,
    after: i64,
    limit: usize,
) -> Result<Value> {
    let mut query = db.prepare(
        "SELECT n.sequence,n.status,o.id,o.responsibility_id,o.revision,o.slot,o.task_id,o.run_id,o.run_thread_id,
         o.source_frontiers,o.scheduled_at,o.admitted_at,o.delta_id,o.coalesced,o.denial,v.thread_id,
         json_extract(v.definition,'$.actor_id'),json_extract(v.definition,'$.file_id')
         FROM responsibility_notifications n JOIN responsibility_occurrences o ON n.occurrence_id=o.id
         JOIN responsibility_revisions v ON o.responsibility_id=v.id AND o.revision=v.revision
         WHERE n.sequence>?1 AND (?2 IS NULL OR v.thread_id=?2) AND (?3 IS NULL OR o.responsibility_id=?3)
         ORDER BY n.sequence LIMIT ?4",
    )?;
    let mut rows = query.query(params![after, thread, id, i64::try_from(limit + 1)?])?;
    let mut items = Vec::new();
    let mut next = after;
    let mut done = true;
    while let Some(row) = rows.next()? {
        if items.len() == limit {
            done = false;
            break;
        }
        next = row.get(0)?;
        items.push(json!({"sequence":next,"status":row.get::<_,String>(1)?,"occurrence_id":row.get::<_,String>(2)?,
            "responsibility_id":row.get::<_,String>(3)?,"revision":row.get::<_,i64>(4)?,"slot":row.get::<_,String>(5)?,
            "task_id":row.get::<_,String>(6)?,"run_id":row.get::<_,Option<String>>(7)?,
            "run_thread_id":row.get::<_,Option<String>>(8)?,"source_frontiers":row.get::<_,String>(9)?,
            "scheduled_at":row.get::<_,i64>(10)?,"admitted_at":row.get::<_,i64>(11)?,"delta_id":row.get::<_,Option<String>>(12)?,
            "coalesced":row.get::<_,i64>(13)?,"denial":row.get::<_,Option<String>>(14)?,"thread_id":row.get::<_,String>(15)?,
            "actor_id":row.get::<_,String>(16)?,"file_id":row.get::<_,String>(17)?}));
    }
    Ok(json!({"items":items,"next":next,"done":done}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(value: &str) -> Result<i64> {
        Ok(value.parse::<DateTime<Utc>>()?.timestamp())
    }

    #[test]
    fn weekly_clock_skips_nonexistent_times_and_picks_first_fold() -> Result<()> {
        let sunday = |hour| Trigger::Weekly {
            timezone: "America/New_York".into(),
            weekday: 7,
            hour,
            minute: 30,
        };
        let spring = utc("2026-03-01T07:30:00Z")?;
        assert_eq!(sunday(2).next(spring)?, Some(utc("2026-03-15T06:30:00Z")?));
        let fold = utc("2026-11-01T05:30:00Z")?;
        assert_eq!(sunday(1).next(fold - 1)?, Some(fold));
        assert_eq!(sunday(1).next(fold)?, Some(utc("2026-11-08T06:30:00Z")?));
        let friday = Trigger::Weekly {
            timezone: "Asia/Seoul".into(),
            weekday: 5,
            hour: 9,
            minute: 0,
        };
        let due = friday.due(utc("2026-12-04T00:00:00Z")?, utc("2026-12-18T11:59:00Z")?)?;
        assert_eq!(due.at, utc("2026-12-18T00:00:00Z")?);
        assert_eq!(due.next, Some(utc("2026-12-25T00:00:00Z")?));
        assert_eq!(due.coalesced, 2);
        Ok(())
    }

    #[test]
    fn interval_skips_missed_slots_without_drift() -> Result<()> {
        let interval = Trigger::Interval { every_seconds: 60 };
        let due = interval.due(60, 245)?;
        assert_eq!((due.at, due.coalesced, due.next), (240, 3, Some(300)));
        assert!(interval.due(300, 245).is_err());
        assert!(Trigger::Interval { every_seconds: 0 }.next(245).is_err());
        Ok(())
    }
}
