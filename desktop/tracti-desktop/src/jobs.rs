//! The Jobs view's state: which orchestrator (and where that choice comes
//! from), whether a credential is saved for it, the jobs worker (a thread
//! of its own, separate from the usage worker, so a slow or failing
//! orchestrator never delays a usage view), the board, the selected job
//! with its log tail, and the cancel confirmation.
//!
//! The credential field is a secure `TextEdit` (masked, no undo, copy or
//! IME, wiped on clear and drop). What is typed there goes to the shared
//! library's save and nowhere else, and the field is cleared on save and
//! when Settings closes; the app never reads a saved credential back.
//!
//! What a second client would share (requests, grouping, wording,
//! escaping) is in `tracti_view::jobs`.

use rune::{TextEdit, Waker};
use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver, Sender};
use tracti_model::jobs::{Job, JobDetail, JobId, JobState};
use tracti_view::jobs::{
    self as jv, Access, Board, Link, LogTail, Payload, Problem, Reply, Request, Slot,
};

/// Lines of log the detail shows.
pub const LOG_LINES: usize = 200;

/// Automatic retries after the first failed read of a finished job's log.
const FINAL_LOG_RETRIES: u8 = 3;

/// Settings › Jobs › Credential: a masked field, secure from the start so
/// nothing typed is ever kept in an undo history.
pub struct CredentialField(pub TextEdit);

impl Default for CredentialField {
    fn default() -> Self {
        CredentialField(TextEdit::new(String::new()).secure())
    }
}

impl CredentialField {
    /// Wipe what was typed.
    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.0.text.trim().is_empty()
    }
}

/// Where the orchestrator in use was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// `--jobs URL`, for this run.
    Flag,
    /// Settings › Jobs, saved in `desktop.toml`.
    Setting,
    /// `[client] orchestrator` in the shared `jobs.toml`.
    Shared,
    None,
}

/// Whether a credential is saved for the orchestrator in use, as the last
/// offline check or board found. The app never reads it back itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Credential {
    #[default]
    Unknown,
    Checking,
    Saved,
    Missing,
    /// It can't be used as saved (escaped text): an unsafe or malformed
    /// file, an invalid address.
    Problem(String),
}

#[derive(Default)]
pub struct Jobs {
    /// `--jobs URL`: overrides the setting for this run.
    pub flag: Option<String>,
    /// Settings › Jobs › Orchestrator as saved in `desktop.toml` (trimmed;
    /// empty: follow `jobs.toml`).
    pub setting: String,
    /// `[client] orchestrator` from `jobs.toml` (interactive runs only).
    pub shared: Option<String>,
    /// The orchestrator in use (`None`: not configured).
    pub url: Option<String>,
    /// Settings › Jobs › Orchestrator, as typed: starts as the effective
    /// choice (the setting, else `jobs.toml`'s).
    pub field: TextEdit,
    /// Settings › Jobs › Credential, as typed (masked).
    pub credential: CredentialField,
    /// Whether a credential is saved for `url`.
    pub credential_state: Credential,
    /// Why the last credential save failed (the library's words, escaped).
    pub credential_error: Option<String>,
    tx: Option<Sender<(u64, Request)>>,
    rx: Option<Receiver<Reply>>,
    /// Restarts the worker when the orchestrator changes.
    wake: Option<Waker>,
    /// Headless: requests answered here, synchronously.
    link: Option<Link>,
    generation: u64,
    pending: BTreeMap<Slot, u64>,
    /// The last board, kept (and marked stale) when a refresh fails.
    pub board: Option<Board>,
    /// Why the last board refresh failed.
    pub problem: Option<Problem>,
    pub selected: Option<JobId>,
    pub detail: Option<JobDetail>,
    pub detail_problem: Option<String>,
    pub log: Option<LogTail>,
    pub log_problem: Option<Problem>,
    final_log_failures: u8,
    /// The job a Cancel waits to be confirmed for.
    pub confirm: Option<JobId>,
    /// A cancellation in flight.
    pub cancelling: Option<JobId>,
    /// Frame time now, and of the last board and log requests.
    now: f64,
    board_at: Option<f64>,
    detail_at: f64,
    log_at: f64,
    /// For the message line: text, and whether it is an error.
    pub messages: Vec<(String, bool)>,
}

