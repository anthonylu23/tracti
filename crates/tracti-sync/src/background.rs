//! The TUI and desktop app refresh prices, pull peers and poll plan meters
//! on a background thread with its own database connection. Between passes
//! it samples this machine's resources every few seconds.

use crate::{PeerConfig, PullOptions, Ssh, pull};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};
use tracti_collect::system::Sampler;
use tracti_engine::Engine;
use tracti_model::{UpdateEvent, UpdateKind};

/// How often interactive clients pull from peers and check for stale
/// prices and plan meters.
pub const PULL_EVERY: Duration = Duration::from_secs(30);

/// How often this machine's resources are sampled (when `sample` is on).
pub const SAMPLE_EVERY: Duration = Duration::from_secs(5);

/// Where the loop finds its peers.
#[derive(Debug, Clone)]
pub enum PeerSource {
    /// These, for as long as the loop runs.
    Fixed(Vec<PeerConfig>),
    /// The `[[peers]]` of this config file, read again before each pass,
    /// so peers added or removed (by hand, `tracti peers` or the desktop
    /// app) are pulled without a restart. A file that no longer parses
    /// keeps the peers last read.
    File(PathBuf),
}

impl PeerSource {
    fn may_have_peers(&self) -> bool {
        match self {
            PeerSource::Fixed(p) => !p.is_empty(),
            PeerSource::File(_) => true,
        }
    }

    /// The peers for this pass; `last` keeps the last good read of a file.
    pub(crate) fn current(&self, last: &mut Vec<PeerConfig>) -> Vec<PeerConfig> {
        match self {
            PeerSource::Fixed(p) => p.clone(),
            PeerSource::File(path) => {
                match tracti_engine::Config::load(path) {
                    Ok(c) => *last = c.peers,
                    Err(e) => tracing::warn!("keeping the peers last read: {e:#}"),
                }
                last.clone()
            }
        }
    }
}

/// What the loop does each pass.
#[derive(Debug, Clone)]
pub struct Background {
    pub peers: PeerSource,
    /// Pull `peers` (nothing to do without any).
    pub pull: bool,
    /// Refresh prices hourly. Poll plan meters at most every
    /// `[meters] min_interval_secs` when no machine has a fresh reading.
    pub poll: bool,
    pub every: Duration,
    /// Sample this machine's resources every [`SAMPLE_EVERY`]. Samples
    /// send no event: views that show them reload on their own timer.
    pub sample: bool,
}

impl Background {
    /// Whether a pass would do anything.
    pub fn is_idle(&self) -> bool {
        !(self.pull && self.peers.may_have_peers()) && !self.poll && !self.sample
    }

    /// Start the loop on `engine` (a connection of its own). Each pass that
    /// stores rows sends an [`UpdateEvent`]; the loop ends when the
    /// receiver is dropped. `None` when there is nothing to do.
    pub fn spawn(self, mut engine: Engine) -> std::io::Result<Option<Running>> {
        if self.is_idle() {
            return Ok(None);
        }
        let (tx, rx) = channel();
        let (wake_tx, wake_rx) = channel::<()>();
        let sync = SyncNow {
            wake: wake_tx,
            started: Arc::new(AtomicU64::new(0)),
            done: Arc::new(AtomicU64::new(0)),
        };
        let (started, done) = (sync.started.clone(), sync.done.clone());
        std::thread::Builder::new()
            .name("tracti-pull".into())
            .spawn(move || {
                let mut sampler = self.sample.then(Sampler::new);
                let mut last_peers = Vec::new();
                let mut sample = |engine: &mut Engine| {
                    if let Some(s) = sampler.as_mut()
                        && let Err(e) = engine.record_system(&s.sample())
                    {
                        tracing::debug!("storing a resource sample: {e:#}");
                    }
                };
                loop {
                    sample(&mut engine);
                    started.fetch_add(1, Ordering::SeqCst);
                    if self.poll {
                        match engine.poll_pricing(false) {
                            Ok(report) if report.repriced > 0 => {
                                if tx
                                    .send(UpdateEvent {
                                        kind: UpdateKind::Scan,
                                        machine: engine.machine().to_string(),
                                        rows: report.repriced,
                                        at: chrono::Utc::now(),
                                    })
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            Err(e) => tracing::warn!("price poll failed: {e:#}"),
                            _ => {}
                        }
                    }
                    let peers = if self.pull {
                        self.peers.current(&mut last_peers)
                    } else {
                        Vec::new()
                    };
                    let reports = if !peers.is_empty() {
                        pull(
                            &mut engine,
                            &peers,
                            &Ssh::default(),
                            &PullOptions::default(),
                        )
                    } else {
                        Ok(Vec::new())
                    };
                    // (Errors show up in the clients' headers at the next
                    // refresh, through `status`.)
                    for r in reports.into_iter().flatten() {
                        if r.rows > 0
                            && tx
                                .send(UpdateEvent {
                                    kind: UpdateKind::Pull,
                                    machine: r.machine.unwrap_or(r.peer),
                                    rows: r.rows,
                                    at: chrono::Utc::now(),
                                })
                                .is_err()
                        {
                            return;
                        }
                    }
                    // After pulling, so a peer's fresh reading suppresses
                    // the poll.
                    if self.poll
                        && let Ok(report) = engine.poll_meters(false)
                        && report.stored() > 0
                        && tx
                            .send(UpdateEvent {
                                kind: UpdateKind::Scan,
                                machine: engine.machine().to_string(),
                                rows: report.stored(),
                                at: chrono::Utc::now(),
                            })
                            .is_err()
                    {
                        return;
                    }
                    done.fetch_add(1, Ordering::SeqCst);
                    // Sleep until the next pass is due, or one is asked
                    // for, sampling along the way.
                    let due = Instant::now() + self.every;
                    loop {
                        let now = Instant::now();
                        if now >= due {
                            break;
                        }
                        let step = if self.sample {
                            SAMPLE_EVERY.min(due - now)
                        } else {
                            due - now
                        };
                        match wake_rx.recv_timeout(step) {
                            Ok(()) => {
                                while wake_rx.try_recv().is_ok() {}
                                break;
                            }
                            Err(RecvTimeoutError::Timeout) => {}
                            // Nobody can ask any more: keep the timer.
                            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(step),
                        }
                        if Instant::now() < due {
                            sample(&mut engine);
                        }
                    }
                }
            })?;
        Ok(Some(Running { events: rx, sync }))
    }
}

/// A running loop: its events, and a way to run a pass now.
pub struct Running {
    pub events: Receiver<UpdateEvent>,
    pub sync: SyncNow,
}

/// Runs the loop's next pass now (a client's Refresh) instead of at the
/// end of its sleep.
#[derive(Debug, Clone)]
pub struct SyncNow {
    wake: Sender<()>,
    started: Arc<AtomicU64>,
    done: Arc<AtomicU64>,
}

impl SyncNow {
    /// Start a pass now (or right after the one running). Returns a ticket
    /// for [`SyncNow::is_done`].
    pub fn trigger(&self) -> u64 {
        let ticket = self.started.load(Ordering::SeqCst) + 1;
        let _ = self.wake.send(());
        ticket
    }

    /// Whether the pass a ticket names has finished.
    pub fn is_done(&self, ticket: u64) -> bool {
        self.done.load(Ordering::SeqCst) >= ticket
    }
}
