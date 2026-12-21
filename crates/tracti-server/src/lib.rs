//! `tracti-server`: `tracti serve`, the optional read-only HTTP API.
//!
//! Nothing needs it: every machine answers from its own store, pulling its
//! peers over SSH (`tracti-sync`). It exists for interfaces that cannot run
//! `tracti` themselves (a web UI, a phone) and for `tracti --remote URL`. It
//! - serves the read API (`GET /v1/usage`, `/v1/tree`, …; paths in
//!   [`tracti_model::api::routes`]);
//! - keeps its store fresh: scans this machine's logs when they change and
//!   refreshes prices, pulls its `[[peers]]` and polls plan meters periodically;
//! - streams changes over server-sent events (`GET /v1/events`).
//!
//! It listens on this machine's tailnet addresses and 127.0.0.1. Callers
//! are identified with Tailscale WhoIs ([`tracti_engine::tailnet::whois`]):
//! only nodes owned by an allowed login may call. Loopback callers are
//! trusted. See `docs/dev/architecture.md`.

mod auth;
mod http;
mod jobs;
pub use jobs::JobRoutes;

pub use auth::{Access, Gate, Identify, decide, is_loopback};
pub use http::{Failure, Qs, SSE_KEEP_ALIVE, ServerState, router, serve_on, status_of};

use anyhow::Context;
use chrono::Utc;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;
use tracti_engine::{Engine, EngineOptions, SharedEngine, tailnet};
use tracti_model::api::routes;
use tracti_model::{DataSource, UpdateEvent, UpdateKind};
use tracti_sync::PeerConfig;

const DRAIN: Duration = Duration::from_secs(2);

/// How to run the server.
#[derive(Debug, Clone)]
pub struct ServeOptions {
    pub engine: EngineOptions,
    /// Addresses to listen on. Empty: this machine's tailnet addresses and
    /// 127.0.0.1 on [`tracti_model::api::routes::DEFAULT_PORT`].
    pub listen: Vec<SocketAddr>,
    /// Tailscale logins allowed to call. Empty: this node's own owner.
    pub allow_logins: Vec<String>,
    /// Scan this machine's logs at least this often (file changes trigger
    /// a scan sooner).
    pub scan_interval: Duration,
    /// Peers to pull from, and how often.
    pub peers: Vec<PeerConfig>,
    pub pull_interval: Duration,
    /// Refresh prices daily. Poll plan usage after each pull, at most
    /// every `[meters] min_interval_secs`.
    pub poll_meters: bool,
}

impl Default for ServeOptions {
    fn default() -> Self {
        ServeOptions {
            engine: EngineOptions::default(),
            listen: Vec::new(),
            allow_logins: Vec::new(),
            scan_interval: Duration::from_secs(60),
            peers: Vec::new(),
            pull_interval: Duration::from_secs(60),
            poll_meters: true,
        }
    }
}

/// Run the server until interrupted (blocks; owns its tokio runtime).
pub fn serve(opts: ServeOptions) -> anyhow::Result<()> {
    serve_with_background(opts, || Ok(()))
}

/// Start a companion only once every listener has bound. Drop its guard
/// as shutdown starts, including while HTTP connections are draining.
pub fn serve_with_background<G>(
    opts: ServeOptions,
    start: impl FnOnce() -> anyhow::Result<G>,
) -> anyhow::Result<()> {
    serve_with_jobs(opts, |_| start())
}

