//! `tracti-store`: SQLite persistence for usage events, sessions, accounts,
//! meter readings, project mappings and incremental scan cursors.
//!
//! Timestamps are stored as Unix milliseconds (UTC). Token buckets are
//! stored raw; API-equivalent cost is computed by the engine at ingest and
//! stored next to them (`tracti reprice` / a pricing fingerprint change
//! recomputes it).

pub mod alloc;
mod backup;
pub mod calib;
pub mod efficiency;
pub mod history;
pub mod launches;
mod plans;
pub mod polls;
mod schema;
pub mod sync;
pub mod system;
pub mod usage;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use std::cell::Cell;
use std::collections::HashMap;
use std::path::Path;
use tracti_model::{
    Account, AccountSource, Cost, DetectedAccount, Machine, MeterReading, MeterWindow, Project,
    Provider, ResolveMethod, SessionObservation, TokenCounts, UsageEvent, WindowKind,
};

pub struct Store {
    conn: Connection,
    plan_cache: std::cell::RefCell<Option<(i64, plans::Histories)>>,
}

/// Synthetic fixture with an arbitrary price.
#[cfg(test)]
#[derive(Debug, Clone)]
pub struct PricedEvent {
    pub event: UsageEvent,
    pub cost: Option<Cost>,
}

/// Incremental scan position for one file.
#[derive(Debug, Clone, PartialEq)]
pub struct FileCursor {
    pub path: String,
    pub provider: Provider,
    pub size: u64,
    pub mtime_ms: i64,
    pub inode: u64,
    pub offset: u64,
    pub ctx: serde_json::Value,
}

pub fn ms(t: DateTime<Utc>) -> i64 {
    t.timestamp_millis()
}

pub fn from_ms(v: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(v).single().unwrap_or_default()
}

fn provider_col(p: Provider) -> &'static str {
    p.as_str()
}

pub(crate) fn parse_provider(s: &str) -> Provider {
    s.parse().unwrap_or(Provider::Claude)
}

pub(crate) fn parse_method(s: &str) -> ResolveMethod {
    match s {
        "rule" => ResolveMethod::Rule,
        "git" => ResolveMethod::Git,
        "tool_metadata" => ResolveMethod::ToolMetadata,
        "heuristic" => ResolveMethod::Heuristic,
        "directory" => ResolveMethod::Directory,
        _ => ResolveMethod::Unresolved,
    }
}

