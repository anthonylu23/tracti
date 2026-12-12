//! `tracti hook session-start`: the `SessionStart` hook of Claude Code and
//! Codex (installed by `tracti hooks install`).
//!
//! It records who launched the session and where, as one
//! [`SessionLaunch`] JSON line appended to the launch spool next to the
//! database (`tracti scan` ingests it); it never opens the database for
//! writing. When the session starts inside a git repository, the line also
//! carries the working directory and the repository's root, so a worktree
//! deleted before the next scan still maps to its project. Then, if the session's project or account is at or over an
//! allocation, it prints one `{"systemMessage": …}` object, which both
//! tools show to the user only. It never prints anything else on stdout:
//! plain stdout of a `SessionStart` hook becomes model context.
//!
//! It never fails the session: every error ends in exit status 0 and
//! silence (one line on stderr with `TRACTI_DEBUG` set).
//!
//! Privacy: from the hook's stdin only `session_id`, `source`, `cwd`,
//! `hook_event_name` and `transcript_path` are read, and only `session_id`,
//! `source` and (inside a repository) `cwd` are stored, `cwd` with its
//! repository root: paths every session row already has. From the environment only `TRACTI_TAG` and
//! `REX_BLOCK`. Of other processes only program names (`comm`), never
//! command lines or environments.

use crate::cli::Cli;
use anyhow::{Context, Result};
use clap::Subcommand;
use serde::Deserialize;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tracti_engine::{Engine, EngineOptions};
use tracti_model::{AllocState, CheckQuery, Limit, NodeId, Provider, SessionLaunch, TractiApi};

#[derive(Subcommand, Debug)]
pub enum HookEvent {
    /// Record a session start (stdin: the tool's SessionStart JSON) and
    /// warn the user if its project or account is over an allocation.
    SessionStart {
        /// The tool running the hook: claude or codex (default: guessed
        /// from the transcript path).
        #[arg(long)]
        tool: Option<String>,
    },
}

/// The `rex block inspect` call is skipped past this.
const REX_TIMEOUT: Duration = Duration::from_millis(300);
/// The allocation check is abandoned past this (the hook stays silent).
const CHECK_BUDGET: Duration = Duration::from_millis(1500);
/// Longest stdin read.
const MAX_STDIN: u64 = 1 << 20;
/// Most parent processes recorded.
#[cfg(unix)]
const MAX_ANCESTRY: usize = tracti_engine::spool::MAX_ANCESTRY;

/// What is read from the hook's stdin. Everything else (prompts, if a tool
/// ever sends them, model names, permission modes) is ignored.
#[derive(Debug, Default, Deserialize)]
struct Input {
    session_id: Option<String>,
    cwd: Option<String>,
    source: Option<String>,
    hook_event_name: Option<String>,
    transcript_path: Option<String>,
}

/// Run a hook event and exit 0, whatever happens.
pub fn run(cli: &Cli, event: &HookEvent) -> ! {
    let debug = std::env::var_os("TRACTI_DEBUG").is_some_and(|v| !v.is_empty());
    let HookEvent::SessionStart { tool } = event;
    match session_start(cli, tool.as_deref()) {
        Ok(Some(message)) => {
            let out = serde_json::json!({ "systemMessage": message });
            let mut stdout = std::io::stdout().lock();
            let _ = writeln!(stdout, "{out}");
            let _ = stdout.flush();
        }
        Ok(None) => {}
        Err(e) => {
            if debug {
                eprintln!("tracti hook: {e:#}");
            }
        }
    }
    std::process::exit(0)
}

