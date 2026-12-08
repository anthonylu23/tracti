//! `tracti hooks install | uninstall | status`: tracti's entries in the agents'
//! settings files.
//!
//! - Claude Code `settings.json` (`$CLAUDE_CONFIG_DIR` or `~/.claude`): a
//!   `SessionStart` command hook running `tracti hook session-start --tool
//!   claude`. tracti does not touch the status line; a status line left
//!   wrapped by an earlier tracti (`tracti statusline --wrap '<original>'`, a
//!   command that no longer exists) is restored to the original by both
//!   install and uninstall.
//! - Codex `hooks.json` (`$CODEX_HOME` or `~/.codex`): the same hook with
//!   `--tool codex`. Codex asks the user to trust a new hook once (`/hooks`);
//!   its trust records in `config.toml` are never edited.
//!
//! Hooks run the absolute path of the tracti binary: agents launched from a GUI,
//! launchd or a terminal multiplexer do not always have `~/.cargo/bin` on
//! their `PATH`, and a hook that cannot find `tracti` silently records nothing.
//!
//! Every other key, hook and group is kept as it is, in its order; tracti's
//! group is appended after the others (Codex keys hook trust by position,
//! so an earlier hook such as Rex's keeps its trust). Writes are atomic
//! (temporary file and rename) and preceded by a backup
//! (`<file>.tracti-backup-<timestamp>`). Installing twice changes nothing.

use crate::cli::Cli;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use clap::Subcommand;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use tracti_collect::Roots;

#[derive(Subcommand, Debug)]
pub enum HooksAction {
    /// Add tracti's SessionStart hook to Claude Code and Codex (each file is
    /// backed up first).
    Install {
        /// Show the changes as a diff and write nothing.
        #[arg(long)]
        dry_run: bool,
        /// The tracti binary the hooks run (default: this one).
        #[arg(long, value_name = "PATH")]
        tracti: Option<PathBuf>,
    },
    /// Remove tracti's hooks.
    Uninstall {
        /// Show the changes as a diff and write nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// What is installed in each file, and when the hook last recorded a
    /// session start.
    Status,
}

/// Seconds an agent waits for the hook.
pub const HOOK_TIMEOUT_SECS: u64 = 5;

/// The files tracti edits or reads.
#[derive(Debug, Clone)]
pub struct Targets {
    pub claude_dir: PathBuf,
    pub codex_dir: PathBuf,
    pub spool: PathBuf,
}

impl Targets {
    pub fn new(roots: &Roots, db: &Path) -> Targets {
        Targets {
            claude_dir: roots.claude.clone(),
            codex_dir: roots.codex.clone(),
            spool: tracti_engine::config::launch_spool_path(db),
        }
    }
    fn claude_settings(&self) -> PathBuf {
        self.claude_dir.join("settings.json")
    }
    fn codex_hooks(&self) -> PathBuf {
        self.codex_dir.join("hooks.json")
    }
}

/// A planned change to one file (`after: None` removes it).
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub path: PathBuf,
    pub before: Option<String>,
    pub after: Option<String>,
}

impl Change {
    fn is_noop(&self) -> bool {
        self.before == self.after
    }
}

/// What planning found besides the changes (shown to the user).
#[derive(Debug, Default)]
pub struct Plan {
    pub changes: Vec<Change>,
    pub notes: Vec<String>,
}

pub fn run(cli: &Cli, action: &HooksAction) -> Result<()> {
    let roots = Roots::from_env().context("cannot determine the home directory")?;
    let db = match &cli.db {
        Some(p) => p.clone(),
        None => tracti_engine::config::default_db_path().context("no data directory")?,
    };
    let t = Targets::new(&roots, &db);
    match action {
        HooksAction::Install { dry_run, tracti } => {
            let tracti = tracti_program(tracti.as_deref())?;
            let plan = plan_install(&t, &tracti)?;
            let codex_new = plan
                .changes
                .iter()
                .any(|c| c.path == t.codex_hooks() && !c.is_noop());
            finish(&plan, *dry_run)?;
            if codex_new {
                println!(
                    "Codex runs a new or changed hook only after you trust it: start Codex and review it with /hooks."
                );
            }
            Ok(())
        }
        HooksAction::Uninstall { dry_run } => finish(&plan_uninstall(&t)?, *dry_run),
        HooksAction::Status => {
            let st = status(&t);
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&st)?);
            } else {
                print_status(&st);
            }
            Ok(())
        }
    }
}

