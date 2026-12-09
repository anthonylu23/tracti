//! The launch spool: `tracti hook session-start` appends one JSON line (a
//! [`SessionLaunch`]) per agent session start to `launches.jsonl` next to
//! the database, without opening the database. Scans read it incrementally
//! from a byte offset kept in `meta` (with the file's inode, so a rotated
//! or truncated spool is read again from the start) and insert each launch
//! under this machine's name. Only complete lines are read; malformed lines
//! are skipped and counted. Re-reading is harmless: a launch's key
//! `(provider, session_id, started_at)` makes repeats no-ops.
//!
//! A line may also carry the session's working directory and the root of
//! the repository it was in ([`SpoolLine`]): a worktree deleted before the
//! next scan still maps to its repository, resolved from that root (for a
//! linked worktree, the main checkout, which outlives it). Older scanners
//! ignore the extra fields.

use crate::{Engine, config};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use tracti_model::{ResolveMethod, SessionLaunch, normalize_tags};

/// One spool line: a launch, and where it started when that was inside a
/// git repository.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpoolLine {
    #[serde(flatten)]
    pub launch: SessionLaunch,
    /// The session's working directory, when it was in a repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The root of that repository (a linked worktree's main checkout).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<String>,
}

const CURSOR_KEY: &str = "launch_spool_cursor";
/// Most ancestry entries kept per launch.
pub const MAX_ANCESTRY: usize = 8;

#[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
struct SpoolCursor {
    inode: u64,
    offset: u64,
}

/// What one pass over the spool read.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct SpoolPass {
    /// Launches read (repeats of stored launches included).
    pub launches: usize,
    /// Lines that were not a launch.
    pub malformed: usize,
}

fn inode(md: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    return std::os::unix::fs::MetadataExt::ino(md);
    #[cfg(not(unix))]
    {
        let _ = md;
        0
    }
}

