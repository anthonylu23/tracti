//! Fold one job at a time. A later observation replaces the previous
//! observation of that attempt, including when a lost reply is reconciled.
use super::*;

struct Window {
    start: i64,
    end: i64,
    live: bool,
}

impl Window {
    fn duration(&self, start: i64, end: i64) -> u64 {
        end.min(self.end)
            .saturating_sub(start.max(self.start))
            .max(0) as u64
    }

    // Include instantaneous outcomes (e.g. refusal), even on a stopped
    // clock. A query up to now also sees events in the current millisecond.
    fn touches(&self, start: i64, end: i64) -> bool {
        self.duration(start, end) > 0
            || (start >= self.start && (start < self.end || (self.live && start == self.end)))
    }
}

struct Execution {
    node: String,
    dispatched: i64,
    started: Option<i64>,
    finished: Option<i64>,
    count_until: Option<i64>,
    state: AttemptState,
    cpus: u32,
    bytes: u64,
    gpus: u32,
    wait: u64,
}

impl Execution {
    fn runtime(&self, w: &Window) -> u64 {
        // Evidence may arrive before the owner of a cancellation or
        // resolution can change state. Never extend a confirmed interval.
        match (self.started, self.finished) {
            (Some(start), Some(end)) => w.duration(start, end),
            (Some(start), None)
                if matches!(
                    self.state,
                    AttemptState::Running | AttemptState::CancelRequested
                ) =>
            {
                w.duration(start, w.end)
            }
            _ => 0,
        }
    }
}

struct History {
    project: String,
    submitted: i64,
    state: JobState,
    closed: Option<i64>,
    queued: Option<i64>,
    wait: u64,
    attempts: BTreeMap<u32, Execution>,
}

fn add_wait(value: &mut u64, ms: u64) -> Result<()> {
    *value = value
        .checked_add(ms)
        .ok_or_else(|| anyhow::anyhow!("queue time overflow"))?;
    Ok(())
}

impl History {
    fn new(r: &Row<'_>) -> Result<Self> {
        let submitted = r.get("submitted")?;
        Ok(Self {
            project: r.get("project")?,
            submitted,
            state: JobState::Queued,
            closed: None,
            queued: Some(submitted),
            wait: 0,
            attempts: BTreeMap::new(),
        })
    }

    fn record(&mut self, r: &Row<'_>, w: &Window) -> Result<()> {
        // Only transitions establish the window for outcome counts.
        if r.get::<_, bool>("timing")? {
            let number = r.get::<_, u32>("number")?;
            let attempt = self
                .attempts
                .get_mut(&number)
                .ok_or_else(|| anyhow::anyhow!("timing before dispatch"))?;
            attempt.started = r.get("started")?;
            attempt.finished = r.get("finished")?;
            return Ok(());
        }
        let at = r.get("at")?;
        self.state = field(r, r.as_ref().column_index("state")?)?;
        if self.state.finished() {
            self.closed.get_or_insert(at);
        }
        // Only re-entry into Queued starts a new wait. Changes of pending
        // reason and repeated fence observations do not reset the clock.
        let mut wait = 0;
        if self.state == JobState::Queued {
            self.queued.get_or_insert(at);
        } else if let Some(start) = self.queued.take() {
            wait = w.duration(start, at);
            add_wait(&mut self.wait, wait)?;
        }
        let Some(number) = r.get::<_, Option<u32>>("number")? else {
            return Ok(());
        };
        let old = self.attempts.get(&number);
        let finished = r.get("finished")?;
        let closed = old
            .and_then(|a| a.count_until)
            .or_else(|| (self.state.finished() || self.state == JobState::Queued).then_some(at));
        self.attempts.insert(
            number,
            Execution {
                node: r.get("node")?,
                dispatched: r.get("dispatched")?,
                started: r.get("started")?,
                finished,
                count_until: closed.map(|at| finished.unwrap_or(at)),
                state: field(r, r.as_ref().column_index("attempt_state")?)?,
                cpus: r.get("cpus")?,
                bytes: r.get::<_, String>("memory")?.parse()?,
                gpus: r.get("gpus")?,
                wait: old.map_or(wait, |a| a.wait),
            },
        );
        Ok(())
    }