impl Jobs {
    /// The orchestrator from the flag, else the setting, else `jobs.toml`.
    pub fn configure(&mut self, flag: Option<String>, setting: &str) {
        self.flag = flag.map(|f| f.trim().to_string()).filter(|f| !f.is_empty());
        self.setting = setting.trim().to_string();
        self.field = TextEdit::new(self.chosen().unwrap_or_default());
        self.url = self.effective();
    }

    /// `jobs.toml`'s `[client] orchestrator`, the default when the app has
    /// no setting of its own.
    pub fn set_shared(&mut self, shared: Option<String>) {
        self.shared = shared
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self.field = TextEdit::new(self.chosen().unwrap_or_default());
        self.url = self.effective();
    }

    /// The saved choice: the app's setting, else the shared one.
    fn chosen(&self) -> Option<String> {
        Some(self.setting.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| self.shared.clone())
    }

    fn effective(&self) -> Option<String> {
        self.flag.clone().or_else(|| self.chosen())
    }

    /// Where the orchestrator in use comes from.
    pub fn source(&self) -> Source {
        if self.flag.is_some() {
            Source::Flag
        } else if !self.setting.is_empty() {
            Source::Setting
        } else if self.shared.is_some() {
            Source::Shared
        } else {
            Source::None
        }
    }

    /// Save the orchestrator typed in Settings: what the app keeps in
    /// `desktop.toml` (empty when it is `jobs.toml`'s, so that stays the
    /// default), and use it unless `--jobs` chose one for this run.
    pub fn choose(&mut self, typed: &str) -> String {
        let typed = typed.trim();
        self.setting = if Some(typed) == self.shared.as_deref() {
            String::new()
        } else {
            typed.to_string()
        };
        self.field = TextEdit::new(self.chosen().unwrap_or_default());
        self.set_url(self.effective());
        self.setting.clone()
    }

    /// Start the worker (interactive runs), on the current orchestrator.
    pub fn start(&mut self, wake: Waker) {
        match crate::backend::default_jobs_url() {
            Ok(url) => self.set_shared(url),
            Err(Problem::Failed(message) | Problem::Unavailable(message)) => {
                self.messages.push((message, true))
            }
            Err(_) => {}
        }
        let access = crate::backend::jobs_access(self.url.clone());
        self.start_with(access, wake);
    }

    /// Start the worker with its own access (tests).
    pub fn start_with(&mut self, access: Access, wake: Waker) {
        let (req_tx, req_rx) = mpsc::channel();
        let (rep_tx, rep_rx) = mpsc::channel();
        let w = wake.clone();
        let spawned = std::thread::Builder::new()
            .name(jv::THREAD_NAME.into())
            .spawn(move || jv::serve(access, req_rx, rep_tx, move || w()));
        match spawned {
            Ok(_) => {
                self.tx = Some(req_tx);
                self.rx = Some(rep_rx);
                self.wake = Some(wake);
                self.link = None;
            }
            Err(e) => self
                .messages
                .push((format!("can't start the jobs worker: {e}"), true)),
        }
    }

    /// Answer requests synchronously (headless scenes and tests).
    pub fn use_link(&mut self, link: Link) {
        self.tx = None;
        self.rx = None;
        self.link = Some(link);
    }

    /// Choose another orchestrator: drop what the old one showed and
    /// restart the worker. The old thread ends after its current call;
    /// its replies go nowhere.
    pub fn set_url(&mut self, url: Option<String>) {
        if url == self.url {
            return;
        }
        self.url = url;
        self.forget();
        if let Some(wake) = self.wake.clone() {
            let access = crate::backend::jobs_access(self.url.clone());
            self.start_with(access, wake);
        }
    }

    /// Ask whether a credential is saved for the orchestrator in use, for
    /// Settings. Offline: the worker reads one local file, and opens its
    /// client afresh only for the next real request.
    pub fn check_credential(&mut self) {
        if self.url.is_none() {
            self.credential_state = Credential::Unknown;
            return;
        }
        self.credential_state = Credential::Checking;
        self.request(Request::Credential);
    }

