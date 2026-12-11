//! `tracti-sync`: machine-to-machine sync by pulling over SSH.
//!
//! Every machine scans its own logs into its own store. To see the others,
//! a machine pulls from each configured peer ([`pull`]): it runs
//! `tracti sync export` there through `ssh` ([`Ssh`]), sends one
//! [`ExportRequest`] line on stdin, and reads [`SyncBatch`]es back, one JSON
//! object per line ([`export`] is the other end). Each batch is stored as
//! it arrives, together with the peer's new position (`peers` table), so an
//! interrupted pull resumes where it stopped. Nothing runs in the
//! background: pulls happen when the CLI or TUI needs fresh data.
//!
//! Also here: the file watcher used by `tracti serve` ([`watch`]).

pub mod background;
pub mod watch;

use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;
use tracing::{debug, info};
use tracti_engine::Engine;
pub use tracti_engine::config::PeerConfig;
use tracti_model::{DEFAULT_PAGE, ExportRequest, SYNC_PROTOCOL, SyncBatch, SystemSample};
pub use tracti_store::sync::PeerState;

/// The command run on a peer unless its config gives one. Non-interactive
/// SSH sessions often lack the PATH a terminal has, so the usual install
/// locations (cargo, `~/.local/bin`, Homebrew) are added.
pub const DEFAULT_REMOTE_COMMAND: &str = "PATH=\"$HOME/.cargo/bin:$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:$PATH\" tracti sync export";

/// After a failed pull, peers are not retried for this long unless asked
/// explicitly (`tracti pull`), so a sleeping laptop does not slow every command.
pub const RETRY_AFTER: Duration = Duration::from_secs(120);

/// Answer one export request (the peer side of a pull): read the
/// [`ExportRequest`] line from `input`, then write this machine's rows after
/// its cursor to `out` as [`SyncBatch`] lines until there are no more.
/// Returns the batches written. The caller scans first, so the export is
/// fresh. `system`, this machine's resources as of now, goes in the first
/// batch.
pub fn export(
    engine: &Engine,
    input: impl BufRead,
    mut out: impl Write,
    system: Option<SystemSample>,
) -> Result<usize> {
    let mut line = String::new();
    let mut input = input;
    input
        .read_line(&mut line)
        .context("reading the export request")?;
    let req: ExportRequest = serde_json::from_str(line.trim())
        .context("the export request is not valid JSON (run `tracti pull` on the other machine)")?;
    if req.protocol != SYNC_PROTOCOL {
        bail!(
            "the puller speaks sync protocol {}, this machine ({}, tracti {}) speaks {SYNC_PROTOCOL}: install the same tracti version on both",
            req.protocol,
            engine.machine(),
            tracti_engine::VERSION
        );
    }
    // A cursor into another database means nothing here: start over.
    let reset = req.db_id.as_deref().is_some_and(|id| id != engine.db_id());
    let mut cursor = if reset || req.db_id.is_none() {
        Default::default()
    } else {
        req.cursor
    };
    let limit = req.limit.unwrap_or(DEFAULT_PAGE);
    let mut batches = 0;
    let mut system = system;
    loop {
        let mut batch = engine.export(&cursor, limit)?;
        batch.reset = reset;
        // The machine's resources as of now, in the first batch.
        batch.system = system.take();
        serde_json::to_writer(&mut out, &batch)?;
        out.write_all(b"\n")?;
        out.flush()?;
        batches += 1;
        cursor = batch.upto;
        if !batch.more {
            return Ok(batches);
        }
    }
}

/// The batches of one export, as they arrive.
pub type BatchStream = Box<dyn Iterator<Item = Result<SyncBatch>> + Send>;

/// How a puller reaches a peer's `tracti sync export`.
pub trait Transport: Sync {
    fn open(&self, peer: &PeerConfig, request: &ExportRequest) -> Result<BatchStream>;
}

/// The real transport: the system `ssh` client (`$TRACTI_SSH` overrides the
/// program), non-interactive, so keys or Tailscale SSH must already work.
#[derive(Debug, Clone)]
pub struct Ssh {
    pub program: OsString,
}

impl Default for Ssh {
    fn default() -> Self {
        Ssh {
            program: std::env::var_os("TRACTI_SSH").unwrap_or_else(|| "ssh".into()),
        }
    }
}

