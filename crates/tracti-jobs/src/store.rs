//! The queue never joins or syncs with the usage store.
use crate::{attempt_transition, job_transition, state::terminal};
use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Mutex,
};
use tracti_model::{ApiError, api::ApiResult, jobs::*};

mod stats;

// Internal accounting events use the same sequence and trigger, but
// never stand in for a state change, stop acknowledgement or retention date.
const TIMING: &str = r#""timing""#;

// Drafts used user_version 1..=11 without an application id.
const APPLICATION_ID: u32 = u32::from_be_bytes(*b"TJOB");
const MIGRATIONS: &[&str] = &[
    include_str!("store/initial.sql"),
    "ALTER TABLE nodes ADD COLUMN inventory TEXT",
];

fn schema_version(db: &Connection) -> Result<usize> {
    let version = db.query_one("PRAGMA user_version", [], |r| r.get::<_, u32>(0))? as usize;
    let app = db.query_one("PRAGMA application_id", [], |r| r.get::<_, u32>(0))?;
    let empty = app == 0
        && version == 0
        && !db.query_one("SELECT EXISTS(SELECT 1 FROM sqlite_master)", [], |r| {
            r.get::<_, bool>(0)
        })?;
    ensure!(
        empty || (app == APPLICATION_ID && version > 0),
        "unsupported draft or foreign jobs.db (version {version}), use fresh jobs state"
    );
    ensure!(version <= MIGRATIONS.len(), "newer jobs database");
    Ok(version)
}

#[derive(Clone)]
pub(crate) struct Store(std::sync::Arc<Mutex<Connection>>, pub(crate) bool);
pub(crate) struct Db<'a>(&'a Connection, bool);
pub(crate) type Cursors = BTreeMap<Priority, String>;

fn json(data: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string(data)?)
}
fn field<T: DeserializeOwned>(row: &Row<'_>, i: usize) -> Result<T> {
    Ok(serde_json::from_str(&row.get::<_, String>(i)?)?)
}
fn time(ms: i64) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp_millis(ms).ok_or_else(|| anyhow::anyhow!("invalid queue timestamp"))
}

// Opening a handle also takes a writer transaction for its generation.
// Preserve lock contention across the API boundary at either step.
pub(crate) fn queue_error(err: impl Into<anyhow::Error>) -> ApiError {
    use rusqlite::ErrorCode::{DatabaseBusy, DatabaseLocked};
    let err = err.into();
    match err
        .downcast_ref::<rusqlite::Error>()
        .and_then(|e| e.sqlite_error_code())
    {
        Some(DatabaseBusy | DatabaseLocked) => ApiError::unavailable("queue busy"),
        _ => err
            .downcast::<ApiError>()
            .unwrap_or_else(ApiError::internal),
    }
}

