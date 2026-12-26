//! Command-line interface. Each read command maps to one `TractiApi` call.

use crate::{render, time};
use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;
use tracti_engine::{Config, Engine, EngineOptions};
use tracti_model::api::RangeQuery;
use tracti_model::{
    AllocWindow, AllocationInput, AllocationKey, Bucket, CheckQuery, Dim, EfficiencyQuery,
    ForecastQuery, Limit, MeterHistoryQuery, MiscQuery, NodeId, SessionQuery, TractiApi, TreeQuery,
    UsageQuery,
};

#[derive(Parser, Debug)]
#[command(name = "tracti", version = tracti_release::VERSION, about = "Usage tracker and allocator for agentic coding tools", long_about = None)]
pub struct Cli {
    /// Print the raw API response as JSON.
    #[arg(long, global = true)]
    pub json: bool,
    /// Database path (default: $TRACTI_DB or ~/.local/share/tracti/tracti.db).
    #[arg(long, global = true, value_name = "PATH")]
    pub db: Option<PathBuf>,
    /// Config path (default: $TRACTI_CONFIG or ~/.config/tracti/config.toml).
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// Do not scan local agent logs before answering.
    #[arg(long, global = true)]
    pub no_scan: bool,
    /// Do not pull from peers before answering (show what was pulled last).
    #[arg(long, global = true)]
    pub no_pull: bool,
    /// Skip price and plan-usage polls and the TUI's release checks.
    #[arg(long, global = true)]
    pub no_poll: bool,
    /// Machine name to record usage under (default: config, else the Tailscale name, else hostname).
    #[arg(long, global = true)]
    pub machine: Option<String>,
    /// Use a remote server for usage (http://box2:7878) or a registered HTTPS endpoint for jobs (https://box2:7879).
    #[arg(long, global = true, value_name = "URL")]
    pub remote: Option<String>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Args, Debug, Clone)]
pub struct Range {
    /// How far back: 30m, 24h, 7d, 2w, today, all.
    #[arg(long, default_value = "7d", conflicts_with = "from")]
    pub since: String,
    /// Start (YYYY-MM-DD local, or RFC 3339).
    #[arg(long)]
    pub from: Option<String>,
    /// End, exclusive (YYYY-MM-DD local, or RFC 3339).
    #[arg(long)]
    pub to: Option<String>,
}