fn session_start(cli: &Cli, tool: Option<&str>) -> Result<Option<String>> {
    let started = Instant::now();
    let input = read_stdin()?;
    if input
        .hook_event_name
        .as_deref()
        .is_some_and(|e| e != "SessionStart")
    {
        anyhow::bail!("not a SessionStart event");
    }
    let session_id = input
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 200)
        .context("no session_id on stdin")?
        .to_string();
    let provider = provider(tool, input.transcript_path.as_deref());

    let rex_block = env_nonempty("REX_BLOCK").filter(|b| b.len() <= 200);
    let (rex_session, rex_label) = match &rex_block {
        Some(b) => rex_inspect(b).unwrap_or_default(),
        None => (None, None),
    };
    let launch = SessionLaunch {
        provider,
        session_id,
        started_at: chrono::Utc::now(),
        source: input.source.filter(|s| {
            !s.is_empty()
                && s.len() <= 32
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        }),
        tags: tracti_model::normalize_tags(&env_nonempty("TRACTI_TAG").unwrap_or_default()),
        rex_block,
        rex_label,
        rex_session,
        ancestry: ancestry(),
    };

    let db = match &cli.db {
        Some(p) => p.clone(),
        None => tracti_engine::config::default_db_path().context("no data directory")?,
    };
    let cwd = input.cwd.filter(|c| !c.is_empty());
    let repo_root = cwd
        .as_deref()
        .and_then(|c| tracti_collect::project::repo_root(Path::new(c)))
        .map(|r| r.display().to_string());
    let line = tracti_engine::spool::SpoolLine {
        launch,
        cwd: repo_root.as_ref().and(cwd.clone()),
        repo_root,
    };
    append_spool(&tracti_engine::config::launch_spool_path(&db), &line)?;
    if std::env::var_os("TRACTI_DEBUG").is_some_and(|v| !v.is_empty()) {
        eprintln!("tracti hook: launch recorded in {:?}", started.elapsed());
    }

    let Some(cwd) = cwd else {
        return Ok(None);
    };
    let opts = EngineOptions {
        db: Some(db),
        config: cli.config.clone(),
        roots: None,
        machine: cli.machine.clone(),
    };
    warn_with_budget(opts, provider, cwd, CHECK_BUDGET)
}

fn env_nonempty(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.trim().is_empty())
}

fn read_stdin() -> Result<Input> {
    let stdin = std::io::stdin();
    if std::io::IsTerminal::is_terminal(&stdin) {
        anyhow::bail!("stdin is a terminal");
    }
    let mut buf = Vec::new();
    stdin.lock().take(MAX_STDIN).read_to_end(&mut buf)?;
    Ok(serde_json::from_slice(&buf)?)
}

/// `--tool`, else Codex if the transcript is under a `.codex` directory,
/// else Claude.
fn provider(tool: Option<&str>, transcript: Option<&str>) -> Provider {
    if let Some(p) = tool.and_then(|t| t.parse().ok()) {
        return p;
    }
    match transcript {
        Some(t) if t.contains("/.codex/") || t.contains("\\.codex\\") => Provider::Codex,
        _ => Provider::Claude,
    }
}

/// Append one line with one `write` on an `O_APPEND` file, so lines of
/// concurrent hooks never interleave.
fn append_spool(path: &Path, launch: &tracti_engine::spool::SpoolLine) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut line = serde_json::to_vec(launch)?;
    line.push(b'\n');
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    f.write_all(&line)?;
    Ok(())
}

/// `rex block inspect BLOCK --json` → (Rex session, pane label), or `None`
/// when rex is missing, fails or takes longer than [`REX_TIMEOUT`].
fn rex_inspect(block: &str) -> Option<(Option<String>, Option<String>)> {
    let mut child = std::process::Command::new("rex")
        .args(["block", "inspect", block, "--json"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(MAX_STDIN).read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let out = rx.recv_timeout(REX_TIMEOUT).ok();
    if !matches!(child.try_wait(), Ok(Some(_))) {
        let _ = child.kill();
    }
    let _ = child.wait();
    let v: serde_json::Value = serde_json::from_slice(&out?).ok()?;
    let s = |p: &str| {
        v.pointer(p)
            .and_then(|x| x.as_str())
            .filter(|x| !x.is_empty() && x.len() <= 200)
            .map(str::to_string)
    };
    Some((s("/session_id"), s("/block/label")))
}

/// Program names of the parent processes, nearest first.
#[cfg(unix)]
fn ancestry() -> Vec<String> {
    let mut out = Vec::new();
    let mut pid = std::os::unix::process::parent_id();
    let table = process_table();
    while out.len() < MAX_ANCESTRY && pid > 0 {
        let Some((ppid, name)) = table(pid) else {
            break;
        };
        let name: String = name
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(64)
            .collect();
        if !name.is_empty() {
            out.push(name);
        }
        if pid == 1 || ppid == pid {
            break;
        }
        pid = ppid;
    }
    out
}

/// No parent-process walk off Unix.
#[cfg(not(unix))]
fn ancestry() -> Vec<String> {
    Vec::new()
}

/// pid → (parent pid, program name) from `/proc/<pid>/stat` (`comm`).
#[cfg(target_os = "linux")]
fn process_table() -> impl Fn(u32) -> Option<(u32, String)> {
    |pid| {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // `pid (comm) state ppid …`; comm may itself contain `)`.
        let (l, r) = (stat.find('(')?, stat.rfind(')')?);
        let comm = stat.get(l + 1..r)?.to_string();
        let ppid = stat.get(r + 1..)?.split_whitespace().nth(1)?.parse().ok()?;
        Some((ppid, comm))
    }
}

/// pid → (parent pid, program name) from one `ps -A -o pid=,ppid=,ucomm=`:
/// the kernel's name for the program, as on Linux. Never `args`, and not
/// `comm`, which shows the title a process gives itself (on macOS,
/// `sshd-session: <user>@<tty>` for every agent started over SSH).
#[cfg(all(unix, not(target_os = "linux")))]
fn process_table() -> impl Fn(u32) -> Option<(u32, String)> {
    let mut map = std::collections::HashMap::new();
    if let Ok(out) = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,ucomm="])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let mut it = line.split_whitespace();
            let (Some(pid), Some(ppid)) = (it.next(), it.next()) else {
                continue;
            };
            let (Ok(pid), Ok(ppid)) = (pid.parse::<u32>(), ppid.parse::<u32>()) else {
                continue;
            };
            let comm = it.collect::<Vec<_>>().join(" ");
            let name = comm.rsplit('/').next().unwrap_or_default().to_string();
            map.insert(pid, (ppid, name));
        }
    }
    move |pid| map.get(&pid).cloned()
}