impl Store {
    pub fn open(directory: &Path, controller: &str) -> Result<Self> {
        let path = directory.join("jobs.db");
        // Reject draft databases before opening for write or changing journal mode.
        // Read the marker and version in one snapshot even during first creation.
        if path.try_exists()? {
            let mut check =
                Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let snapshot = check.transaction()?;
            schema_version(&snapshot)?;
        }
        let mut db = Connection::open(path)?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;",
        )?;
        db.busy_timeout(std::time::Duration::from_secs(1))?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version = schema_version(&tx)?;
        if version == 0 {
            tx.pragma_update(None, "application_id", APPLICATION_ID)?;
        }
        for sql in &MIGRATIONS[version..] {
            tx.execute_batch(sql)?;
        }
        tx.pragma_update(None, "user_version", u32::try_from(MIGRATIONS.len())?)?;
        tx.execute(
            "INSERT OR IGNORE INTO queue(singleton,controller) VALUES(1,?)",
            [controller],
        )?;
        let owner: String = tx.query_one("SELECT controller FROM queue", [], |r| r.get(0))?;
        ensure!(owner == controller, "controller mismatch");
        tx.commit()?;
        Ok(Self(Mutex::new(db).into(), false))
    }

    pub fn tx<T>(&self, f: impl FnOnce(Db<'_>) -> Result<T>) -> ApiResult<T> {
        self.transaction(TransactionBehavior::Immediate, f)
    }

    pub fn read<T>(&self, f: impl FnOnce(Db<'_>) -> Result<T>) -> ApiResult<T> {
        self.transaction(TransactionBehavior::Deferred, f)
    }

    fn transaction<T>(
        &self,
        mode: TransactionBehavior,
        f: impl FnOnce(Db<'_>) -> Result<T>,
    ) -> ApiResult<T> {
        let start = std::time::Instant::now();
        let mut conn = loop {
            match self.0.try_lock() {
                Ok(c) => break c,
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    return Err(ApiError::internal("queue unavailable"));
                }
                Err(_) if start.elapsed() >= std::time::Duration::from_secs(1) => {
                    return Err(ApiError::unavailable("queue busy"));
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(2)),
            }
        };
        let tx = conn.transaction_with_behavior(mode).map_err(queue_error)?;
        let result = f(Db(&tx, self.1)).map_err(queue_error)?;
        tx.commit().map_err(queue_error)?;
        Ok(result)
    }
}

/// Pair the worker's end-of-exchange reading with the local receipt,
/// before any other worker, enrollment check or write transaction can delay it.
#[derive(Clone, Copy)]
pub(crate) struct Receipt {
    pub worker_now: Option<DateTime<Utc>>,
    pub received: DateTime<Utc>,
}

impl Receipt {
    fn normalize(self, raw: DateTime<Utc>, floor: DateTime<Utc>) -> Result<DateTime<Utc>> {
        let received = self.received.timestamp_millis();
        let offset = self
            .worker_now
            .map_or(0, |worker| received - worker.timestamp_millis());
        // If the queue clock rolled back past dispatch or the known
        // start, the lower bound wins, even if it is later than receipt.
        time(
            (raw.timestamp_millis() + offset)
                .min(received)
                .max(floor.timestamp_millis()),
        )
    }
}

pub(crate) struct Observation {
    pub receipt: Receipt,
    pub started_at: Option<DateTime<Utc>>,
    pub exit: Option<ExitStatus>,
}

#[derive(Default)]
pub(crate) struct InventoryBoundary {
    pub sequence: i64,
    pub attempts: BTreeSet<AttemptId>,
    pub pending_fences: BTreeSet<AttemptId>,
    pub limit: u64,
}

impl Db<'_> {
    // Capture the attempt identities and page allowance together. Removal
    // during Inspect must not shrink the limit for a frozen inventory.
    pub fn inventory_boundary(&self, worker: &str) -> Result<InventoryBoundary> {
        let sequence = self
            .0
            .query_one("SELECT coalesce(max(seq),0) FROM events", [], |r| r.get(0))?;
        let mut stmt = self.0.prepare(
            "SELECT job,number,length(CAST(reservation AS BLOB)),fence_pending FROM attempts WHERE worker_id=?",
        )?;
        let mut rows = stmt.query([worker])?;
        let mut attempts = BTreeSet::new();
        let mut pending_fences = BTreeSet::new();
        // Two frames for capabilities and evidence, plus the reservation
        // and 1 KiB for each attempt's identity, timestamps and status.
        let mut limit = 2 * MAX_FRAME_BYTES as u64;
        while let Some(row) = rows.next()? {
            let id = AttemptId {
                job: JobId(row.get::<_, i64>(0)?.try_into()?),
                number: row.get(1)?,
            };
            attempts.insert(id);
            if row.get(3)? {
                pending_fences.insert(id);
            }
            limit += 1024 + u64::try_from(row.get::<_, i64>(2)?)?;
        }
        Ok(InventoryBoundary {
            sequence,
            attempts,
            pending_fences,
            limit,
        })
    }

    pub fn stopped_since(&self, sequence: i64) -> Result<BTreeSet<AttemptId>> {
        let mut stmt = self.0.prepare(
            // A forced loss alone is not a stop. Its later fence
            // acknowledgement clears the flag and appends another event.
            "SELECT e.job,e.attempt FROM events e JOIN attempts a
             ON (a.job,a.number)=(e.job,e.attempt)
             WHERE e.seq>? AND e.state IN (?,?,?) AND a.fence_pending=0 AND e.reason<>? AND a.state<>?",
        )?;
        let mut rows = stmt.query(params![
            sequence,
            json(&JobState::Cancelled)?,
            json(&JobState::ManuallyLost)?,
            json(&JobState::ForcedLost)?,
            TIMING,
            json(&AttemptState::NotSent)?
        ])?;
        let mut stopped = BTreeSet::new();
        while let Some(row) = rows.next()? {
            stopped.insert(AttemptId {
                job: JobId(row.get::<_, i64>(0)?.try_into()?),
                number: row.get(1)?,
            });
        }
        Ok(stopped)
    }

    pub fn preflight(
        &self,
        request: &SubmitJob,
        resolved: &ResolvedJob,
        limit: u32,
    ) -> Result<Option<Job>> {
        let user = if self.1 {
            OWNER
        } else {
            &request.context.submitter
        };
        let key = &request.idempotency_key;
        if self.1
            && self
                .0
                .query_row("SELECT count(*) FROM jobs WHERE idem=?", [key], |r| {
                    r.get::<_, i64>(0)
                })?
                > 1
        {
            return Err(ApiError::invalid("ambiguous legacy idempotency key").into());
        }
        if let Some((id, removed)) = self
            .0
            .query_row(
                "SELECT id,removed FROM jobs WHERE (submitter=? OR ?) AND idem=? ORDER BY id LIMIT 1",
                params![user,self.1,key],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?)),
            )
            .optional()?
        {
            if removed {
                return Err(ApiError::invalid("idempotency_key belongs to a removed job").into());
            }
            let job = self.get(JobId(id.try_into()?))?.job;
            if job.resolved.digest != resolved.digest {
                return Err(ApiError::invalid("idempotency_key: different resolved job").into());
            }
            return Ok(Some(job));
        }
        let queued: i64 = self.0.query_one(
            "SELECT count(*) FROM jobs WHERE (submitter=? OR ?) AND state IN (?,?)",
            params![
                user,
                self.1,
                json(&JobState::Queued)?,
                json(&JobState::Dispatching)?
            ],
            |r| r.get(0),
        )?;
        if queued >= i64::from(limit) {
            return Err(ApiError::invalid("submitter queue limit reached").into());
        }
        Ok(None)
    }

    pub fn submit(
        &self,
        request: &SubmitJob,
        resolved: ResolvedJob,
        now: DateTime<Utc>,
        limit: u32,
    ) -> Result<Job> {
        if let Some(job) = self.preflight(request, &resolved, limit)? {
            return Ok(job);
        }
        let user = if self.1 {
            OWNER
        } else {
            &request.context.submitter
        };
        let key = &request.idempotency_key;
        let id = JobId(self.0.query_one(
            "INSERT INTO jobs(submitter,idem,resolved,context,submitted,state,pending,bypasses)
            VALUES(?,?,?,?,?,?,?,0) RETURNING id",
            params![
                user,
                key,
                json(&resolved)?,
                json(&request.context)?,
                now.timestamp_millis(),
                json(&JobState::Queued)?,
                json(&PendingReason::AwaitingTick)?
            ],
            |r| r.get::<_,i64>(0),
        )?.try_into()?);
        let record = self.get(id)?;
        self.event(&record, now, record.job.pending)?;
        Ok(record.job)
    }

    pub fn records(&self) -> Result<Vec<Record>> {
        let mut stmt = self.0.prepare(
            "SELECT id,resolved,context,submitted,state,pending,bypasses FROM jobs WHERE removed=0 ORDER BY id",
        )?;
        let mut rows = stmt.query([])?;
        let mut records = Vec::new();
        while let Some(row) = rows.next()? {
            records.push(self.record(row)?);
        }
        Ok(records)
    }

    pub fn reserve_delivery(&self, id: AttemptId) -> Result<()> {
        self.0.execute(
            "INSERT INTO unsent(job,number) VALUES(?,?)",
            params![i64::try_from(id.job.0)?, id.number],
        )?;
        Ok(())
    }

    pub fn take_delivery(&self, id: AttemptId) -> Result<bool> {
        Ok(self.0.execute(
            "DELETE FROM unsent WHERE job=? AND number=?",
            params![i64::try_from(id.job.0)?, id.number],
        )? == 1)
    }

    // Both an unclaimed delivery marker and a proven pre-write failure
    // exclude execution. Cancellation can race the transport after claim.
    pub fn finish_unsent(
        &self,
        id: AttemptId,
        at: DateTime<Utc>,
        reason: PendingReason,
    ) -> Result<()> {
        let Some(mut record) = self.batch_record(id.job)? else {
            return Ok(());
        };
        if record.active().is_none_or(|a| a.id != id) {
            return Ok(());
        }
        match record.job.state {
            JobState::Dispatching => record.not_sent(reason)?,
            JobState::CancelRequested => record.finish_cancel(AttemptState::NotSent)?,
            _ => return Ok(()),
        }
        self.save(&record, at, record.job.pending)
    }

    pub fn unsent(&self) -> Result<Vec<AttemptId>> {
        let mut stmt = self.0.prepare("SELECT job,number FROM unsent")?;
        let mut rows = stmt.query([])?;
        let mut entries = Vec::new();
        while let Some(r) = rows.next()? {
            entries.push(AttemptId {
                job: JobId(r.get::<_, i64>(0)?.try_into()?),
                number: r.get(1)?,
            });
        }
        Ok(entries)
    }

    pub fn get(&self, id: JobId) -> Result<Record> {
        self.batch_record(id)?
            .ok_or_else(|| ApiError::not_found("unknown job").into())
    }

    pub fn batch_record(&self, id: JobId) -> Result<Option<Record>> {
        let Ok(key) = i64::try_from(id.0) else {
            return Ok(None);
        };
        let mut stmt = self.0.prepare(
            "SELECT id,resolved,context,submitted,state,pending,bypasses FROM jobs WHERE id=? AND removed=0",
        )?;
        let mut rows = stmt.query([key])?;
        rows.next()?.map(|row| self.record(row)).transpose()
    }

    fn job(&self, row: &Row<'_>) -> Result<Job> {
        let mut job = Job {
            summary: None,
            id: JobId(row.get::<_, i64>(0)?.try_into()?),
            resolved: field(row, 1)?,
            context: field(row, 2)?,
            submitted_at: time(row.get(3)?)?,
            state: field(row, 4)?,
            pending: field(row, 5)?,
            bypasses: row.get(6)?,
        };
        if self.1 {
            job.context.submitter = OWNER.into();
        }
        Ok(job)
    }

    // One queue snapshot and one statement, even with a long history.
    // Select the ids first, before reading any potentially large specs.
    pub fn list(&self, query: &JobListQuery) -> Result<Vec<Job>> {
        let mut stmt=self.0.prepare_cached(r#"
            WITH candidates AS (
              SELECT j.id, j.submitted,
                CASE WHEN j.state IN ('"cancelled"','"succeeded"','"failed"','"manually_lost"','"forced_lost"')
                THEN (SELECT at FROM events WHERE job=j.id AND state=j.state ORDER BY seq LIMIT 1)
                END AS ended
              FROM jobs j WHERE removed=0 AND
                (?1='[]' OR j.state IN (SELECT json_quote(value) FROM json_each(?1)))
            ), selected AS (
              SELECT * FROM candidates WHERE ended IS NULL
              UNION ALL SELECT * FROM (
                SELECT * FROM candidates WHERE ended IS NOT NULL ORDER BY ended DESC,id DESC LIMIT ?2
              )
            )
            SELECT j.id,j.resolved,j.context,j.submitted,j.state,j.pending,j.bypasses,
              j.remove_requested,j.resolve_number,s.ended,
              a.node,a.reservation,a.state,a.dispatched,a.started,a.code,a.oom,a.finished,a.number,
              a.refusal,a.fence_pending,a.worker_id,a.oom_evidence
            FROM selected s JOIN jobs j ON s.id=j.id
              LEFT JOIN attempts a ON a.job=j.id AND a.number=(SELECT max(number) FROM attempts WHERE job=j.id)
            ORDER BY CASE WHEN ?3 THEN s.submitted END DESC, CASE WHEN ?3 THEN j.id END DESC,j.id"#)?;
        let mut rows = stmt.query(params![
            json(&query.states)?,
            query.finished_limit.map(i64::from).unwrap_or(-1),
            query.newest_first
        ])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let mut job = self.job(row)?;
            let last_attempt = if row.get::<_, Option<u32>>(18)?.is_some() {
                Some(Self::attempt(&job, row, 10)?)
            } else {
                None
            };
            job.summary = Some(Box::new(JobSummary {
                last_attempt,
                finished_at: row.get::<_, Option<i64>>(9)?.map(time).transpose()?,
                cancel_requested: job.state == JobState::CancelRequested,
                removal_requested: row.get(7)?,
                resolution_requested: row.get::<_, Option<u32>>(8)?.map(|number| AttemptId {
                    job: job.id,
                    number,
                }),
            }));
            out.push(job);
        }
        Ok(out)
    }

    fn record(&self, row: &Row<'_>) -> Result<Record> {
        let job = self.job(row)?;
        let mut stmt = self.0.prepare("SELECT node,reservation,state,dispatched,started,code,oom,finished,number,refusal,fence_pending,worker_id,oom_evidence FROM attempts WHERE job=? ORDER BY number")?;
        let mut rows = stmt.query([i64::try_from(job.id.0)?])?;
        let mut attempts = Vec::new();
        while let Some(r) = rows.next()? {
            attempts.push(Self::attempt(&job, r, 0)?);
        }
        Ok(Record { job, attempts })
    }

    fn attempt(job: &Job, r: &Row<'_>, i: usize) -> Result<Attempt> {
        let exit = match r.get::<_, Option<i64>>(i + 7)? {
            None => None,
            Some(ms) => Some(ExitStatus {
                code: r.get(i + 5)?,
                oom: r.get(i + 6)?,
                oom_evidence: field(r, i + 12)?,
                finished_at: time(ms)?,
            }),
        };
        Ok(Attempt {
            id: AttemptId {
                job: job.id,
                number: r.get(i + 8)?,
            },
            digest: job.resolved.digest.clone(),
            node: r.get(i)?,
            reservation: field(r, i + 1)?,
            state: field(r, i + 2)?,
            refusal: field(r, i + 9)?,
            fence_pending: r.get(i + 10)?,
            worker_id: r.get(i + 11)?,
            dispatched_at: time(r.get(i + 3)?)?,
            started_at: r.get::<_, Option<i64>>(i + 4)?.map(time).transpose()?,
            exit,
        })
    }

    pub fn detail(&self, id: JobId) -> Result<JobDetail> {
        let record = self.get(id)?;
        let mut stmt = self.0.prepare(
            "SELECT at,state,attempt,reason,loss_evidence FROM events WHERE job=? AND reason<>? ORDER BY seq",
        )?;
        let mut rows = stmt.query(params![i64::try_from(id.0)?, TIMING])?;
        let mut events = Vec::new();
        while let Some(r) = rows.next()? {
            events.push(JobEvent {
                loss_evidence: r
                    .get::<_, Option<String>>(4)?
                    .map(|v| serde_json::from_str(&v))
                    .transpose()?,
                at: time(r.get(0)?)?,
                state: field(r, 1)?,
                attempt: r
                    .get::<_, Option<u32>>(2)?
                    .map(|number| AttemptId { job: id, number }),
                reason: field(r, 3)?,
            });
        }
        Ok(JobDetail {
            job: record.job,
            attempts: record.attempts,
            events,
            collection: self.collection(id)?,
            removal_requested: self.removing(id)?,
            resolution_requested: self.resolving(id)?,
        })
    }

    pub fn resolving(&self, job: JobId) -> Result<Option<AttemptId>> {
        let number: Option<u32> = self.0.query_one(
            "SELECT resolve_number FROM jobs WHERE id=?",
            [i64::try_from(job.0)?],
            |r| r.get(0),
        )?;
        Ok(number.map(|number| AttemptId { job, number }))
    }
    pub fn request_resolution(&self, id: AttemptId) -> Result<()> {
        self.0.execute(
            "UPDATE jobs SET resolve_number=? WHERE id=?",
            params![id.number, i64::try_from(id.job.0)?],
        )?;
        Ok(())
    }
    pub fn removing(&self, id: JobId) -> Result<bool> {
        Ok(self.0.query_one(
            "SELECT remove_requested FROM jobs WHERE id=?",
            [i64::try_from(id.0)?],
            |r| r.get(0),
        )?)
    }
    pub fn request_removal(&self, id: JobId) -> Result<()> {
        let record = self.get(id)?;
        if !terminal(record.job.state) || record.attempts.iter().any(|a| a.fence_pending) {
            return Err(ApiError::invalid("job has not finished or has a pending fence").into());
        }
        if self.collection(id)? == Collection::Collected
            || record
                .attempts
                .last()
                .is_none_or(|a| a.refusal.is_some() || a.state == AttemptState::NotSent)
        {
            self.set_collection(id, Collection::Collected)?;
            return self.remove(id);
        }
        self.0.execute(
            "UPDATE jobs SET remove_requested=1 WHERE id=?",
            [i64::try_from(id.0)?],
        )?;
        Ok(())
    }

    pub fn collection(&self, id: JobId) -> Result<Collection> {
        let text: String = self.0.query_one(
            "SELECT collection FROM jobs WHERE id=?",
            [i64::try_from(id.0)?],
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&text)?)
    }

    pub fn set_collection(&self, id: JobId, state: Collection) -> Result<()> {
        self.0.execute(
            "UPDATE jobs SET collection=? WHERE id=? AND removed=0 AND collection<>?",
            params![
                json(&state)?,
                i64::try_from(id.0)?,
                json(&Collection::Collected)?
            ],
        )?;
        Ok(())
    }

    pub fn expired(&self, cutoff: i64) -> Result<Vec<JobId>> {
        let mut stmt = self.0.prepare(
            "SELECT id FROM jobs WHERE removed=0 AND collection<>?
             AND state IN (?,?,?,?,?) AND
             NOT EXISTS (SELECT 1 FROM attempts WHERE job=jobs.id AND fence_pending=1)
             AND (remove_requested=1 OR collection<>? OR (SELECT at FROM events WHERE job=jobs.id AND reason<>? ORDER BY seq DESC LIMIT 1)<=?)",
        )?;
        let rows = stmt.query_map(
            params![
                json(&Collection::Collected)?,
                json(&JobState::Succeeded)?,
                json(&JobState::Failed)?,
                json(&JobState::Cancelled)?,
                json(&JobState::ManuallyLost)?,
                json(&JobState::ForcedLost)?,
                json(&Collection::Retained)?,
                TIMING,
                cutoff
            ],
            |r| r.get::<_, i64>(0),
        )?;
        rows.map(|row| Ok(JobId(row?.try_into()?))).collect()
    }

    pub fn remove(&self, id: JobId) -> Result<()> {
        let record = self.get(id)?;
        ensure!(
            terminal(record.job.state)
                && self.collection(id)? == Collection::Collected
                && !record.attempts.iter().any(|a| a.fence_pending),
            "job still outstanding"
        );
        let key = i64::try_from(id.0)?;
        // Retain the event sequence for inspections already in flight.
        self.0.execute("DELETE FROM attempts WHERE job=?", [key])?;
        self.0.execute(
            "UPDATE jobs SET removed=1,resolved='',context='' WHERE id=?",
            [key],
        )?;
        Ok(())
    }

    // Keep changed raw readings, without an event per identical inventory.
    // A changed clock sample alone cannot revise an endpoint.
    pub fn record_timing(&self, record: &mut Record, observation: Observation) -> Result<()> {
        self.write_observation(record, None, observation)
    }

    // Count only readings that supplied neither first endpoint. Use durable
    // rows in receipt order, including evidence attached to state changes.
    fn keep_reading(&self, id: AttemptId, start: Option<i64>, end: Option<i64>) -> Result<bool> {
        if start.is_none() && end.is_none() {
            return Ok(false);
        }
        let mut stmt = self.0.prepare(
            "SELECT w.worker_started,w.worker_finished FROM job_accounting h
             JOIN worker_times w USING(seq) WHERE h.job=? AND h.number=?
             ORDER BY h.seq",
        )?;
        let mut rows = stmt.query(params![i64::try_from(id.job.0)?, id.number])?;
        let (mut started, mut finished, mut extra) = (false, false, 0);
        let mut last = None;
        while let Some(row) = rows.next()? {
            let s: Option<i64> = row.get(0)?;
            let e: Option<i64> = row.get(1)?;
            if (started || s.is_none()) && (finished || e.is_none()) {
                extra += 1;
            }
            started |= s.is_some();
            finished |= e.is_some();
            last = Some((s, e));
        }
        Ok((start.is_some() && !started)
            || (end.is_some() && !finished)
            || (extra < 4 && last != Some((start, end))))
    }

    /// The public attempt and accounting event use queue time. Preserve the
    /// original readings alongside this exact event, even after job removal.
    pub fn save_observation(
        &self,
        record: &mut Record,
        now: DateTime<Utc>,
        observation: Observation,
    ) -> Result<()> {
        self.write_observation(record, Some(now), observation)
    }

    fn write_observation(
        &self,
        record: &mut Record,
        transition: Option<DateTime<Utc>>,
        observation: Observation,
    ) -> Result<()> {
        let Observation {
            receipt,
            started_at,
            exit,
        } = observation;
        let a = record
            .attempts
            .last_mut()
            .ok_or_else(|| anyhow::anyhow!("missing attempt"))?;
        let finished = exit.as_ref().map(|e| e.finished_at.timestamp_millis());
        // The stored endpoint is normalized. Compare the original worker
        // reading and exit code before enriching its cause, even when timing
        // is redundant or the allowance for additional readings is spent.
        if let (Some(old), Some(new)) = (&mut a.exit, &exit)
            && old.oom_evidence == OomEvidence::Unknown
            && new.oom && new.oom_evidence != OomEvidence::Unknown
            && new.code == old.code
            && self.0.execute(
                "UPDATE attempts SET oom=1,oom_evidence=?1 WHERE job=?2 AND number=?3
                 AND ?4=(SELECT w.worker_finished FROM job_accounting h JOIN worker_times w USING(seq)
                         WHERE h.job=?2 AND h.number=?3 AND w.worker_finished IS NOT NULL
                         ORDER BY h.seq LIMIT 1)",
                params![json(&new.oom_evidence)?, i64::try_from(a.id.job.0)?, a.id.number, finished],
            )? == 1
        {
            old.oom = true;
            old.oom_evidence = new.oom_evidence;
        }
        if !self.keep_reading(a.id, started_at.map(|t| t.timestamp_millis()), finished)? {
            // Dropping redundant evidence must never drop a state transition.
            return match transition {
                Some(now) => self.save(record, now, None),
                None => Ok(()),
            };
        }
        if a.started_at.is_none()
            && let Some(raw) = started_at
        {
            let start = receipt.normalize(raw, a.dispatched_at)?;
            // An older fence may already have confirmed just the exit.
            a.started_at = Some(a.exit.as_ref().map_or(start, |e| start.min(e.finished_at)));
        }
        if a.exit.is_none()
            && let Some(mut exit) = exit
        {
            exit.finished_at =
                receipt.normalize(exit.finished_at, a.started_at.unwrap_or(a.dispatched_at))?;
            a.exit = Some(exit);
        }
        if let Some(now) = transition {
            self.save(record, now, None)?;
        } else {
            let job = i64::try_from(a.id.job.0)?;
            let status = a.exit.as_ref();
            self.0.execute(
                "UPDATE attempts SET started=?,finished=?,code=?,oom=?,oom_evidence=?
                 WHERE job=? AND number=?",
                params![
                    a.started_at.map(|t| t.timestamp_millis()),
                    status.map(|e| e.finished_at.timestamp_millis()),
                    status.map(|e| e.code),
                    status.map(|e| e.oom),
                    json(&status.map(|e| e.oom_evidence).unwrap_or_default())?,
                    job,
                    a.id.number
                ],
            )?;
            self.0.execute(
                "INSERT INTO events(job,at,state,attempt,reason) VALUES(?,?,?,?,?)",
                params![
                    job,
                    receipt.received.timestamp_millis(),
                    json(&record.job.state)?,
                    a.id.number,
                    TIMING
                ],
            )?;
        }
        self.0.execute(
            "INSERT INTO worker_times(seq,worker_started,worker_finished,worker_now,received)
             VALUES(last_insert_rowid(),?,?,?,?)",
            params![
                started_at.map(|t| t.timestamp_millis()),
                finished,
                receipt.worker_now.map(|t| t.timestamp_millis()),
                receipt.received.timestamp_millis()
            ],
        )?;
        Ok(())
    }

    pub fn save(
        &self,
        record: &Record,
        now: DateTime<Utc>,
        reason: Option<PendingReason>,
    ) -> Result<()> {
        let job = &record.job;
        self.0.execute(
            "UPDATE jobs SET state=?,pending=?,bypasses=? WHERE id=?",
            params![
                json(&job.state)?,
                json(&job.pending)?,
                job.bypasses,
                i64::try_from(job.id.0)?
            ],
        )?;
        if let Some(a) = record.attempts.last() {
            self.0.execute("INSERT INTO attempts(job,node,reservation,state,dispatched,started,code,oom,finished,number,refusal,fence_pending,worker_id,oom_evidence)
                VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(job,number) DO UPDATE SET state=excluded.state,started=excluded.started,refusal=excluded.refusal, fence_pending=excluded.fence_pending,
                    code=excluded.code,oom=excluded.oom,finished=excluded.finished,oom_evidence=excluded.oom_evidence",
                params![i64::try_from(job.id.0)?, a.node, json(&a.reservation)?, json(&a.state)?, a.dispatched_at.timestamp_millis(),
                    a.started_at.map(|t| t.timestamp_millis()), a.exit.as_ref().map(|e| e.code),
                    a.exit.as_ref().map(|e| e.oom), a.exit.as_ref().map(|e| e.finished_at.timestamp_millis()), a.id.number, json(&a.refusal)?, a.fence_pending, a.worker_id,json(&a.exit.as_ref().map(|e|e.oom_evidence).unwrap_or_default())?])?;
        }
        if terminal(job.state) {
            self.0.execute(
                "UPDATE jobs SET resolve_number=NULL WHERE id=?",
                [i64::try_from(job.id.0)?],
            )?;
        }
        self.event(record, now, reason)
    }

    // Called immediately after save, on the same transaction and connection.
    pub fn record_evidence(&self, job: JobId, evidence: &LossEvidence) -> Result<()> {
        ensure!(
            self.0.execute(
                "UPDATE events SET loss_evidence=? WHERE job=? AND seq=last_insert_rowid()",
                params![json(evidence)?, i64::try_from(job.0)?]
            )? == 1
        );
        Ok(())
    }

    fn event(
        &self,
        record: &Record,
        now: DateTime<Utc>,
        reason: Option<PendingReason>,
    ) -> Result<()> {
        self.0.execute(
            "INSERT INTO events(job,at,state,attempt,reason) VALUES(?,?,?,?,?)",
            params![
                i64::try_from(record.job.id.0)?,
                now.timestamp_millis(),
                json(&record.job.state)?,
                record.attempts.last().map(|a| a.id.number),
                json(&reason)?
            ],
        )?;
        Ok(())
    }

    pub fn nodes(&self) -> Result<Vec<JobNode>> {
        let mut stmt = self.0.prepare(
            "SELECT name,draining,contact,blocked,ssh,command,worker_id,generation,capacity,inventory FROM nodes ORDER BY name",
        )?;
        let mut rows = stmt.query([])?;
        let mut nodes = Vec::new();
        while let Some(r) = rows.next()? {
            nodes.push(JobNode {
                capacity: r
                    .get::<_, Option<String>>(8)?
                    .map(|v| serde_json::from_str(&v))
                    .transpose()?,
                reserved: None,
                fence_pending: false,
                probe: r
                    .get::<_, Option<String>>(9)?
                    .map(|v| serde_json::from_str(&v))
                    .transpose()?,
                generation: r.get(7)?,
                name: r.get(0)?,
                ssh: r.get(4)?,
                command: r.get(5)?,
                worker_id: r.get(6)?,
                draining: r.get(1)?,
                last_contact: r.get::<_, Option<i64>>(2)?.map(time).transpose()?,
                blocked: field(r, 3)?,
            });
        }
        Ok(nodes)
    }

    pub fn current(&self, node: &JobNode) -> Result<bool> {
        Ok(self.0.query_one("SELECT EXISTS(SELECT 1 FROM nodes WHERE name=? AND generation=? AND worker_id=? AND ssh=?)",
            params![node.name,node.generation,node.worker_id,node.ssh],|r|r.get(0))?)
    }
    pub fn next_enrollment(&self) -> Result<i64> {
        Ok(self.0.query_one(
            "UPDATE queue SET enrollment=enrollment+1 RETURNING enrollment",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn put_node(&self, node: &JobNode) -> Result<()> {
        self.0.execute(
            "INSERT INTO nodes(name,draining,contact,blocked,ssh,command,worker_id,generation,capacity,inventory)
             VALUES(?,?,?,?,?,?,?,?,?,?) ON CONFLICT(name) DO UPDATE SET
             draining=excluded.draining,contact=excluded.contact,blocked=excluded.blocked,capacity=excluded.capacity,inventory=excluded.inventory",
            params![
                node.name,
                node.draining,
                node.last_contact.map(|t| t.timestamp_millis()),
                json(&node.blocked)?,
                node.ssh,
                node.command,
                node.worker_id,
                node.generation,
                node.capacity.as_ref().map(json).transpose()?,
                node.probe.as_ref().filter(|p|p.observed_at.is_some()).map(json).transpose()?
            ],
        )?;
        Ok(())
    }

    pub fn remove_node(&self, name: &str) -> Result<()> {
        let node = self
            .nodes()?
            .into_iter()
            .find(|n| n.name == name)
            .ok_or_else(|| ApiError::not_found("unknown node"))?;
        if self.records()?.iter().any(|r| {
            r.attempts.last().is_some_and(|a| {
                a.worker_id == node.worker_id
                    && ((a.fence_pending && (!self.1 || node.ssh == "local"))
                        || r.active().is_some())
            })
        }) {
            return Err(
                ApiError::invalid("node has outstanding reservations or a pending fence").into(),
            );
        }
        self.0.execute("DELETE FROM nodes WHERE name=?", [name])?;
        Ok(())
    }

    pub fn cursors(&self) -> Result<Cursors> {
        let text: String = self
            .0
            .query_one("SELECT cursors FROM queue", [], |r| r.get(0))?;
        Ok(serde_json::from_str(&text)?)
    }

    pub fn set_cursors(&self, cursors: &Cursors) -> Result<()> {
        self.0
            .execute("UPDATE queue SET cursors=?", [json(cursors)?])?;
        Ok(())
    }

    pub fn next_generation(&self) -> Result<u32> {
        Ok(self.0.query_one(
            "UPDATE queue SET generation=generation+1 RETURNING generation",
            [],
            |r| r.get(0),
        )?)
    }
}

/// In number order. Only the last attempt may hold a reservation.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Record {
    pub job: Job,
    pub attempts: Vec<Attempt>,
}

impl Record {
    pub fn active(&self) -> Option<&Attempt> {
        self.attempts
            .last()
            .filter(|_| self.job.state != JobState::Queued && !terminal(self.job.state))
    }

    pub fn not_sent(&mut self, reason: PendingReason) -> ApiResult<()> {
        self.change(JobState::Queued, AttemptState::NotSent)?;
        self.job.pending = Some(reason);
        Ok(())
    }

    pub fn finish_cancel(&mut self, outcome: AttemptState) -> ApiResult<()> {
        // A lost Stop can leave the attempt uncertain while the job
        // still owns cancellation. Restore that intent before closing it.
        if let Some(a) = self.attempts.last_mut()
            && a.state == AttemptState::Uncertain
        {
            a.state = attempt_transition(a.state, AttemptState::CancelRequested)?;
        }
        self.change(JobState::Cancelled, outcome)
    }

    pub fn change(&mut self, job: JobState, attempt: AttemptState) -> ApiResult<()> {
        let a = self
            .attempts
            .last_mut()
            .ok_or_else(|| ApiError::internal("missing attempt"))?;
        self.job.state = job_transition(self.job.state, job)?;
        a.state = attempt_transition(a.state, attempt)?;
        Ok(())
    }
}

#[test]
fn busy_connection_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), "test").unwrap();
    let _held = store.0.lock().unwrap();
    let err = store.read(|db| db.nodes()).unwrap_err();
    assert_eq!(err.kind, tracti_model::ApiErrorKind::Unavailable);
}