/// Give the optional companion a publication slot after bind. It can take
/// its time opening jobs.db without delaying any usage endpoint.
pub fn serve_with_jobs<G>(
    opts: ServeOptions,
    start: impl FnOnce(JobRoutes) -> anyhow::Result<G>,
) -> anyhow::Result<()> {
    let me = tailnet::self_node();
    // Without explicit addresses the server is for the tailnet: if
    // Tailscale is not up, say so rather than quietly serving loopback only.
    if opts.listen.is_empty() && me.as_ref().is_none_or(|n| n.ips.is_empty()) {
        anyhow::bail!(
            "Tailscale is not running (or has no addresses); start it, or pass --listen 127.0.0.1:{} to serve this machine only",
            routes::DEFAULT_PORT
        );
    }
    let listen = if opts.listen.is_empty() {
        default_listen(me.as_ref())
    } else {
        opts.listen.clone()
    };
    let allowed: Vec<String> = if opts.allow_logins.is_empty() {
        me.as_ref()
            .and_then(|n| n.login.clone())
            .into_iter()
            .collect()
    } else {
        opts.allow_logins.clone()
    };
    if allowed.is_empty() {
        eprintln!(
            "tracti serve: warning: no Tailscale login to allow (Tailscale unavailable and no --allow-login): only local callers will be accepted"
        );
    }

    let mut engine = Engine::open(opts.engine.clone()).context("opening the database")?;
    engine.set_source(DataSource::Server);
    // Pulls and meter polls wait on the network: they get their own
    // connection so API calls never queue behind them.
    let puller = if opts.peers.is_empty() && !opts.poll_meters {
        None
    } else {
        Some(Engine::open(opts.engine.clone()).context("opening the database")?)
    };
    let machine = engine.machine().to_string();
    let engine_host = engine.hostname().to_string();
    let db = engine.db_path().display().to_string();
    let mut hosts: Vec<String> = me.iter().map(|n| n.name.clone()).collect();
    hosts.push(engine_host.clone());
    let jobs = JobRoutes::production(&listen, engine_host.clone());
    let state = ServerState::new(SharedEngine::new(engine), Gate::tailscale(allowed.clone()))
        .with_hosts(hosts)
        .with_jobs(jobs.clone());

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the async runtime")?;
    let result = rt.block_on(async move {
        let mut listeners = Vec::new();
        for addr in &listen {
            let l = tokio::net::TcpListener::bind(addr)
                .await
                .with_context(|| format!("cannot listen on {addr}"))?;
            listeners.push(l);
        }
        let background = start(jobs)?;
        let addrs: Vec<String> = listeners
            .iter()
            .zip(&listen)
            .map(|(listener, fallback)| listener.local_addr().unwrap_or(*fallback).to_string())
            .collect();
        eprintln!(
            "tracti serve: {machine} serving {db} on {} (allowed: {}; pulling from {} peer(s))",
            addrs.join(", "),
            if allowed.is_empty() {
                "local callers only".to_string()
            } else {
                allowed.join(", ")
            },
            opts.peers.len()
        );

        let scanner = tokio::spawn(scan_own_machine(state.clone(), opts.scan_interval));
        let sampler = tokio::spawn(sample_own_machine(
            state.clone(),
            tracti_sync::background::SAMPLE_EVERY,
        ));
        let pulls = puller.map(|e| {
            tokio::spawn(pull_peers(
                state.clone(),
                e,
                opts.peers.clone(),
                opts.pull_interval,
                opts.poll_meters,
            ))
        });
        let servers: Vec<_> = listeners
            .into_iter()
            .map(|l| tokio::spawn(serve_on(l, state.clone())))
            .collect();
        let signals = state.clone();
        tokio::spawn(async move {
            shutdown_signal().await;
            eprintln!("tracti serve: shutting down");
            signals.shutdown();
        });

        let serving = async {
            let mut result = Ok(());
            for s in servers {
                if let Err(e) = s.await.context("server task failed")? {
                    state.shutdown();
                    result = Err(anyhow::Error::from(e).context("server failed"));
                }
            }
            result
        };
        tokio::pin!(serving);
        let served = tokio::select! {
            _ = state.stopped() => None,
            result = &mut serving => Some(result),
        };
        state.shutdown();
        drop(background);
        // Stop waiting for all listeners and background tasks together.
        // Dropping the owned runtime closes any remaining connections.
        let deadline = tokio::time::Instant::now() + DRAIN;
        let result = match served {
            Some(result) => result,
            None => tokio::time::timeout_at(deadline, serving)
                .await
                .unwrap_or(Ok(())),
        };
        let _ = tokio::time::timeout_at(deadline, async {
            let _ = scanner.await;
            let _ = sampler.await;
            if let Some(p) = pulls {
                let _ = p.await;
            }
        })
        .await;
        result
    });
    // The file watcher may be mid-wait on a blocking thread; don't wait for it.
    rt.shutdown_timeout(Duration::from_secs(2));
    result
}

