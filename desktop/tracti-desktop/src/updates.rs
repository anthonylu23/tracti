//! Desktop update policy. Only a user action requests a restart.
use std::sync::{
    Arc, Mutex,
    mpsc::{self, Receiver, TryRecvError},
};
use tracti_model::{Release, TractiApi, UpdateChannel};
use tracti_release::install::{Installation, Prepared};
use tracti_view::updates::Checks;

type Report = (Option<Release>, Option<Installation>);

struct Download {
    manual: bool,
    result: Receiver<anyhow::Result<Packages>>,
}

struct Packages {
    desktop: Option<Prepared>,
    cli: Option<Prepared>,
}

impl Packages {
    fn install(self) -> anyhow::Result<()> {
        match (self.desktop, self.cli) {
            (Some(app), Some(cli)) => app.install_with_cli(cli),
            (Some(one), None) | (None, Some(one)) => one.install(),
            (None, None) => anyhow::bail!("no packages selected"),
        }
    }
}

#[derive(Default)]
pub struct Updates {
    pub checks: Option<Checks<Report>>,
    pub available: Option<Release>,
    pub installed: Option<Release>,
    pub failure: Option<String>,
    target: Option<Result<Installation, String>>,
    pub cli: Option<Installation>,
    download: Option<Download>,
    restart: bool,
    cli_updated: bool,
    selection: Arc<Mutex<(bool, UpdateChannel)>>,
}

impl Updates {
    pub fn init(
        &mut self,
        api: Arc<dyn TractiApi + Send + Sync>,
        persistent: bool,
        include_cli: bool,
        channel: UpdateChannel,
    ) {
        if persistent {
            self.target = Some(Installation::current_desktop().map_err(|e| e.to_string()));
        }
        let supported = self.supported();
        self.selection = Arc::new(Mutex::new((include_cli, channel)));
        let selection = self.selection.clone();
        self.checks = Some(Checks::start(move || {
            let (include, channel) = *selection.lock().unwrap();
            let cli = if supported && include {
                Installation::find_cli()
            } else {
                None
            };
            // A pair can span channels. Fetch once and filter both components
            // independently, even when only the CLI needs to catch up.
            let baseline = if cli.is_some() {
                "0.0.0"
            } else {
                tracti_release::VERSION
            };
            Ok((api.available_update(baseline, channel)?, cli))
        }));
    }

    fn channel(&self) -> UpdateChannel {
        self.selection.lock().unwrap().1
    }

    pub fn busy(&self) -> bool {
        self.download.is_some() || self.checks.as_ref().is_some_and(Checks::running)
    }

    pub fn request(&mut self) {
        if self.download.is_none()
            && let Some(checks) = &mut self.checks
        {
            self.failure = None;
            self.cli_updated = false;
            checks.request();
        }
    }

    pub fn set_auto(&mut self, on: bool) {
        if on {
            self.request();
        } else if self.download.as_ref().is_some_and(|d| !d.manual) {
            self.download = None;
        }
    }

    pub fn selection_changed(&mut self, include_cli: bool, channel: UpdateChannel) {
        // A worker only stages files. Dropping the receiver cancels commit.
        self.download = None;
        self.available = None;
        self.cli = None;
        self.cli_updated = false;
        self.failure = None;
        *self.selection.lock().unwrap() = (include_cli, channel);
        if let Some(checks) = &mut self.checks {
            checks.invalidate();
        }
    }

    pub fn status(&self) -> String {
        if let Some(r) = &self.installed {
            return format!("{} installed. Restart to finish.", r.tag);
        }
        if self.download.is_some() {
            return "Downloading and verifying updates…".into();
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
        if self.cli_updated {
            return "CLI and TUI updated.".into();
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
            Some(Ok(_)) => "Install in the background. Restart when you’re ready.",
        }
    }

    pub fn supported(&self) -> bool {
        matches!(self.target, Some(Ok(_)))
    }

    pub fn desktop_needed(&self) -> bool {
        self.available.as_ref().is_some_and(|r| {
            tracti_release::is_newer(&r.tag, tracti_release::VERSION, self.channel())
        })
    }

    pub fn action(&self) -> Option<&'static str> {
        if !self.supported() || self.busy() {
            return None;
        }
        if self.installed.is_some() {
            return Some("Restart Now");
        }
        self.available.as_ref()?;
        Some(if self.desktop_needed() {
            "Update and Restart"
        } else {
            "Update CLI and TUI"
        })
    }

