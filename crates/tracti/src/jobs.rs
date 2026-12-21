//! No usage engine, sync, scans, or CLI-selected controller settings here.
mod credentials;
mod fetch;
mod follow;
mod submit;
use crate::render;
use anyhow::{Context, Result, ensure};
use std::sync::Arc;
use std::{
    io::{self, BufRead, Read, Write},
    path::PathBuf,
};
use submit::Input;
use tracti_jobs::LocalJobs;
use tracti_jobs::{DockerWorker, TransportError, Worker};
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
    /// Create or print this orchestrator's HTTP credential.
    Token {
        #[arg(long)]
        rotate: bool,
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
    /// Read one token from redirected stdin and save it for this exact endpoint.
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

fn path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|p| !p.is_empty())
        .map(Into::into)
}

fn paths() -> Result<(PathBuf, PathBuf)> {
    let config = path("TRACTI_JOBS_CONFIG")
        .or_else(|| {
            tracti_engine::config::default_config_path().map(|p| p.with_file_name("jobs.toml"))
        })
        .context("cannot determine worker settings directory")?;
    let root = path("TRACTI_JOBS_STATE")
        .or_else(|| tracti_engine::config::default_db_path().map(|p| p.with_file_name("worker")))
        .context("cannot determine worker data directory")?;
    Ok((root, config))
}

// Jobs are an optional companion. Even opening its database can block
// on another writer, so keep all initialization off the HTTP runtime.
pub struct Companion {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: std::thread::Thread,
    finished: std::sync::mpsc::Receiver<()>,
}
impl Drop for Companion {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        self.thread.unpark();
        // Initialization itself can be stuck behind a database writer.
        let _ = self
            .finished
            .recv_timeout(std::time::Duration::from_secs(2));
    }
}
fn companion(
    stop: Arc<std::sync::atomic::AtomicBool>,
    routes: tracti_server::JobRoutes,
) -> Result<()> {
    let (root, config) = paths()?;
    if !config.try_exists()? {
        anyhow::bail!("missing jobs.toml");
    }
    ensure!(config.is_file(), "cannot read jobs.toml as a regular file");
    let local = LocalJobs::load(root, &config)?;
    if !local.enabled() {
        return Ok(());
    }
    let token = local.private_directory()?.join(credentials::TOKEN);
    let api = Arc::new(local.open_with_shutdown(stop.clone())?.serving());
    if !routes.enable(
        api,
        move || {
            tracti_client::JobToken::read(&token)
                .ok()
                .map(|t| *t.as_bytes())
        },
        local.allow_unspecified_listen(),
    ) {
        eprintln!("tracti jobs: routes disabled on unspecified listen address");
    }
    let mut host = local.foreground_with_shutdown(stop.clone())?;
    if !host.owns_queue() {
        eprintln!("tracti jobs: another scheduler owns this jobs.db, retrying in background");
    }
    while !stop.load(std::sync::atomic::Ordering::Acquire) {
        if host.owns_queue() {
            std::thread::park();
        } else {
            std::thread::park_timeout(std::time::Duration::from_millis(500));
            if !stop.load(std::sync::atomic::Ordering::Acquire) {
                host.poll()?;
            }
        }
    }
    Ok(())
}