    fn accumulate(mut self, w: &Window, out: &mut JobStats) -> Result<()> {
        if let Some(start) = self.queued {
            add_wait(&mut self.wait, w.duration(start, w.end))?;
        }
        let mut touched = BTreeSet::new();
        for a in self.attempts.values() {
            let ms = a.runtime(w);
            let attempted = w.touches(a.dispatched, a.count_until.unwrap_or(w.end));
            let count_job = attempted || a.wait > 0;
            if !count_job && ms == 0 {
                continue;
            }
            let project = out.projects.entry(self.project.clone()).or_default();
            let node = out.nodes.entry(a.node.clone()).or_default();
            if count_job && touched.insert(&a.node) {
                *node.jobs.entry(self.state).or_default() += 1;
            }
            add_wait(&mut node.queue_wait_ms, a.wait)?;
            for totals in [project, node] {
                if attempted {
                    *totals.attempts.entry(a.state).or_default() += 1;
                }
                for (value, amount) in [
                    (&mut totals.core_ms, u64::from(a.cpus)),
                    (&mut totals.memory_byte_ms, a.bytes),
                    (&mut totals.gpu_ms, u64::from(a.gpus)),
                ] {
                    *value = value
                        .checked_add(u128::from(ms) * u128::from(amount))
                        .ok_or_else(|| anyhow::anyhow!("compute usage overflow"))?;
                }
            }
        }
        if !touched.is_empty()
            || self.wait > 0
            || w.touches(self.submitted, self.closed.unwrap_or(w.end))
        {
            let project = out.projects.entry(self.project).or_default();
            *project.jobs.entry(self.state).or_default() += 1;
            add_wait(&mut project.queue_wait_ms, self.wait)?;
        }
        Ok(())
    }
}

impl Db<'_> {
    pub fn stats(&self, query: &JobStatsQuery, now: DateTime<Utc>) -> Result<JobStats> {
        let until = query.until.unwrap_or(now).min(now);
        if query.since.is_some_and(|since| since > until) {
            return Err(ApiError::invalid("stats start exceeds the effective end").into());
        }
        let end = until.timestamp_millis();
        let start = query.since.map(|s| s.timestamp_millis());
        let w = Window {
            start: start.unwrap_or(i64::MIN),
            end,
            live: query.until.is_none(),
        };
        let mut out = JobStats {
            since: start.map(time).transpose()?,
            until: time(end)?,
            projects: BTreeMap::new(),
            nodes: BTreeMap::new(),
        };
        let mut stmt = self.0.prepare(
            "SELECT h.*, e.reason=? AS timing FROM job_accounting h
             JOIN events e USING(seq) ORDER BY h.job,h.seq",
        )?;
        let mut rows = stmt.query([TIMING])?;
        let mut row = rows.next()?;
        while let Some(first) = row {
            let id = first.get::<_, i64>("job")?;
            let mut history = History::new(first)?;
            while let Some(r) = row {
                if r.get::<_, i64>("job")? != id {
                    break;
                }
                history.record(r, &w)?;
                row = rows.next()?;
            }
            history.accumulate(&w, &mut out)?;
        }
        for totals in out.nodes.values_mut().chain(out.projects.values_mut()) {
            totals.core_hours = totals.core_ms as f64 / 3_600_000.;
            totals.memory_gib_hours =
                totals.memory_byte_ms as f64 / 3_600_000. / (1u64 << 30) as f64;
            totals.gpu_hours = totals.gpu_ms as f64 / 3_600_000.;
        }
        Ok(out)
    }
}