/// The shell-quoted program the hooks run.
fn tracti_program(given: Option<&Path>) -> Result<String> {
    let path = match given {
        Some(p) => std::path::absolute(p)?,
        None => std::env::current_exe().context("locating the tracti binary")?,
    };
    let path = std::fs::canonicalize(&path).unwrap_or(path);
    let s = path.to_string_lossy().into_owned();
    if s.contains("/target/debug/") || s.contains("/target/release/") {
        eprintln!(
            "note: the hooks will run {s}, a build directory; pass --tracti ~/.cargo/bin/tracti for the installed binary"
        );
    }
    Ok(sh_quote(&s))
}

fn finish(plan: &Plan, dry_run: bool) -> Result<()> {
    for n in &plan.notes {
        println!("{n}");
    }
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    for c in &plan.changes {
        let p = c.path.display();
        if c.is_noop() {
            println!("{p}: up to date");
            continue;
        }
        if dry_run {
            println!("--- {p}");
            print!(
                "{}",
                diff(
                    c.before.as_deref().unwrap_or(""),
                    c.after.as_deref().unwrap_or("")
                )
            );
            continue;
        }
        let backup = apply(c, &stamp)?;
        let what = match (&c.before, &c.after) {
            (None, _) => "created",
            (Some(_), None) => "removed",
            _ => "updated",
        };
        match backup {
            Some(b) => println!("{what} {p} (backup: {})", b.display()),
            None => println!("{what} {p}"),
        }
    }
    if dry_run {
        println!("(dry run: nothing written)");
    }
    Ok(())
}

// ---------------------------------------------------------------- planning

pub fn plan_install(t: &Targets, tracti: &str) -> Result<Plan> {
    let mut plan = Plan::default();
    if t.claude_dir.is_dir() {
        let cmd = hook_command(tracti, "claude");
        plan.changes.push(edit(&t.claude_settings(), false, |doc| {
            let changed = add_hook(doc, &cmd)?;
            // An earlier tracti wrapped the status line; that command is gone.
            Ok(unwrap_statusline(doc) | changed)
        })?);
    } else {
        plan.notes.push(format!(
            "Claude Code: {} not found; skipped",
            t.claude_dir.display()
        ));
    }
    if t.codex_dir.is_dir() {
        let cmd = hook_command(tracti, "codex");
        plan.changes
            .push(edit(&t.codex_hooks(), false, |doc| add_hook(doc, &cmd))?);
    } else {
        plan.notes.push(format!(
            "Codex: {} not found; skipped",
            t.codex_dir.display()
        ));
    }
    Ok(plan)
}

pub fn plan_uninstall(t: &Targets) -> Result<Plan> {
    let mut plan = Plan::default();
    for (path, statusline) in [(t.claude_settings(), true), (t.codex_hooks(), false)] {
        if !path.exists() {
            continue;
        }
        plan.changes.push(edit(&path, true, |doc| {
            let mut changed = remove_hook(doc);
            if statusline {
                changed |= unwrap_statusline(doc);
            }
            Ok(changed)
        })?);
    }
    Ok(plan)
}

