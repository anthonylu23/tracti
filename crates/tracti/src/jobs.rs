//! No usage engine, sync, scans, or CLI-selected controller settings here.
mod credentials;
mod fetch;
mod follow;
mod submit;
mod tls;
use crate::render;
use anyhow::{Context, Result, ensure};
use std::sync::Arc;
use std::{
    io::{self, BufRead, Read, Write},
    path::PathBuf,
};
use submit::Input;
use tracti_client::jobs_config::{self, clean};
use tracti_jobs::{DockerWorker, JobShutdown, LocalJobs, TransportError, Worker};
use tracti_model::jobs::*;

#[derive(clap::Subcommand, Debug)]
pub enum Action {
    /// Queue a job, uploading its snapshot first.
    Submit(Input),
    /// Show the resolved job, hashes and eligible workers.
    Plan(Input),
    /// Run here in the foreground. Ctrl-C requests cancellation.
    Run {
        #[command(flatten)]
        input: Input,
        #[arg(long, required = true)]
        local: bool,
    },
    /// Reserved compute and queue wait by project and node.
    Stats {
        /// Look back from now (e.g. 24h, 7d, today, all).
        #[arg(long, default_value = "7d")]
        since: String,
    },
    /// List queued, active and finished jobs.
    List {
        /// Include these states only (repeatable).
        #[arg(long="state",value_parser=parse_state)]
        states: Vec<JobState>,
        /// Keep only this many recently finished jobs.
        #[arg(long)]
        finished_limit: Option<u32>,
        #[arg(long)]
        newest_first: bool,
    },
    /// Show a job, its attempts and event history.
    Show { id: u64 },
    /// Read retained container logs.
    Logs {
        id: u64,
        #[arg(long, short)]
        follow: bool,
        /// Emit exact bytes even when stdout is a terminal.
        #[arg(long, conflicts_with = "json")]
        raw: bool,
    },
    /// Request cancellation and stop a running container.
    Cancel { id: u64 },
    /// Wait for a terminal job state and return its exit status.
    Wait { id: u64 },
    /// Download retained outputs and verify available digests.
    Fetch {
        id: u64,
        #[arg(long)]
        to: Option<PathBuf>,
        /// Maximum total download size across the manifest.
        #[arg(long,default_value="10GiB",value_parser=Resources::parse_size)]
        max_size: u64,
        #[arg(long)]
        force: bool,
    },
    /// Collect a finished job and remove it from the queue.
    Rm { id: u64 },
    /// List enrolled nodes or edit enrollment.
    Nodes {
        #[command(subcommand)]
        action: Option<NodeAction>,
    },
    /// Pause new placements.
    Drain { node: String },
    /// Allow placement again.
    Resume { node: String },
    /// Resolve an uncertain attempt, written JOB.NUMBER.
    ResolveLost {
        #[arg(value_parser=parse_attempt)]
        attempt: AttemptId,
        /// Give up proof of termination on an unreachable worker. Work may continue.
        #[arg(long)]
        force: bool,
        #[arg(long)]
        yes: bool,
    },
    /// Answer worker protocol requests on stdin until EOF.
    Agent {
        #[arg(long)]
        forced: bool,
        #[arg(long, requires = "forced")]
        state: Option<PathBuf>,
    },
    /// Show this machine's worker identity, policy and runtime probes.
    Worker {
        #[command(subcommand)]
        action: Option<WorkerAction>,
    },
    /// Save credentials for a specific orchestrator.
    Remote {
        #[command(subcommand)]
        action: RemoteAction,
    },
    /// Create or print this orchestrator's registration line (bearer and certificate pin).
    Token {
        #[arg(long)]
        rotate: bool,
        /// Replace the TLS identity while the jobs listener is stopped.
        #[arg(long)]
        rotate_tls: bool,
    },
    /// Create or print the public half of this orchestrator's dedicated SSH key.
    Key,
}

#[derive(clap::Subcommand, Debug)]
pub enum WorkerAction {
    /// Print one restricted authorized_keys line. Optional --config and --state must be absolute.
    Authorize {
        public_key: String,
        #[arg(long)]
        state: Option<PathBuf>,
    },
}