impl Transport for Ssh {
    fn open(&self, peer: &PeerConfig, request: &ExportRequest) -> Result<BatchStream> {
        let remote = peer.command.as_deref().unwrap_or(DEFAULT_REMOTE_COMMAND);
        let mut child = Command::new(&self.program)
            .args([
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=5",
                "-o",
                "ServerAliveInterval=10",
                "-o",
                "ServerAliveCountMax=3",
                "-o",
                "Compression=yes",
                "--",
                &peer.ssh,
                remote,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("running {}", self.program.to_string_lossy()))?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let mut line = serde_json::to_vec(request)?;
        line.push(b'\n');
        // The peer reads one line; a write error shows up as its exit status.
        let _ = stdin.write_all(&line);
        drop(stdin);
        // Drain stderr on its own thread so a chatty peer cannot block.
        let mut stderr = child.stderr.take().expect("piped stderr");
        let errors = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.by_ref().take(64 * 1024).read_to_string(&mut text);
            text
        });
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        Ok(Box::new(SshStream {
            peer: peer.ssh.clone(),
            child,
            stdout,
            errors: Some(errors),
            done: false,
        }))
    }
}

struct SshStream {
    peer: String,
    child: Child,
    stdout: BufReader<ChildStdout>,
    errors: Option<std::thread::JoinHandle<String>>,
    done: bool,
}

impl SshStream {
    /// The process ended: an error if it failed, with what it printed.
    fn finish(&mut self) -> Option<Result<SyncBatch>> {
        self.done = true;
        let status = match self.child.wait() {
            Ok(s) => s,
            Err(e) => return Some(Err(anyhow!("waiting for ssh: {e}"))),
        };
        let stderr = self
            .errors
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        if status.success() {
            return None;
        }
        let detail = last_lines(&stderr, 3);
        Some(Err(match status.code() {
            Some(255) => anyhow!("ssh to {} failed: {detail}", self.peer),
            Some(127) => anyhow!(
                "tracti is not installed on {} (or not on the PATH of non-interactive SSH sessions; set `command` in its [[peers]] entry): {detail}",
                self.peer
            ),
            _ => anyhow!("`tracti sync export` on {} failed: {detail}", self.peer),
        }))
    }
}

impl Iterator for SshStream {
    type Item = Result<SyncBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let mut line = String::new();
        match self.stdout.read_line(&mut line) {
            Ok(0) => self.finish(),
            Ok(_) => Some(serde_json::from_str(line.trim()).with_context(|| {
                format!(
                    "{} sent something other than a sync batch (is its tracti the same version?)",
                    self.peer
                )
            })),
            Err(e) => {
                let _ = self.child.kill();
                Some(self.finish().unwrap_or_else(|| Err(e.into())))
            }
        }
    }
}

impl Drop for SshStream {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return "no error output".into();
    }
    lines[lines.len().saturating_sub(n)..].join(" / ")
}

#[derive(Debug, Clone, Default)]
pub struct PullOptions {
    /// Rows per table per batch (default [`DEFAULT_PAGE`]).
    pub page: Option<usize>,
    /// Retry peers whose last attempt failed less than [`RETRY_AFTER`] ago
    /// (an explicit `tracti pull` does; automatic pulls do not).
    pub retry_failed: bool,
}

/// What pulling from one peer did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PullReport {
    pub peer: String,
    /// The machine name the peer reported.
    pub machine: Option<String>,
    pub batches: usize,
    pub rows: usize,
    /// The peer's database was new to this machine: everything was pulled.
    pub reset: bool,
    /// Not attempted: the last attempt failed recently.
    pub skipped: bool,
    pub error: Option<String>,
}

enum Msg {
    Batch(Box<Result<SyncBatch>>),
    Done,
}