/// Read `path` as a JSON object, edit it, and plan writing it back
/// (removing it if `remove_empty` and nothing is left).
fn edit(
    path: &Path,
    remove_empty: bool,
    f: impl FnOnce(&mut Map<String, Value>) -> Result<bool>,
) -> Result<Change> {
    let before = match std::fs::read_to_string(path) {
        Ok(s) => Some(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut doc = match before.as_deref() {
        None => Map::new(),
        Some(s) if s.trim().is_empty() => Map::new(),
        Some(s) => match serde_json::from_str::<Value>(s)
            .with_context(|| format!("{} is not valid JSON; not touching it", path.display()))?
        {
            Value::Object(m) => m,
            _ => bail!("{} is not a JSON object; not touching it", path.display()),
        },
    };
    let changed = f(&mut doc).with_context(|| format!("in {}", path.display()))?;
    let after = if !changed {
        before.clone()
    } else if remove_empty && doc.is_empty() {
        None
    } else {
        let mut s = serde_json::to_string_pretty(&Value::Object(doc))?;
        if before.as_deref().is_none_or(|b| b.ends_with('\n')) {
            s.push('\n');
        }
        Some(s)
    };
    Ok(Change {
        path: path.to_path_buf(),
        before,
        after,
    })
}

pub fn hook_command(tracti: &str, tool: &str) -> String {
    format!("{tracti} hook session-start --tool {tool}")
}

fn is_tracti_program(word: &str) -> bool {
    Path::new(word).file_name().is_some_and(|n| n == "tracti")
}

/// `…/tracti hook session-start …`.
fn is_tracti_hook(cmd: &str) -> bool {
    matches!(shell_words(cmd).as_deref(),
        Some([p, h, s, ..]) if is_tracti_program(p) && h == "hook" && s == "session-start")
}

fn command_of(h: &Value) -> Option<&str> {
    h.get("command").and_then(Value::as_str)
}

/// Add tracti's `SessionStart` hook (or update its command in place).
fn add_hook(doc: &mut Map<String, Value>, cmd: &str) -> Result<bool> {
    let hooks = doc
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("`hooks` is not an object")?;
    let groups = hooks
        .entry("SessionStart")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .context("`hooks.SessionStart` is not an array")?;
    for g in groups.iter_mut() {
        for h in g
            .get_mut("hooks")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if command_of(h).is_some_and(is_tracti_hook) {
                if command_of(h) == Some(cmd) {
                    return Ok(false);
                }
                h["command"] = json!(cmd);
                return Ok(true);
            }
        }
    }
    groups.push(json!({
        "hooks": [{ "type": "command", "command": cmd, "timeout": HOOK_TIMEOUT_SECS }]
    }));
    Ok(true)
}

/// Remove tracti's `SessionStart` hooks, and any group or table left empty by
/// that.
fn remove_hook(doc: &mut Map<String, Value>) -> bool {
    let Some(hooks) = doc.get_mut("hooks").and_then(Value::as_object_mut) else {
        return false;
    };
    let Some(groups) = hooks.get_mut("SessionStart").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    groups.retain_mut(|g| {
        let Some(hs) = g.get_mut("hooks").and_then(Value::as_array_mut) else {
            return true;
        };
        let n = hs.len();
        hs.retain(|h| !command_of(h).is_some_and(is_tracti_hook));
        if hs.len() == n {
            return true;
        }
        changed = true;
        !hs.is_empty()
    });
    if changed && groups.is_empty() {
        hooks.shift_remove("SessionStart");
    }
    if changed && hooks.is_empty() {
        doc.shift_remove("hooks");
    }
    changed
}

/// What a status-line command is, as far as tracti is concerned.
#[derive(Debug, PartialEq)]
enum StatusLine {
    /// `tracti statusline`.
    Plain,
    /// `tracti statusline --wrap '<original>'`.
    Wrapped(String),
}

fn parse_statusline(cmd: &str) -> Option<StatusLine> {
    let w = shell_words(cmd)?;
    match w.as_slice() {
        [p, s] if is_tracti_program(p) && s == "statusline" => Some(StatusLine::Plain),
        [p, s, f, orig] if is_tracti_program(p) && s == "statusline" && f == "--wrap" => {
            Some(StatusLine::Wrapped(orig.clone()))
        }
        _ => None,
    }
}

/// Restore a status line an earlier tracti wrapped (`tracti statusline --wrap
/// '<original>'`), or remove a bare `tracti statusline`.
fn unwrap_statusline(doc: &mut Map<String, Value>) -> bool {
    let Some(sl) = doc.get_mut("statusLine").and_then(Value::as_object_mut) else {
        return false;
    };
    match sl
        .get("command")
        .and_then(Value::as_str)
        .and_then(parse_statusline)
    {
        None => false,
        Some(StatusLine::Wrapped(o)) => {
            sl.insert("command".into(), json!(o));
            true
        }
        Some(StatusLine::Plain) => {
            doc.shift_remove("statusLine");
            true
        }
    }
}

// ------------------------------------------------------------------ quoting

/// Quote for a POSIX shell (unchanged if it needs no quoting).
pub fn sh_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./=:,+@%-".contains(c))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Split a command line into words as a POSIX shell would (quotes and
/// backslashes; no expansion). `None` on an unterminated quote.
pub fn shell_words(s: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        ch => cur.push(ch),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            ch @ ('"' | '\\' | '$' | '`') => cur.push(ch),
                            '\n' => {}
                            ch => {
                                cur.push('\\');
                                cur.push(ch);
                            }
                        },
                        ch => cur.push(ch),
                    }
                }
            }
            '\\' => {
                in_word = true;
                match chars.next()? {
                    '\n' => {}
                    ch => cur.push(ch),
                }
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    Some(words)
}

