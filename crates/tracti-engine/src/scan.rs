//! Incremental scanning of this machine's agent logs into the store.

use crate::Engine;
use anyhow::Result;
use chrono::Utc;
use serde::Serialize;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};
use tracti_collect::{SourceFile, accounts, discover, scan_file};
use tracti_model::{IngestBatch, Provider};
use tracti_store::{FileCursor, PricedEvent};

#[derive(Debug, Clone, Default, Serialize)]
pub struct ScanReport {
    pub machine: String,
    pub files_seen: usize,
    pub files_scanned: usize,
    pub events: usize,
    pub sessions: usize,
    pub meter_readings: usize,
    pub new_dirs: usize,
    pub accounts_detected: usize,
    /// Session launches read from the launch spool (`tracti hook session-start`).
    pub launches: usize,
    /// Spool lines that were not a launch (skipped).
    pub launches_malformed: usize,
    pub errors: Vec<String>,
    #[serde(serialize_with = "secs")]
    pub duration: Duration,
}

impl ScanReport {
    /// What the scan added: usage events, meter readings, launches and
    /// newly detected accounts. Zero means nothing a client shows changed.
    pub fn rows_stored(&self) -> u64 {
        (self.events + self.meter_readings + self.launches + self.accounts_detected) as u64
    }
}

fn secs<S: serde::Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_f64(d.as_secs_f64())
}

struct FileState {
    size: u64,
    mtime_ms: i64,
    inode: u64,
}

fn mtime_ms(md: &std::fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

/// Size, mtime and inode of a source. A database's write-ahead log counts
/// too: until a checkpoint, new rows change only `<path>-wal`.
fn file_state(file: &SourceFile) -> std::io::Result<FileState> {
    let path = &file.path;
    let md = std::fs::metadata(path)?;
    let mut mtime_ms = mtime_ms(&md);
    let mut size = md.len();
    if tracti_collect::is_database(file) {
        let mut wal = path.clone().into_os_string();
        wal.push("-wal");
        if let Ok(w) = std::fs::metadata(wal) {
            size += w.len();
            mtime_ms = mtime_ms.max(self::mtime_ms(&w));
        }
    }
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&md);
    #[cfg(not(unix))]
    let inode = 0;
    Ok(FileState {
        size,
        mtime_ms,
        inode,
    })
}

impl Engine {
    /// Scan new log data. With `full`, forget cursors and re-read everything
    /// (safe: ingestion is idempotent).
    pub fn scan(&mut self, full: bool) -> Result<ScanReport> {
        let started = Instant::now();
        let now = Utc::now();
        let mut report = ScanReport {
            machine: self.machine.clone(),
            ..Default::default()
        };

        let detected = accounts::detect(&self.roots);
        report.accounts_detected = detected.len();
        let (machine, hostname) = (self.machine.clone(), self.hostname.clone());
        let labels: Vec<Option<String>> = detected
            .iter()
            .map(|a| self.account_label(a.provider, &a.account_id))
            .collect();
        self.store.tx(|tx| {
            if full {
                tx.clear_cursors()?;
            }
            tx.touch_machine(&machine, &hostname, now)?;
            tx.set_machine_info(&machine, std::env::consts::OS, crate::VERSION, None)?;
            for (a, label) in detected.iter().zip(&labels) {
                tx.upsert_account(a, &machine, label.as_deref(), now)?;
                tx.observe_login(
                    a,
                    &machine,
                    accounts::plan_time(&self.roots, a).unwrap_or(now).min(now),
                )?;
            }
            Ok(())
        })?;

        let files = discover(&self.roots);
        report.files_seen = files.len();
        for file in files {
            match self.scan_one(&file) {
                Ok(Some(batch)) => {
                    report.files_scanned += 1;
                    report.events += batch.events.len();
                    report.sessions += batch.sessions.len();
                    report.meter_readings += batch.meters.len();
                }
                Ok(None) => {}
                Err(e) => report
                    .errors
                    .push(format!("{}: {e:#}", file.path.display())),
            }
        }

        match self.ingest_spool(full) {
            Ok(pass) => {
                report.launches = pass.launches;
                report.launches_malformed = pass.malformed;
            }
            Err(e) => report.errors.push(format!("launch spool: {e:#}")),
        }

        // Resolve every known directory again: repositories gain remotes,
        // worktrees get deleted, directories get created. It is a few stat
        // calls per directory.
        report.new_dirs = self.store.unmapped_dirs(&machine)?.len();
        self.reresolve()?;

        self.fill_accounts(&machine)?;
        self.store.tx(|tx| tx.update_session_roots())?;

        report.duration = started.elapsed();
        Ok(report)
    }

    /// Scan one file from its cursor. `Ok(None)` when unchanged.
    fn scan_one(&mut self, file: &SourceFile) -> Result<Option<IngestBatch>> {
        let path_str = file.path.to_string_lossy().into_owned();
        let st = file_state(file)?;
        let (offset, ctx) = match self.store.cursor(&path_str)? {
            Some(c) if c.inode == st.inode && st.size >= c.offset => {
                if c.size == st.size && c.mtime_ms == st.mtime_ms {
                    return Ok(None);
                }
                (c.offset, c.ctx)
            }
            // New, replaced or truncated file: read from the start.
            _ => (0, serde_json::Value::Null),
        };

        let mut out = scan_file(file.provider, &file.path, offset, ctx)?;
        if !self.config.privacy.session_titles {
            for s in &mut out.batch.sessions {
                s.title = None;
            }
        }
        let priced: Vec<PricedEvent> = out
            .batch
            .events
            .iter()
            .map(|e| PricedEvent {
                cost: self.pricing.cost(e.provider, &e.model, &e.tokens),
                event: e.clone(),
            })
            .collect();
        let accounts: BTreeSet<(Provider, String)> = out
            .batch
            .events
            .iter()
            .filter_map(|e| e.account_id.clone().map(|a| (e.provider, a)))
            .chain(
                out.batch
                    .sessions
                    .iter()
                    .filter_map(|s| Some((s.provider?, s.account_id.clone()?))),
            )
            .collect();

        let machine = self.machine.clone();
        let cursor = FileCursor {
            path: path_str,
            provider: file.provider,
            size: st.size,
            mtime_ms: st.mtime_ms,
            inode: st.inode,
            offset: out.end_offset,
            ctx: out.ctx,
        };
        let batch = out.batch;
        self.store.tx(|tx| {
            tx.upsert_events(&priced, &machine)?;
            for s in &batch.sessions {
                tx.upsert_session(s, &machine)?;
            }
            for m in &batch.meters {
                tx.insert_meter(m, &machine)?;
            }
            for (p, a) in &accounts {
                tx.link_account_machine(*p, a, &machine)?;
            }
            tx.set_cursor(&cursor)?;
            Ok(())
        })?;
        Ok(Some(batch))
    }
}