impl Engine {
    /// Ingest new complete lines of the launch spool (all of it with
    /// `full`).
    pub(crate) fn ingest_spool(&mut self, full: bool) -> Result<SpoolPass> {
        let path = config::launch_spool_path(&self.db_path);
        let mut file = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(SpoolPass::default()),
            Err(e) => return Err(e).with_context(|| format!("opening {}", path.display())),
        };
        let md = file.metadata()?;
        let ino = inode(&md);
        let stored: Option<SpoolCursor> = if full {
            None
        } else {
            self.store
                .meta_get(CURSOR_KEY)?
                .and_then(|s| serde_json::from_str(&s).ok())
        };
        let start = match stored {
            Some(c) if c.inode == ino && c.offset <= md.len() => {
                if c.offset == md.len() {
                    return Ok(SpoolPass::default());
                }
                c.offset
            }
            // New, rotated or truncated: from the start.
            _ => 0,
        };
        file.seek(SeekFrom::Start(start))?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)?;
        // Complete lines only: a hook may be writing the last one.
        let end = buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let mut pass = SpoolPass::default();
        let mut launches = Vec::new();
        let mut repos: BTreeMap<String, String> = BTreeMap::new();
        for line in buf[..end].split(|&b| b == b'\n') {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            match serde_json::from_slice::<SpoolLine>(line) {
                Ok(SpoolLine {
                    launch: mut l,
                    cwd,
                    repo_root,
                }) if !l.session_id.is_empty() => {
                    // The spool is a plain file: hold it to the hook's rules.
                    l.tags = normalize_tags(&l.tags.join(","));
                    l.ancestry.truncate(MAX_ANCESTRY);
                    launches.push(l);
                    if let (Some(cwd), Some(root)) = (cwd, repo_root) {
                        repos.insert(cwd, root);
                    }
                }
                _ => pass.malformed += 1,
            }
        }
        pass.launches = launches.len();
        let cursor = serde_json::to_string(&SpoolCursor {
            inode: ino,
            offset: start + end as u64,
        })?;
        let machine = self.machine.clone();
        self.store.tx(|tx| {
            for l in &launches {
                tx.insert_launch(l, &machine)?;
            }
            tx.meta_set(CURSOR_KEY, &cursor)
        })?;
        self.map_launch_dirs(&repos)?;
        Ok(pass)
    }

    /// Map launch directories to the repositories they were in, where no
    /// stronger mapping exists. Resolved before the write transaction (see
    /// [`Engine::reresolve`]).
    fn map_launch_dirs(&mut self, repos: &BTreeMap<String, String>) -> Result<()> {
        if repos.is_empty() {
            return Ok(());
        }
        let machine = self.machine.clone();
        let previous = self.store.project_mappings(&machine)?;
        let git = crate::rank(ResolveMethod::Git);
        let found: Vec<_> = repos
            .iter()
            .filter(|(cwd, _)| {
                previous
                    .get(*cwd)
                    .is_none_or(|(_, m)| crate::rank(*m) < git)
            })
            .filter_map(|(cwd, root)| {
                let r = self.resolver.resolve(root, None);
                (r.method == ResolveMethod::Git).then_some((cwd, r.project?))
            })
            .collect();
        if found.is_empty() {
            return Ok(());
        }
        self.store.tx(|tx| {
            for (cwd, p) in &found {
                tx.set_project_map(&machine, cwd, Some(p), ResolveMethod::Git)?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::{Engine, EngineOptions};
    use std::io::Write;
    use tracti_collect::Roots;
    use tracti_model::{Provider, SessionLaunch};

    fn engine(dir: &std::path::Path) -> Engine {
        std::fs::write(dir.join("config.toml"), "").unwrap();
        Engine::open(EngineOptions {
            db: Some(dir.join("tracti.db")),
            config: Some(dir.join("config.toml")),
            roots: Some(Roots::under(dir)),
            machine: Some("box".into()),
        })
        .unwrap()
    }

    fn line(session: &str, at: &str, tags: &[&str]) -> String {
        let l = SessionLaunch {
            provider: Provider::Claude,
            session_id: session.into(),
            started_at: at.parse().unwrap(),
            source: Some("startup".into()),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            rex_block: Some("block:1".into()),
            rex_label: None,
            rex_session: None,
            ancestry: vec!["zsh".into()],
        };
        serde_json::to_string(&l).unwrap() + "\n"
    }

    fn append(path: &std::path::Path, s: &str) {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap()
            .write_all(s.as_bytes())
            .unwrap();
    }

    fn count(e: &Engine) -> i64 {
        e.store()
            .conn()
            .query_row("SELECT COUNT(*) FROM session_launches", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn spool_is_ingested_once_with_partial_lines_and_bad_lines() {
        let dir = tempfile::tempdir().unwrap();
        let mut e = engine(dir.path());
        let spool = dir.path().join("launches.jsonl");

        // No spool yet: nothing to do.
        assert_eq!(e.scan(false).unwrap().launches, 0);

        let a = line("A", "2026-12-06T12:00:00Z", &["team/lane-3"]);
        let b = line("B", "2026-12-06T12:01:00Z", &[]);
        // B is half written.
        append(&spool, &format!("{a}not json\n{{\"x\":1}}\n{}", &b[..10]));
        let r = e.scan(false).unwrap();
        assert_eq!((r.launches, r.launches_malformed), (1, 2));
        assert_eq!(count(&e), 1);

        // The rest of B arrives.
        append(&spool, &b[10..]);
        let r = e.scan(false).unwrap();
        assert_eq!((r.launches, r.launches_malformed), (1, 0));
        assert_eq!(count(&e), 2);

        // Nothing new; then a full rescan reads everything again, adding nothing.
        assert_eq!(e.scan(false).unwrap().launches, 0);
        let r = e.scan(true).unwrap();
        assert_eq!((r.launches, r.launches_malformed), (2, 2));
        assert_eq!(count(&e), 2);
        let got = e.store().launches_of(Provider::Claude, "A").unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].tags, vec!["team/lane-3"]);
    }

    #[test]
    fn truncated_or_replaced_spool_restarts_from_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let mut e = engine(dir.path());
        let spool = dir.path().join("launches.jsonl");
        append(&spool, &line("A", "2026-12-06T12:00:00Z", &[]));
        append(&spool, &line("B", "2026-12-06T12:00:00Z", &[]));
        assert_eq!(e.scan(false).unwrap().launches, 2);

        // Truncated in place (same inode), then one new line.
        std::fs::write(&spool, line("C", "2026-12-06T13:00:00Z", &[])).unwrap();
        assert_eq!(e.scan(false).unwrap().launches, 1);
        assert_eq!(count(&e), 3);

        // Rotated: a new file (new inode) as long as the old offset.
        let old = dir.path().join("launches.jsonl.1");
        std::fs::rename(&spool, &old).unwrap();
        append(&spool, &line("D", "2026-12-06T14:00:00Z", &[]));
        assert_eq!(e.scan(false).unwrap().launches, 1);
        assert_eq!(count(&e), 4);
        assert_eq!(
            e.store().launches_of(Provider::Claude, "D").unwrap().len(),
            1
        );
    }
}
