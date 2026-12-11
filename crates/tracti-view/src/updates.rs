//! One optional check per interactive launch, independent of the data worker.

use std::sync::mpsc::{self, Receiver};
use tracti_model::{Release, TractiApi};

pub fn check(
    api: impl TractiApi + Send + 'static,
    current: &'static str,
    no_poll: bool,
) -> Option<Receiver<Release>> {
    if no_poll || std::env::var_os("TRACTI_NO_UPDATE_CHECK").is_some() {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("tracti-release".into())
        .spawn(move || {
            if let Ok(Some(release)) = api.available_update(current) {
                let _ = tx.send(release);
            }
        })
        .ok()?;
    Some(rx)
}

/// The UI's existing tick picks up the result. No retries on refresh.
pub fn poll(check: &mut Option<Receiver<Release>>) -> Option<Release> {
    let result = check.as_ref()?.try_recv();
    if matches!(result, Err(mpsc::TryRecvError::Empty)) {
        return None;
    }
    *check = None;
    result.ok()
}