impl Range {
    fn resolve(&self) -> Result<RangeQuery> {
        let now = chrono::Utc::now();
        let from = match &self.from {
            Some(f) => Some(time::parse_instant(f)?),
            None => time::parse_since(&self.since, now)?,
        };
        let to = self.to.as_deref().map(time::parse_instant).transpose()?;
        Ok(RangeQuery { from, to })
    }
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Submit, follow and manage CPU jobs locally or on a remote orchestrator.
    #[cfg(target_os = "linux")]
    Jobs {
        #[command(subcommand)]
        action: crate::jobs::Action,
    },
    /// Read new data from local agent logs (incremental).
    Scan {
        /// Forget scan positions and re-read every log (safe; nothing is double counted).
        #[arg(long)]
        full: bool,
    },
    /// Usage and API-equivalent cost, grouped and filtered.
    Usage {
        /// Group by: provider, account, machine, project, session, model,
        /// branch, tag, pane (comma separated). By tag, a request counts
        /// under each of its tags.
        #[arg(
            long,
            short = 'b',
            value_delimiter = ',',
            default_value = "provider,project"
        )]
        by: Vec<Dim>,
        /// Only usage under these nodes, e.g. proj:github.com/me/repo,
        /// provider:codex, tag:team (and tags below it), pane:block:… (repeatable).
        #[arg(long, short = 'f')]
        filter: Vec<NodeId>,
        /// Bucket over time: hour, day, week.
        #[arg(long)]
        bucket: Option<Bucket>,
        /// Show at most this many rows.
        #[arg(long)]
        limit: Option<usize>,
        #[command(flatten)]
        range: Range,
    },
    /// Sessions, with subagent usage rolled into their parent.
    Sessions {
        /// Only sessions active in the last 10 minutes.
        #[arg(long)]
        live: bool,
        /// List subagent and continuation sessions separately.
        #[arg(long)]
        children: bool,
        #[arg(long, short = 'f')]
        filter: Vec<NodeId>,
        #[arg(long, default_value_t = 25)]
        limit: usize,
        #[command(flatten)]
        range: Range,
    },
    /// One session with its descendants' usage, e.g. `tracti session sess:claude:<id>`.
    Session { id: NodeId },
    /// The usage tree: account → project → session → subagents.
    Tree {
        /// Root the tree at a node: account, project, machine, session,
        /// provider, tag or pane.
        #[arg(long)]
        root: Option<NodeId>,
        /// Levels to show below the root (accounts=1, projects=2, sessions=3, …).
        #[arg(long, default_value_t = 2)]
        depth: usize,
        /// Children to show per node before collapsing the rest.
        #[arg(long, default_value_t = 8)]
        top: usize,
        #[command(flatten)]
        range: Range,
    },
    /// Projects by usage.
    Projects {
        /// List working directories outside any repository instead (each
        /// is its own `dir:` project until a `[[rules]]` entry maps it).
        #[arg(long)]
        unresolved: bool,
        #[command(flatten)]
        range: Range,
    },
    /// Detected logins and plans.
    Accounts {
        /// Include observed subscription periods, newest first.
        #[arg(long)]
        history: bool,
    },
    /// Machines that reported usage.
    Machines,
    /// Each machine's resources: CPU, memory, swap, GPUs, temperatures,
    /// disk, load and uptime (peers as of their last pull).
    Compute {
        /// Only this machine.
        #[arg(long)]
        machine: Option<String>,
        /// Also show the last hour as sparklines (with --json: history
        /// points this far back, e.g. 1h, 24h; kept for 24 hours).
        #[arg(long, num_args = 0..=1, default_missing_value = "1h")]
        history: Option<String>,
    },
    /// Latest plan-window readings (5-hour and weekly limits).
    Meters {
        /// Show every reading in the range instead of the latest.
        #[arg(long)]
        history: bool,
        /// Only this provider's meters (with --history).
        #[arg(long)]
        provider: Option<tracti_model::Provider>,
        /// Poll the providers' plan-usage endpoints now, even if the latest
        /// readings are fresh (backoff after failures still applies).
        #[arg(long)]
        refresh: bool,
        #[command(flatten)]
        range: Range,
    },
    /// Pace of each plan window and when it runs out at the current rate.
    Forecast {
        #[arg(long)]
        provider: Option<tracti_model::Provider>,
    },
    /// When each plan window resets next, and resets that came early
    /// (unscheduled or bonus resets).
    Resets {
        #[arg(long)]
        provider: Option<tracti_model::Provider>,
        /// How far back to look for unscheduled resets: 7d, 2w, 30d, all.
        #[arg(long, default_value = "30d", conflicts_with = "from")]
        since: String,
        /// Start of that range (YYYY-MM-DD local, or RFC 3339).
        #[arg(long)]
        from: Option<String>,
        /// End, exclusive.
        #[arg(long)]
        to: Option<String>,
    },
    /// Plan usage not explained by local logs (chat, cloud, untracked machines).
    Misc {
        #[arg(long)]
        provider: Option<tracti_model::Provider>,
        /// Also estimate this many past windows.
        #[arg(long, default_value_t = 0)]
        past: u32,
    },
    /// Cache hit ratio, cache savings, subagent share and model mix.
    Efficiency {
        /// Group by: provider, account, machine, project, session, branch, pane (comma separated).
        #[arg(long, short = 'b', value_delimiter = ',', default_value = "project")]
        by: Vec<Dim>,
        #[arg(long, short = 'f')]
        filter: Vec<NodeId>,
        #[arg(long)]
        limit: Option<usize>,
        #[command(flatten)]
        range: Range,
    },
    /// Optional limits on accounts, projects, machines, sessions, providers, tags, panes, misc nodes.
    Alloc {
        #[command(subcommand)]
        action: AllocAction,
    },
    /// Check a node and its ancestors against their allocations.
    Check { node: NodeId },
    /// API-equivalent rates, sources and last successful price checks.
    Pricing {
        /// Refresh local prices from models.dev now, even if fresh.
        #[arg(long)]
        refresh: bool,
    },
    /// Recompute costs of stored usage from the current price tables.
    Reprice,
    /// Re-run project resolution (after editing rules).
    Resolve,
    /// Print the JSON Schemas of the API types.
    Schema,
    /// Where answers come from, and how fresh each machine's data is.
    Status,
    /// Open the terminal UI.
    Tui,
    /// Pull new usage from every peer in the config (`[[peers]]`), now.
    Pull,
    /// Machines to pull from: find them on the tailnet and in ~/.ssh/config,
    /// check them over SSH, add or remove them (default: `discover`).
    #[command(args_conflicts_with_subcommands = true)]
    Peers {
        #[command(subcommand)]
        action: Option<PeersAction>,
        #[command(flatten)]
        discover: DiscoverArgs,
    },
    /// Serve the read API over HTTP on the tailnet (optional: for interfaces
    /// that cannot run tracti themselves, and `tracti --remote`).
    Serve {
        /// Address to listen on (repeatable; default: tailnet addresses and 127.0.0.1, port 7878).
        #[arg(long)]
        listen: Vec<std::net::SocketAddr>,
        /// Tailscale login allowed to call (repeatable; default: this node's owner).
        #[arg(long)]
        allow_login: Vec<String>,
    },
    /// The agent skill: teaches Claude Code, Codex and Antigravity to answer
    /// usage questions with this CLI (`tracti skill install`, `tracti skill guide`).
    Skill {
        #[command(subcommand)]
        action: crate::skill::SkillAction,
    },
    /// Machine-to-machine plumbing (run by `tracti pull` over SSH).
    #[command(hide = true)]
    Sync {
        #[command(subcommand)]
        action: SyncAction,
    },
    /// Agent hook entry points (run by Claude Code / Codex; see `tracti hooks`).
    #[command(hide = true)]
    Hook {
        #[command(subcommand)]
        event: crate::hook::HookEvent,
    },
    /// Install, remove or inspect tracti's Claude Code / Codex hooks.
    Hooks {
        #[command(subcommand)]
        action: crate::hooks_install::HooksAction,
    },
}

