//! Linux single-machine host. The database remains the only work queue.
//! An empty local datagram is just a hint to inspect it sooner.
use crate::{JobShutdown, Orchestrator};
use anyhow::{Result, ensure};
use serde::Deserialize;
use std::{
    fs,
    io::{self, ErrorKind},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{FileTypeExt, MetadataExt},
            net::UnixDatagram,
        },
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use tracti_model::{ApiError, api::ApiResult, jobs::*};

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
    // Synthetic worker policies must be rejected by a production binary.
    #[cfg(feature = "test-deadlines")]
    pub fixture_docker: bool,
    pub worker: WorkerPolicy,
    orchestrator: HostSettings,
    client: JobClientSettings,
}

impl Settings {
    pub(crate) fn retention(&self) -> u32 {
        self.orchestrator.retention_secs
    }
    pub fn load(config: &Path) -> Result<Self> {
        match fs::read_to_string(config) {
            Ok(text) => toml::from_str(&text).map_err(|_| anyhow::anyhow!("invalid jobs.toml")),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }
}

// Keep host policy and defaults separate from the scheduler contract.
#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct HostSettings {
    enabled: bool,
    allow_unspecified_listen: bool,
    listen: Vec<String>,
    controller_id: String,
    max_queued_per_submitter: u32,
    max_running_per_submitter: u32,
    bypass_limit: u32,
    max_launch_refusals: u32,
    retention_secs: u32,
    tick_ms: u32,
}

impl Default for HostSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_unspecified_listen: false,
            listen: Vec::new(),
            controller_id: String::new(),
            max_queued_per_submitter: 32,
            max_running_per_submitter: 4,
            bypass_limit: 3,
            max_launch_refusals: 3,
            retention_secs: 7 * 24 * 3600,
            tick_ms: 2000,
        }
    }
}

/// Reject unsupported local jobs before uploading or persisting them.
/// Linux limits individual exec strings to 32 pages including NUL. Leave
/// room for the mount prefix and worker path in generated Docker arguments.
pub fn validate_local(spec: &JobSpec) -> ApiResult<()> {
    const ARG: usize = 128 * 1024;
    if spec.resources.gpus != 0 {
        return Err(ApiError::invalid("GPU launches are not supported"));
    }
    if spec.command.iter().any(|a| a.len() >= ARG)
        || spec.image.len() >= ARG
        || spec
            .env
            .values()
            .iter()
            .any(|(k, v)| k.len() + 1 + v.len() >= ARG)
        || spec
            .secrets
            .iter()
            .any(|n| n.as_str().len() + 1 + MAX_CHUNK_BYTES as usize >= ARG)
        || spec.volumes.iter().any(|v| v.target.len() > 4095)
        || spec.outputs.len() > 4095
    {
        return Err(ApiError::invalid(
            "Docker argument exceeds Linux exec or path limit",
        ));
    }
    Ok(())
}

