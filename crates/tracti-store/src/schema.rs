//! Schema migrations, applied in order and tracked with `PRAGMA user_version`.

use anyhow::Result;
use rusqlite::{Connection, Transaction, TransactionBehavior};

const MIGRATIONS: &[&str] = &[
    // 1: initial schema
    r#"
    CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);

    CREATE TABLE machines (
        name TEXT PRIMARY KEY,
        hostname TEXT NOT NULL,
        first_seen INTEGER NOT NULL,
        last_seen INTEGER NOT NULL
    );

    CREATE TABLE accounts (
        provider TEXT NOT NULL,
        account_id TEXT NOT NULL,
        plan TEXT,
        tier TEXT,
        label TEXT,
        source TEXT,
        detected_at INTEGER NOT NULL,
        PRIMARY KEY (provider, account_id)
    );

    CREATE TABLE account_machines (
        provider TEXT NOT NULL,
        account_id TEXT NOT NULL,
        machine TEXT NOT NULL,
        PRIMARY KEY (provider, account_id, machine)
    );

    CREATE TABLE sessions (
        provider TEXT NOT NULL,
        session_id TEXT NOT NULL,
        kind TEXT,
        parent_session_id TEXT,
        agent_name TEXT,
        account_id TEXT,
        machine TEXT NOT NULL,
        cwd TEXT,
        git_branch TEXT,
        git_remote TEXT,
        title TEXT,
        first_ts INTEGER,
        last_ts INTEGER,
        reported_cost_usd REAL,
        tool_version TEXT,
        PRIMARY KEY (provider, session_id)
    );
    CREATE INDEX sessions_parent ON sessions(provider, parent_session_id);
    CREATE INDEX sessions_cwd ON sessions(cwd);

    CREATE TABLE usage_events (
        key TEXT PRIMARY KEY,
        provider TEXT NOT NULL,
        session_id TEXT NOT NULL,
        machine TEXT NOT NULL,
        account_id TEXT,
        ts INTEGER NOT NULL,
        model TEXT NOT NULL,
        input INTEGER NOT NULL,
        cache_read INTEGER NOT NULL,
        cache_write_short INTEGER NOT NULL,
        cache_write_long INTEGER NOT NULL,
        output INTEGER NOT NULL,
        reasoning INTEGER NOT NULL,
        web_search INTEGER NOT NULL DEFAULT 0,
        cost_input REAL NOT NULL DEFAULT 0,
        cost_cache_read REAL NOT NULL DEFAULT 0,
        cost_cache_write REAL NOT NULL DEFAULT 0,
        cost_output REAL NOT NULL DEFAULT 0,
        cost_other REAL NOT NULL DEFAULT 0,
        priced INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX usage_events_ts ON usage_events(ts);
    CREATE INDEX usage_events_session ON usage_events(provider, session_id);

    CREATE TABLE meter_readings (
        provider TEXT NOT NULL,
        account_id TEXT,
        window_minutes INTEGER NOT NULL,
        used_percent REAL NOT NULL,
        resets_at INTEGER,
        observed_at INTEGER NOT NULL,
        plan TEXT,
        source TEXT NOT NULL,
        machine TEXT NOT NULL,
        UNIQUE (provider, account_id, window_minutes, observed_at, source)
    );
    CREATE INDEX meter_readings_latest ON meter_readings(provider, account_id, window_minutes, observed_at);

    CREATE TABLE projects (
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        root TEXT,
        remote TEXT
    );

    CREATE TABLE project_map (
        cwd TEXT PRIMARY KEY,
        project_id TEXT,
        method TEXT NOT NULL,
        resolved_at INTEGER NOT NULL
    );

    CREATE TABLE files (
        path TEXT PRIMARY KEY,
        provider TEXT NOT NULL,
        size INTEGER NOT NULL,
        mtime_ms INTEGER NOT NULL,
        inode INTEGER NOT NULL,
        offset INTEGER NOT NULL,
        ctx TEXT NOT NULL,
        scanned_at INTEGER NOT NULL
    );
    "#,
    // 2: costs priced with an assumed rate (e.g. unpublished cache prices)
    r#"
    ALTER TABLE usage_events ADD COLUMN cost_estimated INTEGER NOT NULL DEFAULT 0;
    "#,
    // 3: multi-machine sync. Rows carry the revision of the transaction that
    // last wrote them; project mappings are per (machine, directory) and keep
    // what the owning machine reported next to the effective mapping.
    r#"
    ALTER TABLE usage_events ADD COLUMN rev INTEGER NOT NULL DEFAULT 0;
    CREATE INDEX usage_events_rev ON usage_events(rev);
    ALTER TABLE sessions ADD COLUMN rev INTEGER NOT NULL DEFAULT 0;
    CREATE INDEX sessions_rev ON sessions(rev);
    ALTER TABLE meter_readings ADD COLUMN rev INTEGER NOT NULL DEFAULT 0;
    CREATE INDEX meter_readings_rev ON meter_readings(rev);

    CREATE TABLE project_map_v3 (
        machine TEXT NOT NULL,
        cwd TEXT NOT NULL,
        project_id TEXT,
        method TEXT NOT NULL,
        reported_project_id TEXT,
        reported_method TEXT NOT NULL,
        resolved_at INTEGER NOT NULL,
        rev INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (machine, cwd)
    );
    INSERT INTO project_map_v3(machine, cwd, project_id, method, reported_project_id, reported_method, resolved_at)
        SELECT DISTINCT s.machine, pm.cwd, pm.project_id, pm.method, pm.project_id, pm.method, pm.resolved_at
        FROM project_map pm JOIN sessions s ON s.cwd = pm.cwd;
    DROP TABLE project_map;
    ALTER TABLE project_map_v3 RENAME TO project_map;
    CREATE INDEX project_map_rev ON project_map(rev);
    CREATE INDEX sessions_machine_cwd ON sessions(machine, cwd);

    ALTER TABLE machines ADD COLUMN os TEXT;
    ALTER TABLE machines ADD COLUMN version TEXT;
    ALTER TABLE machines ADD COLUMN last_push INTEGER;

    CREATE TABLE sync_peers (
        hub TEXT PRIMARY KEY,
        hub_id TEXT,
        cursor TEXT NOT NULL DEFAULT '{}',
        last_push INTEGER,
        last_error TEXT
    );

    INSERT OR IGNORE INTO meta(key, value) VALUES ('rev', '0');
    "#,
    // 4: subagents and continuations count toward their root session's
    // project. Derived on each machine (not synced).
    r#"
    ALTER TABLE sessions ADD COLUMN root_session_id TEXT;
    "#,
    // 5: pull instead of push. Each machine pulls its peers' own rows; the
    // per-hub push state is replaced by per-peer pull state.
    r#"
    DROP TABLE sync_peers;
    CREATE TABLE peers (
        peer TEXT PRIMARY KEY,
        machine TEXT,
        db_id TEXT,
        cursor TEXT NOT NULL DEFAULT '{}',
        last_attempt INTEGER,
        last_pull INTEGER,
        last_error TEXT
    );
    ALTER TABLE machines RENAME COLUMN last_push TO last_sync;
    CREATE INDEX usage_events_machine_rev ON usage_events(machine, rev);
    "#,
    // 6: phase 3. Meter readings get a scope (`""` plan-wide, `model:<m>`,
    // `surface:<s>`); allocations (synced, latest edit wins; a NULL
    // `limit_kind` is a deletion); per-account plan-endpoint poll state
    // (local only, not synced).
    r#"
    CREATE TABLE meter_readings_v6 (
        provider TEXT NOT NULL,
        account_id TEXT,
        window_minutes INTEGER NOT NULL,
        scope TEXT NOT NULL DEFAULT '',
        used_percent REAL NOT NULL,
        resets_at INTEGER,
        observed_at INTEGER NOT NULL,
        plan TEXT,
        source TEXT NOT NULL,
        machine TEXT NOT NULL,
        rev INTEGER NOT NULL DEFAULT 0,
        UNIQUE (provider, account_id, window_minutes, scope, observed_at, source)
    );
    INSERT INTO meter_readings_v6(provider, account_id, window_minutes, scope, used_percent, resets_at, observed_at, plan, source, machine, rev)
        SELECT provider, account_id, window_minutes, '', used_percent, resets_at, observed_at, plan, source, machine, rev
        FROM meter_readings;
    DROP TABLE meter_readings;
    ALTER TABLE meter_readings_v6 RENAME TO meter_readings;
    CREATE INDEX meter_readings_latest ON meter_readings(provider, account_id, window_minutes, scope, observed_at);
    CREATE INDEX meter_readings_rev ON meter_readings(rev);

    CREATE TABLE allocations (
        node TEXT NOT NULL,
        win TEXT NOT NULL,
        limit_kind TEXT,
        amount REAL,
        note TEXT,
        updated_at INTEGER NOT NULL,
        updated_on TEXT NOT NULL,
        rev INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (node, win)
    );
    CREATE INDEX allocations_rev ON allocations(rev);

    CREATE TABLE meter_polls (
        provider TEXT NOT NULL,
        account_id TEXT NOT NULL,
        next_at INTEGER,
        backoff_secs INTEGER NOT NULL DEFAULT 0,
        last_attempt INTEGER,
        last_ok INTEGER,
        last_error TEXT,
        PRIMARY KEY (provider, account_id)
    );
    "#,
    // 7: session launches captured by `tracti hook session-start` (synced) and
    // their tags (derived on insert, for joins).
    r#"
    CREATE TABLE session_launches (
        provider TEXT NOT NULL,
        session_id TEXT NOT NULL,
        started_at INTEGER NOT NULL,
        source TEXT,
        rex_block TEXT,
        rex_label TEXT,
        rex_session TEXT,
        ancestry TEXT NOT NULL DEFAULT '[]',
        tags TEXT NOT NULL DEFAULT '[]',
        machine TEXT NOT NULL,
        rev INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (provider, session_id, started_at)
    );
    CREATE INDEX session_launches_rev ON session_launches(rev);
    CREATE INDEX session_launches_block ON session_launches(rex_block);

    CREATE TABLE launch_tags (
        provider TEXT NOT NULL,
        session_id TEXT NOT NULL,
        started_at INTEGER NOT NULL,
        tag TEXT NOT NULL,
        PRIMARY KEY (provider, session_id, started_at, tag)
    );
    CREATE INDEX launch_tags_tag ON launch_tags(tag);
    "#,
    // 8: machines' resource samples (local cache, not synchronized): the
    // newest per machine, and compact history points kept for 24 hours.
    r#"
    CREATE TABLE system_latest (
        machine TEXT PRIMARY KEY,
        at_ms INTEGER NOT NULL,
        sample TEXT NOT NULL
    );

    CREATE TABLE system_points (
        machine TEXT NOT NULL,
        at_ms INTEGER NOT NULL,
        cpu_pct REAL,
        mem_pct REAL,
        gpu_pct REAL,
        cpu_temp REAL,
        gpu_temp REAL,
        PRIMARY KEY (machine, at_ms)
    );
    CREATE INDEX system_points_at ON system_points(at_ms);
    "#,
    // 9: each machine owns its login observations. Meter history already
    // contains timestamped provider evidence, including pre-migration rows.
    r#"
    ALTER TABLE account_machines ADD COLUMN detected INTEGER NOT NULL DEFAULT 0;
    CREATE TABLE plan_observations (
        provider TEXT NOT NULL, account_id TEXT NOT NULL, machine TEXT NOT NULL,
        observed_at INTEGER NOT NULL, plan TEXT NOT NULL, tier TEXT,
        source TEXT NOT NULL, rev INTEGER NOT NULL,
        PRIMARY KEY(provider, account_id, machine, observed_at, source, plan)
    );
    CREATE INDEX plan_observations_rev ON plan_observations(machine, rev);
    CREATE INDEX meter_plan_history ON meter_readings(provider, account_id, observed_at, source)
        WHERE plan IS NOT NULL AND account_id IS NOT NULL AND scope = '';
    "#,
    // 10: old IDs are retained until stronger evidence is re-read or pulled.
    // 0 legacy/absent, 1 sole login, 2 inherited session, 3 recorded owner.
    r#"
    ALTER TABLE sessions ADD COLUMN account_source INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE usage_events ADD COLUMN account_source INTEGER NOT NULL DEFAULT 0;
    "#,
];