#[derive(Subcommand, Debug)]
pub enum AllocAction {
    /// List allocations.
    List,
    /// Set (or replace) the allocation of a node for a window,
    /// e.g. `tracti alloc set proj:github.com/me/repo weekly --percent 20`.
    Set {
        node: NodeId,
        /// five_hour, weekly, day or month.
        window: AllocWindow,
        /// Limit in API-equivalent USD.
        #[arg(long, conflicts_with = "percent", required_unless_present = "percent")]
        usd: Option<f64>,
        /// Limit in percent of the account's plan window.
        #[arg(long)]
        percent: Option<f64>,
        /// Set the note, or pass an empty string to clear it. Omit to keep it.
        #[arg(long)]
        note: Option<String>,
    },
    /// Remove an allocation.
    Rm { node: NodeId, window: AllocWindow },
}

#[derive(clap::Args, Debug, Clone, Default)]
pub struct DiscoverArgs {
    /// Also tailnet nodes shared with you, tagged or offline.
    #[arg(long)]
    all: bool,
    /// Do not try SSH (faster; no states).
    #[arg(long)]
    no_probe: bool,
}

#[derive(Subcommand, Debug)]
pub enum PeersAction {
    /// List the configured peers and machines that could be added, each
    /// checked over SSH.
    Discover(DiscoverArgs),
    /// Check one SSH destination (host, user@host or ~/.ssh/config alias).
    Probe {
        ssh: String,
        /// Command to run there instead of `tracti sync export`.
        #[arg(long)]
        command: Option<String>,
    },
    /// Add a peer to the config, once it checks out.
    Add {
        ssh: String,
        /// Command to run there instead of `tracti sync export`.
        #[arg(long)]
        command: Option<String>,
        /// Add it even if the check fails.
        #[arg(long)]
        force: bool,
    },
    /// Remove a peer from the config; what was pulled from it stays.
    Rm { ssh: String },
}

#[derive(Subcommand, Debug)]
pub enum SyncAction {
    /// Read an export request on stdin; write this machine's new rows to
    /// stdout as JSON lines (after scanning its logs).
    Export,
}

fn engine_options(cli: &Cli) -> EngineOptions {
    EngineOptions {
        db: cli.db.clone(),
        config: cli.config.clone(),
        roots: None,
        machine: cli.machine.clone(),
    }
}

pub(crate) fn open(cli: &Cli) -> Result<Engine> {
    Engine::open(engine_options(cli))
}

fn load_config(cli: &Cli) -> Result<Config> {
    match cli
        .config
        .clone()
        .or_else(tracti_engine::config::default_config_path)
    {
        Some(p) => Config::load(&p),
        None => Ok(Config::default()),
    }
}

/// Where read commands get their answers.
enum Backend {
    Local(Box<Engine>),
    Remote(tracti_client::HttpClient),
}

impl Backend {
    fn api(&self) -> &dyn TractiApi {
        match self {
            Backend::Local(e) => e.as_ref(),
            Backend::Remote(c) => c,
        }
    }
}

