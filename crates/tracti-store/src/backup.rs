//! A copy of the database from before a schema upgrade. Migrations only go
//! forward and an older build refuses a newer schema, so the copy is the way
//! back to the previous version.

use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use rusqlite::types::{ToSqlOutput, ValueRef};
use std::fs::{self, File, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Copies kept per database.
const KEEP: usize = 3;

/// `tracti.db` at schema 12 is copied to `tracti.db.v12.bak`.
fn backup_path(db: &Path, version: i64) -> PathBuf {
    with_suffix(db, &format!(".v{version}.bak"))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// Copy the database at the absolute path `db`, at schema `version`, beside
/// itself. The caller holds its write lock until the upgrade commits, so
/// nothing can change between the copy and the upgrade, and no other process
/// is copying.
pub(crate) fn create(db: &Path, version: i64) -> Result<()> {
    let dest = backup_path(db, version);
    // One name, so that the next attempt replaces what a crash left behind.
    let tmp = with_suffix(&dest, ".tmp");
    let copied = copy(db, &tmp, version).and_then(|()| {
        fs::rename(&tmp, &dest)?;
        // The new name must survive a power loss before the upgrade does.
        File::open(db.parent().context("no parent directory")?)?.sync_all()?;
        Ok(())
    });
    if copied.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    copied.with_context(|| {
        format!(
            "backing up the database to {} before upgrading it",
            dest.display()
        )
    })
}

fn copy(db: &Path, tmp: &Path, version: i64) -> Result<()> {
    if tmp.is_file() {
        fs::remove_file(tmp)?;
    }
    // Owner only, whatever the database's own mode is.
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(tmp)?;
    // SQLite takes any bytes as a file name; `to_str` would refuse some.
    let name = ToSqlOutput::Borrowed(ValueRef::Text(tmp.as_os_str().as_bytes()));
    Connection::open(db)?.execute("VACUUM INTO ?1", [name])?;
    let copy = Connection::open(tmp)?;
    let copied: i64 = copy.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    ensure!(
        copied == version,
        "the copy has schema v{copied}, not v{version}"
    );
    // Peers remember how far they have pulled from a database id. Without
    // one, a restored copy gets a new id and they start over instead of
    // skipping rows recorded after the restore.
    copy.execute("DELETE FROM meta WHERE key = 'db_id'", [])?;
    // `VACUUM INTO` leaves the mode at its default. Processes opening a
    // restored copy at once would race to change it, and some would fail.
    copy.pragma_update(None, "journal_mode", "WAL")?;
    copy.close().map_err(|(_, e)| e)?;
    File::open(tmp)?.sync_all()?;
    Ok(())
}

/// After an upgrade from `version`, keep its copy and the newest others.
pub(crate) fn prune(db: &Path, version: i64) {
    let old = (1..crate::schema::latest_version())
        .rev()
        .filter(|v| *v != version)
        .map(|v| backup_path(db, v))
        .filter(|p| p.is_file())
        .skip(KEEP - 1);
    for path in old {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use crate::schema::{latest_version, migrate_to};
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn at_version(path: &Path, version: i64) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        migrate_to(&conn, version, |_| Ok(())).unwrap();
        conn.execute("INSERT INTO meta(key, value) VALUES ('db_id', 'old')", [])
            .unwrap();
        conn
    }

    fn version(path: &Path) -> i64 {
        let conn = Connection::open(path).unwrap();
        conn.query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap()
    }

    fn backups(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".bak"))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn an_upgrade_keeps_a_restorable_copy() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("tracti.db");
        let old = latest_version() - 1;
        // Held open, so its rows are still in the WAL.
        let _writer = at_version(&db, old);
        fs::set_permissions(&db, fs::Permissions::from_mode(0o644)).unwrap();
        let mut store = Store::open(&db).unwrap();
        assert_eq!(version(&db), latest_version());
        assert_eq!(store.db_id().unwrap(), "old");
        store.meta_set("later", "x").unwrap();
        drop(store);

        let copy = backup_path(&db, old);
        assert_eq!(backups(dir.path()), [format!("tracti.db.v{old}.bak")]);
        assert_eq!(version(&copy), old);
        let journal: String = Connection::open(&copy)
            .unwrap()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(journal, "wal");
        let mode = fs::metadata(&copy).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let restored = dir.path().join("restored.db");
        fs::copy(&copy, &restored).unwrap();
        let mut store = Store::open(&restored).unwrap();
        assert_eq!(store.meta_get("later").unwrap(), None);
        assert_ne!(store.db_id().unwrap(), "old");
    }

    #[test]
    fn new_and_current_databases_are_not_copied() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("tracti.db");
        for _ in 0..2 {
            Store::open(&db).unwrap();
        }
        assert!(backups(dir.path()).is_empty());
    }

    #[test]
    fn a_current_database_opens_while_another_process_writes() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("tracti.db");
        let writer = Store::open(&db).unwrap();
        writer.conn().execute_batch("BEGIN IMMEDIATE").unwrap();
        let start = std::time::Instant::now();
        Store::open(&db).unwrap();
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn nothing_can_write_between_the_copy_and_the_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("tracti.db");
        let old = latest_version() - 1;
        let writer = at_version(&db, old);
        writer.busy_timeout(std::time::Duration::ZERO).unwrap();
        let conn = Connection::open(&db).unwrap();
        let from = migrate_to(&conn, latest_version(), |v| {
            create(&db, v)?;
            let late = writer.execute("INSERT INTO meta VALUES ('late', 'x')", []);
            assert!(late.is_err());
            Ok(())
        });
        assert_eq!(from.unwrap(), Some(old));
    }

    #[test]
    fn processes_upgrading_at_once_all_succeed_with_one_copy() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("tracti.db");
        let old = latest_version() - 2;
        drop(at_version(&db, old));
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    start.wait();
                    Store::open(&db).unwrap();
                });
            }
        });
        assert_eq!(version(&db), latest_version());
        assert_eq!(backups(dir.path()), [format!("tracti.db.v{old}.bak")]);
        assert_eq!(version(&backup_path(&db, old)), old);
    }

    #[test]
    fn processes_opening_a_restored_copy_agree_on_its_id() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..20 {
            let db = dir.path().join(format!("{i}.db"));
            let stores: Vec<_> = (0..4).map(|_| Store::open(&db).unwrap()).collect();
            let start = std::sync::Barrier::new(stores.len());
            let ids: std::collections::BTreeSet<_> = std::thread::scope(|s| {
                let ids: Vec<_> = stores
                    .into_iter()
                    .map(|mut store| {
                        let start = &start;
                        s.spawn(move || {
                            start.wait();
                            store.db_id().unwrap()
                        })
                    })
                    .collect();
                ids.into_iter().map(|id| id.join().unwrap()).collect()
            });
            assert_eq!(ids.len(), 1);
        }
    }

    #[test]
    fn a_failed_copy_stops_the_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("tracti.db");
        let old = latest_version() - 1;
        drop(at_version(&db, old));
        fs::create_dir_all(backup_path(&db, old).join("in-the-way")).unwrap();
        assert!(Store::open(&db).is_err());
        assert_eq!(version(&db), old);
        assert_eq!(backups(dir.path()).len(), 1);
    }

    #[test]
    fn a_copy_left_by_a_crash_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("tracti.db");
        let old = latest_version() - 1;
        drop(at_version(&db, old));
        let tmp = with_suffix(&backup_path(&db, old), ".tmp");
        fs::write(tmp, "half a copy").unwrap();
        Store::open(&db).unwrap();
        assert_eq!(backups(dir.path()), [format!("tracti.db.v{old}.bak")]);
        assert_eq!(version(&backup_path(&db, old)), old);
    }

    #[test]
    fn the_copy_is_beside_the_real_file_under_any_name() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        // macOS refuses file names that are not UTF-8.
        let name = if cfg!(target_os = "linux") {
            OsString::from_vec(b"db-\xff".to_vec())
        } else {
            "db".into()
        };
        let db = real.join(name);
        let old = latest_version() - 1;
        drop(at_version(&db, old));
        let link = dir.path().join("tracti.db");
        symlink(&db, &link).unwrap();
        Store::open(&link).unwrap();
        assert!(backups(dir.path()).is_empty());
        assert_eq!(version(&backup_path(&db, old)), old);
    }

    #[test]
    fn recent_copies_and_the_one_just_made_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("tracti.db");
        // A restored old database beside copies from later upgrades.
        let old = latest_version() - 5;
        drop(at_version(&db, old));
        for v in 1..latest_version() {
            fs::write(backup_path(&db, v), "x").unwrap();
        }
        Store::open(&db).unwrap();
        let mut kept: Vec<_> = [old, latest_version() - 2, latest_version() - 1]
            .map(|v| format!("tracti.db.v{v}.bak"))
            .into();
        kept.sort();
        assert_eq!(backups(dir.path()), kept);
        assert_eq!(version(&backup_path(&db, old)), old);
    }
}