#[derive(clap::Subcommand, Debug)]
pub enum RemoteAction {
    /// Read one registration line from redirected stdin and save it for this exact endpoint.
    Add { url: String },
}

#[derive(clap::Subcommand, Debug)]
pub enum NodeAction {
    /// Actively probe the workers (requires fresh authorization).
    Probe,
    /// Enroll a local worker or a remote worker over SSH.
    Add {
        #[arg(default_value = "local")]
        name: String,
        #[arg(long, conflicts_with = "ssh")]
        local: bool,
        #[arg(long, value_name = "USER@HOST")]
        ssh: Option<String>,
    },
    /// Remove the routing entry. Worker ownership is unchanged.
    Remove { name: String },
}

fn parse_state(text: &str) -> Result<JobState, String> {
    serde_json::from_value(serde_json::Value::String(text.into()))
        .map_err(|_| "invalid job state".into())
}

fn parse_attempt(text: &str) -> Result<AttemptId, String> {
    let (job, n) = text
        .split_once('.')
        .or_else(|| text.split_once(':'))
        .ok_or("expected JOB.NUMBER")?;
    Ok(AttemptId {
        job: JobId(job.parse().map_err(|_| "invalid job")?),
        number: n.parse().map_err(|_| "invalid attempt")?,
    })
}

fn config_path() -> Result<PathBuf> {
    jobs_config::config_path().context("cannot determine worker settings directory")
}

fn state_path() -> Result<PathBuf> {
    jobs_config::state_path().context("cannot determine worker data directory")
}