    /// Settings › Jobs › Credential › Save: hand what was typed to `save`
    /// (the shared library's, through the backend) for the orchestrator in
    /// use, then wipe the field whatever happened. Nothing else sees it.
    pub fn save_credential(&mut self, save: &dyn Fn(&str, &str) -> Result<(), Problem>) {
        let Some(url) = self.url.clone() else {
            self.credential.clear();
            return;
        };
        if self.credential.is_empty() {
            self.credential.clear();
            return;
        }
        let result = save(&url, &self.credential.0.text);
        self.credential.clear();
        match result {
            Ok(()) => {
                self.credential_error = None;
                self.messages
                    .push((format!("Credential saved for {}", jv::clean(&url)), false));
                // Settings shows it saved, and the next board opens with it.
                self.check_credential();
            }
            Err(p) => self.credential_error = Some(problem_text(&p)),
        }
    }

    fn forget(&mut self) {
        self.pending.clear();
        self.board = None;
        self.problem = None;
        self.selected = None;
        self.detail = None;
        self.detail_problem = None;
        self.log = None;
        self.clear_log_problem();
        self.confirm = None;
        self.cancelling = None;
        self.board_at = None;
        self.credential_state = Credential::Unknown;
        self.credential_error = None;
    }

    pub fn is_pending(&self, slot: Slot) -> bool {
        self.pending.contains_key(&slot)
    }

    fn request(&mut self, req: Request) {
        if req.slot() == Slot::Detail {
            self.detail_at = self.now;
        }
        self.generation += 1;
        let g = self.generation;
        self.pending.insert(req.slot(), g);
        if let Some(tx) = &self.tx {
            if tx.send((g, req)).is_err() {
                self.pending.clear();
                self.messages
                    .push(("the jobs worker stopped; restart the app".into(), true));
            }
            return;
        }
        if let Some(link) = self.link.as_mut() {
            let result = link.run(&req);
            self.apply(Reply {
                slot: req.slot(),
                generation: g,
                result,
            });
        } else {
            // Neither a worker nor a link (a headless run of another
            // view): nothing will answer.
            self.pending.remove(&req.slot());
        }
    }

    /// Explicit Refresh also retries an unavailable log from its saved offset.
    pub fn refresh(&mut self) {
        if matches!(self.log_problem, Some(Problem::Unavailable(_))) {
            self.final_log_failures = 0;
            self.log_at = self.now - jv::LOG_EVERY.as_secs_f64();
        }
        self.reload();
    }

    /// Reloading the board and detail must not restart a stopped log.
    pub fn reload(&mut self) {
        self.board_at = Some(self.now);
        if !self.is_pending(Slot::Board) {
            self.request(Request::Board);
        }
        self.reload_detail();
    }

    fn reload_detail(&mut self) {
        if let Some(id) = self.selected
            && !self.is_pending(Slot::Detail)
        {
            self.request(Request::Detail(id));
        }
    }

    /// The jobs in the queue's order: running, queued, finished.
    pub fn order(&self) -> Vec<JobId> {
        self.board
            .as_ref()
            .map(|b| jv::lists(b).rows().map(|r| r.job.id).collect())
            .unwrap_or_default()
    }

    pub fn select(&mut self, id: JobId) {
        if self.selected == Some(id) {
            return;
        }
        self.selected = Some(id);
        self.detail = self
            .board
            .as_ref()
            .and_then(|b| b.details.get(&id))
            .cloned();
        self.detail_problem = None;
        self.log = None;
        self.clear_log_problem();
        self.confirm = None;
        self.pending.remove(&Slot::Log);
        self.request(Request::Detail(id));
    }

    pub fn deselect(&mut self) {
        self.selected = None;
        self.detail = None;
        self.log = None;
        self.clear_log_problem();
        self.confirm = None;
        self.pending.remove(&Slot::Log);
        self.pending.remove(&Slot::Detail);
    }

    /// Move the selection by `by` rows.
    pub fn move_by(&mut self, by: isize) {
        let order = self.order();
        if order.is_empty() {
            return;
        }
        let cur = self
            .selected
            .and_then(|id| order.iter().position(|x| *x == id))
            .map_or(if by > 0 { -1 } else { order.len() as isize }, |i| {
                i as isize
            });
        let i = (cur + by).clamp(0, order.len() as isize - 1) as usize;
        self.select(order[i]);
    }

    /// The selected job, as the latest detail or board has it.
    pub fn selected_job(&self) -> Option<&Job> {
        let id = self.selected?;
        self.detail
            .as_ref()
            .filter(|d| d.job.id == id)
            .map(|d| &d.job)
            .or_else(|| self.board.as_ref()?.jobs.iter().find(|j| j.id == id))
    }