/// `--remote`: another machine's server. Otherwise this machine's store,
/// brought up to date first (unless `fresh` is false): scan the local logs
/// and pull from the peers.
fn connect(cli: &Cli, fresh: bool) -> Result<Backend> {
    let force_prices = matches!(cli.command, Command::Pricing { refresh: true });
    if force_prices && (cli.no_poll || cli.remote.is_some()) {
        bail!("pricing --refresh cannot be combined with --no-poll or --remote");
    }
    if let Some(url) = &cli.remote {
        if refresh_meters(cli) {
            bail!("--refresh polls from this machine; it cannot be combined with --remote");
        }
        let client = tracti_client::HttpClient::new(url).map_err(api_err)?;
        return Ok(Backend::Remote(client));
    }
    // `tracti compute`: sample this machine while the rest is brought up
    // to date (CPU usage needs an interval to measure).
    let sampler = matches!(cli.command, Command::Compute { .. })
        .then(|| std::thread::spawn(|| tracti_collect::system::Sampler::new().sample()));
    let mut engine = open(cli)?;
    if !cli.no_poll && (fresh || matches!(cli.command, Command::Pricing { .. })) {
        let report = engine.poll_pricing(force_prices)?;
        for (provider, code) in report.errors {
            eprintln!("tracti: {provider} prices {code}, keeping previous prices");
        }
    }
    if fresh {
        auto_scan(cli, &mut engine)?;
        auto_pull(cli, &mut engine)?;
        auto_poll(cli, &mut engine)?;
    }
    if let Some(Ok(sample)) = sampler.map(|t| t.join()) {
        engine.record_system(&sample)?;
    }
    Ok(Backend::Local(Box::new(engine)))
}

/// `tracti meters --refresh`.
fn refresh_meters(cli: &Cli) -> bool {
    matches!(cli.command, Command::Meters { refresh: true, .. })
}

/// Poll the providers' plan-usage endpoints if their readings are stale
/// (always with `tracti meters --refresh`), unless `--no-poll`. Failures are
/// reported on stderr; the answer then uses the readings stored before.
pub(crate) fn auto_poll(cli: &Cli, engine: &mut Engine) -> Result<()> {
    let force = refresh_meters(cli);
    if cli.no_poll && !force {
        return Ok(());
    }
    let report = engine.poll_meters(force)?;
    for (acct, code) in &report.errors {
        // An expired login renews itself the next time the tool runs; only
        // an explicit refresh reports it.
        if code == "token-expired" && !force {
            continue;
        }
        eprintln!("tracti: plan meter {acct}: {code}");
    }
    Ok(())
}

/// Pull from the configured peers, unless `--no-pull`. Peers that fail are
/// reported on stderr; the answer then uses what was pulled before.
pub(crate) fn auto_pull(cli: &Cli, engine: &mut Engine) -> Result<()> {
    let peers = engine.config().peers.clone();
    if cli.no_pull || peers.is_empty() {
        return Ok(());
    }
    let reports = tracti_sync::pull(
        engine,
        &peers,
        &tracti_sync::Ssh::default(),
        &tracti_sync::PullOptions::default(),
    )?;
    let now = chrono::Utc::now();
    for r in reports.iter().filter(|r| r.error.is_some()) {
        let state = engine.store().peer_state(&r.peer)?.unwrap_or_default();
        let name = r.machine.as_deref().unwrap_or(&r.peer);
        let age = match state.last_pull {
            Some(t) => format!("data as of {}", crate::fmt::ago(Some(t), now)),
            None => "no data yet".into(),
        };
        if r.skipped {
            eprintln!(
                "tracti: {name} unreachable recently, not retried ({age}; `tracti pull` retries now)"
            );
        } else {
            eprintln!(
                "tracti: {name}: {} ({age})",
                r.error.as_deref().unwrap_or_default()
            );
        }
    }
    Ok(())
}

pub(crate) fn api_err(e: tracti_model::ApiError) -> anyhow::Error {
    anyhow::anyhow!(e.message)
}

pub(crate) fn auto_scan(cli: &Cli, engine: &mut Engine) -> Result<()> {
    if cli.no_scan {
        return Ok(());
    }
    let report = engine.scan(false)?;
    if !report.errors.is_empty() {
        eprintln!(
            "tracti: {} log file(s) could not be read (run `tracti scan` for details)",
            report.errors.len()
        );
    }
    Ok(())
}