    pub fn manual(&mut self, include_cli: bool) {
        if self.action().is_none() {
            return;
        }
        if self.installed.is_some() {
            self.restart = true;
        } else {
            self.start(true, include_cli);
        }
    }

    fn start(&mut self, manual: bool, include_cli: bool) {
        let (Some(Ok(target)), Some(release)) = (&self.target, self.available.clone()) else {
            return;
        };
        let channel = self.channel();
        let desktop = target.needs(&release, channel).then(|| target.clone());
        let cli = self
            .cli
            .clone()
            .filter(|c| include_cli && c.needs(&release, channel));
        let (tx, result) = mpsc::channel();
        self.failure = None;
        let _ = std::thread::Builder::new()
            .name("tracti-download".into())
            .spawn(move || {
                #[cfg(not(test))]
                let prepare = |target: Installation| target.prepare(&release, channel);
                #[cfg(test)]
                let prepare = |target: Installation| anyhow::Ok(target.fixture_update());
                let _ = tx.send((|| {
                    Ok(Packages {
                        desktop: desktop.map(prepare).transpose()?,
                        cli: cli.map(prepare).transpose()?,
                    })
                })());
            });
        self.download = Some(Download { manual, result });
    }

    pub fn take_restart(&mut self) -> bool {
        std::mem::take(&mut self.restart) && self.installed.is_some()
    }