    /// Ask to cancel the selected job: shows the confirmation.
    pub fn ask_cancel(&mut self) {
        if let Some(j) = self.selected_job()
            && jv::can_cancel(j.state)
            && self.cancelling.is_none()
        {
            self.confirm = Some(j.id);
        }
    }

    /// Confirmed: send the cancellation for the job it names.
    pub fn confirm_cancel(&mut self) {
        let Some(id) = self.confirm.take() else {
            return;
        };
        if self.selected != Some(id) || self.cancelling.is_some() {
            return;
        }
        self.cancelling = Some(id);
        self.request(Request::Cancel(id));
    }

    fn clear_log_problem(&mut self) {
        self.log_problem = None;
        self.final_log_failures = 0;
    }

    pub fn retrying_log(&self) -> bool {
        matches!(self.log_problem, Some(Problem::Unavailable(_)))
            && self.final_log_failures <= FINAL_LOG_RETRIES
    }

    /// Whether the open job's log should be read again now.
    fn log_due(&self) -> bool {
        let Some(log) = &self.log else { return false };
        if self.is_pending(Slot::Log) {
            return false;
        }
        let elapsed = self.now - self.log_at >= jv::LOG_EVERY.as_secs_f64();
        if self.log_problem.is_some() {
            return self.retrying_log() && elapsed;
        }
        if !log.read || !log.eof {
            return true;
        }
        let active = self
            .selected_job()
            .is_some_and(|j| !jv::is_terminal(j.state));
        active && elapsed
    }

    fn read_log(&mut self) {
        let Some(log) = &self.log else { return };
        let (Some(job), attempt, offset) = (log.job, log.attempt, log.offset) else {
            return;
        };
        self.log_at = self.now;
        self.request(Request::Log {
            job,
            attempt,
            offset,
        });
    }

    /// Only the board waits for the view to be visible. Follow an open
    /// job even before it starts or if the worker withholds its log.
    pub fn poll(&mut self, t: f64, visible: bool) -> bool {
        self.now = t;
        let mut changed = false;
        let replies: Vec<Reply> = self
            .rx
            .as_ref()
            .map(|r| r.try_iter().collect())
            .unwrap_or_default();
        for r in replies {
            self.apply(r);
            changed = true;
        }
        if visible
            && self.url.is_some()
            && self
                .board_at
                .is_none_or(|at| t - at >= jv::BOARD_EVERY.as_secs_f64())
        {
            self.reload();
            changed = true;
        } else if !visible
            && !self.is_pending(Slot::Detail)
            && t - self.detail_at >= jv::BOARD_EVERY.as_secs_f64()
            && let Some(job) = self.selected_job()
            && !jv::is_terminal(job.state)
        {
            self.request(Request::Detail(job.id));
            changed = true;
        }
        if self.log_due() {
            self.read_log();
            changed = true;
        }
        changed
    }