// Correct a restrictive umask on each new component before descending.
// Never change permissions on an existing directory, including a race.
pub(crate) fn create_private_dirs(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let missing: Vec<_> = path
        .ancestors()
        .take_while(|p| !p.as_os_str().is_empty() && !p.is_dir())
        .collect();
    for dir in missing.into_iter().rev() {
        match fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[derive(Clone)]
pub struct LocalJobs {
    root: PathBuf,
    settings: HostSettings,
    client: JobClientSettings,
}

impl LocalJobs {
    pub fn load(root: PathBuf, config: &Path) -> Result<Self> {
        let Settings {
            orchestrator: settings,
            client,
            ..
        } = Settings::load(config)?;
        ensure!(
            settings.tick_ms > 0,
            "orchestrator.tick_ms must be positive"
        );
        Ok(Self {
            root,
            settings,
            client,
        })
    }

    pub fn client_settings(&self) -> &JobClientSettings {
        &self.client
    }

    pub fn allow_unverified(&self) -> &[String] {
        &self.client.allow_unverified
    }
    pub fn remote(&self) -> Option<&str> {
        self.client.orchestrator.as_deref()
    }

    pub fn listen(&self) -> &[String] {
        &self.settings.listen
    }

    pub fn allow_unspecified_listen(&self) -> bool {
        self.settings.allow_unspecified_listen
    }

    pub fn enabled(&self) -> bool {
        self.settings.enabled
    }

    pub fn private_directory(&self) -> ApiResult<PathBuf> {
        // Keep the controller inside the private state tree protected from
        // volume mounts, alongside (and independent of) the worker journal.
        let dir = self.root.join("orchestrator");
        for path in [&self.root, &dir] {
            create_private_dirs(path).map_err(ApiError::internal)?;
            let meta = fs::symlink_metadata(path).map_err(ApiError::internal)?;
            if !meta.is_dir()
                || meta.uid() != rustix::process::geteuid().as_raw()
                || meta.mode() & 0o7777 != 0o700
            {
                return Err(ApiError::invalid(
                    "jobs state directory must be private (0700)",
                ));
            }
        }
        dir.canonicalize().map_err(ApiError::internal)
    }

    /// Opening a client does not acquire the scheduling lock.
    pub fn open(&self) -> ApiResult<Orchestrator> {
        self.open_with_shutdown(Arc::default())
    }

    pub fn open_with_shutdown(&self, shutdown: Arc<JobShutdown>) -> ApiResult<Orchestrator> {
        let s = &self.settings;
        if s.controller_id.trim().is_empty() || s.controller_id.contains('\0') {
            return Err(ApiError::invalid(
                "set orchestrator.controller_id in jobs.toml",
            ));
        }
        let dir = self.private_directory()?;
        let mut q = Orchestrator::open(
            &dir,
            OrchestratorSettings {
                controller_id: s.controller_id.clone(),
                max_queued_per_submitter: s.max_queued_per_submitter,
                max_running_per_submitter: s.max_running_per_submitter,
                bypass_limit: s.bypass_limit,
                max_launch_refusals: s.max_launch_refusals,
            },
            Default::default(),
            Arc::new(chrono::Utc::now),
        )?
        .with_retention(s.retention_secs);
        if q.nodes()?.iter().any(|node| {
            (node.ssh != "local" && !crate::process::ssh::valid(&node.ssh))
                || node.command.is_some()
        }) {
            return Err(ApiError::invalid("invalid stored jobs route"));
        }
        q.set_local(
            std::env::current_exe().map_err(ApiError::internal)?,
            shutdown,
        );
        Ok(q)
    }

    /// Another foreground run may own the lock only briefly. Keep a
    /// standby connection so the follower can take over without polling
    /// SQLite with new writable connections.
    pub fn foreground(&self) -> ApiResult<ForegroundHost> {
        self.foreground_with_shutdown(Arc::default())
    }

    /// Share the companion's stop signal from the very first exchange.
    pub fn foreground_with_shutdown(
        &self,
        shutdown: Arc<JobShutdown>,
    ) -> ApiResult<ForegroundHost> {
        if !self.enabled() {
            return Err(ApiError::invalid("set orchestrator.enabled in jobs.toml"));
        }
        let mut host = ForegroundHost {
            local: self.clone(),
            shutdown,
            standby: None,
            running: None,
        };
        host.poll()?;
        Ok(host)
    }

    pub fn start(&self) -> ApiResult<SchedulerHost> {
        if !self.enabled() {
            return Err(ApiError::invalid("set orchestrator.enabled in jobs.toml"));
        }
        SchedulerHost::start(
            self.open()?,
            Duration::from_millis(self.settings.tick_ms.into()),
        )
    }
}

pub struct ForegroundHost {
    local: LocalJobs,
    shutdown: Arc<JobShutdown>,
    standby: Option<Orchestrator>,
    running: Option<SchedulerHost>,
}

impl ForegroundHost {
    pub fn request_stop(&self) {
        if let Some(host) = &self.running {
            host.request_stop();
        }
    }

    pub fn owns_queue(&self) -> bool {
        self.running
            .as_ref()
            .and_then(|host| host.handle.as_ref())
            .is_some_and(|thread| !thread.is_finished())
    }

    pub fn poll(&mut self) -> ApiResult<()> {
        if self.owns_queue() || self.shutdown.is_stopped() {
            return Ok(());
        }
        if let Some(mut host) = self.running.take() {
            // Reap without signalling the shared shutdown. Never reuse
            // a queue whose scheduler panicked during a tick.
            if let Some(thread) = host.handle.take() {
                let _ = thread.join();
            }
            eprintln!("tracti jobs: scheduler exited, retrying takeover");
        }
        if self.standby.is_none() {
            self.standby = Some(self.local.open_with_shutdown(self.shutdown.clone())?);
        }
        let queue = self.standby.as_ref().unwrap();
        match queue.acquire() {
            Err(e) if e.kind == tracti_model::ApiErrorKind::Unavailable => return Ok(()),
            Err(e) => return Err(e),
            Ok(guard) => drop(guard),
        }
        self.running = Some(SchedulerHost::start(
            self.standby.take().unwrap(),
            Duration::from_millis(self.local.settings.tick_ms.into()),
        )?);
        Ok(())
    }
}

// CLI hosts are leaving the process. Give the scheduler a chance to
// commit pending transitions without waiting indefinitely on I/O. If
// detached, the thread still owns its queue lock until it actually exits.
impl Drop for ForegroundHost {
    fn drop(&mut self) {
        self.request_stop();
        if let Some(handle) = self.running.as_mut().and_then(|host| host.handle.take()) {
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            while !handle.is_finished() && std::time::Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

// Address through a short alias for the pinned directory. A long state
// path can exceed sockaddr_un even when the filesystem supports it.
fn endpoint<T>(dir: &Path, f: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    let dir = fs::File::open(dir)?;
    let name = format!("/proc/self/fd/{}/wake.sock", dir.as_raw_fd());
    f(Path::new(&name))
}

pub(crate) fn wake(dir: &Path) {
    let _ = endpoint(dir, |path| {
        let socket = UnixDatagram::unbound()?;
        socket.set_nonblocking(true)?;
        socket.send_to(&[], path)
    });
}

fn listen(dir: &Path, interval: Duration) -> io::Result<UnixDatagram> {
    endpoint(dir, |path| {
        // Only the scheduler lock owner can replace a stale endpoint.
        if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket()) {
            fs::remove_file(path)?;
        }
        let socket = UnixDatagram::bind(path)?;
        socket.set_read_timeout(Some(interval))?;
        Ok(socket)
    })
}

fn wait(socket: &UnixDatagram) -> io::Result<()> {
    if let Err(e) = socket.recv(&mut [0]) {
        if matches!(
            e.kind(),
            ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
        ) {
            return Ok(());
        }
        return Err(e);
    }
    socket.set_nonblocking(true)?;
    // Bound the drain so a continuous producer cannot starve the tick.
    for _ in 0..1024 {
        if socket.recv(&mut [0]).is_err() {
            break;
        }
    }
    socket.set_nonblocking(false)
}

// The listener and owner may be in different processes. Only the
// scheduler thread holds this exclusive lock. Background exchanges can
// outlive it and keep the separate queue ownership lock during takeover.
// Checking with a shared lock keeps concurrent checks from fooling each
// other, and a stale file after a process exit means nothing.
const READY: &str = "scheduler.ready";

pub(crate) fn check_scheduler(directory: &Path) -> ApiResult<()> {
    if let Ok(file) = fs::File::open(directory.join(READY))
        && matches!(file.try_lock_shared(), Err(fs::TryLockError::WouldBlock))
    {
        return Ok(());
    }
    Err(ApiError::unavailable(
        "scheduler stopped or ticks repeatedly failed, retry submission after recovery",
    ))
}

struct Readiness {
    file: fs::File,
    failures: u8,
}

impl Readiness {
    fn start(directory: &Path) -> io::Result<Self> {
        let file = fs::File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join(READY))?;
        file.lock()?;
        Ok(Self { file, failures: 0 })
    }

    fn record(&mut self, success: bool) -> io::Result<()> {
        // No wall-clock cutoff: a slow worker or a single failed tick
        // must not close admission.
        if success {
            if self.failures >= 2 {
                self.file.lock()?;
            }
            self.failures = 0;
        } else if self.failures < 2 {
            self.failures += 1;
            if self.failures == 2 {
                self.file.unlock()?;
            }
        }
        Ok(())
    }
}

impl Drop for Readiness {
    fn drop(&mut self) {
        // A forked child might still share this file description.
        let _ = self.file.unlock();
    }
}

pub struct SchedulerHost {
    directory: PathBuf,
    stop: Arc<JobShutdown>,
    handle: Option<JoinHandle<()>>,
}

impl SchedulerHost {
    pub fn start(queue: Orchestrator, interval: Duration) -> ApiResult<Self> {
        if interval.is_zero() {
            return Err(ApiError::invalid("tick interval must be positive"));
        }
        drop(queue.acquire()?);
        let directory = queue.directory.clone();
        let ready = Readiness::start(&directory).map_err(ApiError::internal)?;
        let socket = listen(&directory, interval).ok();
        let stop = queue.shutdown.clone();
        let shutdown = stop.clone();
        let handle = thread::Builder::new()
            .name("jobs-scheduler".into())
            .spawn(move || {
                let mut ready = ready;
                run_loop(&shutdown.stopped, socket.as_ref(), interval, || {
                    let result = queue.tick();
                    ready.record(result.is_ok()).map_err(ApiError::internal)?;
                    result
                });
                drop(ready);
                if socket.is_some() {
                    let _ = fs::remove_file(queue.directory.join("wake.sock"));
                }
            })
            .map_err(ApiError::internal)?;
        Ok(Self {
            directory,
            stop,
            handle: Some(handle),
        })
    }

    pub fn request_stop(&self) {
        self.stop.stop();
        wake(&self.directory);
        if let Some(handle) = &self.handle {
            handle.thread().unpark();
        }
    }
}

impl Drop for SchedulerHost {
    fn drop(&mut self) {
        if self.handle.is_none() {
            return;
        }
        self.request_stop();
        if let Some(handle) = self.handle.take()
            && handle.join().is_err()
        {
            eprintln!("tracti jobs: scheduler thread interrupted");
        }
    }
}

fn run_loop(
    stop: &AtomicBool,
    socket: Option<&UnixDatagram>,
    interval: Duration,
    mut tick: impl FnMut() -> ApiResult<()>,
) {
    let initial = Duration::from_millis(250);
    let mut delay = initial;
    while !stop.load(Ordering::Acquire) {
        if tick().is_err() {
            eprintln!("tracti jobs: scheduler tick failed, retrying");
            thread::park_timeout(delay);
            delay = (delay * 2).min(Duration::from_secs(30));
            continue;
        }
        delay = initial;
        if stop.load(Ordering::Acquire) {
            break;
        }
        if socket.is_none_or(|s| wait(s).is_err()) {
            thread::park_timeout(interval);
        }
    }
}

#[test]
fn private_wakeup_coalesces_and_a_blocked_path_preserves_polling() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("wake.sock");
    let socket = listen(dir.path(), Duration::from_secs(10)).unwrap();
    assert!(p.exists());
    for _ in 0..6 {
        wake(dir.path());
    }
    wait(&socket).unwrap();
    socket.set_nonblocking(true).unwrap();
    assert_eq!(
        socket.recv(&mut [0]).unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
    fs::remove_file(&p).unwrap();
    fs::create_dir(&p).unwrap();
    assert!(listen(dir.path(), Duration::from_secs(1)).is_err());
    let stop = AtomicBool::new(false);
    let mut n = 0;
    run_loop(&stop, None, Duration::from_millis(1), || {
        n += 1;
        stop.store(n == 2, Ordering::Release);
        Ok(())
    });
    assert_eq!(n, 2);
}

#[test]
fn failing_tick_is_retried_and_can_recover() {
    let socket = UnixDatagram::unbound().unwrap();
    let stop = AtomicBool::new(false);
    let mut n = 0;
    run_loop(&stop, Some(&socket), Duration::from_secs(1), || {
        n += 1;
        if n == 1 {
            return Err(ApiError::internal("synthetic failure"));
        }
        stop.store(true, Ordering::Release);
        Ok(())
    });
    assert_eq!(n, 2);
}

#[test]
fn stale_wakeup_is_replaced_even_with_a_long_state_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x".repeat(120));
    fs::create_dir(&path).unwrap();
    drop(listen(&path, Duration::from_secs(30)).unwrap());
    let socket = listen(&path, Duration::from_secs(30)).unwrap();
    wake(&path);
    socket.set_nonblocking(true).unwrap();
    assert_eq!(socket.recv(&mut [0]).unwrap(), 0);
}

#[test]
fn admission_ignores_a_single_failure_and_reopens_on_the_first_good_tick() {
    let dir = tempfile::tempdir().unwrap();
    let mut ready = Readiness::start(dir.path()).unwrap();
    for success in [true, false, true, false] {
        ready.record(success).unwrap();
        check_scheduler(dir.path()).unwrap();
    }
    for _ in 0..3 {
        ready.record(false).unwrap();
        assert!(check_scheduler(dir.path()).is_err());
    }
    ready.record(true).unwrap();
    check_scheduler(dir.path()).unwrap();
    drop(ready);
    assert!(check_scheduler(dir.path()).is_err());
}

#[test]
fn a_panicked_scheduler_is_reaped_without_stopping_the_listener() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jobs.toml");
    fs::write(&path, "[orchestrator]\ncontroller_id='test'\nenabled=true").unwrap();
    let local = LocalJobs::load(dir.path().join("state"), &path).unwrap();
    let directory = local.private_directory().unwrap();
    let queue = Orchestrator::open(
        &directory,
        OrchestratorSettings {
            controller_id: "test".into(),
            max_queued_per_submitter: 1,
            max_running_per_submitter: 1,
            bypass_limit: 1,
            max_launch_refusals: 1,
        },
        Default::default(),
        Arc::new(|| panic!("interrupted tick")),
    )
    .unwrap();
    let shutdown = queue.shutdown.clone();
    let mut host = ForegroundHost {
        local,
        shutdown: shutdown.clone(),
        standby: Some(queue),
        running: None,
    };
    host.poll().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while host.owns_queue() {
        assert!(std::time::Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    assert!(check_scheduler(&directory).is_err());
    host.poll().unwrap();
    assert!(host.owns_queue());
    assert!(!shutdown.is_stopped());
    check_scheduler(&directory).unwrap();
}