pub fn scheduler(routes: tracti_server::JobRoutes) -> Result<Option<Companion>> {
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = stop.clone();
    let (done, finished) = std::sync::mpsc::channel();
    let worker = std::thread::Builder::new()
        .name("jobs-companion".into())
        .spawn(move || {
            if let Err(err) = companion(stopped, routes) {
                eprintln!("tracti jobs: scheduler disabled ({err})");
            }
            let _ = done.send(());
        });
    Ok(match worker {
        Ok(thread) => Some(Companion {
            stop,
            thread: thread.thread().clone(),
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
    let line = |text: &str| print(json, &text, |s| println!("{s}")).map(|_| 0);
    if let Action::Worker {
        action: Some(WorkerAction::Authorize { public_key, state }),
    } = action
    {
        return line(&credentials::authorize(
            public_key,
            config_arg,
            state.as_deref(),
        )?);
    }
    let (root, config) = paths()?;
    if let Action::Remote {
        action: RemoteAction::Add { url },
    } = action
    {
        credentials::save_remote(url, &config)?;
        print(json, &(), |_| println!("Saved orchestrator credential"))?;
        return Ok(0);
    }
    if matches!(action, Action::Token { .. } | Action::Key) {
        let dir = LocalJobs::load(root, &config)?.private_directory()?;
        return match action {
            Action::Token { rotate } => line(credentials::token(&dir, *rotate)?.expose()),
            _ => line(&credentials::key(&dir)?),
        };
    }
    if !matches!(action, Action::Agent { .. } | Action::Worker { .. }) {
        let local = LocalJobs::load(root, &config)?;
        if !matches!(action, Action::Run { .. })
            && let Some(url) = remote.or(local.remote())
        {
            let api = tracti_client::JobsClient::configured(
                url,
                &config,
                local.allow_unverified(),
                tracti_engine::tailnet::tailscale_bin().as_deref(),
            )?;
            if !json {
                eprintln!("tracti jobs: orchestrator {}", api.base_url());
            }
            return client(&local, &api, action, json, Some(&api));
        }
        if !json || matches!(action, Action::Run { .. }) {
            eprintln!("tracti jobs: local orchestrator");
        }
        return client(&local, &local.open()?, action, json, None);
    }
    let worker = DockerWorker::new(root, config);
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
            println!("Worker   {}", caps.worker_id);
            println!(
                "Controller  {}",
                status
                    .controller_id
                    .as_deref()
                    .unwrap_or("(none)")
                    .escape_default()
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
                    .map(|s| s.escape_default().to_string())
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
                    d.uuid.escape_default(),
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
fn reason(r: PendingReason) -> String {
    // Use the same names as the API, with word boundaries for people.
    serde_json::to_value(r)
        .unwrap()
        .as_str()
        .unwrap()
        .replace('_', " ")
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
            spec.name.escape_default().to_string(),
            format!("{:?}", j.state),
            spec.project
                .as_deref()
                .unwrap_or(&j.context.project)
                .escape_default()
                .to_string(),
            a.map(|a| a.node.escape_default().to_string())
                .unwrap_or_default(),
            a.and_then(|a| a.exit.as_ref())
                .map(|e| e.code.to_string())
                .unwrap_or_default(),
            match j.summary.as_deref() {
                Some(s) if s.removal_requested => "removal".into(),
                Some(s) if s.resolution_requested.is_some() => "resolution".into(),
                Some(s) if s.cancel_requested => "cancellation".into(),
                _ => j.pending.map(reason).unwrap_or_default(),
            },
        ]);
    }
    println!("{table}");
}
fn summary(resolved: &ResolvedJob) {
    let spec = &resolved.spec;
    println!(
        "Job         {}   {:?} priority",
        spec.name.escape_default(),
        spec.priority
    );
    println!("Image       {}", spec.image.escape_default());
    println!(
        "Command     {}",
        spec.command
            .iter()
            .map(|s| s.escape_default().to_string())
            .collect::<Vec<_>>()
            .join(" ")
    );
    println!(
        "Resources   {} CPUs, {} memory, {} shared memory",
        spec.resources.cpus,
        size(spec.resources.memory),
        size(spec.resources.shm_bytes())
    );
    println!("Outputs     {}", spec.outputs.escape_default());
    if let Some(a) = &resolved.artifact {
        println!(
            "Commit      {}   dirty {}",
            a.git_commit.escape_default(),
            yes(Some(a.dirty))
        );
        println!("Snapshot    {}", a.sha256.escape_default());
    } else {
        println!("Source      image only");
    }
    println!("Job digest  {}", resolved.digest.escape_default());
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
            a.node.escape_default(),
            a.state
        );
        println!("  Dispatched  {}", time(a.dispatched_at));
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
            println!("  Refused     {}", reason(r));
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
            e.reason.map(reason).unwrap_or_default()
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
            n.name.escape_default().to_string(),
            n.worker_id.escape_default().to_string(),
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
                    .map(|c| c.gpus.len().to_string())
                    .unwrap_or_else(|| "?".into())
            ),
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
                n.blocked.map(reason).unwrap_or_default()
            },
            n.last_contact.map(time).unwrap_or_default(),
        ]);
    }
    println!("{table}");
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
    local: &LocalJobs,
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
                    println!("{}  eligible", n.escape_default());
                }
                for (n, r) in &p.excluded {
                    println!("{}  excluded, {}", n.escape_default(), reason(*r));
                }
                if let Some(r) = p.pending {
                    println!("Pending  {}", reason(r));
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
            let host = local.foreground()?;
            let j = api.submit(&request)?;
            eprintln!("tracti jobs: following job {}", j.id.0);
            return follow::run(api, j.id, json, &interrupted, host);
        }
        Action::Stats { since } => {
            let query = JobStatsQuery {
                since: crate::time::parse_since(since, chrono::Utc::now())?,
                until: None,
            };
            print(json, &api.stats(&query)?, |stats| {
                for (label, groups) in [("Project", &stats.projects), ("Node", &stats.nodes)] {
                    println!(
                        "{label}    core-hours    GiB-hours    GPU-hours    queued (s)    jobs    attempts"
                    );
                    for (name, t) in groups {
                        println!(
                            "{}    {:.4}    {:.4}    {:.4}    {:.3}    {:?}    {:?}",
                            name.escape_default(),
                            t.core_hours,
                            t.memory_gib_hours,
                            t.gpu_hours,
                            t.queue_wait_ms as f64 / 1000.,
                            t.jobs,
                            t.attempts
                        );
                    }
                }
            })?;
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
        Action::Logs { id, follow, raw } => follow::logs(api, JobId(*id), json, *follow, *raw)?,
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
                println!("Fetched {} files to {target:?}", m.files.len())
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
                print(json, &(), |_| {
                    println!("Removed node {}", name.escape_default())
                })?;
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
