//! Desktop-only installation policy. The shared checker also serves the TUI.
use crate::install::{Installation, Prepared};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use tracti_model::Release;
use tracti_view::updates::Checks;

#[derive(Default)]
pub struct Updates {
    pub checks: Option<Checks>,
    pub available: Option<Release>,
    pub installed: Option<Release>,
    pub failure: Option<String>,
    target: Option<Result<Installation, String>>,
    download: Option<Receiver<anyhow::Result<Prepared>>>,
}

impl Updates {
    pub fn init(&mut self, checks: Option<Checks>, persistent: bool) {
        if checks.is_some() && persistent {
            self.target = Some(Installation::current().map_err(|e| e.to_string()));
        }
        self.checks = checks;
    }

    pub fn busy(&self) -> bool {
        self.download.is_some() || self.checks.as_ref().is_some_and(Checks::running)
    }

    pub fn request(&mut self) {
        if self.download.is_none()
            && let Some(checks) = &mut self.checks
        {
            self.failure = None;
            checks.request();
        }
    }

    pub fn set_auto(&mut self, on: bool) {
        if on {
            // Revalidate a potentially stale notice before installing.
            self.request();
        } else {
            // The worker can only stage files. Dropping the receiver discards
            // its temporary directory even if a result is already queued.
            self.download = None;
        }
    }

    pub fn status(&self) -> String {
        if let Some(r) = &self.installed {
            return format!("{} installed. Relaunch Tracti to use it.", r.tag);
        }
        if self.download.is_some() {
            return "Downloading and verifying the desktop app…".into();
        }
        if self.busy() {
            return "Checking for updates…".into();
        }
        if let Some(error) = &self.failure {
            return error.clone();
        }
        if let Some(r) = &self.available {
            return format!("{} available", r.tag);
        }
        if self.checks.is_none() {
            return "Update checks are disabled for this run.".into();
        }
        "Up to date".into()
    }

    pub fn auto_detail(&self) -> &str {
        match &self.target {
            Some(Err(reason)) => reason,
            None if self.checks.is_none() => "Requires release checks.",
            None => "Unavailable with a temporary database.",
            Some(Ok(_)) => {
                "Install desktop releases in the background. Changes take effect on next launch."
            }
        }
    }

    pub fn supported(&self) -> bool {
        matches!(self.target, Some(Ok(_)))
    }

    pub fn poll(&mut self, auto: bool) -> bool {
        if let Some(rx) = &self.download {
            if let Some(checks) = &mut self.checks {
                checks.pause();
            }
            let result = match rx.try_recv() {
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("download interrupted")),
                Ok(result) => result,
            };
            self.download = None;
            if auto {
                match result.and_then(Prepared::install) {
                    Ok(()) => {
                        self.installed = self.available.take();
                        self.checks = None;
                    }
                    Err(e) => self.failure = Some(format!("Couldn’t install update. {e}")),
                }
            }
            return true;
        }
        let Some(checks) = &mut self.checks else {
            return false;
        };
        let running = checks.running();
        let Some(answer) = checks.poll() else {
            return !running && checks.running();
        };
        match answer {
            Err(_) => self.failure = Some("Couldn’t check for updates. Try again later.".into()),
            Ok(release) => {
                self.available = release;
                self.failure = None;
                if auto && let (Some(Ok(target)), Some(release)) = (&self.target, &self.available) {
                    let target = target.clone();
                    let release = release.clone();
                    let (tx, rx) = mpsc::channel();
                    let _ = std::thread::Builder::new()
                        .name("tracti-download".into())
                        .spawn(move || {
                            let _ = tx.send(target.prepare(&release));
                        });
                    self.download = Some(rx);
                }
            }
        }
        true
    }
}

#[cfg(test)]
impl Updates {
    pub fn fixture(root: &std::path::Path) -> Self {
        Self {
            checks: Some(Checks::start(|| Ok(None))),
            target: Some(Ok(Installation::fixture(root))),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_a_finished_download_prevents_replacement() {
        for cancel in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let old = Installation::fixture(dir.path());
            let (tx, rx) = mpsc::channel();
            tx.send(Ok(old.fixture_update())).unwrap();
            let mut u = Updates {
                download: Some(rx),
                available: Some(Release {
                    tag: "v1.2.0".into(),
                }),
                ..Default::default()
            };
            if cancel {
                u.set_auto(false);
            }
            u.poll(!cancel);
            assert_eq!(
                std::fs::read(dir.path().join("tracti-desktop")).unwrap(),
                if cancel { b"old" } else { b"new" }
            );
            assert_eq!(u.installed.is_some(), !cancel);
            assert_eq!(u.available.is_some(), cancel);
        }
    }
}