// ----------------------------------------------------------------- writing

/// Back up and write (or remove) one file. Returns the backup's path.
fn apply(c: &Change, stamp: &str) -> Result<Option<PathBuf>> {
    // Write through a symlink (dotfile managers), not over it.
    let target = std::fs::canonicalize(&c.path).unwrap_or_else(|_| c.path.clone());
    let now = match std::fs::read_to_string(&target) {
        Ok(s) => Some(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("reading {}", target.display())),
    };
    if now != c.before {
        bail!(
            "{} changed while tracti was reading it; run the command again",
            c.path.display()
        );
    }
    let backup = match &c.before {
        Some(_) => {
            let b = backup_path(&target, stamp);
            std::fs::copy(&target, &b)
                .with_context(|| format!("backing up {} to {}", target.display(), b.display()))?;
            Some(b)
        }
        None => None,
    };
    match &c.after {
        Some(text) => write_atomic(&target, text)?,
        None => std::fs::remove_file(&target)
            .with_context(|| format!("removing {}", target.display()))?,
    }
    Ok(backup)
}

fn backup_path(path: &Path, stamp: &str) -> PathBuf {
    let base = format!("{}.tracti-backup-{stamp}", path.display());
    let mut p = PathBuf::from(&base);
    let mut i = 2;
    while p.exists() {
        p = PathBuf::from(format!("{base}-{i}"));
        i += 1;
    }
    p
}

/// Write via a temporary file in the same directory and a rename, keeping
/// the file's permissions.
fn write_atomic(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let dir = path.parent().context("no parent directory")?;
    std::fs::create_dir_all(dir)?;
    let name = path.file_name().context("no file name")?.to_string_lossy();
    let tmp = dir.join(format!(".{name}.tracti-tmp-{}", std::process::id()));
    let result = (|| -> Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        if let Ok(md) = std::fs::metadata(path) {
            std::fs::set_permissions(&tmp, md.permissions())?;
        }
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.with_context(|| format!("writing {}", path.display()))
}

/// A line diff of `a` → `b` (`-`/`+`, two lines of context).
pub fn diff(a: &str, b: &str) -> String {
    let a: Vec<&str> = a.lines().collect();
    let b: Vec<&str> = b.lines().collect();
    let (n, m) = (a.len(), b.len());
    // lcs[i][j]: longest common subsequence of a[i..] and b[j..].
    let mut lcs = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if a[i] == b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let mut ops: Vec<(char, &str)> = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            ops.push((' ', a[i]));
            i += 1;
            j += 1;
        } else if i < n && (j == m || lcs[i + 1][j] >= lcs[i][j + 1]) {
            // Removals before additions.
            ops.push(('-', a[i]));
            i += 1;
        } else {
            ops.push(('+', b[j]));
            j += 1;
        }
    }
    const CONTEXT: usize = 2;
    let near = |k: usize| {
        let lo = k.saturating_sub(CONTEXT);
        let hi = (k + CONTEXT).min(ops.len() - 1);
        ops[lo..=hi].iter().any(|(c, _)| *c != ' ')
    };
    let mut out = String::new();
    let mut skipped = false;
    for (k, (c, line)) in ops.iter().enumerate() {
        if near(k) {
            if skipped {
                out.push_str("  …\n");
                skipped = false;
            }
            out.push_str(&format!("{c} {line}\n"));
        } else {
            skipped = true;
        }
    }
    out
}