/// [`warning`] on another thread, abandoned after `budget`.
fn warn_with_budget(
    opts: EngineOptions,
    provider: Provider,
    cwd: String,
    budget: Duration,
) -> Result<Option<String>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(warning(opts, provider, &cwd, budget));
    });
    match rx.recv_timeout(budget) {
        Ok(r) => r,
        Err(_) => anyhow::bail!("allocation check took longer than {budget:?}"),
    }
}

/// The user-facing warning for the session's project and account, if
/// either (or the account's provider) is at warn or over in an allocation.
fn warning(
    opts: EngineOptions,
    provider: Provider,
    cwd: &str,
    budget: Duration,
) -> Result<Option<String>> {
    let engine = Engine::open_read_only(opts, budget)?;
    let tz = crate::time::local_offset_secs();
    let mut found: Vec<(AllocState, String)> = Vec::new();

    // The project's own allocations (its chain would add every account
    // the project was ever used under, also other tools').
    if let Ok(Some(project)) = engine.project_for_dir(cwd) {
        let r = engine
            .check(&CheckQuery {
                tz_offset_secs: tz,
                own_only: true,
                ..CheckQuery::new(NodeId::Project(project.id.clone()))
            })
            .map_err(|e| anyhow::anyhow!(e.message))?;
        for s in &r.statuses {
            found.extend(describe(s, &format!("project {}", project.name)));
        }
    }

    // The login this session runs under, and its provider.
    let login = match provider {
        Provider::Claude => tracti_collect::accounts::detect_claude(engine.roots()),
        Provider::Codex => tracti_collect::accounts::detect_codex(engine.roots()),
        Provider::Antigravity => None,
    };
    if let Some(a) = login {
        let node = NodeId::Account {
            provider,
            account_id: tracti_model::ids::account_key(&a.account_id),
        };
        let r = engine
            .check(&CheckQuery {
                tz_offset_secs: tz,
                ..CheckQuery::new(node)
            })
            .map_err(|e| anyhow::anyhow!(e.message))?;
        let label = engine
            .config()
            .accounts
            .get(&format!("{provider}:{}", a.account_id))
            .and_then(|c| c.label.clone())
            .unwrap_or_else(|| crate::fmt::short_id(&a.account_id));
        for s in &r.statuses {
            let name = match &s.allocation.node {
                NodeId::Account { .. } => format!("{provider} account {label}"),
                NodeId::Provider(p) => format!("all {p} usage"),
                other => other.to_string(),
            };
            found.extend(describe(s, &name));
        }
    }

    if found.is_empty() {
        return Ok(None);
    }
    // Over first.
    found.sort_by_key(|(s, _)| u8::from(*s != AllocState::Over));
    let parts: Vec<String> = found.into_iter().map(|(_, m)| m).collect();
    Ok(Some(format!("tracti: {}", parts.join("; "))))
}

/// `project X is over its weekly limit ($52.10/$50.00)` for a status at
/// warn or over.
fn describe(s: &tracti_model::AllocationStatus, name: &str) -> Option<(AllocState, String)> {
    let verb = match s.state {
        AllocState::Over => "is over",
        AllocState::Warn => "is close to",
        AllocState::Ok | AllocState::Unknown => return None,
    };
    let (used, limit) = match s.allocation.limit {
        Limit::Usd(l) => (crate::fmt::usd(s.used_usd), crate::fmt::usd(l)),
        Limit::Percent(l) => (
            s.used_percent
                .map_or_else(|| "?".into(), |u| format!("{u:.0}%")),
            format!("{l}%"),
        ),
    };
    Some((
        s.state,
        format!(
            "{name} {verb} its {} limit ({used}/{limit})",
            s.allocation.window
        ),
    ))
}
