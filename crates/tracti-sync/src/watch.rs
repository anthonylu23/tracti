//! Waiting for new agent log data.
//!
//! [`Watcher`] watches the log directories recursively (inotify on Linux,
//! FSEvents on macOS) and wakes up when a `.jsonl` or `.jsonl.zst` file is created or
//! written. It is only a trigger: whatever it misses (a directory that did
//! not exist yet, a full event queue, a backend that failed to start) is
//! picked up by the periodic `max_wait` timeout, because the scan itself
//! is incremental and finds everything new on disk.

use notify::event::{AccessKind, AccessMode, CreateKind, ModifyKind};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant, SystemTime};
use tracing::{debug, info, warn};
use tracti_collect::{Roots, is_compressed_jsonl};

/// Why [`Watcher::wait`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    /// A log file changed (and the burst of changes settled).
    Changed,
    /// `max_wait` elapsed with no change.
    Timeout,
    /// The system just woke from sleep.
    Resumed,
}

/// How often the wait loop checks the clocks (to notice a system sleep).
const TICK: Duration = Duration::from_secs(5);
/// A wall-clock jump this much larger than the monotonic time elapsed in
/// one tick means the system was asleep (monotonic clocks stop in sleep).
const SLEEP_JUMP: Duration = Duration::from_secs(30);

/// The directories agent tools write their session logs to.
pub fn log_dirs(roots: &Roots) -> Vec<PathBuf> {
    vec![
        roots.claude.join("projects"),
        roots.codex.join("sessions"),
        roots.codex.join("archived_sessions"),
    ]
}

/// Watches log directories for new plain or compressed JSONL data.
pub struct Watcher {
    dirs: Vec<PathBuf>,
    watched: Vec<bool>,
    /// `None` when the platform watcher failed: plain timer.
    inner: Option<RecommendedWatcher>,
    rx: Receiver<notify::Result<Event>>,
}

impl Watcher {
    /// Watch `dirs` recursively. Never fails: directories that do not exist
    /// yet are retried on every [`wait`](Self::wait), and without a working
    /// file watcher `wait` simply sleeps until `max_wait`.
    pub fn new(dirs: Vec<PathBuf>) -> Watcher {
        let (tx, rx) = channel();
        let inner = match notify::recommended_watcher(tx) {
            Ok(w) => Some(w),
            Err(e) => {
                warn!("file watcher unavailable ({e}): scanning on a timer only");
                None
            }
        };
        let mut w = Watcher {
            watched: vec![false; dirs.len()],
            dirs,
            inner,
            rx,
        };
        w.watch_new_dirs();
        w
    }

    /// Watch the log directories under `roots` ([`log_dirs`]).
    pub fn for_roots(roots: &Roots) -> Watcher {
        Self::new(log_dirs(roots))
    }

    /// Directories currently watched.
    pub fn watching(&self) -> Vec<&Path> {
        self.dirs
            .iter()
            .zip(&self.watched)
            .filter(|(_, w)| **w)
            .map(|(d, _)| d.as_path())
            .collect()
    }

    fn watch_new_dirs(&mut self) {
        let Some(inner) = self.inner.as_mut() else {
            return;
        };
        for (dir, watched) in self.dirs.iter().zip(self.watched.iter_mut()) {
            if *watched || !dir.is_dir() {
                continue;
            }
            match inner.watch(dir, RecursiveMode::Recursive) {
                Ok(()) => {
                    *watched = true;
                    info!("watching {}", dir.display());
                }
                Err(e) => warn!(
                    "cannot watch {} ({e}): scanning it on a timer",
                    dir.display()
                ),
            }
        }
    }

    /// Block until a log file changes (then wait `debounce` more so a burst
    /// of writes becomes one scan), the system resumes from sleep, or
    /// `max_wait` elapses.
    pub fn wait(&mut self, debounce: Duration, max_wait: Duration) -> Wake {
        self.watch_new_dirs();
        let deadline = Instant::now() + max_wait;
        let mut wall = SystemTime::now();
        let mut mono = Instant::now();
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Wake::Timeout;
            }
            if let Some(ev) = self.recv((deadline - now).min(TICK))
                && relevant(&ev)
            {
                debug!("log change: {:?} {:?}", ev.kind, ev.paths);
                self.settle(debounce);
                return Wake::Changed;
            }
            let (wall2, mono2) = (SystemTime::now(), Instant::now());
            if slept(wall2.duration_since(wall).unwrap_or_default(), mono2 - mono) {
                return Wake::Resumed;
            }
            (wall, mono) = (wall2, mono2);
        }
    }

    /// Swallow events for `debounce`.
    fn settle(&mut self, debounce: Duration) {
        let until = Instant::now() + debounce;
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            if left.is_zero() {
                break;
            }
            self.recv(left);
        }
    }

    /// The next event within `timeout`, if any.
    fn recv(&mut self, timeout: Duration) -> Option<Event> {
        if self.inner.is_none() {
            std::thread::sleep(timeout);
            return None;
        }
        match self.rx.recv_timeout(timeout) {
            Ok(Ok(ev)) => Some(ev),
            Ok(Err(e)) => {
                warn!("file watcher: {e}");
                None
            }
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => {
                warn!("file watcher stopped: scanning on a timer only");
                self.inner = None;
                None
            }
        }
    }
}