/// Pull from every peer now and then every `interval`, until shutdown;
/// publishes an [`UpdateKind::Pull`] event per peer that delivered rows.
/// With `poll_meters`, refreshes stale prices before pulling and polls
/// stale meters afterwards. Publishes an [`UpdateKind::Scan`] event for
/// repriced rows or new meter readings.
pub async fn pull_peers(
    state: ServerState,
    engine: Engine,
    peers: Vec<PeerConfig>,
    interval: Duration,
    poll_meters: bool,
) {
    let stopped = state.stopped();
    tokio::pin!(stopped);
    let mut engine = Some(engine);
    loop {
        let Some(mut e) = engine.take() else { break };
        let p = peers.clone();
        let done = tokio::task::spawn_blocking(move || {
            let prices = poll_meters.then(|| e.poll_pricing(false));
            let r = if p.is_empty() {
                Ok(Vec::new())
            } else {
                tracti_sync::pull(
                    &mut e,
                    &p,
                    &tracti_sync::Ssh::default(),
                    &tracti_sync::PullOptions::default(),
                )
            };
            let polled = poll_meters.then(|| e.poll_meters(false));
            (e, r, polled, prices)
        });
        match done.await {
            Ok((e, r, polled, prices)) => {
                match prices {
                    Some(Ok(report)) if report.repriced > 0 => state.publish(UpdateEvent {
                        kind: UpdateKind::Scan,
                        machine: e.machine().to_string(),
                        rows: report.repriced,
                        at: Utc::now(),
                    }),
                    Some(Err(err)) => tracing::warn!("price poll failed: {err:#}"),
                    _ => {}
                }
                match polled {
                    Some(Ok(report)) => {
                        for (account, code) in &report.errors {
                            tracing::warn!("plan meter {account}: {code}");
                        }
                        if report.stored() > 0 {
                            state.publish(UpdateEvent {
                                kind: UpdateKind::Scan,
                                machine: e.machine().to_string(),
                                rows: report.stored(),
                                at: Utc::now(),
                            });
                        }
                    }
                    Some(Err(err)) => tracing::warn!("meter poll failed: {err:#}"),
                    None => {}
                }
                engine = Some(e);
                match r {
                    Ok(reports) => {
                        for r in reports.into_iter().filter(|r| r.rows > 0) {
                            state.publish(UpdateEvent {
                                kind: UpdateKind::Pull,
                                machine: r.machine.unwrap_or(r.peer),
                                rows: r.rows,
                                at: Utc::now(),
                            });
                        }
                    }
                    Err(e) => tracing::warn!("pull failed: {e:#}"),
                }
            }
            Err(e) => {
                tracing::warn!("pull task failed: {e}");
                break;
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(interval.max(Duration::from_secs(1))) => {}
            _ = &mut stopped => break,
        }
    }
}

/// This machine's tailnet addresses plus 127.0.0.1, on the default port.
fn default_listen(me: Option<&tailnet::SelfNode>) -> Vec<SocketAddr> {
    let mut ips: Vec<IpAddr> = match me {
        Some(n) if !n.ips.is_empty() => n.ips.clone(),
        _ => {
            eprintln!(
                "tracti serve: warning: Tailscale is not available; listening on 127.0.0.1 only"
            );
            Vec::new()
        }
    };
    ips.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
    ips.dedup();
    ips.into_iter()
        .map(|ip| SocketAddr::new(ip, routes::DEFAULT_PORT))
        .collect()
}

/// Ctrl-C, or SIGTERM on Unix (service managers).
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    {
        let term = async {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut s) => {
                    s.recv().await;
                }
                Err(_) => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            _ = ctrl_c => {}
            _ = term => {}
        }
    }
    #[cfg(not(unix))]
    ctrl_c.await;
}

/// Scan this machine's agent logs now, then whenever its log files change
/// (after a 2 s settle) and at least every `interval`, until shutdown.
pub async fn scan_own_machine(state: ServerState, interval: Duration) {
    let roots = state.engine().lock().roots().clone();
    let mut watcher = Some(tracti_sync::watch::Watcher::for_roots(&roots));
    let stopped = state.stopped();
    tokio::pin!(stopped);
    loop {
        scan_once(&state).await;
        let Some(mut w) = watcher.take() else { break };
        let wait = tokio::task::spawn_blocking(move || {
            w.wait(Duration::from_secs(2), interval.max(Duration::from_secs(1)));
            w
        });
        tokio::select! {
            w = wait => match w {
                Ok(w) => watcher = Some(w),
                Err(e) => {
                    tracing::warn!("file watcher failed: {e}");
                    break;
                }
            },
            _ = &mut stopped => break,
        }
    }
}

/// Sample this machine's resources now and then every `interval`, until
/// shutdown. Publishes nothing: clients showing them reload on a timer.
pub async fn sample_own_machine(state: ServerState, interval: Duration) {
    let stopped = state.stopped();
    tokio::pin!(stopped);
    let mut sampler = Some(tracti_collect::system::Sampler::new());
    loop {
        let Some(mut s) = sampler.take() else { break };
        let engine = state.engine().clone();
        let done = tokio::task::spawn_blocking(move || {
            let sample = s.sample();
            if let Err(e) = engine.lock().record_system(&sample) {
                tracing::debug!("storing a resource sample: {e:#}");
            }
            s
        });
        match done.await {
            Ok(s) => sampler = Some(s),
            Err(e) => {
                tracing::warn!("resource sampling failed: {e}");
                break;
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(interval.max(Duration::from_secs(1))) => {}
            _ = &mut stopped => break,
        }
    }
}

/// One incremental scan of this machine's logs; publishes an
/// [`UpdateKind::Scan`] event when it stored something.
pub async fn scan_once(state: &ServerState) {
    let engine = state.engine().clone();
    let report = match tokio::task::spawn_blocking(move || engine.lock().scan(false)).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            tracing::warn!("scan failed: {e:#}");
            return;
        }
        Err(e) => {
            tracing::warn!("scan task failed: {e}");
            return;
        }
    };
    if !report.errors.is_empty() {
        tracing::warn!("{} log file(s) could not be read", report.errors.len());
        for e in &report.errors {
            tracing::debug!("scan error: {e}");
        }
    }
    let rows = report.events + report.sessions + report.meter_readings;
    if rows > 0 {
        tracing::debug!(
            machine = report.machine,
            events = report.events,
            sessions = report.sessions,
            meters = report.meter_readings,
            "scanned own logs"
        );
        state.publish(UpdateEvent {
            kind: UpdateKind::Scan,
            machine: report.machine,
            rows,
            at: Utc::now(),
        });
    }
}