/// The schema version this build expects (`PRAGMA user_version`).
pub fn latest_version() -> i64 {
    MIGRATIONS.len() as i64
}

/// Bring the database to `target` in one transaction. `before` runs under its
/// write lock with the old version, unless the database is new; an error from
/// it leaves the database alone. Returns the old version after an upgrade.
pub(crate) fn migrate_to(
    conn: &Connection,
    target: i64,
    before: impl FnOnce(i64) -> Result<()>,
) -> Result<Option<i64>> {
    let version = || -> Result<i64> {
        let current = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        anyhow::ensure!(
            current <= target,
            "database schema v{current} is newer than this build of tracti (v{target}); upgrade tracti"
        );
        Ok(current)
    };
    if version()? == target {
        return Ok(None);
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    // Another process may have upgraded it while this one waited.
    let current = version()?;
    if current == target {
        return Ok(None);
    }
    if current > 0 {
        before(current)?;
    }
    for sql in &MIGRATIONS[current as usize..target as usize] {
        tx.execute_batch(sql)?;
    }
    tx.pragma_update(None, "user_version", target)?;
    tx.commit()?;
    Ok((current > 0).then_some(current))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn existing_windows_are_reconstructed_when_upgrading_v8() {
        let conn = Connection::open_in_memory().unwrap();
        for sql in &MIGRATIONS[..8] {
            conn.execute_batch(sql).unwrap();
        }
        conn.execute_batch("PRAGMA user_version=8;
          INSERT INTO accounts(provider,account_id,plan,detected_at) VALUES ('codex','x','Plus',900);
          INSERT INTO meter_readings(provider,account_id,window_minutes,used_percent,observed_at,plan,source,machine) VALUES
          ('codex','x',300,98,1,'plus','codex_log','a'),
          ('codex','x',10080,1,2,'prolite','codex_api','b');").unwrap();
        let (db, _) = crate::Store::init(conn, |_| Ok(())).unwrap();
        assert_eq!(db.accounts().unwrap()[0].plan_history.len(), 2);
        assert_eq!(db.meters().unwrap().len(), 1);
        assert_eq!(db.meter_series(&Default::default()).unwrap().len(), 2);
        assert_eq!(
            migrate_to(db.conn(), latest_version(), |_| panic!()).unwrap(),
            None
        );
        assert_eq!(db.accounts().unwrap()[0].plan.as_deref(), Some("Pro Lite"));
    }
}