#[test]
fn draft_databases_are_refused_before_making_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jobs.db");
    for version in 1..=11 {
        let db = Connection::open(&path).unwrap();
        db.pragma_update(None, "user_version", version).unwrap();
        drop(db);
        let before = std::fs::read(&path).unwrap();
        let err = Store::open(dir.path(), "test").err().unwrap();
        assert!(err.to_string().contains("unsupported draft"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[test]
fn v1_nodes_keep_capacity_without_inventing_inventory() {
    let dir = tempfile::tempdir().unwrap();
    let db = Connection::open(dir.path().join("jobs.db")).unwrap();
    db.execute_batch(MIGRATIONS[0]).unwrap();
    db.pragma_update(None, "application_id", APPLICATION_ID)
        .unwrap();
    db.pragma_update(None, "user_version", 1).unwrap();
    db.execute("INSERT INTO nodes(name,worker_id,ssh,draining,contact,blocked,generation,capacity) VALUES('one','abc','local',0,1000,'null',1,?)", [r#"{"cpus":4,"memory":4096,"gpus":[]}"#]).unwrap();
    drop(db);
    let store = Store::open(dir.path(), "test").unwrap();
    let node = store.read(|db| db.nodes()).unwrap().pop().unwrap();
    assert_eq!(node.capacity.unwrap().cpus, 4);
    assert_eq!(node.last_contact.unwrap().timestamp_millis(), 1000);
    assert!(node.probe.is_none());
}