pub(crate) fn method_str(m: ResolveMethod) -> &'static str {
    match m {
        ResolveMethod::Rule => "rule",
        ResolveMethod::Git => "git",
        ResolveMethod::ToolMetadata => "tool_metadata",
        ResolveMethod::Heuristic => "heuristic",
        ResolveMethod::Directory => "directory",
        ResolveMethod::Unresolved => "unresolved",
    }
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        // Copies go beside the file itself, where SQLite keeps the WAL. A new
        // database has no path to resolve and needs no copy.
        let path = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        let conn =
            Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
        let (store, upgraded) = Self::init(conn, |version| backup::create(&path, version))?;
        if let Some(version) = upgraded {
            backup::prune(&path, version);
        }
        Ok(store)
    }

    /// Open an existing database for reading only: no migrations, no
    /// pragmas that write, and SQLite refuses any write. Fails unless the
    /// schema is exactly this build's (a reader cannot migrate). Waits at
    /// most `busy` for a lock.
    pub fn open_read_only(path: &Path, busy: std::time::Duration) -> Result<Store> {
        use rusqlite::OpenFlags;
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening {} read-only", path.display()))?;
        conn.busy_timeout(busy)?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        anyhow::ensure!(
            version == schema::latest_version(),
            "database schema v{version}, expected v{}",
            schema::latest_version()
        );
        Ok(Store {
            conn,
            plan_cache: Default::default(),
        })
    }

    pub fn open_in_memory() -> Result<Store> {
        Ok(Self::init(Connection::open_in_memory()?, |_| Ok(()))?.0)
    }

    /// `backup` runs before an upgrade, with the version it is from.
    fn init(
        conn: Connection,
        backup: impl FnOnce(i64) -> Result<()>,
    ) -> Result<(Store, Option<i64>)> {
        // Another process may be copying and upgrading a large database.
        conn.busy_timeout(std::time::Duration::from_secs(60))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let upgraded = schema::migrate_to(&conn, schema::latest_version(), backup)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let store = Store {
            conn,
            plan_cache: Default::default(),
        };
        Ok((store, upgraded))
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Run `f` in one write transaction.
    ///
    /// The transaction takes the write lock up front (`BEGIN IMMEDIATE`),
    /// so revisions ([`Tx::rev`]) are committed in the order they are
    /// allocated: a reader that has seen revision N has seen everything
    /// below it.
    pub fn tx<T>(&mut self, f: impl FnOnce(&Tx<'_>) -> Result<T>) -> Result<T> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let out = f(&Tx {
            tx: &tx,
            rev: Cell::new(None),
        })?;
        tx.commit()?;
        Ok(out)
    }

    /// Like [`Store::tx`], through a shared reference (for API writes,
    /// which hold the store immutably). Must not be nested.
    pub fn tx_shared<T>(&self, f: impl FnOnce(&Tx<'_>) -> Result<T>) -> Result<T> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let out = f(&Tx {
            tx: &tx,
            rev: Cell::new(None),
        })?;
        tx.commit()?;
        Ok(out)
    }

    /// Random, stable id of this database (created on first use).
    pub fn db_id(&mut self) -> Result<String> {
        if let Some(id) = self.meta_get("db_id")? {
            return Ok(id);
        }
        let nanos = Utc::now().timestamp_nanos_opt().unwrap_or_default() as u128;
        let mut h = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(
            &(nanos, std::process::id(), self as *const _ as usize),
            &mut h,
        );
        let id = format!(
            "{:016x}{:016x}",
            std::hash::Hasher::finish(&h),
            nanos as u64
        );
        // Another process may have chosen one first.
        self.conn.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES ('db_id', ?1)",
            [id],
        )?;
        self.meta_get("db_id")?.context("no database id")
    }

    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn cursor(&self, path: &str) -> Result<Option<FileCursor>> {
        Ok(self
            .conn
            .query_row(
                "SELECT path, provider, size, mtime_ms, inode, offset, ctx FROM files WHERE path = ?1",
                [path],
                |r| {
                    let ctx: String = r.get(6)?;
                    Ok(FileCursor {
                        path: r.get(0)?,
                        provider: parse_provider(&r.get::<_, String>(1)?),
                        size: r.get::<_, i64>(2)? as u64,
                        mtime_ms: r.get(3)?,
                        inode: r.get::<_, i64>(4)? as u64,
                        offset: r.get::<_, i64>(5)? as u64,
                        ctx: serde_json::from_str(&ctx).unwrap_or(serde_json::Value::Null),
                    })
                },
            )
            .optional()?)
    }

    /// Every distinct working directory of `machine`'s sessions, with the
    /// tool-recorded remote hint, for (re)resolution.
    pub fn session_dirs(&self, machine: &str) -> Result<Vec<(String, Option<String>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT cwd, MAX(git_remote) FROM sessions WHERE machine = ?1 AND cwd IS NOT NULL GROUP BY cwd ORDER BY cwd",
        )?;
        let rows = stmt.query_map([machine], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Current effective mapping of `machine`'s directories: (project id, method).
    pub fn project_mappings(
        &self,
        machine: &str,
    ) -> Result<HashMap<String, (Option<String>, ResolveMethod)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT cwd, project_id, method FROM project_map WHERE machine = ?1")?;
        let rows = stmt.query_map([machine], |r| {
            let method: String = r.get(2)?;
            Ok((r.get::<_, String>(0)?, (r.get(1)?, parse_method(&method))))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Mappings reported by machines other than `machine` (pulled from
    /// them): (machine, cwd, reported project, reported method).
    pub fn reported_mappings(&self, except_machine: &str) -> Result<Vec<ReportedMapping>> {
        let mut stmt = self.conn.prepare(
            "SELECT pm.machine, pm.cwd, pm.reported_method, p.id, p.name, p.root, p.remote
             FROM project_map pm LEFT JOIN projects p ON p.id = pm.reported_project_id
             WHERE pm.machine != ?1 ORDER BY pm.machine, pm.cwd",
        )?;
        let rows = stmt.query_map([except_machine], |r| {
            let method: String = r.get(2)?;
            let id: Option<String> = r.get(3)?;
            Ok(ReportedMapping {
                machine: r.get(0)?,
                cwd: r.get(1)?,
                method: parse_method(&method),
                project: match id {
                    Some(id) => Some(Project {
                        id,
                        name: r.get(4)?,
                        root: r.get(5)?,
                        remote: r.get(6)?,
                    }),
                    None => None,
                },
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// `machine`'s working directories that have no project mapping yet.
    pub fn unmapped_dirs(&self, machine: &str) -> Result<Vec<(String, Option<String>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.cwd, MAX(s.git_remote) FROM sessions s
             LEFT JOIN project_map pm ON pm.machine = s.machine AND pm.cwd = s.cwd
             WHERE s.machine = ?1 AND s.cwd IS NOT NULL AND pm.cwd IS NULL GROUP BY s.cwd",
        )?;
        let rows = stmt.query_map([machine], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// All events with their raw tokens, for repricing.
    pub fn for_each_event(&self, mut f: impl FnMut(&str, &str, TokenCounts)) -> Result<()> {
        let mut stmt = self.conn.prepare(
            "SELECT key, model, input, cache_read, cache_write_short, cache_write_long, output, reasoning, web_search FROM usage_events",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let key: String = r.get(0)?;
            let model: String = r.get(1)?;
            f(&key, &model, usage::tokens_at(r, 2)?);
        }
        Ok(())
    }

    pub fn accounts(&self) -> Result<Vec<Account>> {
        let mut stmt = self.conn.prepare(
            "SELECT a.provider, a.account_id, a.plan, a.tier, a.label, a.source, a.detected_at,
                    (SELECT group_concat(DISTINCT machine) FROM account_machines am
                      WHERE am.provider = a.provider AND am.account_id = a.account_id)
             FROM accounts a ORDER BY a.provider, a.account_id",
        )?;
        let rows = stmt.query_map([], |r| {
            let machines: Option<String> = r.get(7)?;
            Ok(Account {
                provider: parse_provider(&r.get::<_, String>(0)?),
                account_id: r.get(1)?,
                plan: r.get(2)?,
                tier: r.get(3)?,
                label: r.get(4)?,
                source: r.get(5)?,
                detected_at: from_ms(r.get(6)?),
                plan_history: vec![],
                machines: machines
                    .map(|m| m.split(',').map(str::to_string).collect())
                    .unwrap_or_default(),
            })
        })?;
        let mut accounts: Vec<Account> = rows.collect::<Result<_, _>>()?;
        let mut plans = self.plan_histories()?;
        for a in &mut accounts {
            a.plan_history = plans
                .remove(&(a.provider, a.account_id.clone()))
                .unwrap_or_default();
            if let Some(p) = a.plan_history.last() {
                a.plan = Some(p.plan.clone());
                a.tier.clone_from(&p.tier);
                a.source = Some(p.source.clone());
                a.detected_at = p.last_observed;
            }
        }
        Ok(accounts)
    }

    /// The only account seen for `provider` on `machine`, if exactly one.
    pub fn sole_account(&self, provider: Provider, machine: &str) -> Result<Option<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT account_id FROM account_machines WHERE provider = ?1 AND machine = ?2 LIMIT 2",
        )?;
        let ids: Vec<String> = stmt
            .query_map(params![provider_col(provider), machine], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(if ids.len() == 1 {
            ids.into_iter().next()
        } else {
            None
        })
    }

    pub fn machines(&self) -> Result<Vec<Machine>> {
        let mut stmt = self
            .conn
            .prepare("SELECT name, hostname, first_seen, last_seen, os, version, last_sync FROM machines ORDER BY name")?;
        let rows = stmt.query_map([], |r| {
            Ok(Machine {
                name: r.get(0)?,
                hostname: r.get(1)?,
                first_seen: from_ms(r.get(2)?),
                last_seen: from_ms(r.get(3)?),
                os: r.get(4)?,
                version: r.get(5)?,
                last_sync: r.get::<_, Option<i64>>(6)?.map(from_ms),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Latest reading of each (provider, account, window, scope).
    pub fn meters(&self) -> Result<Vec<MeterWindow>> {
        self.meters_at(i64::MAX)
    }

    /// Latest as of an inclusive millisecond. Filter before ranking so
    /// a fast peer clock cannot hide a valid earlier reading.
    pub fn meters_at(&self, at_ms: i64) -> Result<Vec<MeterWindow>> {
        // Older Codex rollouts did not identify the login. Once this machine
        // reports a named plan past an anonymous window's end, that window
        // is history. Never assign it to a guessed owner. Filter before
        // ranking so another machine's anonymous reading can still win.
        let mut stmt = self.conn.prepare(
            "WITH identified AS (
                SELECT machine, MAX(observed_at) AS last_seen
                FROM meter_readings
                WHERE provider = 'codex' AND account_id IS NOT NULL AND scope = ''
                    AND observed_at <= ?1
                GROUP BY machine
             )
             SELECT m.provider, m.account_id, m.window_minutes, m.used_percent, m.resets_at, m.observed_at, m.plan, m.source, m.machine, m.scope
             FROM meter_readings m
             WHERE m.rowid IN (SELECT winner FROM (
               SELECT r.rowid AS winner, row_number() OVER (
                   PARTITION BY r.provider, r.account_id, r.window_minutes, r.scope
                   ORDER BY r.observed_at DESC, r.source, r.machine) AS position
               FROM meter_readings r
               LEFT JOIN identified i ON r.provider = 'codex' AND r.account_id IS NULL
                   AND r.scope = '' AND r.machine = i.machine
                   AND i.last_seen > r.observed_at
                   AND i.last_seen >= COALESCE(r.resets_at, r.observed_at + r.window_minutes * 60000)
               WHERE r.observed_at <= ?1 AND i.last_seen IS NULL
             ) WHERE position=1)
             ORDER BY m.provider, m.account_id, m.window_minutes, m.scope",
        )?;
        let rows = stmt.query_map([at_ms], |r| {
            let minutes = r.get::<_, i64>(2)? as u64;
            let (used_percent, observed_ms): (f64, i64) = (r.get(3)?, r.get(5)?);
            Ok(MeterWindow {
                provider: parse_provider(&r.get::<_, String>(0)?),
                account_id: r.get(1)?,
                window: WindowKind::from_minutes(minutes),
                window_minutes: minutes,
                scope: r.get(9)?,
                used_percent,
                // A window that has not started has no reset yet.
                resets_at: tracti_model::effective_reset_ms(
                    used_percent,
                    observed_ms,
                    r.get(4)?,
                    minutes,
                )
                .map(from_ms),
                observed_at: from_ms(observed_ms),
                plan: r.get(6)?,
                source: r.get(7)?,
                machine: r.get(8)?,
            })
        })?;
        let histories = self.plan_histories()?;
        let mut active = Vec::new();
        for row in rows {
            let mut m = row?;
            if let Some(id) = &m.account_id
                && let Some(h) = histories.get(&(m.provider, id.clone()))
                && let Some((index, p)) = h
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, p)| ms(p.since) <= at_ms)
            {
                // A returning plan starts a new period too.
                if index > 0 && m.observed_at < p.since {
                    continue;
                }
                // A log and an API snapshot may disagree at the same
                // instant. Never borrow a losing snapshot's extra window.
                if m.provider == Provider::Codex
                    && let (Some(raw), Some(tier)) = (&m.plan, &p.tier)
                    && !raw.eq_ignore_ascii_case(tier)
                {
                    continue;
                }
                m.plan = Some(if m.provider == Provider::Codex {
                    p.tier.clone().unwrap_or_else(|| p.plan.clone())
                } else {
                    p.plan.clone()
                });
            }
            active.push(m);
        }
        Ok(active)
    }

    pub fn project(&self, id: &str) -> Result<Option<Project>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, name, root, remote FROM projects WHERE id = ?1",
                [id],
                |r| {
                    Ok(Project {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        root: r.get(2)?,
                        remote: r.get(3)?,
                    })
                },
            )
            .optional()?)
    }
}

/// A mapping as the owning machine reported it.
#[derive(Debug, Clone, PartialEq)]
pub struct ReportedMapping {
    pub machine: String,
    pub cwd: String,
    pub project: Option<Project>,
    pub method: ResolveMethod,
}

/// Write operations, always inside a transaction.
pub struct Tx<'a> {
    tx: &'a rusqlite::Transaction<'a>,
    rev: Cell<Option<i64>>,
}

impl Tx<'_> {
    pub fn conn(&self) -> &Connection {
        self.tx
    }

    /// This transaction's revision, allocated on first use. Every row a
    /// transaction writes is stamped with it, so a peer pulling from this
    /// store gets only what changed since its last pull.
    pub fn rev(&self) -> Result<i64> {
        if let Some(r) = self.rev.get() {
            return Ok(r);
        }
        let r: i64 = self.tx.query_row(
            "INSERT INTO meta(key, value) VALUES ('rev', '1')
             ON CONFLICT(key) DO UPDATE SET value = CAST(value AS INTEGER) + 1
             RETURNING CAST(value AS INTEGER)",
            [],
            |r| r.get(0),
        )?;
        self.rev.set(Some(r));
        Ok(r)
    }

    /// Record what a machine says about itself (`synced_at`: when its
    /// data was pulled).
    pub fn set_machine_info(
        &self,
        name: &str,
        os: &str,
        version: &str,
        synced_at: Option<DateTime<Utc>>,
    ) -> Result<()> {
        self.tx.execute(
            "UPDATE machines SET os = ?2, version = ?3, last_sync = COALESCE(?4, last_sync) WHERE name = ?1",
            params![name, os, version, synced_at.map(ms)],
        )?;
        Ok(())
    }

    pub fn touch_machine(&self, name: &str, hostname: &str, now: DateTime<Utc>) -> Result<()> {
        self.tx.execute(
            "INSERT INTO machines(name, hostname, first_seen, last_seen) VALUES (?1, ?2, ?3, ?3)
             ON CONFLICT(name) DO UPDATE SET hostname = excluded.hostname, last_seen = MAX(last_seen, excluded.last_seen)",
            params![name, hostname, ms(now)],
        )?;
        Ok(())
    }

    pub fn upsert_account(
        &self,
        a: &DetectedAccount,
        machine: &str,
        label: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.tx.execute(
            "INSERT INTO accounts(provider, account_id, plan, tier, label, source, detected_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(provider, account_id) DO UPDATE SET
               label = COALESCE(excluded.label, label),
               plan = COALESCE(plan, excluded.plan), tier = COALESCE(tier, excluded.tier)",
            params![
                provider_col(a.provider),
                a.account_id,
                a.plan,
                a.tier,
                label,
                a.source,
                ms(now)
            ],
        )?;
        self.tx.execute(
            "INSERT INTO account_machines(provider,account_id,machine,detected) VALUES (?1,?2,?3,1)
             ON CONFLICT(provider,account_id,machine) DO UPDATE SET detected=1",
            params![provider_col(a.provider), a.account_id, machine],
        )?;
        Ok(())
    }

    /// Record that `account` was used on `machine` (also for accounts only
    /// seen in logs, e.g. a previous login).
    pub fn link_account_machine(
        &self,
        provider: Provider,
        account_id: &str,
        machine: &str,
    ) -> Result<()> {
        self.tx.execute(
            "INSERT OR IGNORE INTO account_machines(provider, account_id, machine) VALUES (?1, ?2, ?3)",
            params![provider_col(provider), account_id, machine],
        )?;
        Ok(())
    }

    /// Merge raw facts before pricing. A single request can cross a tier as
    /// fragments arrive, and a later observation can identify its model.
    /// Both the lookup and the replacement run in this write transaction.
    pub fn upsert_events(
        &self,
        events: &[UsageEvent],
        machine: &str,
        price: impl Fn(Provider, &str, &TokenCounts) -> Option<Cost>,
    ) -> Result<usize> {
        self.merge_events(events, machine, None, price)
    }

    /// Local non-empty owners come directly from the log. Peers include
    /// their own evidence, or no sources for pre-migration batches.
    pub fn merge_events(
        &self,
        events: &[UsageEvent],
        machine: &str,
        sources: Option<&[AccountSource]>,
        price: impl Fn(Provider, &str, &TokenCounts) -> Option<Cost>,
    ) -> Result<usize> {
        if events.is_empty() {
            return Ok(0);
        }
        let mut previous = self.tx.prepare_cached(
            "SELECT provider, model, input, cache_read, cache_write_short, cache_write_long, output, reasoning, web_search
             FROM usage_events WHERE key = ?1",
        )?;
        // Avoid revising every request on a full scan or a peer replay.
        // A stronger account source is a correction even for the same ID.
        let mut stmt = self.tx.prepare_cached(
            "INSERT INTO usage_events(key, provider, session_id, machine, account_id, ts, model,
                input, cache_read, cache_write_short, cache_write_long, output, reasoning, web_search,
                cost_input, cost_cache_read, cost_cache_write, cost_output, cost_other, priced, cost_estimated, rev, account_source)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)
             ON CONFLICT(key) DO UPDATE SET
               rev = excluded.rev,
               account_id = CASE WHEN usage_events.account_id IS NULL OR
                    (excluded.account_source > MAX(1, usage_events.account_source)
                     AND usage_events.machine = excluded.machine AND usage_events.session_id = excluded.session_id)
                    THEN excluded.account_id ELSE usage_events.account_id END,
               account_source = CASE WHEN usage_events.account_id IS NULL OR
                    (excluded.account_source > MAX(1, usage_events.account_source)
                     AND usage_events.machine = excluded.machine AND usage_events.session_id = excluded.session_id)
                    THEN excluded.account_source ELSE usage_events.account_source END,
               ts = MIN(usage_events.ts, excluded.ts),
               model = excluded.model, input = excluded.input, cache_read = excluded.cache_read,
               cache_write_short = excluded.cache_write_short, cache_write_long = excluded.cache_write_long,
               output = excluded.output, reasoning = excluded.reasoning, web_search = excluded.web_search,
               cost_input = excluded.cost_input, cost_cache_read = excluded.cost_cache_read,
               cost_cache_write = excluded.cost_cache_write, cost_output = excluded.cost_output,
               cost_other = excluded.cost_other, priced = excluded.priced, cost_estimated = excluded.cost_estimated
             WHERE excluded.ts < usage_events.ts
                OR (usage_events.account_id IS NULL AND excluded.account_id IS NOT NULL)
                OR (excluded.account_source > MAX(1, usage_events.account_source)
                    AND usage_events.machine = excluded.machine AND usage_events.session_id = excluded.session_id)
                OR (model, input, cache_read, cache_write_short, cache_write_long, output, reasoning, web_search)
                   IS NOT (excluded.model, excluded.input, excluded.cache_read, excluded.cache_write_short,
                           excluded.cache_write_long, excluded.output, excluded.reasoning, excluded.web_search)
                OR (cost_input, cost_cache_read, cost_cache_write, cost_output, cost_other, priced, cost_estimated)
                   IS NOT (excluded.cost_input, excluded.cost_cache_read, excluded.cost_cache_write,
                           excluded.cost_output, excluded.cost_other, excluded.priced, excluded.cost_estimated)",
        )?;
        let rev = self.rev()?;
        let mut n = 0;
        // Sessions cannot change between these inserts. Look up each owner
        // once, even when a transcript has thousands of unowned requests.
        let mut owners = HashMap::new();
        for (i, e) in events.iter().enumerate() {
            let mut source = match (e.account_id.is_some(), sources) {
                (false, _) => AccountSource::Legacy,
                (true, None) => AccountSource::Recorded,
                (true, Some(s)) => s.get(i).copied().unwrap_or_default(),
            };
            let mut account = e.account_id.as_deref();
            // A session correction may have arrived on an earlier page,
            // or the event may be from a different file than its owner.
            if e.provider == Provider::Claude
                && (account.is_none()
                    || matches!(source, AccountSource::Login | AccountSource::Session))
            {
                use std::collections::hash_map::Entry;
                let known = match owners.entry(e.session_id.as_str()) {
                    Entry::Occupied(o) => o.into_mut(),
                    Entry::Vacant(v) => v.insert(self.claude_owner(machine, &e.session_id)?),
                };
                if let Some(owner) = known.as_deref() {
                    account = Some(owner);
                    source = AccountSource::Session;
                }
            }
            let old = previous
                .query_row([&e.key], |r| {
                    Ok((
                        parse_provider(&r.get::<_, String>(0)?),
                        r.get::<_, String>(1)?,
                        usage::tokens_at(r, 2)?,
                    ))
                })
                .optional()?;
            let (provider, model, t) = match &old {
                Some((provider, model, tokens)) => (
                    *provider,
                    tracti_model::preferred_model(model, &e.model),
                    (*tokens).max(e.tokens),
                ),
                None => (e.provider, e.model.as_str(), e.tokens),
            };
            let cost = price(provider, model, &t);
            let c = cost.unwrap_or_default();
            n += stmt.execute(params![
                e.key,
                provider_col(provider),
                e.session_id,
                machine,
                account,
                ms(e.ts),
                model,
                t.input as i64,
                t.cache_read as i64,
                t.cache_write_short as i64,
                t.cache_write_long as i64,
                t.output as i64,
                t.reasoning as i64,
                t.web_search_requests as i64,
                c.input,
                c.cache_read,
                c.cache_write,
                c.output,
                c.other,
                cost.is_some(),
                c.estimated,
                rev,
                source as i64,
            ])?;
        }
        Ok(n)
    }

    #[cfg(test)]
    fn seed_events(&self, events: &[PricedEvent], machine: &str) -> Result<usize> {
        for e in events {
            self.upsert_events(std::slice::from_ref(&e.event), machine, |_, _, _| e.cost)?;
        }
        Ok(events.len())
    }

    /// Read and reprice under one write lock so a concurrent scan cannot
    /// leave a request with an older cost. Only derived columns change.
    pub fn reprice(
        &self,
        price: impl Fn(Provider, &str, &TokenCounts) -> Option<Cost>,
    ) -> Result<usize> {
        let mut stmt = self.tx.prepare(
            "SELECT key, provider, model, input, cache_read, cache_write_short, cache_write_long, output, reasoning, web_search
             FROM usage_events ORDER BY rowid",
        )?;
        let mut rows = stmt.query([])?;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            let provider = parse_provider(&row.get::<_, String>(1)?);
            let cost = price(
                provider,
                &row.get::<_, String>(2)?,
                &usage::tokens_at(row, 3)?,
            );
            self.set_event_cost(&row.get::<_, String>(0)?, cost)?;
            count += 1;
        }
        Ok(count)
    }

    /// Overwrite one event's cost (repricing).
    pub fn set_event_cost(&self, key: &str, cost: Option<Cost>) -> Result<()> {
        let c = cost.unwrap_or_default();
        self.tx.prepare_cached(
            "UPDATE usage_events SET cost_input = ?2, cost_cache_read = ?3, cost_cache_write = ?4,
               cost_output = ?5, cost_other = ?6, priced = ?7, cost_estimated = ?8 WHERE key = ?1",
        )?
        .execute(params![key, c.input, c.cache_read, c.cache_write, c.output, c.other, cost.is_some(), c.estimated])?;
        Ok(())
    }

    /// Merge a session observation: earliest start, latest activity, first
    /// non-empty value for descriptive fields (titles: latest wins).
    pub fn upsert_session(&self, o: &SessionObservation, machine: &str) -> Result<()> {
        self.merge_session(o, machine, AccountSource::Recorded)
    }

    fn claude_owner(&self, machine: &str, session: &str) -> Result<Option<String>> {
        Ok(self
            .tx
            .prepare_cached(
                "SELECT account_id FROM sessions WHERE provider = 'claude' AND machine = ?1
                AND session_id = ?2 AND account_source >= 2 AND account_id IS NOT NULL",
            )?
            .query_row(params![machine, session], |r| r.get(0))
            .optional()?)
    }

    pub fn merge_session(
        &self,
        o: &SessionObservation,
        machine: &str,
        source: AccountSource,
    ) -> Result<()> {
        let provider = o.provider.unwrap_or(Provider::Claude);
        let mut source = if o.account_id.is_some() {
            source
        } else {
            AccountSource::Legacy
        };
        let mut account = o.account_id.as_deref();
        let inherited;
        if provider == Provider::Claude
            && source < AccountSource::Session
            && o.kind == Some(tracti_model::SessionKind::Subagent)
            && let Some(parent) = &o.parent_session_id
            && let Some(owner) = self.claude_owner(machine, parent)?
        {
            inherited = owner;
            account = Some(&inherited);
            source = AccountSource::Session;
        }
        let kind = o.kind.and_then(|k| {
            serde_json::to_value(k)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
        });
        self.tx.prepare_cached(
            "INSERT INTO sessions(provider, session_id, kind, parent_session_id, agent_name, account_id, machine,
                cwd, git_branch, git_remote, title, first_ts, last_ts, reported_cost_usd, tool_version, rev, account_source)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
             ON CONFLICT(provider, session_id) DO UPDATE SET
               rev = excluded.rev,
               kind = CASE WHEN sessions.kind IS NULL OR sessions.kind = 'main' THEN COALESCE(excluded.kind, sessions.kind) ELSE sessions.kind END,
               parent_session_id = COALESCE(sessions.parent_session_id, excluded.parent_session_id),
               agent_name = COALESCE(sessions.agent_name, excluded.agent_name),
               account_id = CASE WHEN sessions.account_id IS NULL OR
                   (excluded.account_source > MAX(1, sessions.account_source) AND sessions.machine = excluded.machine)
                   THEN excluded.account_id ELSE sessions.account_id END,
               account_source = CASE WHEN sessions.account_id IS NULL OR
                   (excluded.account_source > MAX(1, sessions.account_source) AND sessions.machine = excluded.machine)
                   THEN excluded.account_source ELSE sessions.account_source END,
               cwd = COALESCE(sessions.cwd, excluded.cwd),
               git_branch = COALESCE(sessions.git_branch, excluded.git_branch),
               git_remote = COALESCE(sessions.git_remote, excluded.git_remote),
               title = COALESCE(excluded.title, sessions.title),
               first_ts = MIN(IFNULL(sessions.first_ts, excluded.first_ts), IFNULL(excluded.first_ts, sessions.first_ts)),
               last_ts = MAX(IFNULL(sessions.last_ts, excluded.last_ts), IFNULL(excluded.last_ts, sessions.last_ts)),
               reported_cost_usd = MAX(IFNULL(sessions.reported_cost_usd, excluded.reported_cost_usd), IFNULL(excluded.reported_cost_usd, sessions.reported_cost_usd)),
               tool_version = COALESCE(excluded.tool_version, sessions.tool_version)",
        )?
        .execute(params![
            provider_col(provider),
            o.session_id,
            kind,
            o.parent_session_id,
            o.agent_name,
            account,
            machine,
            o.cwd,
            o.git_branch,
            o.git_remote,
            o.title,
            o.first_ts.map(ms),
            o.last_ts.map(ms),
            o.reported_cost_usd,
            o.tool_version,
            self.rev()?,
            source as i64,
        ])?;
        if provider == Provider::Claude
            && source >= AccountSource::Session
            && let Some(owner) = self.claude_owner(machine, &o.session_id)?
        {
            self.apply_claude_owner(machine, &o.session_id, &owner)?;
        }
        Ok(())
    }

    /// Resolve earlier unowned requests and sole-login guesses, including
    /// subagent transcripts. A subagent's own owner supersedes one it
    /// inherited. Never move a request with a recorded owner or a
    /// continuation with a different session ID.
    fn apply_claude_owner(&self, machine: &str, session: &str, owner: &str) -> Result<()> {
        let rev = self.rev()?;
        self.tx
            .prepare_cached(
                "UPDATE sessions SET account_id = ?3, account_source = 2, rev = ?4
             WHERE provider = 'claude' AND machine = ?1 AND parent_session_id = ?2
               AND kind = 'subagent' AND account_source < 2",
            )?
            .execute(params![machine, session, owner, rev])?;
        // The IN subquery can make SQLite prefer the machine/revision
        // index. That visits the entire machine once per session on a
        // rebuild. Look up only this session and its children.
        self.tx
            .prepare_cached(
                "UPDATE usage_events INDEXED BY usage_events_session
             SET account_id = ?3, account_source = 2, rev = ?4
             WHERE provider = 'claude' AND machine = ?1
               AND (account_source < 2 OR (session_id = ?2 AND account_source = 2 AND account_id IS NOT ?3))
               AND session_id IN (SELECT ?2 UNION ALL SELECT session_id FROM sessions
                 WHERE provider = 'claude' AND machine = ?1 AND parent_session_id = ?2
                   AND kind = 'subagent' AND account_source = 2 AND account_id = ?3)",
            )?
            .execute(params![machine, session, owner, rev])?;
        Ok(())
    }

    /// Fill in a missing account on events and sessions (fallback attribution).
    pub fn fill_missing_account(
        &self,
        provider: Provider,
        machine: &str,
        account_id: &str,
    ) -> Result<usize> {
        let p = provider_col(provider);
        let exists: bool = self.tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM usage_events WHERE provider = ?1 AND machine = ?2 AND account_id IS NULL)
                 OR EXISTS(SELECT 1 FROM sessions WHERE provider = ?1 AND machine = ?2 AND account_id IS NULL)",
            params![p, machine],
            |r| r.get(0),
        )?;
        if !exists {
            return Ok(0);
        }
        let rev = self.rev()?;
        let n = self.tx.execute(
            "UPDATE usage_events SET account_id = ?3, account_source = 1, rev = ?4 WHERE provider = ?1 AND machine = ?2 AND account_id IS NULL",
            params![p, machine, account_id, rev],
        )?;
        self.tx.execute(
            "UPDATE sessions SET account_id = ?3, account_source = 1, rev = ?4 WHERE provider = ?1 AND machine = ?2 AND account_id IS NULL",
            params![p, machine, account_id, rev],
        )?;
        Ok(n)
    }

    pub fn insert_meter(&self, m: &MeterReading, machine: &str) -> Result<()> {
        self.tx.prepare_cached(
            // `account_id IS ?2`: the UNIQUE constraint does not catch
            // repeats when the account is NULL (NULLs are distinct in SQL).
            "INSERT OR IGNORE INTO meter_readings(provider, account_id, window_minutes, used_percent, resets_at, observed_at, plan, source, machine, rev, scope)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11
             WHERE NOT EXISTS (SELECT 1 FROM meter_readings WHERE provider = ?1 AND account_id IS ?2
                 AND window_minutes = ?3 AND scope = ?11 AND observed_at = ?6 AND source = ?8)",
        )?
        .execute(params![
            provider_col(m.provider),
            m.account_id,
            m.window_minutes as i64,
            m.used_percent,
            m.resets_at.map(ms),
            ms(m.observed_at),
            m.plan,
            m.source,
            machine,
            self.rev()?,
            m.scope,
        ])?;
        Ok(())
    }

    pub fn set_cursor(&self, c: &FileCursor) -> Result<()> {
        self.tx
            .prepare_cached(
                "INSERT INTO files(path, provider, size, mtime_ms, inode, offset, ctx, scanned_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(path) DO UPDATE SET provider = excluded.provider, size = excluded.size,
               mtime_ms = excluded.mtime_ms, inode = excluded.inode, offset = excluded.offset,
               ctx = excluded.ctx, scanned_at = excluded.scanned_at",
            )?
            .execute(params![
                c.path,
                provider_col(c.provider),
                c.size as i64,
                c.mtime_ms,
                c.inode as i64,
                c.offset as i64,
                c.ctx.to_string(),
                ms(Utc::now()),
            ])?;
        Ok(())
    }

    fn upsert_project(&self, p: &Project) -> Result<()> {
        self.tx
            .prepare_cached(
                "INSERT INTO projects(id, name, root, remote) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(id) DO UPDATE SET name = excluded.name,
                   root = COALESCE(excluded.root, projects.root), remote = COALESCE(excluded.remote, projects.remote)",
            )?
            .execute(params![p.id, p.name, p.root, p.remote])?;
        Ok(())
    }

    /// Map a directory of this store's own machine (resolved locally: the
    /// reported and effective mappings are the same).
    pub fn set_project_map(
        &self,
        machine: &str,
        cwd: &str,
        project: Option<&Project>,
        method: ResolveMethod,
    ) -> Result<()> {
        self.set_mapping(machine, cwd, (project, method), (project, method))
    }

    /// Store a directory's mapping: what its machine `reported`, and the
    /// `effective` mapping after this store's rules. Writes (and takes a new
    /// revision) only when something changed.
    pub fn set_mapping(
        &self,
        machine: &str,
        cwd: &str,
        reported: (Option<&Project>, ResolveMethod),
        effective: (Option<&Project>, ResolveMethod),
    ) -> Result<()> {
        for p in [reported.0, effective.0].into_iter().flatten() {
            self.upsert_project(p)?;
        }
        let (rp, rm) = (reported.0.map(|p| p.id.as_str()), method_str(reported.1));
        let (ep, em) = (effective.0.map(|p| p.id.as_str()), method_str(effective.1));
        let unchanged: bool = self
            .tx
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM project_map WHERE machine = ?1 AND cwd = ?2
                   AND project_id IS ?3 AND method = ?4 AND reported_project_id IS ?5 AND reported_method = ?6)",
            )?
            .query_row(params![machine, cwd, ep, em, rp, rm], |r| r.get(0))?;
        if unchanged {
            return Ok(());
        }
        self.tx
            .prepare_cached(
                "INSERT INTO project_map(machine, cwd, project_id, method, reported_project_id, reported_method, resolved_at, rev)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(machine, cwd) DO UPDATE SET project_id = excluded.project_id, method = excluded.method,
                   reported_project_id = excluded.reported_project_id, reported_method = excluded.reported_method,
                   resolved_at = excluded.resolved_at, rev = excluded.rev",
            )?
            .execute(params![machine, cwd, ep, em, rp, rm, ms(Utc::now()), self.rev()?])?;
        Ok(())
    }

    /// Recompute every session's root (the topmost ancestor present in the
    /// store). Derived data: it takes no revision and is not synced.
    pub fn update_session_roots(&self) -> Result<usize> {
        let mut parents: HashMap<(String, String), Option<String>> = HashMap::new();
        let mut current: HashMap<(String, String), Option<String>> = HashMap::new();
        {
            let mut stmt = self.tx.prepare(
                "SELECT provider, session_id, parent_session_id, root_session_id FROM sessions",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let key: (String, String) = (r.get(0)?, r.get(1)?);
                parents.insert(key.clone(), r.get(2)?);
                current.insert(key, r.get(3)?);
            }
        }
        let mut stmt = self.tx.prepare_cached(
            "UPDATE sessions SET root_session_id = ?3 WHERE provider = ?1 AND session_id = ?2",
        )?;
        let mut changed = 0;
        for (key, cur) in &current {
            let mut root = key.1.clone();
            for _ in 0..64 {
                match parents.get(&(key.0.clone(), root.clone())) {
                    Some(Some(p)) if parents.contains_key(&(key.0.clone(), p.clone())) => {
                        root = p.clone()
                    }
                    _ => break,
                }
            }
            let root = (root != key.1).then_some(root);
            if &root != cur {
                stmt.execute(params![key.0, key.1, root])?;
                changed += 1;
            }
        }
        Ok(changed)
    }

    /// Remove projects no mapping points at any more (after re-resolution).
    pub fn prune_projects(&self) -> Result<usize> {
        Ok(self.tx.execute(
            "DELETE FROM projects WHERE id NOT IN (SELECT project_id FROM project_map WHERE project_id IS NOT NULL)
               AND id NOT IN (SELECT reported_project_id FROM project_map WHERE reported_project_id IS NOT NULL)",
            [],
        )?)
    }

    pub fn clear_cursors(&self) -> Result<()> {
        self.tx.execute("DELETE FROM files", [])?;
        Ok(())
    }

    /// Forget one provider's scan cursors: its files are read from the start.
    pub fn clear_provider_cursors(&self, provider: Provider) -> Result<()> {
        self.tx.execute(
            "DELETE FROM files WHERE provider = ?1",
            [provider_col(provider)],
        )?;
        Ok(())
    }

    /// [`Store::meta_set`] inside this transaction.
    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        self.tx.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