/// Pull new rows from every peer, all peers at once. Batches are stored on
/// this thread as they arrive; a peer that fails keeps what it delivered
/// and records the error (see [`tracti_model::PeerStatus`]). Errors of a single
/// peer are reported, not returned.
pub fn pull(
    engine: &mut Engine,
    peers: &[PeerConfig],
    transport: &dyn Transport,
    opts: &PullOptions,
) -> Result<Vec<PullReport>> {
    let now = Utc::now();
    let mut peers: Vec<&PeerConfig> = peers.iter().collect();
    peers.dedup_by(|a, b| a.ssh == b.ssh);
    let mut states = Vec::new();
    let mut reports = Vec::new();
    for p in &peers {
        let mut state = engine
            .store()
            .peer_state(&p.ssh)?
            .unwrap_or_else(|| PeerState {
                peer: p.ssh.clone(),
                ..Default::default()
            });
        let recent_failure = state.last_error.is_some()
            && state
                .last_attempt
                .is_some_and(|t| (now - t).to_std().unwrap_or_default() < RETRY_AFTER);
        let mut report = PullReport {
            peer: p.ssh.clone(),
            machine: state.machine.clone(),
            ..Default::default()
        };
        if recent_failure && !opts.retry_failed {
            report.skipped = true;
            report.error = state.last_error.clone();
        } else {
            state.last_attempt = Some(now);
            engine.store().set_peer_state(&state)?;
        }
        states.push(state);
        reports.push(report);
    }

    let (tx, rx) = mpsc::channel::<(usize, Msg)>();
    let stop: Vec<AtomicBool> = peers.iter().map(|_| AtomicBool::new(false)).collect();
    std::thread::scope(|scope| -> Result<()> {
        let mut running = 0;
        for (i, p) in peers.iter().enumerate() {
            if reports[i].skipped {
                continue;
            }
            let request = ExportRequest {
                protocol: SYNC_PROTOCOL,
                cursor: states[i].cursor,
                db_id: states[i].db_id.clone(),
                limit: opts.page,
            };
            let (tx, stop) = (tx.clone(), &stop[i]);
            running += 1;
            scope.spawn(move || {
                match transport.open(p, &request) {
                    Ok(stream) => {
                        for item in stream {
                            if stop.load(Ordering::Relaxed) {
                                break;
                            }
                            let failed = item.is_err();
                            if tx.send((i, Msg::Batch(Box::new(item)))).is_err() || failed {
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = tx.send((i, Msg::Batch(Box::new(Err(e)))));
                    }
                }
                let _ = tx.send((i, Msg::Done));
            });
        }
        drop(tx);
        let mut finished = vec![false; peers.len()];
        while running > 0 {
            let Ok((i, msg)) = rx.recv() else { break };
            let (state, report) = (&mut states[i], &mut reports[i]);
            match msg {
                Msg::Batch(item) => match *item {
                    Ok(batch) if report.error.is_none() => {
                        match store_batch(engine, state, report, &batch) {
                            Ok(()) => finished[i] = !batch.more,
                            Err(e) => {
                                report.error = Some(format!("{e:#}"));
                                stop[i].store(true, Ordering::Relaxed);
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        if report.error.is_none() {
                            report.error = Some(format!("{e:#}"));
                        }
                    }
                },
                Msg::Done => {
                    running -= 1;
                    if report.error.is_none() && !finished[i] {
                        report.error = Some(format!(
                            "the export from {} ended before its last batch",
                            report.peer
                        ));
                    }
                    if report.error.is_none() {
                        state.last_pull = Some(Utc::now());
                    }
                    state.last_error = report.error.clone();
                    engine.store().set_peer_state(state)?;
                    match &report.error {
                        Some(e) => info!("pull from {}: {e}", report.peer),
                        None => debug!(
                            "pulled {} rows in {} batches from {}",
                            report.rows, report.batches, report.peer
                        ),
                    }
                }
            }
        }
        Ok(())
    })?;
    Ok(reports)
}

/// Store one batch and the peer's new position.
fn store_batch(
    engine: &mut Engine,
    state: &mut PeerState,
    report: &mut PullReport,
    batch: &SyncBatch,
) -> Result<()> {
    if let Some(known) = &state.machine
        && *known != batch.machine.name
    {
        info!(
            "{} now calls itself {} (was {known})",
            state.peer, batch.machine.name
        );
    }
    if batch.reset || state.db_id.as_deref() != Some(batch.db_id.as_str()) {
        if state.db_id.is_some() && report.batches == 0 {
            info!(
                "{} has a new database: pulling everything again",
                state.peer
            );
        }
        report.reset |= state.db_id.is_some();
    }
    report.rows += engine.ingest(batch)?;
    report.batches += 1;
    report.machine = Some(batch.machine.name.clone());
    state.machine = Some(batch.machine.name.clone());
    state.db_id = Some(batch.db_id.clone());
    state.cursor = batch.upto;
    engine.store().set_peer_state(state)?;
    Ok(())
}

#[cfg(test)]
mod tests;
