//! `tracti-collect`: reads what agent tools write locally and turns it into
//! [`tracti_model::IngestBatch`]es.
//!
//! - [`discover`] finds log files per provider.
//! - [`scan_file`] parses a file *incrementally*: from a byte offset, with a
//!   small per-file context carried between passes, so re-scans only read
//!   appended lines.
//! - [`accounts`] detects logged-in accounts and plans.
//! - [`plan_meters`] reads plan usage from the providers' endpoints.
//! - [`project`] maps working directories to canonical projects.
//! - [`system`] samples this machine's resources (CPU, memory, GPUs, temperatures).
//!
//! Collectors never keep prompt or response text: only token counts, ids,
//! timestamps, models, working directories and (optionally) session titles.

pub mod accounts;
pub mod antigravity;
pub mod claude;
pub mod codex;
mod lines;
pub mod plan_meters;
pub mod project;
pub mod system;
pub(crate) mod util;

use std::path::{Path, PathBuf};
use tracti_model::{IngestBatch, Provider};

/// Where a provider keeps its logs on this machine.
#[derive(Debug, Clone)]
pub struct Roots {
    /// `~/.claude` (or `$CLAUDE_CONFIG_DIR`).
    pub claude: PathBuf,
    /// `~/.codex` (or `$CODEX_HOME`).
    pub codex: PathBuf,
    /// `~/.gemini/antigravity-cli`.
    pub antigravity: PathBuf,
    /// `$HOME`, for files such as `~/.claude.json`.
    pub home: PathBuf,
}

impl Roots {
    /// Default locations, honoring `CLAUDE_CONFIG_DIR` and `CODEX_HOME`.
    pub fn from_env() -> Option<Roots> {
        let home = dirs::home_dir()?;
        let env_dir = |k: &str| {
            std::env::var_os(k)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        Some(Roots {
            claude: env_dir("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.join(".claude")),
            codex: env_dir("CODEX_HOME").unwrap_or_else(|| home.join(".codex")),
            antigravity: home.join(".gemini").join("antigravity-cli"),
            home,
        })
    }

    /// Roots under one directory, for tests and fixtures.
    pub fn under(home: &Path) -> Roots {
        Roots {
            claude: home.join(".claude"),
            codex: home.join(".codex"),
            antigravity: home.join(".gemini").join("antigravity-cli"),
            home: home.to_path_buf(),
        }
    }
}

/// A log file to scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFile {
    pub provider: Provider,
    pub path: PathBuf,
}

/// True for a zstd-compressed JSONL file (`*.jsonl.zst`), which Codex makes
/// of a finished rollout.
pub fn is_compressed_jsonl(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".jsonl.zst"))
}

/// Find every log file `tracti` knows how to read.
pub fn discover(roots: &Roots) -> Vec<SourceFile> {
    let mut out = Vec::new();
    // `compressed`: also take `*.jsonl.zst` (Codex compresses finished rollouts).
    let mut jsonl_under = |provider, dir: PathBuf, compressed: bool| {
        if !dir.is_dir() {
            return;
        }
        for entry in walkdir::WalkDir::new(&dir)
            .follow_links(false)
            .into_iter()
            .flatten()
        {
            let path = entry.path();
            if entry.file_type().is_file()
                && (path.extension().is_some_and(|e| e == "jsonl")
                    || (compressed && is_compressed_jsonl(path)))
            {
                out.push(SourceFile {
                    provider,
                    path: entry.into_path(),
                });
            }
        }
    };
    jsonl_under(Provider::Claude, roots.claude.join("projects"), false);
    jsonl_under(Provider::Codex, roots.codex.join("sessions"), true);
    jsonl_under(Provider::Codex, roots.codex.join("archived_sessions"), true);
    let index = roots.codex.join(codex::SESSION_INDEX);
    if index.is_file() {
        out.push(SourceFile {
            provider: Provider::Codex,
            path: index,
        });
    }
    let agy = roots.antigravity.join(antigravity::CONVERSATIONS);
    if let Ok(entries) = std::fs::read_dir(&agy) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "db") && path.is_file() {
                out.push(SourceFile {
                    provider: Provider::Antigravity,
                    path,
                });
            }
        }
    }
    let summaries = roots.antigravity.join(antigravity::SUMMARIES);
    if summaries.is_file() {
        out.push(SourceFile {
            provider: Provider::Antigravity,
            path: summaries,
        });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// True for a source that is a SQLite database (in WAL mode, its writes land
/// in `<path>-wal` first: watch both).
pub fn is_database(file: &SourceFile) -> bool {
    file.provider == Provider::Antigravity
}

/// Result of one incremental pass over one file.
#[derive(Debug, Clone, Default)]
pub struct ScanOutput {
    pub batch: IngestBatch,
    /// Offset just past the last complete line read.
    pub end_offset: u64,
    /// Provider-specific context to pass to the next pass over this file.
    pub ctx: serde_json::Value,
}

/// Version of a provider's parsers. Bump it when a fix means files already
/// read must be read again (e.g. records were missed): the engine then drops
/// that provider's scan cursors once, and ingestion's stable keys keep the
/// re-read from double counting. A version never recorded counts as 1.
pub fn parser_version(provider: Provider) -> u32 {
    match provider {
        // 2: recover the model when usage precedes its turn context.
        Provider::Codex => 2,
        // 2: recover model names and recorded owners from later observations.
        Provider::Claude => 2,
        // 2: generations seen at status 8 before completing were dropped.
        // 3: recover names for generations ingested with only a model enum.
        Provider::Antigravity => 3,
    }
}

/// Parse `path` from `offset`, continuing from `ctx` (pass `Value::Null` on
/// the first pass). Only complete (newline-terminated) lines are consumed.
/// Databases (Antigravity) ignore `offset` and resume from `ctx`. Compressed
/// Codex rollouts ignore both: they are read whole, and `end_offset` is
/// their compressed size.
pub fn scan_file(
    provider: Provider,
    path: &Path,
    offset: u64,
    ctx: serde_json::Value,
) -> anyhow::Result<ScanOutput> {
    match provider {
        Provider::Claude => claude::scan(path, offset, ctx),
        Provider::Codex if path.file_name().is_some_and(|n| n == codex::SESSION_INDEX) => {
            codex::scan_index(path, offset)
        }
        Provider::Codex => codex::scan(path, offset, ctx),
        Provider::Antigravity
            if path
                .file_name()
                .is_some_and(|n| n == antigravity::SUMMARIES) =>
        {
            antigravity::scan_summaries(path)
        }
        Provider::Antigravity => antigravity::scan_conversation(path, ctx),
    }
}
