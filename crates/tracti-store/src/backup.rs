//! A copy of the database from before a schema upgrade. Migrations only go
//! forward and an older build refuses a newer schema, so the copy is the way
//! back to the previous version.

use anyhow::{Context, Result};
use rusqlite::Connection;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Copies kept per database, newest schemas first.
const KEEP: usize = 3;

/// `tracti.db` at schema 12 is copied to `tracti.db.v12.bak`.
fn backup_path(db: &Path, version: i64) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(format!(".v{version}.bak"));
    name.into()
}

/// Copy the database at `path` beside itself if opening it is about to
/// migrate it. A failure stops the upgrade and leaves the database alone.
pub(crate) fn before_upgrade(conn: &Connection, path: &Path) -> Result<()> {
    let version = user_version(conn)?;
    if version == 0 || version >= crate::schema::latest_version() {
        return Ok(());
    }
    let dest = backup_path(path, version);
    let mut tmp = dest.clone().into_os_string();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let copied = copy(conn, path, &tmp, version).and_then(|same| {
        if same {
            fs::rename(&tmp, &dest)?;
        }
        Ok(())
    });
    let _ = fs::remove_file(&tmp);
    copied.with_context(|| {
        format!(
            "backing up the database to {} before upgrading it",
            dest.display()
        )
    })?;
    prune(path);
    Ok(())
}

fn user_version(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}

/// Whether the copy has the expected schema: another process may have
/// upgraded the database (and made its own copy) in the meantime.
fn copy(conn: &Connection, path: &Path, tmp: &Path, version: i64) -> Result<bool> {
    let _ = fs::remove_file(tmp);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(tmp)?;
    conn.execute("VACUUM INTO ?1", [tmp.to_str().context("path not UTF-8")?])?;
    let copy = Connection::open(tmp)?;
    if user_version(&copy)? != version {
        return Ok(false);
    }
    // Peers remember how far they have pulled from a database id. Without
    // one, a restored copy gets a new id and they start over instead of
    // skipping rows recorded after the restore.
    copy.execute("DELETE FROM meta WHERE key = 'db_id'", [])?;
    copy.close().map_err(|(_, e)| e)?;
    fs::set_permissions(tmp, fs::metadata(path)?.permissions())?;
    fs::File::open(tmp)?.sync_all()?;
    Ok(true)
}

fn prune(db: &Path) {
    let old = (1..crate::schema::latest_version())
        .rev()
        .map(|v| backup_path(db, v))
        .filter(|p| p.is_file())
        .skip(KEEP);
    for path in old {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use crate::schema::{latest_version, migrate_to};

    fn at_version(path: &Path, version: i64) {
        let conn = Connection::open(path).unwrap();
        migrate_to(&conn, version).unwrap();
        conn.execute("INSERT INTO meta(key, value) VALUES ('db_id', 'old')", [])
            .unwrap();
    }

    fn backups(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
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
        at_version(&db, old);
        let mut store = Store::open(&db).unwrap();
        assert_eq!(user_version(store.conn()).unwrap(), latest_version());
        assert_eq!(store.db_id().unwrap(), "old");
        store.meta_set("later", "x").unwrap();
        drop(store);

        let copy = backup_path(&db, old);
        assert_eq!(backups(dir.path()), [format!("tracti.db.v{old}.bak")]);
        assert_eq!(
            user_version(&Connection::open(&copy).unwrap()).unwrap(),
            old
        );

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
    fn a_failed_copy_stops_the_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("tracti.db");
        let old = latest_version() - 1;
        at_version(&db, old);
        fs::create_dir_all(backup_path(&db, old).join("in-the-way")).unwrap();
        assert!(Store::open(&db).is_err());
        assert_eq!(user_version(&Connection::open(&db).unwrap()).unwrap(), old);
        assert_eq!(backups(dir.path()).len(), 1);
    }

    #[test]
    fn only_recent_copies_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("tracti.db");
        let old = latest_version() - 1;
        at_version(&db, old);
        for v in 1..old {
            fs::write(backup_path(&db, v), "x").unwrap();
        }
        Store::open(&db).unwrap();
        let mut kept: Vec<_> = (0..KEEP as i64)
            .map(|n| format!("tracti.db.v{}.bak", old - n))
            .collect();
        kept.sort();
        assert_eq!(backups(dir.path()), kept);
    }
}