// Jobs are an optional companion. Even opening its database can block
// on another writer, so keep all initialization off the HTTP runtime.
pub struct Companion {
    stop: Arc<JobShutdown>,
    wake: std::sync::mpsc::Sender<()>,
    finished: std::sync::mpsc::Receiver<()>,
}
impl Drop for Companion {
    fn drop(&mut self) {
        self.stop.stop();
        let _ = self.wake.send(());
        // Initialization itself can be stuck behind a database writer.
        let _ = self
            .finished
            .recv_timeout(std::time::Duration::from_secs(2));
    }
}
fn companion(
    stop: Arc<JobShutdown>,
    wake: std::sync::mpsc::Receiver<()>,
    routes: tracti_server::JobPublisher,
) -> Result<()> {
    let config = config_path()?;
    if config
        .symlink_metadata()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    {
        return Ok(());
    }
    ensure!(config.is_file(), "cannot read jobs.toml as a regular file");
    let local = LocalJobs::load(state_path()?, &config)?;
    if !local.enabled() {
        return Ok(());
    }
    let dir = local.private_directory()?;
    let addresses = routes.addresses(local.listen(), local.allow_unspecified_listen());
    let identity = if addresses.is_empty() || stop.is_stopped() {
        None
    } else {
        tls::load(&dir).inspect_err(|_| {
            eprintln!(
                "tracti jobs: missing or invalid TLS identity. Check private state and run tracti jobs token, then restart serve"
            );
        }).ok()
    };
    // A queued shutdown message interrupts either retry loop.
    let retry = || {
        matches!(
            wake.recv_timeout(std::time::Duration::from_millis(500)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ) && !stop.is_stopped()
    };
    // Keep the serving handle private until a scheduler owns the queue
    // or has a standby connection ready to take over.
    let open = || -> tracti_model::api::ApiResult<_> {
        let api = identity
            .as_ref()
            .map(|_| local.open_with_shutdown(stop.clone()))
            .transpose()?;
        let host = local.foreground_with_shutdown(stop.clone())?;
        Ok((api, host))
    };
    let mut warned = false;
    let (api, mut host) = loop {
        if stop.is_stopped() {
            return Ok(());
        }
        match open() {
            Ok(handles) => break handles,
            Err(err) if err.kind == tracti_model::ApiErrorKind::Unavailable => {
                if !warned {
                    eprintln!("tracti jobs: queue busy, retrying startup in background");
                    warned = true;
                }
            }
            Err(err) => return Err(err.into()),
        }
        if !retry() {
            return Ok(());
        }
    };
    if stop.is_stopped() {
        return Ok(());
    }
    if !host.owns_queue() {
        eprintln!("tracti jobs: another scheduler owns this jobs.db, retrying in background");
    }
    let _published = identity.zip(api).map(|(identity, api)| {
        let token = dir.join(credentials::TOKEN);
        routes.publish(addresses, identity, Arc::new(api.serving()), move || {
            tracti_client::JobToken::read(&token)
                .ok()
                .map(|t| *t.as_bytes())
        })
    });
    // Keep the listener available for existing jobs even if restarting
    // the owner takes several attempts.
    let mut warned = false;
    while retry() {
        match host.poll() {
            Ok(()) => warned = false,
            Err(_) if !warned => {
                eprintln!("tracti jobs: scheduler takeover failed, retrying");
                warned = true;
            }
            Err(_) => {}
        }
    }
    Ok(())
}

pub fn scheduler(routes: tracti_server::JobPublisher) -> Result<Option<Companion>> {
    let stop = Arc::new(JobShutdown::default());
    let (wake, receive) = std::sync::mpsc::channel();
    let stopped = stop.clone();
    let (done, finished) = std::sync::mpsc::channel();
    let worker = std::thread::Builder::new()
        .name("jobs-companion".into())
        .spawn(move || {
            if let Err(err) = companion(stopped, receive, routes) {
                eprintln!("tracti jobs: scheduler disabled ({err})");
            }
            let _ = done.send(());
        });
    Ok(match worker {
        Ok(_) => Some(Companion {
            stop,
            wake,
            finished,
        }),
        Err(_) => {
            eprintln!("tracti jobs: cannot start scheduler thread");
            None
        }
    })
}

pub fn run(
    action: &Action,
    json: bool,
    config_arg: Option<&std::path::Path>,
    remote: Option<&str>,
) -> Result<i32> {
    if let Action::Agent {
        forced: true,
        state,
    } = action
    {
        let worker = DockerWorker::locked(state.clone(), config_arg.map(Into::into))?;
        serve(&worker, io::stdin().lock(), io::stdout().lock())?;
        return Ok(0);
    }
    if let Action::Worker {
        action: Some(WorkerAction::Authorize { public_key, state }),
    } = action
    {
        return line(
            json,
            &credentials::authorize(public_key, config_arg, state.as_deref())?,
        );
    }
    configured(action, json, remote, config_path()?, state_path)
}

fn line(json: bool, text: &str) -> Result<i32> {
    print(json, &text, |s| println!("{s}")).map(|_| 0)
}

fn configured(
    action: &Action,
    json: bool,
    remote: Option<&str>,
    config: PathBuf,
    state: impl FnOnce() -> Result<PathBuf>,
) -> Result<i32> {
    if let Action::Remote {
        action: RemoteAction::Add { url },
    } = action
    {
        tracing::trace!("saving orchestrator credential");
        credentials::save_remote(url, &config)?;
        print(json, &(), |_| println!("Saved orchestrator credential"))?;
        return Ok(0);
    }
    if matches!(action, Action::Token { .. } | Action::Key) {
        let dir = LocalJobs::load(state()?, &config)?.private_directory()?;
        return match action {
            Action::Token { rotate, rotate_tls } => {
                tracing::trace!("preparing jobs registration line");
                credentials::token(&dir, *rotate, *rotate_tls, |line| {
                    let mut out = io::stdout().lock();
                    if json {
                        serde_json::to_writer(&mut out, line)?;
                        writeln!(out)?;
                    } else {
                        writeln!(out, "{line}")?;
                        writeln!(
                            io::stderr(),
                            "tracti jobs: allow a moment for the server to recognize a new or rotated token"
                        )?;
                    }
                    Ok(out.flush()?)
                })?;
                Ok(0)
            }
            _ => line(json, &credentials::key(&dir)?),
        };
    }
    if !matches!(action, Action::Agent { .. } | Action::Worker { .. }) {
        if !matches!(action, Action::Run { .. }) {
            let settings = jobs_config::load(&config)?;
            if let Some(url) = settings.endpoint(remote) {
                let api = jobs_config::open_remote(&config, url, &settings)?;
                if !json {
                    eprintln!("tracti jobs: orchestrator {}", api.base_url());
                }
                return client(None, &api, action, json, Some(&api));
            }
        }
        let local = LocalJobs::load(state()?, &config)?;
        if !json || matches!(action, Action::Run { .. }) {
            eprintln!("tracti jobs: local orchestrator");
        }
        let shutdown = Arc::new(JobShutdown::default());
        let api = local.open_with_shutdown(shutdown.clone())?;
        let result = client(Some((&local, &shutdown)), &api, action, json, None);
        // A reusable SSH session may be idle on its own thread.
        shutdown.stop();
        return result;
    }
    let worker = DockerWorker::new(state()?, config);
    match action {
        Action::Agent { .. } => serve(&worker, io::stdin().lock(), io::stdout().lock())?,
        Action::Worker { .. } => {
            let status = worker.status()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
                return Ok(0);
            }
            let caps = status.capabilities;
            println!("Enabled  {}", yes(Some(caps.enabled)));
            println!("Worker   {}", clean(&caps.worker_id));
            println!(
                "Controller  {}",
                clean(status.controller_id.as_deref().unwrap_or("(none)"))
            );
            println!(
                "Pool  {} CPUs, {}, {} reserved",
                caps.pool.cpus,
                size(caps.pool.memory),
                size(caps.reserve)
            );
            println!(
                "Volumes  {}",
                caps.volumes
                    .keys()
                    .map(|s| clean(s))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            println!("Docker usable  {}", yes(Some(caps.docker)));
            println!("Free memory  {}", size(status.evidence.free_memory));
            println!(
                "NVIDIA runtime registered  {}",
                yes(status.nvidia_runtime_registered)
            );
            for d in status.evidence.devices {
                println!(
                    "{}  VRAM free/total {} / {}  outside CUDA {}",
                    clean(&d.uuid),
                    optional_size(d.free_vram),
                    optional_size(d.total_vram),
                    yes(d.outside_cuda)
                );
            }
        }
        _ => unreachable!(),
    }
    Ok(0)
}

fn serve(worker: &dyn Worker, mut input: impl BufRead, mut output: impl Write) -> Result<()> {
    let mut frame = Vec::new();
    loop {
        frame.clear();
        let bytes = input
            .by_ref()
            .take(MAX_FRAME_BYTES as u64 + 1)
            .read_until(b'\n', &mut frame)?;
        if bytes == 0 {
            return Ok(());
        }
        if frame.last() == Some(&b'\n') {
            frame.pop();
        } else if bytes > MAX_FRAME_BYTES {
            input.skip_until(b'\n')?;
        }
        let mut request_id = 0;
        let result = if frame.len() <= MAX_FRAME_BYTES
            && let Ok(request) = serde_json::from_slice::<AgentRequest>(&frame)
        {
            request_id = request.request_id;
            worker.call(request)
        } else {
            Err(TransportError::InvalidFrame)
        };
        let response = result.unwrap_or_else(|error| {
            tracing::warn!(?error, "jobs agent exchange failed");
            AgentResponse {
                worker_now: None,
                protocol: JOBS_AGENT_PROTOCOL,
                request_id,
                reply: match error {
                    TransportError::InvalidFrame => AgentReply::Invalid,
                    TransportError::NotSent
                    | TransportError::Lost
                    | TransportError::Unreachable => {
                        AgentReply::Refused(PendingReason::Unreachable)
                    }
                },
            }
        });
        serde_json::to_writer(&mut output, &response)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
}

fn print<T: serde::Serialize>(json: bool, response: &T, human: impl FnOnce(&T)) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(response)?);
    } else {
        human(response);
    }
    Ok(())
}

