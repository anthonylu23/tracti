//! Linux single-machine host. The database remains the only work queue.
//! An empty local datagram is just a hint to inspect it sooner.
use crate::{Orchestrator, ProcessWorker, input::sha256};
use anyhow::{Result, ensure};
use serde::Deserialize;
use std::{
    fs,
    io::{self, ErrorKind},
    os::{
        linux::net::SocketAddrExt,
        unix::{
            fs::{DirBuilderExt, MetadataExt},
            net::{SocketAddr, UnixDatagram},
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
    pub worker: WorkerPolicy,
    orchestrator: HostSettings,
}

impl Settings {
    pub fn load(config: &Path) -> Result<Self> {
        match fs::read_to_string(config) {
            Ok(text) => toml::from_str(&text).map_err(|_| anyhow::anyhow!("invalid jobs.toml")),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }
}

// Keep host policy and defaults separate from the scheduler contract.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct HostSettings {
    enabled: bool,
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
        return Err(ApiError::invalid("GPU launches arrive in phase 3"));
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

pub struct LocalJobs {
    root: PathBuf,
    settings: HostSettings,
}

impl LocalJobs {
    pub fn load(root: PathBuf, config: &Path) -> Result<Self> {
        let settings = Settings::load(config)?.orchestrator;
        ensure!(
            settings.tick_ms > 0,
            "orchestrator.tick_ms must be positive"
        );
        Ok(Self { root, settings })
    }

    pub fn enabled(&self) -> bool {
        self.settings.enabled
    }

    /// Opening a client does not acquire the scheduling lock.
    pub fn open(&self) -> ApiResult<Orchestrator> {
        let s = &self.settings;
        if s.controller_id.trim().is_empty() || s.controller_id.contains('\0') {
            return Err(ApiError::invalid(
                "set orchestrator.controller_id in jobs.toml",
            ));
        }
        // Keep the controller inside the private state tree protected from
        // volume mounts, alongside (and independent of) the worker journal.
        let dir = self.root.join("orchestrator");
        for path in [&self.root, &dir] {
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(path)
                .map_err(ApiError::internal)?;
            let meta = fs::symlink_metadata(path).map_err(ApiError::internal)?;
            if !meta.is_dir()
                || meta.uid() != rustix::process::geteuid().as_raw()
                || meta.mode() & 0o077 != 0
            {
                return Err(ApiError::invalid("jobs state directory must be private"));
            }
        }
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
        if q.nodes()?
            .iter()
            .any(|node| node.ssh != "local" || node.command.is_some())
        {
            return Err(ApiError::invalid("remote nodes arrive in phase 3"));
        }
        q.local = Some(Arc::new(ProcessWorker::local(
            std::env::current_exe().map_err(ApiError::internal)?,
        )));
        Ok(q)
    }

    /// Another foreground run may own the lock only briefly. Keep a
    /// standby connection so the follower can take over without polling
    /// SQLite with new writable connections.
    pub fn foreground(&self) -> ApiResult<ForegroundHost> {
        if !self.enabled() {
            return Err(ApiError::invalid("set orchestrator.enabled in jobs.toml"));
        }
        let mut host = ForegroundHost {
            standby: Some(self.open()?),
            running: None,
            interval: Duration::from_millis(self.settings.tick_ms.into()),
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
    standby: Option<Orchestrator>,
    running: Option<SchedulerHost>,
    interval: Duration,
}

impl ForegroundHost {
    pub fn poll(&mut self) -> ApiResult<()> {
        let Some(queue) = &self.standby else {
            return Ok(());
        };
        match queue.acquire() {
            Err(e) if e.kind == tracti_model::ApiErrorKind::Unavailable => return Ok(()),
            Err(e) => return Err(e),
            Ok(guard) => drop(guard),
        }
        self.running = Some(SchedulerHost::start(
            self.standby.take().unwrap(),
            self.interval,
        )?);
        Ok(())
    }
}

fn address(dir: &Path) -> io::Result<SocketAddr> {
    let hash = sha256(dir.as_os_str().as_encoded_bytes());
    SocketAddr::from_abstract_name(format!("tracti-jobs-{hash}"))
}

pub(crate) fn wake(dir: &Path) {
    let send = || -> io::Result<()> {
        let socket = UnixDatagram::unbound()?;
        socket.set_nonblocking(true)?;
        socket.send_to_addr(&[], &address(dir)?)?;
        Ok(())
    };
    // No listener or an already full queue needs no further action.
    let _ = send();
}

pub struct SchedulerHost {
    directory: PathBuf,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SchedulerHost {
    pub fn start(queue: Orchestrator, interval: Duration) -> ApiResult<Self> {
        if interval.is_zero() {
            return Err(ApiError::invalid("tick interval must be positive"));
        }
        drop(queue.acquire()?);
        let directory = queue.directory.clone();
        let socket = UnixDatagram::bind_addr(&address(&directory).map_err(ApiError::internal)?)
            .map_err(ApiError::internal)?;
        socket
            .set_read_timeout(Some(interval))
            .map_err(ApiError::internal)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let handle = thread::Builder::new()
            .name("jobs-scheduler".into())
            .spawn(move || {
                run_loop(&stopped, &socket, || queue.tick());
            })
            .map_err(ApiError::internal)?;
        Ok(Self {
            directory,
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for SchedulerHost {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        wake(&self.directory);
        if let Some(handle) = self.handle.take() {
            handle.thread().unpark();
            if handle.join().is_err() {
                eprintln!("tracti jobs: scheduler thread interrupted");
            }
        }
    }
}

fn run_loop(stop: &AtomicBool, socket: &UnixDatagram, mut tick: impl FnMut() -> ApiResult<()>) {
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
        if let Err(e) = socket.recv(&mut [0])
            && !matches!(
                e.kind(),
                ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
            )
        {
            thread::park_timeout(delay);
        }
    }
}

#[test]
fn failing_tick_is_retried_and_can_recover() {
    let socket = UnixDatagram::unbound().unwrap();
    let stop = AtomicBool::new(false);
    let mut n = 0;
    run_loop(&stop, &socket, || {
        n += 1;
        if n == 1 {
            return Err(ApiError::internal("synthetic failure"));
        }
        stop.store(true, Ordering::Release);
        Ok(())
    });
    assert_eq!(n, 2);
}
