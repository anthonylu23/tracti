//! Release checks run independently of usage refreshes and the data worker.

use std::sync::{
    Arc,
    mpsc::{self, Receiver},
};
use std::time::{Duration, Instant, SystemTime};
use tracti_model::{ApiError, Release, TractiApi, api::ApiResult};

const INTERVAL: Duration = Duration::from_secs(6 * 3600);
// Both interactive loops tick at least every two seconds. A long wall-clock
// gap also detects suspend on platforms whose monotonic clock stops in sleep.
const WAKE_GAP: Duration = Duration::from_secs(30);
type Answer<T> = ApiResult<T>;

pub struct Checks<T = Option<Release>> {
    lookup: Arc<dyn Fn() -> Answer<T> + Send + Sync>,
    pending: Option<Receiver<Answer<T>>>,
    last_start: Instant,
    last_tick: SystemTime,
    recheck: bool,
}

pub fn enabled(no_poll: bool) -> bool {
    !no_poll && std::env::var_os("TRACTI_NO_UPDATE_CHECK").is_none()
}

pub fn check(
    api: impl TractiApi + Send + Sync + 'static,
    current: &'static str,
    channel: tracti_model::UpdateChannel,
    no_poll: bool,
) -> Option<Checks> {
    if !enabled(no_poll) {
        return None;
    }
    Some(Checks::start(move || {
        api.available_update(current, channel)
    }))
}

impl<T: Send + 'static> Checks<T> {
    pub fn start(lookup: impl Fn() -> Answer<T> + Send + Sync + 'static) -> Self {
        let mut checks = Self {
            lookup: Arc::new(lookup),
            pending: None,
            last_start: Instant::now(),
            last_tick: SystemTime::now(),
            recheck: false,
        };
        checks.request();
        checks
    }

    pub fn running(&self) -> bool {
        self.pending.is_some()
    }

    /// A manual check shares any request already in progress.
    pub fn request(&mut self) {
        if self.running() {
            return;
        }
        self.last_start = Instant::now();
        self.last_tick = SystemTime::now();
        let lookup = self.lookup.clone();
        let (tx, rx) = mpsc::channel();
        // A failed spawn disconnects the channel, just like a stopped worker.
        let _ = std::thread::Builder::new()
            .name("tracti-release".into())
            .spawn(move || {
                let _ = tx.send(lookup());
            });
        self.pending = Some(rx);
    }

    /// Discard a pending reply when the selected components changed.
    pub fn invalidate(&mut self) {
        if self.running() {
            self.recheck = true;
        } else {
            self.request();
        }
    }

    /// An active download suspends checks. Keep its duration from being
    /// mistaken for sleep and immediately retrying a slow failed download.
    pub fn pause(&mut self) {
        self.last_tick = SystemTime::now();
    }

    pub fn poll(&mut self) -> Option<Answer<T>> {
        let now = SystemTime::now();
        let gap = now.duration_since(self.last_tick).unwrap_or_default();
        self.last_tick = now;
        if self.running() {
            // A reply waiting since before sleep can be stale. Finish that
            // lookup first, then refresh once before offering an install.
            self.recheck |= gap >= WAKE_GAP;
        } else if self.last_start.elapsed() >= INTERVAL || gap >= WAKE_GAP {
            self.request();
        }
        let result = match self.pending.as_ref()?.try_recv() {
            Ok(answer) => answer,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(ApiError::unavailable("update check stopped"))
            }
        };
        self.pending = None;
        if std::mem::take(&mut self.recheck) {
            self.request();
            return None;
        }
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(checks: &mut Checks) -> Answer<Option<Release>> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(answer) = checks.poll() {
                return answer;
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
    }

    #[test]
    fn startup_periodic_wake_and_manual_requests_share_one_worker() {
        let (tx, rx) = mpsc::channel();
        let mut checks = Checks::start(move || {
            tx.send(()).unwrap();
            Ok(None)
        });
        checks.request();
        assert_eq!(answer(&mut checks), Ok(None));
        assert_eq!(rx.try_iter().count(), 1);
        assert!(checks.poll().is_none());
        assert!(!checks.running());
        checks.last_tick -= WAKE_GAP;
        checks.pause();
        assert!(checks.poll().is_none());
        assert!(!checks.running());
        checks.last_start -= INTERVAL;
        answer(&mut checks).unwrap();
        checks.last_tick -= WAKE_GAP;
        answer(&mut checks).unwrap();
        checks.request();
        answer(&mut checks).unwrap();
        assert_eq!(rx.try_iter().count(), 3);
    }

    #[test]
    fn wake_discards_a_pre_sleep_reply_before_installation() {
        let first = std::sync::atomic::AtomicBool::new(true);
        let mut checks = Checks::start(move || {
            if first.swap(false, std::sync::atomic::Ordering::Relaxed) {
                Ok(Some(Release {
                    tag: "v1.0.0".into(),
                }))
            } else {
                Ok(None)
            }
        });
        checks.last_tick -= WAKE_GAP;
        assert_eq!(answer(&mut checks), Ok(None));
    }

    #[test]
    fn failure_does_not_spin_or_prevent_a_retry() {
        let mut checks = Checks::start(|| Err(ApiError::unavailable("offline")));
        assert!(answer(&mut checks).is_err());
        assert!(checks.poll().is_none());
        assert!(!checks.running());
        checks.request();
        assert!(answer(&mut checks).is_err());
    }
}