    // Rune's normal relaunch looks up current_exe after quitting. On Linux
    // that path names the old, deleted inode after the package exchange.
    // Use the original install path on both platforms.
    pub fn relaunch(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.installed.is_some(), "no installed update");
        let Some(Ok(target)) = &self.target else {
            anyhow::bail!("missing app path")
        };
        let pid = std::process::id().to_string();
        let args = std::env::args_os().skip(1);
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::process::CommandExt;
            anyhow::ensure!(
                target
                    .path()
                    .join("Contents/MacOS/tracti-desktop")
                    .is_file(),
                "missing installed app"
            );
            mac_reopen(&pid)
                .arg("/usr/bin/open")
                .arg(target.path())
                .arg("--args")
                .args(args)
                .process_group(0)
                .spawn()?;
        }
        #[cfg(not(target_os = "macos"))]
        {
            let mut cmd = std::process::Command::new(target.path());
            cmd.args(args)
                .env_remove("RUNE_INSTANCE_HANDED")
                .env("RUNE_RELAUNCH_AFTER", pid);
            // A concurrent fork can briefly retain a writer for the new
            // executable. Retry ETXTBSY only, never a successful launch.
            let mut retries = 10;
            loop {
                match cmd.spawn() {
                    Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && retries > 0 => {
                        retries -= 1;
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    Err(e) => return Err(e.into()),
                    Ok(_) => break,
                }
            }
        }
        Ok(())
    }

    pub fn poll(&mut self, auto: bool, include_cli: bool) -> bool {
        if let Some(d) = &self.download {
            if let Some(checks) = &mut self.checks {
                checks.pause();
            }
            let result = match d.result.try_recv() {
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("download interrupted")),
                Ok(result) => result,
            };
            let manual = d.manual;
            self.download = None;
            if manual || auto {
                match result.and_then(Packages::install) {
                    Ok(()) if self.desktop_needed() => {
                        self.installed = self.available.take();
                        self.checks = None;
                        self.restart = manual;
                    }
                    Ok(()) => {
                        self.cli = None;
                        self.available = None;
                        self.request();
                        self.cli_updated = true;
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
            Err(_) => {
                self.failure = Some(
                    match self.channel() {
                        UpdateChannel::Stable => "Couldn’t check for updates. Try again later.",
                        UpdateChannel::Development => {
                            "Development feed unavailable. Try again later."
                        }
                    }
                    .into(),
                )
            }
            Ok((release, cli)) => {
                self.cli = cli;
                self.available = release.filter(|r| {
                    tracti_release::is_newer(&r.tag, tracti_release::VERSION, self.channel())
                        || include_cli
                            && self
                                .cli
                                .as_ref()
                                .is_some_and(|c| c.needs(r, self.channel()))
                });
                self.failure = None;
                if auto {
                    self.start(false, include_cli);
                }
            }
        }
        true
    }
}

// Launch Services normally activates the old app while it is quitting.
// Wait outside the bundle, then open the installed app normally. Forcing
// another instance with open -n can leave a second icon in the Dock.
// All paths and launch arguments are positional parameters, never shell code.
#[cfg(any(target_os = "macos", test))]
fn mac_reopen(pid: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new("/bin/sh");
    cmd.args([
        "-c",
        r#"
        parent=$1
        shift
        tries=600
        while kill -0 "$parent" 2>/dev/null; do
            [ "$tries" -gt 0 ] || { echo "Tracti restart timed out" >&2; exit 1; }
            tries=$((tries - 1))
            /bin/sleep 0.1
        done
        exec "$@"
    "#,
        "tracti-restart",
        pid,
    ]);
    cmd
}

#[cfg(test)]
#[test]
fn mac_reopen_waits_before_forwarding_arguments_verbatim() {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("launch arguments");
    let mut parent = std::process::Command::new("/bin/sleep")
        .arg("10")
        .spawn()
        .unwrap();
    let mut helper = mac_reopen(&parent.id().to_string())
        .args(["/bin/sh", "-c", r#"printf '%s' "$2" > "$1""#, "launch"])
        .arg(&out)
        .arg("App $HOME 'with spaces'")
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(150));
    let early = out.exists();
    parent.kill().unwrap();
    parent.wait().unwrap();
    assert!(helper.wait().unwrap().success());
    assert!(!early);
    assert_eq!(
        std::fs::read_to_string(out).unwrap(),
        "App $HOME 'with spaces'"
    );
}

#[cfg(test)]
impl Updates {
    pub fn fixture(root: &std::path::Path) -> Self {
        let cli = Installation::fixture_cli(root, "0.1.1");
        Self {
            checks: Some(Checks::start(move || Ok((None, Some(cli.clone()))))),
            target: Some(Ok(Installation::fixture(root))),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finish(u: &mut Updates, auto: bool, include: bool) {
        let start = std::time::Instant::now();
        while u.busy() {
            assert!(start.elapsed().as_secs() < 3);
            u.poll(auto, include);
            std::thread::yield_now();
        }
    }

    #[test]
    fn automatic_updates_wait_for_explicit_restart_and_respect_selection() {
        for include in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut u = Updates::fixture(dir.path());
            let cli = Installation::fixture_cli(dir.path(), "0.1.1");
            u.checks = Some(Checks::start(move || {
                Ok((
                    Some(Release {
                        tag: "v2.0.0".into(),
                    }),
                    Some(cli.clone()),
                ))
            }));
            finish(&mut u, true, include);
            assert_eq!(
                std::fs::read(dir.path().join("tracti")).unwrap(),
                if include { b"new" } else { b"old" }
            );
            assert_eq!(u.action(), Some("Restart Now"));
            assert!(!u.take_restart());
            u.manual(include);
            assert!(u.take_restart());
            assert!(!u.take_restart());
        }
    }

    #[test]
    fn cli_catchup_has_no_desktop_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut u = Updates::fixture(dir.path());
        u.selection_changed(true, tracti_release::build_channel());
        finish(&mut u, false, true);
        u.available = Some(Release {
            tag: format!("v{}", tracti_release::VERSION),
        });
        assert_eq!(u.action(), Some("Update CLI and TUI"));
        u.manual(true);
        finish(&mut u, false, true);
        assert!(!u.take_restart());
        assert_eq!(std::fs::read(dir.path().join("tracti")).unwrap(), b"new");
        assert_eq!(
            std::fs::read(dir.path().join("tracti-desktop")).unwrap(),
            b"old"
        );
    }

    #[test]
    fn disabling_auto_update_cancels_a_queued_pair() {
        let dir = tempfile::tempdir().unwrap();
        let mut u = Updates::fixture(dir.path());
        finish(&mut u, false, true);
        u.available = Some(Release {
            tag: "v2.0.0".into(),
        });
        let (tx, result) = mpsc::channel();
        tx.send(Ok(Packages {
            desktop: Some(
                u.target
                    .as_ref()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .fixture_update(),
            ),
            cli: Some(u.cli.as_ref().unwrap().fixture_update()),
        }))
        .unwrap();
        u.download = Some(Download {
            manual: false,
            result,
        });
        u.set_auto(false);
        assert!(!u.poll(false, true));
        assert!(!u.take_restart());
        for file in ["tracti", "tracti-desktop"] {
            assert_eq!(std::fs::read(dir.path().join(file)).unwrap(), b"old");
        }
    }

    #[test]
    fn failed_download_keeps_retry_and_does_not_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut u = Updates::fixture(dir.path());
        finish(&mut u, false, true);
        u.available = Some(Release {
            tag: "v2.0.0".into(),
        });
        let (tx, result) = mpsc::channel();
        tx.send(Err(anyhow::anyhow!("bad package"))).unwrap();
        u.download = Some(Download {
            manual: true,
            result,
        });
        u.poll(false, true);
        assert!(u.status().contains("bad package"));
        assert_eq!(u.action(), Some("Update and Restart"));
        assert!(!u.take_restart());
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn relaunch_uses_the_installed_path_and_waits_for_the_parent() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let mut state = crate::State::new(None);
    state.updates = Updates::fixture(dir.path());
    state.settings_path = Some(dir.path().join("desktop.toml"));
    let exe = dir.path().join("tracti-desktop");
    assert!(state.updates.relaunch().is_err());
    state.updates.installed = Some(Release {
        tag: format!("v{}", tracti_release::VERSION),
    });
    std::fs::write(
        &exe,
        b"#!/bin/sh\ntest -s \"${0%/*}/desktop.restart.toml\" || exit 1\necho \"$RUNE_RELAUNCH_AFTER\" > \"$0.pid\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let writer = std::fs::OpenOptions::new().write(true).open(&exe).unwrap();
    let closer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(40));
        drop(writer);
    });
    crate::Restart::relaunch(&mut state).unwrap();
    closer.join().unwrap();
    let start = std::time::Instant::now();
    let pid = format!("{}\n", std::process::id());
    while std::fs::read_to_string(exe.with_extension("pid"))
        .ok()
        .as_ref()
        != Some(&pid)
    {
        assert!(
            start.elapsed().as_secs() < 3,
            "restarted app did not receive parent PID"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let path = state.settings_path.as_deref().unwrap();
    assert!(crate::Restart::take(path).is_some());
    crate::Restart::save(&state).unwrap();
    assert!(crate::Restart::take(path).is_none());
}

#[cfg(test)]
#[test]
fn changing_channel_discards_an_already_staged_manual_install() {
    let dir = tempfile::tempdir().unwrap();
    let mut u = Updates::fixture(dir.path());
    let staged = u
        .target
        .as_ref()
        .unwrap()
        .as_ref()
        .unwrap()
        .fixture_update();
    let (tx, result) = mpsc::channel();
    tx.send(Ok(Packages {
        desktop: Some(staged),
        cli: None,
    }))
    .unwrap();
    u.available = Some(Release {
        tag: "v2.0.0".into(),
    });
    u.download = Some(Download {
        manual: true,
        result,
    });
    u.selection_changed(false, UpdateChannel::Development);
    assert!(u.download.is_none() && u.available.is_none());
    u.poll(true, false);
    assert_eq!(
        std::fs::read(dir.path().join("tracti-desktop")).unwrap(),
        b"old"
    );
    assert!(!u.take_restart());
}