// ------------------------------------------------------------------ status

#[derive(Debug, Serialize)]
pub struct HooksStatus {
    pub files: Vec<FileStatus>,
    pub spool: SpoolStatus,
}

#[derive(Debug, Serialize)]
pub struct FileStatus {
    pub tool: &'static str,
    pub path: PathBuf,
    pub exists: bool,
    /// tracti's `SessionStart` hook command, if installed.
    pub hook: Option<String>,
    /// Other `SessionStart` hooks (e.g. Rex's).
    pub other_session_start_hooks: usize,
    /// `wrapped`, `tracti`, `other` or `none` (Claude Code only).
    pub status_line: Option<&'static str>,
    /// The command tracti's status line wraps.
    pub status_line_wraps: Option<String>,
    /// Codex: whether `config.toml` holds a trust record for tracti's hook.
    pub codex_trust_recorded: Option<bool>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SpoolStatus {
    pub path: PathBuf,
    pub launches: usize,
    pub modified: Option<DateTime<Utc>>,
    pub last_launch: Option<DateTime<Utc>>,
}

pub fn status(t: &Targets) -> HooksStatus {
    let mut files = vec![file_status("claude", &t.claude_settings())];
    let mut codex = file_status("codex", &t.codex_hooks());
    if codex.hook.is_some() {
        codex.codex_trust_recorded = Some(codex_trusted(t).unwrap_or(false));
    }
    files.push(codex);
    HooksStatus {
        files,
        spool: spool_status(&t.spool),
    }
}

fn read_doc(path: &Path) -> Result<Option<Map<String, Value>>> {
    match std::fs::read_to_string(path) {
        Ok(s) => match serde_json::from_str(&s)? {
            Value::Object(m) => Ok(Some(m)),
            _ => bail!("not a JSON object"),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// `(group, handler)` positions and commands of every `SessionStart` hook.
fn session_start_hooks(doc: &Map<String, Value>) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let groups = doc
        .get("hooks")
        .and_then(|h| h.get("SessionStart"))
        .and_then(Value::as_array);
    for (g, group) in groups.into_iter().flatten().enumerate() {
        let hs = group.get("hooks").and_then(Value::as_array);
        for (h, handler) in hs.into_iter().flatten().enumerate() {
            out.push((g, h, command_of(handler).unwrap_or_default().to_string()));
        }
    }
    out
}

fn file_status(tool: &'static str, path: &Path) -> FileStatus {
    let mut st = FileStatus {
        tool,
        path: path.to_path_buf(),
        exists: path.exists(),
        hook: None,
        other_session_start_hooks: 0,
        status_line: None,
        status_line_wraps: None,
        codex_trust_recorded: None,
        error: None,
    };
    let doc = match read_doc(path) {
        Ok(Some(d)) => d,
        Ok(None) => Map::new(),
        Err(e) => {
            st.error = Some(format!("{e:#}"));
            return st;
        }
    };
    for (_, _, cmd) in session_start_hooks(&doc) {
        if is_tracti_hook(&cmd) {
            st.hook = Some(cmd);
        } else {
            st.other_session_start_hooks += 1;
        }
    }
    if tool == "claude" {
        let cmd = doc
            .get("statusLine")
            .and_then(|s| s.get("command"))
            .and_then(Value::as_str);
        st.status_line = Some(match cmd.map(|c| (c, parse_statusline(c))) {
            None => "none",
            Some((_, Some(StatusLine::Plain))) => "tracti",
            Some((_, Some(StatusLine::Wrapped(o)))) => {
                st.status_line_wraps = Some(o);
                "wrapped"
            }
            Some((_, None)) => "other",
        });
    }
    st
}

/// Whether Codex's `config.toml` has a `[hooks.state."<file>:session_start:<g>:<h>"]`
/// trust record for tracti's hook (read only; never edited).
fn codex_trusted(t: &Targets) -> Result<bool> {
    let path = t.codex_hooks();
    let Some(doc) = read_doc(&path)? else {
        return Ok(false);
    };
    let Some((g, h, _)) = session_start_hooks(&doc)
        .into_iter()
        .find(|(_, _, c)| is_tracti_hook(c))
    else {
        return Ok(false);
    };
    let text = std::fs::read_to_string(t.codex_dir.join("config.toml"))?;
    let config: toml::Table = toml::from_str(&text)?;
    let key = format!("{}:session_start:{g}:{h}", path.display());
    Ok(config
        .get("hooks")
        .and_then(|h| h.get("state"))
        .and_then(|s| s.get(&key))
        .and_then(|e| e.get("trusted_hash"))
        .is_some())
}

fn spool_status(path: &Path) -> SpoolStatus {
    let mut st = SpoolStatus {
        path: path.to_path_buf(),
        launches: 0,
        modified: None,
        last_launch: None,
    };
    if let Ok(md) = std::fs::metadata(path) {
        st.modified = md.modified().ok().map(DateTime::<Utc>::from);
    }
    if let Ok(text) = std::fs::read_to_string(path) {
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            st.launches += 1;
            if let Ok(l) = serde_json::from_str::<tracti_model::SessionLaunch>(line) {
                st.last_launch = st.last_launch.max(Some(l.started_at));
            }
        }
    }
    st
}

fn print_status(st: &HooksStatus) {
    let now = Utc::now();
    for f in &st.files {
        let tool = if f.tool == "claude" {
            "Claude Code"
        } else {
            "Codex"
        };
        println!("{tool}: {}", f.path.display());
        if let Some(e) = &f.error {
            println!("  cannot read it: {e}");
            continue;
        }
        if !f.exists {
            println!("  (no file)");
        }
        let others = match f.other_session_start_hooks {
            0 => String::new(),
            n => format!(
                " ({n} other SessionStart hook{} kept)",
                if n == 1 { "" } else { "s" }
            ),
        };
        match &f.hook {
            Some(cmd) => println!("  SessionStart hook: installed: {cmd}{others}"),
            None => println!("  SessionStart hook: not installed{others}"),
        }
        match f.codex_trust_recorded {
            Some(true) => println!("  Codex trust: recorded"),
            Some(false) => {
                println!("  Codex trust: not yet (start Codex and trust the hook with /hooks)")
            }
            None => {}
        }
        // tracti no longer has a status line; flag one an earlier tracti left.
        match (f.status_line, &f.status_line_wraps) {
            (Some("wrapped"), Some(o)) => println!(
                "  status line: still wrapped by an earlier tracti; `tracti hooks install` restores: {o}"
            ),
            (Some("tracti"), _) => {
                println!(
                    "  status line: set to an earlier tracti's; `tracti hooks install` removes it"
                )
            }
            _ => {}
        }
    }
    let s = &st.spool;
    println!("launch spool: {}", s.path.display());
    match s.last_launch {
        Some(t) => println!(
            "  {} launches; last recorded {}",
            s.launches,
            crate::fmt::ago(Some(t), now)
        ),
        None if s.launches > 0 => println!("  {} lines, none readable", s.launches),
        None => println!("  nothing recorded yet"),
    }
}

#[cfg(test)]
#[path = "hooks_install_tests.rs"]
mod tests;