fn print_json<T: serde::Serialize>(v: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

pub fn run(cli: Cli) -> Result<()> {
    match &cli.command {
        #[cfg(target_os = "linux")]
        Command::Jobs { action } => {
            let status = crate::jobs::run(
                action,
                cli.json,
                cli.config.as_deref(),
                cli.remote.as_deref(),
            )?;
            if status != 0 {
                std::process::exit(status);
            }
            Ok(())
        }
        Command::Schema => print_json(&render::schemas()),
        Command::Scan { full } => {
            let mut engine = open(&cli)?;
            let report = engine.scan(*full)?;
            if cli.json {
                return print_json(&report);
            }
            render::scan_report(&report, engine.db_path());
            Ok(())
        }
        Command::Reprice => {
            let n = open(&cli)?.reprice()?;
            println!("repriced {n} requests");
            Ok(())
        }
        Command::Resolve => {
            let n = open(&cli)?.reresolve().context("re-resolving projects")?;
            println!("re-resolved {n} working directories");
            Ok(())
        }
        Command::Serve {
            listen,
            allow_login,
        } => run_serve(&cli, listen, allow_login),
        Command::Pull => run_pull(&cli),
        Command::Sync {
            action: SyncAction::Export,
        } => {
            // Sample this machine's resources while the logs are scanned
            // (CPU usage needs an interval to measure).
            let request = tracti_sync::read_request(std::io::stdin().lock())?;
            let stdout = std::io::BufWriter::new(std::io::stdout().lock());
            // A probe only asks who answers: no scan, no sample.
            if request.probe {
                tracti_sync::answer(&open(&cli)?, &request, stdout, None)?;
                return Ok(());
            }
            let sampler = std::thread::spawn(|| tracti_collect::system::Sampler::new().sample());
            let mut engine = open(&cli)?;
            engine.scan(false)?;
            let system = sampler.join().ok();
            if let Some(s) = &system
                && let Err(e) = engine.record_system(s)
            {
                tracing::debug!("storing this machine's resource sample: {e:#}");
            }
            tracti_sync::answer(&engine, &request, stdout, system)?;
            Ok(())
        }
        Command::Tui => run_tui(&cli),
        Command::Skill { action } => crate::skill::run(&cli, action),
        Command::Hook { event } => crate::hook::run(&cli, event),
        Command::Hooks { action } => crate::hooks_install::run(&cli, action),
        _ => {
            let fresh = !matches!(
                cli.command,
                Command::Machines
                    | Command::Status
                    | Command::Pricing { .. }
                    | Command::Alloc { .. }
                    | Command::Peers { .. }
            );
            let backend = connect(&cli, fresh)?;
            read(&cli, backend.api())?;
            // Allocations warn after local reads (`tracti check` shows them itself).
            if fresh
                && matches!(backend, Backend::Local(_))
                && !matches!(cli.command, Command::Check { .. })
            {
                crate::render_alloc::warn_stderr(backend.api(), time::local_offset_secs());
            }
            Ok(())
        }
    }
}

/// `tracti peers`: discovery, checks and config edits, all through the API.
fn peers(
    cli: &Cli,
    engine: &dyn TractiApi,
    action: Option<&PeersAction>,
    discover: &DiscoverArgs,
) -> Result<()> {
    use tracti_model::{DiscoverQuery, PeerInput, PeerKey, ProbeState};
    let api = api_err;
    let default = PeersAction::Discover(discover.clone());
    match action.unwrap_or(&default) {
        PeersAction::Discover(d) => {
            let found = engine
                .discover_peers(&DiscoverQuery {
                    probe: !d.no_probe,
                    all: d.all,
                })
                .map_err(api)?;
            if cli.json {
                return print_json(&found);
            }
            render::peer_candidates(&found);
        }
        PeersAction::Probe { ssh, command } => {
            let p = engine
                .probe_peer(&PeerInput {
                    ssh: ssh.clone(),
                    command: command.clone(),
                })
                .map_err(api)?;
            if cli.json {
                return print_json(&p);
            }
            render::probe(ssh, &p);
        }
        PeersAction::Add {
            ssh,
            command,
            force,
        } => {
            let input = PeerInput {
                ssh: ssh.clone(),
                command: command.clone(),
            };
            let probe = engine.probe_peer(&input).map_err(api)?;
            if probe.state != ProbeState::Ready && !force {
                if !cli.json {
                    render::probe(ssh, &probe);
                }
                bail!("not added: {ssh} cannot be pulled yet (--force adds it anyway)");
            }
            let mut added = engine.add_peer(&input).map_err(api)?;
            if let Some(m) = &probe.machine {
                added.label = m.clone();
            }
            added.probe = Some(probe);
            if cli.json {
                return print_json(&added);
            }
            let version = added.probe.as_ref().and_then(|p| p.version.as_deref());
            match version {
                Some(v) => println!("added {ssh} ({}, tracti {v})", added.label),
                None => println!("added {ssh}"),
            }
            println!("its usage is pulled from the next pull on (`tracti pull` pulls now)");
        }
        PeersAction::Rm { ssh } => {
            engine
                .remove_peer(&PeerKey { ssh: ssh.clone() })
                .map_err(api)?;
            if !cli.json {
                println!("removed {ssh}; the usage already pulled from it stays");
            }
        }
    }
    Ok(())
}

/// Read commands: one `TractiApi` call each.
fn read(cli: &Cli, engine: &dyn TractiApi) -> Result<()> {
    let api = api_err;
    match &cli.command {
        Command::Pricing { .. } => {
            let tables = engine.pricing().map_err(api)?;
            if cli.json {
                return print_json(&tables);
            }
            render::pricing(&tables);
        }
        Command::Status => {
            let st = engine.status().map_err(api)?;
            if cli.json {
                return print_json(&st);
            }
            render::status(&st);
        }
        Command::Usage {
            by,
            filter,
            bucket,
            limit,
            range,
        } => {
            let r = range.resolve()?;
            let q = UsageQuery {
                from: r.from,
                to: r.to,
                group_by: by.clone(),
                filter: filter.clone(),
                bucket: *bucket,
                tz_offset_secs: time::local_offset_secs(),
                limit: *limit,
            };
            let table = engine.usage(&q).map_err(api)?;
            if cli.json {
                return print_json(&table);
            }
            render::usage(engine, &table)?;
        }
        Command::Sessions {
            live,
            children,
            filter,
            limit,
            range,
        } => {
            let r = range.resolve()?;
            let q = SessionQuery {
                from: r.from,
                to: r.to,
                filter: filter.clone(),
                live: *live,
                include_children: *children,
                limit: Some(*limit),
            };
            let sessions = engine.sessions(&q).map_err(api)?;
            if cli.json {
                return print_json(&sessions);
            }
            render::sessions(engine, &sessions)?;
        }
        Command::Session { id } => {
            let NodeId::Session {
                provider,
                session_id,
            } = id
            else {
                bail!("expected a session id like sess:claude:<id>, got {id}");
            };
            let s = engine.session(*provider, session_id).map_err(api)?;
            if cli.json {
                return print_json(&s);
            }
            render::session_detail(engine, &s)?;
        }
        Command::Tree {
            root,
            depth,
            top,
            range,
        } => {
            let r = range.resolve()?;
            let q = TreeQuery {
                root: root.clone(),
                from: r.from,
                to: r.to,
                depth: if cli.json { None } else { Some(*depth) },
            };
            let tree = engine.tree(&q).map_err(api)?;
            if cli.json {
                return print_json(&tree);
            }
            render::tree(&tree, *top);
        }
        Command::Projects { unresolved, range } => {
            let r = range.resolve()?;
            if *unresolved {
                let dirs = engine.unresolved(&r).map_err(api)?;
                if cli.json {
                    return print_json(&dirs);
                }
                render::unresolved(&dirs);
            } else {
                let projects = engine.projects(&r).map_err(api)?;
                if cli.json {
                    return print_json(&projects);
                }
                render::projects(&projects);
            }
        }
        Command::Accounts { history } => {
            let accounts = engine.accounts().map_err(api)?;
            if cli.json {
                return print_json(&accounts);
            }
            render::accounts(&accounts, *history);
        }
        Command::Compute { machine, history } => {
            let now = chrono::Utc::now();
            let history_from = history
                .as_deref()
                .map(|h| time::parse_since(h, now))
                .transpose()?
                .flatten();
            let q = tracti_model::SystemQuery {
                machine: machine.clone(),
                history_from,
            };
            let machines = engine.system(&q).map_err(api)?;
            if cli.json {
                return print_json(&machines);
            }
            crate::render_compute::compute(&machines, history.is_some());
        }
        Command::Machines => {
            let machines = engine.machines().map_err(api)?;
            if cli.json {
                return print_json(&machines);
            }
            render::machines(&machines);
        }
        Command::Meters {
            history,
            provider,
            range,
            ..
        } => {
            if *history {
                let r = range.resolve()?;
                let q = MeterHistoryQuery {
                    provider: *provider,
                    from: r.from,
                    to: r.to,
                    ..Default::default()
                };
                let series = engine.meter_history(&q).map_err(api)?;
                if cli.json {
                    return print_json(&series);
                }
                crate::render_meters::history(&series);
            } else {
                let meters = engine.meters().map_err(api)?;
                if cli.json {
                    return print_json(&meters);
                }
                render::meters(&meters);
            }
        }
        Command::Forecast { provider } => {
            let q = ForecastQuery {
                provider: *provider,
                ..Default::default()
            };
            let f = engine.forecast(&q).map_err(api)?;
            if cli.json {
                return print_json(&f);
            }
            crate::render_meters::forecast(&f);
        }
        Command::Resets {
            provider,
            since,
            from,
            to,
        } => {
            let r = Range {
                since: since.clone(),
                from: from.clone(),
                to: to.clone(),
            }
            .resolve()?;
            let q = tracti_model::ResetsQuery {
                provider: *provider,
                account_id: None,
                from: r.from,
                to: r.to,
            };
            let resets = engine.resets(&q).map_err(api)?;
            if cli.json {
                return print_json(&resets);
            }
            let providers: Vec<tracti_model::Provider> = match provider {
                Some(p) => vec![*p],
                None => tracti_model::Provider::ALL.to_vec(),
            };
            crate::render_meters::resets(&resets, &providers, r.from);
        }
        Command::Misc { provider, past } => {
            let q = MiscQuery {
                provider: *provider,
                past_windows: *past,
                ..Default::default()
            };
            let m = engine.misc(&q).map_err(api)?;
            if cli.json {
                return print_json(&m);
            }
            crate::render_misc::misc(&m);
        }
        Command::Efficiency {
            by,
            filter,
            limit,
            range,
        } => {
            let r = range.resolve()?;
            let q = EfficiencyQuery {
                from: r.from,
                to: r.to,
                group_by: by.clone(),
                filter: filter.clone(),
                limit: *limit,
            };
            let t = engine.efficiency(&q).map_err(api)?;
            if cli.json {
                return print_json(&t);
            }
            crate::render_efficiency::efficiency(engine, &t)?;
        }
        Command::Alloc { action } => match action {
            AllocAction::List => {
                let a = engine.allocations().map_err(api)?;
                if cli.json {
                    return print_json(&a);
                }
                crate::render_alloc::allocations(&a);
            }
            AllocAction::Set {
                node,
                window,
                usd,
                percent,
                note,
            } => {
                let limit = match (usd, percent) {
                    (Some(v), _) => Limit::Usd(*v),
                    (None, Some(v)) => Limit::Percent(*v),
                    (None, None) => bail!("give --usd or --percent"),
                };
                let a = engine
                    .put_allocation(&AllocationInput {
                        node: node.clone(),
                        window: *window,
                        limit,
                        note: note.clone(),
                    })
                    .map_err(api)?;
                if cli.json {
                    return print_json(&a);
                }
                crate::render_alloc::allocations(std::slice::from_ref(&a));
            }
            AllocAction::Rm { node, window } => {
                engine
                    .delete_allocation(&AllocationKey {
                        node: node.clone(),
                        window: *window,
                    })
                    .map_err(api)?;
                if !cli.json {
                    println!("removed the {window} allocation on {node}");
                }
            }
        },
        Command::Peers { action, discover } => peers(cli, engine, action.as_ref(), discover)?,
        Command::Check { node } => {
            let r = engine
                .check(&CheckQuery {
                    tz_offset_secs: time::local_offset_secs(),
                    ..CheckQuery::new(node.clone())
                })
                .map_err(api)?;
            if cli.json {
                return print_json(&r);
            }
            crate::render_alloc::check(&r);
        }
        _ => unreachable!("not a read command"),
    }
    Ok(())
}

fn run_serve(cli: &Cli, listen: &[std::net::SocketAddr], allow_login: &[String]) -> Result<()> {
    let config = load_config(cli)?;
    let mut listen = listen.to_vec();
    if listen.is_empty() {
        for a in &config.serve.listen {
            listen.push(
                a.parse()
                    .with_context(|| format!("invalid [serve] listen address `{a}`"))?,
            );
        }
    }
    let allow_logins = if allow_login.is_empty() {
        config.serve.allow_logins.clone()
    } else {
        allow_login.to_vec()
    };
    let opts = tracti_server::ServeOptions {
        engine: engine_options(cli),
        listen,
        allow_logins,
        peers: if cli.no_pull {
            Vec::new()
        } else {
            config.peers.clone()
        },
        poll_meters: !cli.no_poll,
        ..Default::default()
    };
    #[cfg(target_os = "linux")]
    return tracti_server::serve_with_jobs(opts, crate::jobs::scheduler);
    #[cfg(not(target_os = "linux"))]
    tracti_server::serve(opts)
}

fn run_pull(cli: &Cli) -> Result<()> {
    let mut engine = open(cli)?;
    let peers = engine.config().peers.clone();
    if peers.is_empty() {
        bail!(
            "no peers configured: add one per machine to the config, e.g.\n\n[[peers]]\nssh = \"me@other-machine\"\n"
        );
    }
    let reports = tracti_sync::pull(
        &mut engine,
        &peers,
        &tracti_sync::Ssh::default(),
        &tracti_sync::PullOptions {
            retry_failed: true,
            ..Default::default()
        },
    )?;
    let mut failed = 0;
    for r in &reports {
        let name = match &r.machine {
            Some(m) if *m != r.peer => format!("{m} ({})", r.peer),
            _ => r.peer.clone(),
        };
        match &r.error {
            Some(e) => {
                failed += 1;
                println!("{name}: failed: {e}");
            }
            None => println!(
                "{name}: {} new rows{}",
                r.rows,
                if r.reset {
                    " (its database is new: pulled everything again)"
                } else {
                    ""
                }
            ),
        }
    }
    if failed > 0 {
        bail!("{failed} of {} peers failed", reports.len());
    }
    Ok(())
}

/// The peers a long-running client pulls: its config file, re-read each
/// pass, when it has one.
fn peer_source(engine: &tracti_engine::Engine) -> tracti_sync::background::PeerSource {
    use tracti_sync::background::PeerSource;
    match engine.config_path() {
        Some(p) => PeerSource::File(p.to_path_buf()),
        None => PeerSource::Fixed(engine.config().peers.clone()),
    }
}

fn run_tui(cli: &Cli) -> Result<()> {
    if let Some(url) = &cli.remote {
        let client = tracti_client::HttpClient::new(url).map_err(api_err)?;
        let events = client.subscribe().ok();
        let opts = tracti_tui::TuiOptions {
            update_check: tracti_view::updates::check(
                client.clone(),
                tracti_release::VERSION,
                tracti_release::build_channel(),
                cli.no_poll,
            ),
            ..Default::default()
        };
        return tracti_tui::run(Box::new(client), events, opts);
    }
    let engine = open(cli)?;
    let background = tracti_sync::background::Background {
        peers: peer_source(&engine),
        pull: !cli.no_pull,
        poll: !cli.no_poll,
        every: tracti_sync::background::PULL_EVERY,
        sample: true,
    };
    let shared = tracti_engine::SharedEngine::new(engine);
    let scanner = shared.clone();
    let no_scan = cli.no_scan;
    // Peers are pulled, and plan meters polled, on a thread of their own
    // with its own database connection; each pass that brings rows
    // triggers a refresh.
    let running = if background.is_idle() {
        None
    } else {
        background.spawn(open(cli)?)?
    };
    let (events, sync) = running.map(|r| (r.events, r.sync)).unzip();
    let update_check = tracti_view::updates::check(
        shared.clone(),
        tracti_release::VERSION,
        tracti_release::build_channel(),
        cli.no_poll,
    );
    tracti_tui::run(
        Box::new(shared),
        events,
        tracti_tui::TuiOptions {
            update_check,
            before_refresh: Some(Box::new(move || {
                if no_scan {
                    return Ok(0);
                }
                Ok(scanner.lock().scan(false)?.rows_stored())
            })),
            // `R` also pulls peers and polls meters now.
            sync_now: sync.map(|s| {
                Box::new(move || {
                    s.trigger();
                }) as Box<dyn Fn() + Send>
            }),
            ..Default::default()
        },
    )
}

#[cfg(target_os = "linux")]
#[test]
fn jobs_help_distinguishes_the_https_listener_from_usage() {
    let help = Cli::try_parse_from(["tracti", "jobs", "--help"])
        .unwrap_err()
        .to_string();
    assert!(help.contains("http://box2:7878"));
    assert!(help.contains("https://box2:7879"), "{help}");
}