    pub fn apply(&mut self, reply: Reply) {
        if self.pending.get(&reply.slot) != Some(&reply.generation) {
            return;
        }
        self.pending.remove(&reply.slot);
        if reply.slot == Slot::Cancel {
            self.cancelling = None;
            // The reply can arrive on another tab. Let the next visible
            // poll reload the list, but update the open job right away.
            self.board_at = None;
            self.reload_detail();
        }
        match (reply.slot, reply.result) {
            (Slot::Board, Ok(Payload::Board(b))) => {
                self.board = Some(*b);
                self.problem = None;
                self.credential_state = Credential::Saved;
            }
            (Slot::Board, Err(p)) => {
                if matches!(p, Problem::NoCredential { .. }) {
                    self.credential_state = Credential::Missing;
                }
                self.problem = Some(p);
            }
            (Slot::Credential, result) => {
                self.credential_state = match result {
                    Ok(_) => Credential::Saved,
                    Err(Problem::NoCredential { .. }) => Credential::Missing,
                    Err(Problem::NotConfigured) => Credential::Unknown,
                    Err(Problem::Failed(m) | Problem::Unavailable(m)) => Credential::Problem(m),
                };
                // A board that failed for want of a credential may work now.
                if self.credential_state == Credential::Saved
                    && matches!(self.problem, Some(Problem::NoCredential { .. }))
                {
                    self.problem = None;
                    self.board_at = None;
                }
            }
            (Slot::Detail, Ok(Payload::Detail(d))) => {
                if self.selected == Some(d.job.id) {
                    self.detail_problem = None;
                    self.set_detail(*d);
                }
            }
            (Slot::Detail, Err(p)) => self.detail_problem = Some(problem_text(&p)),
            (Slot::Log, Ok(Payload::Log(r))) => {
                if let Some(log) = self.log.as_mut()
                    && log.apply(&r)
                {
                    self.clear_log_problem();
                    let over = self
                        .selected_job()
                        .is_some_and(|j| jv::is_terminal(j.state));
                    if r.eof
                        && over
                        && let Some(log) = self.log.as_mut()
                    {
                        log.finish();
                    }
                    if !r.eof {
                        // More is waiting: read on at once.
                        self.read_log();
                    }
                }
            }
            (Slot::Log, Err(p)) => {
                self.log_at = self.now;
                if matches!(p, Problem::Unavailable(_))
                    && self
                        .selected_job()
                        .is_some_and(|j| jv::is_terminal(j.state))
                {
                    self.final_log_failures += 1;
                }
                self.log_problem = Some(p);
            }
            (Slot::Cancel, Ok(Payload::Cancelled(j))) => {
                let text = match j.state {
                    JobState::Cancelled => format!("Job {} cancelled", j.id.0),
                    JobState::CancelRequested => {
                        format!("Job {}: stop requested, waiting for the worker", j.id.0)
                    }
                    s => format!("Job {} is {}", j.id.0, jv::state_text(s)),
                };
                self.messages.push((text, false));
            }
            (Slot::Cancel, Err(p)) => {
                self.messages
                    .push((format!("Cancel failed: {}", problem_text(&p)), true));
            }
            _ => {}
        }
    }

    fn set_detail(&mut self, d: JobDetail) {
        let id = d.job.id;
        let finishing = jv::is_terminal(d.job.state)
            && self
                .detail
                .as_ref()
                .is_some_and(|old| old.job.id == id && !jv::is_terminal(old.job.state));
        if let Some(attempt) = jv::log_attempt(&d) {
            let same = self
                .log
                .as_ref()
                .is_some_and(|l| l.job == Some(id) && l.attempt == attempt);
            if !same {
                self.log = Some(LogTail::new(id, attempt));
                self.clear_log_problem();
                self.pending.remove(&Slot::Log);
            }
        }
        if self.confirm == Some(id) && !jv::can_cancel(d.job.state) {
            self.confirm = None;
        }
        self.detail = Some(d);
        // A live EOF can predate the last lines. Supersede even an
        // in-flight poll so only a post-completion read can finish the tail.
        if finishing && matches!(self.log_problem, None | Some(Problem::Unavailable(_))) {
            self.pending.remove(&Slot::Log);
            if let Some(log) = &mut self.log {
                log.eof = false;
            }
            self.clear_log_problem();
        }
        if self.log_due() {
            self.read_log();
        }
    }
}

/// One line for a problem (the view words the first two itself).
pub fn problem_text(p: &Problem) -> String {
    match p {
        Problem::NotConfigured => "no orchestrator chosen".into(),
        Problem::NoCredential { url } => format!("no credential saved for {url}"),
        Problem::Failed(m) | Problem::Unavailable(m) => m.clone(),
    }
}

#[test]
fn finishing_a_job_reads_past_live_eof_once_even_with_a_poll_pending() {
    for pending in [false, true] {
        let sample = jv::sample::SampleJobs::new(chrono::Utc::now());
        let id = sample.running_job();
        sample.set_log(id, b"running\n\xe2".to_vec());
        let mut jobs = Jobs::default();
        jobs.use_link(Link::new(sample.access()));
        jobs.select(id);
        assert!(jobs.log.as_ref().unwrap().eof);
        if pending {
            jobs.pending.insert(Slot::Log, jobs.generation);
        }
        sample.append_log(id, b"\x9c\x93 finished\n\xef");
        let mut done = jobs.detail.clone().unwrap();
        done.job.state = JobState::Succeeded;
        jobs.set_detail(done.clone());
        assert_eq!(
            jobs.log.as_ref().unwrap().text,
            "running\n✓ finished\n\\xef"
        );
        let requests = jobs.generation;
        jobs.set_detail(done);
        jobs.poll(20.0, false);
        assert_eq!(jobs.generation, requests, "stopped at final EOF");
    }
}