/// Whether an event may mean new log data: a JSONL file created,
/// written or renamed, a new directory, or a hint that events were lost.
/// Opens, reads and metadata changes (our own scans cause those) are
/// ignored.
fn relevant(ev: &Event) -> bool {
    // A new directory (a new project or subagent folder) gets its watch
    // only after it exists, so the first log written into it can be missed:
    // treat the directory itself as the change.
    if ev.need_rescan() || matches!(ev.kind, EventKind::Create(CreateKind::Folder)) {
        return true;
    }
    let kind = match ev.kind {
        EventKind::Create(_) | EventKind::Any => true,
        EventKind::Modify(ModifyKind::Metadata(_)) => false,
        EventKind::Modify(_) => true,
        EventKind::Access(AccessKind::Close(AccessMode::Write)) => true,
        EventKind::Access(_) | EventKind::Remove(_) | EventKind::Other => false,
    };
    kind && ev
        .paths
        .iter()
        .any(|p| p.extension().is_some_and(|e| e == "jsonl") || is_compressed_jsonl(p))
}

/// The wall clock moved much further than the monotonic clock: the system
/// was suspended in between.
fn slept(wall: Duration, mono: Duration) -> bool {
    wall > mono + SLEEP_JUMP
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_later(path: PathBuf, after: Duration) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            std::thread::sleep(after);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "{}\n").unwrap();
        })
    }

    #[test]
    fn wakes_on_jsonl_writes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        std::fs::create_dir_all(&root).unwrap();
        let mut w = Watcher::new(vec![root.clone()]);
        assert_eq!(w.watching(), vec![root.as_path()]);
        let t = write_later(root.join("p/S1.jsonl"), Duration::from_millis(300));
        let started = Instant::now();
        let wake = w.wait(Duration::from_millis(200), Duration::from_secs(30));
        t.join().unwrap();
        assert_eq!(wake, Wake::Changed);
        assert!(started.elapsed() < Duration::from_secs(15));
    }

    #[test]
    fn wakes_on_compressed_rollouts_in_an_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut w = Watcher::new(vec![root.clone()]);
        // Creating a directory would itself wake the watcher.
        let t = write_later(root.join("rollout-1.jsonl.zst"), Duration::from_millis(300));
        let wake = w.wait(Duration::from_millis(200), Duration::from_secs(15));
        t.join().unwrap();
        assert_eq!(wake, Wake::Changed);
    }

    #[test]
    fn times_out_without_relevant_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        std::fs::create_dir_all(&root).unwrap();
        let mut w = Watcher::new(vec![root.clone()]);
        // FSEvents can deliver a setup write after the watch starts. Observe
        // and debounce that write before timing the quiet period.
        std::fs::write(root.join("old.jsonl"), "{}\n").unwrap();
        assert_eq!(
            w.wait(Duration::from_millis(200), Duration::from_secs(15)),
            Wake::Changed
        );
        // Other files and reads of log files are not new data.
        let t = write_later(root.join("notes.txt.zst"), Duration::from_millis(100));
        let _ = std::fs::read(root.join("old.jsonl")).unwrap();
        let started = Instant::now();
        let wake = w.wait(Duration::from_millis(100), Duration::from_millis(1500));
        t.join().unwrap();
        assert_eq!(wake, Wake::Timeout);
        assert!(started.elapsed() >= Duration::from_millis(1500));
    }

    #[test]
    fn picks_up_directories_created_later() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let mut w = Watcher::new(vec![root.clone()]);
        assert!(w.watching().is_empty());
        // Nothing to watch yet: the timer still works.
        assert_eq!(
            w.wait(Duration::from_millis(10), Duration::from_millis(200)),
            Wake::Timeout
        );
        std::fs::create_dir_all(&root).unwrap();
        let t = write_later(root.join("r.jsonl"), Duration::from_millis(300));
        let wake = w.wait(Duration::from_millis(100), Duration::from_secs(30));
        t.join().unwrap();
        assert_eq!(wake, Wake::Changed);
        assert_eq!(w.watching(), vec![root.as_path()]);
    }

    #[test]
    fn detects_sleep_from_clock_drift() {
        assert!(!slept(Duration::from_secs(5), Duration::from_secs(5)));
        assert!(!slept(Duration::from_secs(20), Duration::from_secs(5)));
        assert!(slept(Duration::from_secs(3600), Duration::from_secs(5)));
    }
}
