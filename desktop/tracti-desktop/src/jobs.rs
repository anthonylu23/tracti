//! The Jobs view's state: which orchestrator, the jobs worker (a thread
//! of its own, separate from the usage worker, so a slow or failing
//! orchestrator never delays a usage view), the board, the selected job
//! with its log tail, and the cancel confirmation.
//!
//! What a second client would share (requests, grouping, wording,
//! escaping) is in `tracti_view::jobs`.

use rune::{TextEdit, Waker};
use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver, Sender};
use tracti_model::jobs::{Job, JobDetail, JobId, JobState};
use tracti_view::jobs::{
    self as jv, Board, Link, LogTail, Opener, Payload, Problem, Reply, Request, Slot,
};

/// Lines of log the detail shows.
pub const LOG_LINES: usize = 200;

#[derive(Default)]
pub struct Jobs {
    /// `--jobs URL`: overrides the setting for this run.
    pub flag: Option<String>,
    /// The orchestrator in use (`None`: not configured).
    pub url: Option<String>,
    /// Settings › Jobs › Orchestrator, as typed.
    pub field: TextEdit,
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
    pub log_problem: Option<String>,
    /// The job a Cancel waits to be confirmed for.
    pub confirm: Option<JobId>,
    /// A cancellation in flight.
    pub cancelling: Option<JobId>,
    /// Frame time now, and of the last board and log requests.
    now: f64,
    board_at: Option<f64>,
    log_at: f64,
    /// For the message line: text, and whether it is an error.
    pub messages: Vec<(String, bool)>,
}

impl Jobs {
    /// The orchestrator from the flag, else the setting.
    pub fn configure(&mut self, flag: Option<String>, setting: &str) {
        self.flag = flag.filter(|f| !f.trim().is_empty());
        self.field = TextEdit::new(setting.to_string());
        self.url = self
            .flag
            .clone()
            .or_else(|| Some(setting.trim().to_string()).filter(|s| !s.is_empty()));
    }

    /// Start the worker (interactive runs), on the current orchestrator.
    pub fn start(&mut self, wake: Waker) {
        if self.url.is_none() {
            match crate::backend::default_jobs_url() {
                Ok(url) => self.url = url,
                Err(jv::Problem::Failed(message)) => self.messages.push((message, true)),
                Err(_) => {}
            }
        }
        let opener = crate::backend::jobs_opener(self.url.clone());
        self.start_with(opener, wake);
    }

    /// Start the worker with its own opener (tests).
    pub fn start_with(&mut self, opener: Opener, wake: Waker) {
        let (req_tx, req_rx) = mpsc::channel();
        let (rep_tx, rep_rx) = mpsc::channel();
        let w = wake.clone();
        let spawned = std::thread::Builder::new()
            .name(jv::THREAD_NAME.into())
            .spawn(move || jv::serve(opener, req_rx, rep_tx, move || w()));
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
            self.start(wake);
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
        self.log_problem = None;
        self.confirm = None;
        self.cancelling = None;
        self.board_at = None;
    }

    pub fn is_pending(&self, slot: Slot) -> bool {
        self.pending.contains_key(&slot)
    }

    fn request(&mut self, req: Request) {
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

    /// Reload the board, and the open detail (on entering the view, on
    /// its timer, on Refresh).
    pub fn refresh(&mut self) {
        self.board_at = Some(self.now);
        if !self.is_pending(Slot::Board) {
            self.request(Request::Board);
        }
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
        self.log_problem = None;
        self.confirm = None;
        self.pending.remove(&Slot::Log);
        self.request(Request::Detail(id));
    }

    pub fn deselect(&mut self) {
        self.selected = None;
        self.detail = None;
        self.log = None;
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

    /// Whether the open job's log should be read again now.
    fn log_due(&self) -> bool {
        let Some(log) = &self.log else { return false };
        if self.is_pending(Slot::Log) || self.log_problem.is_some() {
            return false;
        }
        if !log.read || !log.eof {
            return true;
        }
        let active = self
            .selected_job()
            .is_some_and(|j| !jv::is_terminal(j.state));
        active && self.now - self.log_at >= jv::LOG_EVERY.as_secs_f64()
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

    /// Drain replies; reload on the timers. Only the board waits for the
    /// view to be visible: an open job's log follows either way.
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
            self.refresh();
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
        match (reply.slot, reply.result) {
            (Slot::Board, Ok(Payload::Board(b))) => {
                self.board = Some(*b);
                self.problem = None;
            }
            (Slot::Board, Err(p)) => self.problem = Some(p),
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
                    self.log_problem = None;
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
            (Slot::Log, Err(p)) => self.log_problem = Some(problem_text(&p)),
            (Slot::Cancel, Ok(Payload::Cancelled(j))) => {
                self.cancelling = None;
                let text = match j.state {
                    JobState::Cancelled => format!("Job {} cancelled", j.id.0),
                    JobState::CancelRequested => {
                        format!("Job {}: stop requested, waiting for the worker", j.id.0)
                    }
                    s => format!("Job {} is {}", j.id.0, jv::state_text(s)),
                };
                self.messages.push((text, false));
                self.refresh();
            }
            (Slot::Cancel, Err(p)) => {
                self.cancelling = None;
                self.messages
                    .push((format!("Cancel failed: {}", problem_text(&p)), true));
                self.refresh();
            }
            _ => {}
        }
    }

    fn set_detail(&mut self, d: JobDetail) {
        let id = d.job.id;
        if let Some(attempt) = jv::log_attempt(&d) {
            let same = self
                .log
                .as_ref()
                .is_some_and(|l| l.job == Some(id) && l.attempt == attempt);
            if !same {
                self.log = Some(LogTail::new(id, attempt));
                self.log_problem = None;
                self.pending.remove(&Slot::Log);
            }
        }
        if self.confirm == Some(id) && !jv::can_cancel(d.job.state) {
            self.confirm = None;
        }
        self.detail = Some(d);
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
        Problem::Failed(m) => m.clone(),
    }
}