#[cfg(test)]
fn running_tail() -> (Jobs, jv::sample::SampleJobs, JobId) {
    let sample = jv::sample::SampleJobs::new(chrono::Utc::now());
    let id = sample.running_job();
    sample.set_log(id, b"running\n".to_vec());
    let mut jobs = Jobs::default();
    jobs.use_link(Link::new(sample.access()));
    jobs.select(id);
    (jobs, sample, id)
}

#[test]
fn unavailable_logs_retry_on_refresh_and_after_completion_until_final_eof() {
    for manual in [false, true] {
        let (mut jobs, sample, id) = running_tail();
        sample.fail_logs(Some(tracti_model::ApiError::unavailable("restarting")));
        jobs.poll(3.0, false);
        assert_eq!(
            jobs.log_problem.as_ref().map(problem_text).as_deref(),
            Some("restarting")
        );
        if !manual {
            let mut done = jobs.detail.clone().unwrap();
            done.job.state = JobState::Succeeded;
            jobs.set_detail(done);
        }
        let requests = jobs.generation;
        jobs.poll(3.1, false);
        assert_eq!(jobs.generation, requests, "no retries on every frame");
        sample.fail_logs(None);
        sample.append_log(id, b"last line\n");
        if manual {
            jobs.refresh();
        } else {
            jobs.poll(6.0, false);
        }
        assert_eq!(jobs.log.as_ref().unwrap().text, "running\nlast line\n");
        assert!(jobs.log_problem.is_none());
    }
}

#[test]
fn hidden_final_log_stops_after_three_retries_and_refresh_resumes_at_the_cursor() {
    use tracti_model::jobs::JobsApi;

    let sample = jv::sample::SampleJobs::new(chrono::Utc::now());
    let id = JobId(1);
    let mut running = sample.get(id).unwrap();
    running.job.state = JobState::Running;
    sample.set_log(id, b"running\n".to_vec());
    let mut jobs = Jobs::default();
    jobs.use_link(Link::new(sample.access()));
    jobs.selected = Some(id);
    jobs.set_detail(running);
    sample.fail_logs(Some(tracti_model::ApiError::unavailable(
        "worker is no longer enrolled",
    )));
    jobs.poll(5.0, false);
    assert_eq!(jobs.selected_job().unwrap().state, JobState::Succeeded);
    let first = jobs.generation;
    for t in [7.0, 9.0, 11.0, 13.0, 60.0, 600.0] {
        jobs.poll(t, false);
    }
    assert_eq!(jobs.generation - first, 3);
    assert_eq!(
        jobs.log_problem.as_ref().map(problem_text).as_deref(),
        Some("worker is no longer enrolled")
    );
    sample.fail_logs(None);
    sample.append_log(id, b"finished\n");
    jobs.refresh();
    assert_eq!(jobs.log.as_ref().unwrap().text, "running\nfinished\n");
    assert_eq!(sample.log_bytes(), b"running\nfinished\n".len());
    assert!(jobs.log_problem.is_none());
}

#[test]
fn withheld_logs_stay_stopped_through_refresh_and_completion() {
    let (mut jobs, sample, id) = running_tail();
    sample.fail_logs(Some(tracti_model::ApiError::forbidden("withheld")));
    jobs.poll(3.0, false);
    sample.fail_logs(None);
    sample.append_log(id, b"later");
    jobs.refresh();
    let mut done = jobs.detail.clone().unwrap();
    done.job.state = JobState::Succeeded;
    jobs.set_detail(done);
    jobs.poll(9.0, false);
    assert_eq!(jobs.log.as_ref().unwrap().text, "running\n");
    assert!(matches!(jobs.log_problem, Some(Problem::Failed(_))));
}

#[test]
fn completion_after_rotation_discards_the_previous_utf8_carry() {
    let (mut jobs, sample, id) = running_tail();
    sample.append_log(id, b"\xe2");
    jobs.poll(2.0, false);
    sample.set_log(id, b"new\n".to_vec());
    let mut done = jobs.detail.clone().unwrap();
    done.job.state = JobState::Succeeded;
    jobs.set_detail(done);
    let tail = jobs.log.as_ref().unwrap();
    assert!(tail.eof);
    assert_eq!(tail.text, "new\n");
    assert_eq!(tail.offset, 4);
}