fn size(bytes: u64) -> String {
    for (scale, unit) in [
        (1u64 << 40, "TiB"),
        (1 << 30, "GiB"),
        (1 << 20, "MiB"),
        (1 << 10, "KiB"),
    ] {
        if bytes >= scale {
            return if bytes.is_multiple_of(scale) {
                format!("{} {unit}", bytes / scale)
            } else {
                format!("{:.1} {unit}", bytes as f64 / scale as f64)
            };
        }
    }
    format!("{bytes} B")
}
fn optional_size(bytes: Option<u64>) -> String {
    bytes.map(size).unwrap_or_else(|| "unknown".into())
}
fn yes(v: Option<bool>) -> &'static str {
    match v {
        Some(true) => "yes",
        Some(false) => "no",
        None => "unknown",
    }
}
fn time(t: chrono::DateTime<chrono::Utc>) -> String {
    t.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}
fn words(r: impl serde::Serialize) -> String {
    // Use the same names as the API, with word boundaries for people.
    serde_json::to_value(r)
        .unwrap()
        .as_str()
        .unwrap()
        .replace('_', " ")
}
fn outcomes<T: serde::Serialize>(counts: &std::collections::BTreeMap<T, u64>) -> String {
    counts
        .iter()
        .map(|(state, n)| format!("{n} {}", words(state)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn show_stats(stats: &JobStats) {
    for (label, groups) in [("project", &stats.projects), ("node", &stats.nodes)] {
        let mut table = render::table(&[
            label,
            "core-hours",
            "GiB-hours",
            "GPU-hours",
            "queued (s)",
            "jobs",
            "attempts",
        ]);
        for (name, t) in groups {
            table.add_row([
                clean(name),
                format!("{:.4}", t.core_hours),
                format!("{:.4}", t.memory_gib_hours),
                format!("{:.4}", t.gpu_hours),
                format!("{:.3}", t.queue_wait_ms as f64 / 1000.),
                outcomes(&t.jobs),
                outcomes(&t.attempts),
            ]);
        }
        render::right(&mut table, 1);
        println!("{table}");
    }
}

fn jobs(items: &[Job]) {
    rows(items.iter().map(|job| {
        (
            job,
            job.summary.as_ref().and_then(|s| s.last_attempt.as_ref()),
        )
    }));
}
fn rows<'a>(items: impl Iterator<Item = (&'a Job, Option<&'a Attempt>)>) {
    let mut table = render::table(&["id", "name", "state", "project", "node", "exit", "pending"]);
    for (j, a) in items {
        let spec = &j.resolved.spec;
        table.add_row([
            j.id.0.to_string(),
            clean(&spec.name),
            format!("{:?}", j.state),
            clean(spec.project.as_deref().unwrap_or(&j.context.project)),
            a.map(|a| clean(&a.node)).unwrap_or_default(),
            a.and_then(|a| a.exit.as_ref())
                .map(|e| e.code.to_string())
                .unwrap_or_default(),
            match j.summary.as_deref() {
                Some(s) if s.removal_requested => "removal".into(),
                Some(s) if s.resolution_requested.is_some() => "resolution".into(),
                Some(s) if s.cancel_requested => "cancellation".into(),
                _ => j.pending.map(words).unwrap_or_default(),
            },
        ]);
    }
    println!("{table}");
}
fn summary(resolved: &ResolvedJob) {
    let spec = &resolved.spec;
    println!(
        "Job         {}   {:?} priority",
        clean(&spec.name),
        spec.priority
    );
    println!("Image       {}", clean(&spec.image));
    println!(
        "Command     {}",
        spec.command
            .iter()
            .map(|s| clean(s))
            .collect::<Vec<_>>()
            .join(" ")
    );
    println!(
        "Resources   {} CPUs, {} memory, {} shared memory",
        spec.resources.cpus,
        size(spec.resources.memory),
        size(spec.resources.shm_bytes())
    );
    println!("Outputs     {}", clean(&spec.outputs));
    if let Some(a) = &resolved.artifact {
        println!(
            "Commit      {}   dirty {}",
            clean(&a.git_commit),
            yes(Some(a.dirty))
        );
        println!("Snapshot    {}", clean(&a.sha256));
    } else {
        println!("Source      image only");
    }
    println!("Job digest  {}", clean(&resolved.digest));
}
fn show(detail: &JobDetail) {
    rows(std::iter::once((&detail.job, detail.attempts.last())));
    summary(&detail.job.resolved);
    println!("Submitted   {}", time(detail.job.submitted_at));
    let collection: String = match detail.collection {
        Collection::Collected => "collected".into(),
        Collection::Retained => "retained".into(),
        Collection::OutputCleanupFailed { errno } => format!(
            "cleanup failed{}, retry pending",
            errno.map(|n| format!(" (errno {n})")).unwrap_or_default()
        ),
    };
    println!("Collection  {collection}");
    if detail.removal_requested {
        println!("Removal pending worker cleanup");
    }
    if detail.resolution_requested.is_some() {
        println!("Loss resolution pending worker fence");
    }
    for a in &detail.attempts {
        println!(
            "Attempt {}.{}  {}  {:?}",
            a.id.job.0,
            a.id.number,
            clean(&a.node),
            a.state
        );
        println!("  Dispatched  {}", time(a.dispatched_at));
        if matches!(
            a.state,
            AttemptState::Cancelled | AttemptState::ManuallyLost | AttemptState::ForcedLost
        ) && a.execution() == Execution::Unknown
        {
            println!("  Execution unknown");
        }
        if let Some(t) = a.started_at {
            println!("  Started     {}", time(t));
        }
        if let Some(e) = &a.exit {
            println!(
                "  Finished    {}   exit {}   OOM {}",
                time(e.finished_at),
                e.code,
                if e.oom { "yes" } else { "unknown" }
            );
        }
        if let Some(r) = a.refusal {
            println!("  Refused     {}", words(r));
        }
        if a.fence_pending {
            println!("  Worker fence pending");
        }
    }
    println!("Recent events");
    for e in &detail.events[detail.events.len().saturating_sub(10)..] {
        if let Some(evidence) = &e.loss_evidence {
            println!("  Loss evidence  {}", describe(evidence));
        }
        println!(
            "  {}  {:?}  {}",
            time(e.at),
            e.state,
            e.reason.map(words).unwrap_or_default()
        );
    }
}

fn inventory_age(elapsed: chrono::TimeDelta) -> String {
    // Up to 5 seconds ahead is ordinary drift, as in the desktop app.
    if elapsed < -chrono::TimeDelta::seconds(5) {
        "inventory (clock skew)".into()
    } else {
        format!("inventory {}s ago", elapsed.num_seconds().max(0))
    }
}

#[test]
fn inventory_age_allows_five_seconds_of_clock_skew() {
    for ms in [-60_000, -6000, -5001] {
        assert_eq!(
            inventory_age(chrono::TimeDelta::milliseconds(ms)),
            "inventory (clock skew)"
        );
    }
    for (ms, seconds) in [
        (-5000, 0),
        (-1000, 0),
        (-1, 0),
        (0, 0),
        (1, 0),
        (999, 0),
        (1000, 1),
    ] {
        assert_eq!(
            inventory_age(chrono::TimeDelta::milliseconds(ms)),
            format!("inventory {seconds}s ago")
        );
    }
}

fn nodes(items: &[JobNode]) {
    let mut table = render::table(&[
        "name",
        "worker",
        "CPU held/pool",
        "memory held/pool",
        "GPU held/pool",
        "observed",
        "reachable",
        "enabled",
        "enrolled",
        "protocol",
        "Docker",
        "NVIDIA registered",
        "draining",
        "blocked",
        "last contact",
    ]);
    for n in items {
        let p = n.probe.as_ref();
        table.add_row([
            clean(&n.name),
            clean(&n.worker_id),
            format!(
                "{}/{}",
                n.reserved
                    .as_ref()
                    .map(|r| r.cpus.to_string())
                    .unwrap_or_else(|| "?".into()),
                n.capacity
                    .as_ref()
                    .map(|c| c.cpus.to_string())
                    .unwrap_or_else(|| "?".into())
            ),
            format!(
                "{}/{}",
                n.reserved
                    .as_ref()
                    .map(|r| tracti_view::jobs::size(r.memory))
                    .unwrap_or_else(|| "?".into()),
                n.capacity
                    .as_ref()
                    .map(|c| tracti_view::jobs::size(c.memory))
                    .unwrap_or_else(|| "?".into())
            ),
            format!(
                "{}/{}",
                n.reserved
                    .as_ref()
                    .map(|r| r.devices.len().to_string())
                    .unwrap_or_else(|| "?".into()),
                n.capacity
                    .as_ref()
                    .map(|c| c.gpus.iter().filter(|g| g.in_pool).count().to_string())
                    .unwrap_or_else(|| "?".into())
            ),
            match p {
                Some(NodeProbe {
                    observed_at: Some(at),
                    ..
                }) => inventory_age(chrono::Utc::now() - *at),
                Some(_) => "live".into(),
                None => "unknown".into(),
            },
            yes(p.map(|p| p.reachable)).to_string(),
            yes(p.and_then(|p| p.enabled)).to_string(),
            yes(p.and_then(|p| p.enrolled)).to_string(),
            match p.and_then(|p| p.protocol) {
                Some(v) if v != JOBS_AGENT_PROTOCOL => format!("{v} incompatible"),
                Some(v) => v.to_string(),
                None => "unknown".into(),
            },
            yes(p.and_then(|p| p.docker)).to_string(),
            yes(p.and_then(|p| p.nvidia_runtime_registered)).to_string(),
            yes(Some(n.draining)).to_string(),
            if n.fence_pending {
                "fence pending".into()
            } else {
                n.blocked.map(words).unwrap_or_default()
            },
            n.last_contact.map(time).unwrap_or_default(),
        ]);
    }
    println!("{table}");
    for n in items {
        if let Some(p) = &n.probe {
            if let Some(message) = &p.diagnostic {
                println!("{}  {}", clean(&n.name), clean(message));
            }
            if p.tailscale_ssh {
                println!("{}  {}", clean(&n.name), NodeProbe::TAILSCALE_NOTICE);
            }
        }
    }
}

fn describe(e: &LossEvidence) -> &'static str {
    match e {
        LossEvidence::ConnectionRefused => "TCP connection refused",
        LossEvidence::NetworkUnreachable => "TCP destination unreachable",
        LossEvidence::ConnectionTimeout => "TCP connection timed out",
        LossEvidence::NameUnresolved => "SSH destination name did not resolve",
        LossEvidence::HostKeyFailure => "SSH host-key verification failed",
        LossEvidence::AuthenticatedTimeout => "authenticated SSH probe timed out without a reply",
        LossEvidence::TransportUnreachable => "worker transport reported unreachable",
    }
}
fn confirm(api: &dyn JobsApi, a: AttemptId, force: bool) -> Result<Option<LossEvidence>> {
    let mut expected = None;
    if force {
        eprintln!(
            "Forced loss requires a fresh failed probe (connection failure, timeout or host-key failure). It gives up proof that the worker stopped this attempt. The container may still be running. It may still execute or write outputs. The job will be marked lost without retry. The worker stays blocked until a fence is confirmed."
        );
        let evidence = api.loss_evidence(a)?;
        eprintln!(
            "Evidence: {}. A timeout proves only that no answer arrived.",
            describe(&evidence)
        );
        expected = Some(evidence);
    } else {
        eprintln!("Stop and fence this attempt, then mark the job lost without retry.");
    }
    eprint!("Resolve {}.{}? [y/N] ", a.job.0, a.number);
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    ensure!(
        matches!(line.trim().to_ascii_lowercase().as_str(), "yes" | "y"),
        "aborted"
    );
    Ok(expected)
}

fn client(
    local: Option<(&LocalJobs, &JobShutdown)>,
    api: &dyn JobsApi,
    action: &Action,
    json: bool,
    remote: Option<&tracti_client::JobsClient>,
) -> Result<i32> {
    let job = |j: Job| print(json, &j, |j| jobs(std::slice::from_ref(j)));
    let node = |n: JobNode| print(json, &n, |n| nodes(std::slice::from_ref(n)));
    match action {
        Action::Plan(input) => {
            let plan = api.plan(&input.prepare(api, false, None, remote)?)?;
            print(json, &plan, |p| {
                summary(&p.resolved);
                for n in &p.candidates {
                    println!("{}  eligible", clean(n));
                }
                for (n, r) in &p.excluded {
                    println!("{}  excluded, {}", clean(n), words(*r));
                }
                if let Some(r) = p.pending {
                    println!("Pending  {}", words(r));
                }
            })?;
        }
        Action::Submit(input) => job(api.submit(&input.prepare(api, true, None, remote)?)?)?,
        Action::Run { input, .. } => {
            let name = api
                .nodes()?
                .into_iter()
                .find(|n| n.ssh == "local")
                .context("enroll this machine with tracti jobs nodes add")?
                .name;
            let request = input.prepare(api, true, Some(&name), None)?;
            let interrupted = Arc::new(std::sync::atomic::AtomicBool::new(false));
            signal_hook::flag::register(signal_hook::consts::SIGINT, interrupted.clone())?;
            let (local, shutdown) = local.context("foreground jobs require the local queue")?;
            let host = local.foreground()?;
            let j = api.submit(&request)?;
            eprintln!("tracti jobs: following job {}", j.id.0);
            return follow::run(api, j.id, json, &interrupted, host, shutdown);
        }
        Action::Stats { since } => {
            let query = JobStatsQuery {
                since: crate::time::parse_since(since, chrono::Utc::now())?,
                until: None,
            };
            print(json, &api.stats(&query)?, show_stats)?;
        }
        Action::List {
            states,
            finished_limit,
            newest_first,
        } => {
            let items = api.list_filtered(&JobListQuery {
                states: states.clone(),
                finished_limit: *finished_limit,
                newest_first: *newest_first,
            })?;
            print(json, &items, |items| jobs(items))?;
        }
        Action::Show { id } => print(json, &api.get(JobId(*id))?, show)?,
        Action::Cancel { id } => {
            let result = api.cancel(JobId(*id))?;
            if !json && result.state == JobState::CancelRequested {
                println!(
                    "Cancellation pending. Run the scheduler and check jobs wait {id} or jobs show {id}."
                );
            }
            job(result)?;
        }
        Action::Wait { id } => return follow::wait(api, JobId(*id), json),
        Action::Logs { id, follow, raw } => {
            return follow::logs(api, JobId(*id), json, *follow, *raw);
        }
        Action::Fetch {
            id,
            to,
            force,
            max_size,
        } => {
            let target = to
                .clone()
                .unwrap_or_else(|| PathBuf::from(format!("job-{id}")));
            let manifest = fetch::download(api, JobId(*id), &target, *force, *max_size)?;
            print(json, &manifest, |m| {
                println!(
                    "Fetched {} files to {}",
                    m.files.len(),
                    clean(&target.to_string_lossy())
                )
            })?;
        }
        Action::Rm { id } => {
            api.remove(JobId(*id))?;
            print(json, &(), |_| {
                if remote.is_some() {
                    println!(
                        "Removal requested. Check jobs show {id} for pending cleanup. The entry disappears after confirmation."
                    )
                } else {
                    println!("Removed job {id}")
                }
            })?;
        }
        Action::Drain { node: name } => node(api.drain(name)?)?,
        Action::Resume { node: name } => node(api.resume(name)?)?,
        Action::Nodes { action } => match action {
            None => print(json, &api.nodes()?, |items| nodes(items))?,
            Some(NodeAction::Probe) => print(json, &api.probe_nodes()?, |items| nodes(items))?,
            Some(NodeAction::Add { name, ssh, .. }) => {
                node(api.add_node(&JobNodeInput {
                    name: name.clone(),
                    ssh: ssh.clone().unwrap_or_else(|| "local".into()),
                    command: None,
                })?)?;
            }
            Some(NodeAction::Remove { name }) => {
                api.remove_node(name)?;
                print(json, &(), |_| println!("Removed node {}", clean(name)))?;
            }
        },
        Action::ResolveLost {
            attempt,
            force,
            yes,
        } => {
            let expected = if !yes {
                confirm(api, *attempt, *force)?
            } else {
                None
            };
            let result = if let Some(evidence) = expected {
                api.confirm_loss(*attempt, evidence)?
            } else if *force {
                api.force_resolve_lost(*attempt)?
            } else {
                api.resolve_lost(*attempt)?
            };
            if !json && remote.is_some() && !*force {
                println!("Loss resolution pending worker fence. Check jobs wait or jobs show.");
            }
            job(result)?;
        }
        Action::Agent { .. }
        | Action::Worker { .. }
        | Action::Remote { .. }
        | Action::Key
        | Action::Token { .. } => {
            unreachable!()
        }
    }
    Ok(0)
}

#[test]
fn remote_client_does_not_resolve_local_state() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("jobs.toml");
    let url = "https://127.0.0.1:7879";
    std::fs::write(&config, format!("[client]\norchestrator='{url}'")).unwrap();
    for selected in [None, Some(url)] {
        let err = configured(
            &Action::List {
                states: vec![],
                finished_limit: None,
                newest_first: false,
            },
            true,
            selected,
            config.clone(),
            || anyhow::bail!("no local state"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("no credential saved"), "{err}");
    }
}