#[test]
fn hidden_queued_job_observes_cancellation_without_refreshing_the_board() {
    use tracti_model::jobs::JobsApi;

    let sample = jv::sample::SampleJobs::new(chrono::Utc::now());
    let id = sample.queued_job();
    let mut jobs = Jobs::default();
    jobs.configure(Some("https://desk:7879".into()), "");
    jobs.use_link(Link::new(sample.access()));
    jobs.select(id);
    assert!(jobs.log.is_none());
    sample.cancel(id).unwrap();
    jobs.poll(4.0, false);
    assert_eq!(jobs.selected_job().unwrap().state, JobState::Queued);
    jobs.poll(5.0, false);
    assert_eq!(jobs.selected_job().unwrap().state, JobState::Cancelled);
    jobs.poll(10.0, false);
    assert_eq!(sample.gets(), 2, "stop checking after cancellation");
    assert_eq!(sample.lists(), 0);
}

#[test]
fn a_cancel_reply_while_hidden_defers_the_board_until_the_view_is_visible() {
    use tracti_model::jobs::JobsApi;

    let sample = jv::sample::SampleJobs::new(chrono::Utc::now());
    let id = sample.queued_job();
    let mut jobs = Jobs::default();
    jobs.configure(Some("https://desk:7879".into()), "");
    jobs.use_link(Link::new(sample.access()));
    jobs.select(id);
    let (tx, rx) = mpsc::channel();
    jobs.rx = Some(rx);
    jobs.pending.insert(Slot::Cancel, 2);
    tx.send(Reply {
        generation: 2,
        slot: Slot::Cancel,
        result: Ok(Payload::Cancelled(Box::new(sample.cancel(id).unwrap()))),
    })
    .unwrap();
    jobs.poll(6.0, false);
    assert_eq!(jobs.selected_job().unwrap().state, JobState::Cancelled);
    assert_eq!(sample.lists(), 0);
    jobs.poll(7.0, true);
    assert_eq!(sample.lists(), 1);
}

#[test]
fn hidden_detail_finds_the_first_log_and_keeps_updating_after_a_refusal() {
    use tracti_model::jobs::JobsApi;

    let sample = jv::sample::SampleJobs::new(chrono::Utc::now());
    let id = sample.running_job();
    let mut queued = sample.get(id).unwrap();
    queued.job.state = JobState::Queued;
    queued.attempts.clear();
    let mut jobs = Jobs::default();
    jobs.use_link(Link::new(sample.access()));
    jobs.selected = Some(id);
    jobs.set_detail(queued);
    assert!(jobs.log.is_none());
    jobs.poll(5.0, false);
    assert_eq!(jobs.selected_job().unwrap().state, JobState::Running);
    assert!(jobs.log.as_ref().unwrap().read);
    sample.fail_logs(Some(tracti_model::ApiError::forbidden("withheld")));
    jobs.poll(7.0, false);
    sample.cancel(id).unwrap();
    sample.fail_logs(None);
    jobs.poll(10.0, false);
    assert_eq!(
        jobs.selected_job().unwrap().state,
        JobState::CancelRequested
    );
    assert!(matches!(jobs.log_problem, Some(Problem::Failed(_))));
    assert_eq!(sample.lists(), 0);
}

#[test]
fn hidden_job_rechecks_detail_and_stops_after_final_eof() {
    let (mut jobs, sample, id) = running_tail();
    let (tx, requests) = mpsc::channel();
    jobs.tx = Some(tx);
    jobs.poll(6.0, false);
    let queued = requests.try_iter().collect::<Vec<_>>();
    let (generation, _) = queued
        .iter()
        .find(|(_, r)| *r == Request::Detail(id))
        .expect("refresh the open job even while hidden");
    assert!(queued.iter().all(|(_, r)| *r != Request::Board));
    jobs.tx = None;
    sample.append_log(id, b"finished\n");
    let mut done = jobs.detail.clone().unwrap();
    done.job.state = JobState::Succeeded;
    jobs.apply(Reply {
        generation: *generation,
        slot: Slot::Detail,
        result: Ok(Payload::Detail(Box::new(done))),
    });
    assert_eq!(jobs.log.as_ref().unwrap().text, "running\nfinished\n");
    let count = jobs.generation;
    jobs.poll(20.0, false);
    assert_eq!(jobs.generation, count);
}
