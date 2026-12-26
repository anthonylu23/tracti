//! Sequential writes to a private spool. Only a completely verified tree
//! can appear at the path used by HasArtifact and by the mount builder.
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Seek},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::SystemTime,
};
use tracti_model::jobs::*;

// A concurrent fork can retain the open file description briefly after
// close. Explicitly unlock so the next entry for this digest can be swept.
struct DigestLock(File);

impl Drop for DigestLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(super) fn upload(
    root: &Path,
    hash: &str,
    offset: u64,
    bytes: &[u8],
    last: bool,
) -> Result<AgentReply> {
    let dir = root.join("artifacts");
    fs::create_dir_all(&dir)?;
    let lock = DigestLock(super::operation_lock(&dir.join(format!("{hash}.lock")))?);
    let spool = dir.join(format!("{hash}.part"));
    let dest = dir.join(hash);
    // A parallel transfer may already have published and retired the
    // partial. Preserve the per-chunk acknowledgement expected by stage.
    if dest.is_dir() {
        File::open(dest)?.set_modified(SystemTime::now())?;
        return Ok(AgentReply::Artifact { present: last });
    }
    if offset != 0 && !spool.try_exists()? {
        return Ok(AgentReply::Invalid);
    }
    let mut file = File::options()
        .create(offset == 0)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&spool)?;
    if !crate::spool::append(&mut file, offset, bytes, last)? {
        return Ok(AgentReply::Invalid);
    }
    // A fully overlapping replay performs no write.
    file.set_modified(SystemTime::now())?;
    if last {
        fs::remove_file(spool)?;
        file.rewind()?;
        let mut digest = Sha256::new();
        io::copy(&mut file, &mut digest)?;
        if format!("{:x}", digest.finalize()) != hash {
            return Ok(AgentReply::Invalid);
        }
        let tmp = dir.join(format!("{hash}.unpacking"));
        if tmp.exists() {
            fs::remove_dir_all(&tmp)?;
        }
        fs::create_dir(&tmp)?;
        file.rewind()?;
        if unpack(file, &tmp, |path| File::open(path)?.sync_all()).is_err() {
            fs::remove_dir_all(tmp)?;
            return Ok(AgentReply::Invalid);
        }
        fs::rename(tmp, dest)?;
        File::open(dir)?.sync_all()?;
    }
    drop(lock);
    Ok(AgentReply::Artifact { present: last })
}

fn unpack(file: File, dest: &Path, mut sync: impl FnMut(&Path) -> io::Result<()>) -> Result<()> {
    const MAX_ENTRIES: usize = 16_384;
    let len = file.metadata()?.len();
    let mut archive = tar::Archive::new(file);
    let mut budget = MAX_ARTIFACT_BYTES;
    let mut end = 0;
    // Do not interpret pax, long-name or sparse extensions. Never ask tar
    // to create links or apply ownership, modes, xattrs or timestamps.
    for (index, item) in archive.entries()?.raw(true).enumerate() {
        ensure!(index < MAX_ENTRIES);
        let mut entry = item?;
        let size = entry.size();
        ensure!(size <= budget);
        budget -= size;
        end = entry.raw_file_position() + size.next_multiple_of(512);
        let kind = entry.header().entry_type();
        ensure!(kind.is_file() || (kind.is_dir() && size == 0));
        let raw = entry.path_bytes();
        let path = std::str::from_utf8(&raw)?;
        let path = if kind.is_dir() {
            path.strip_suffix('/').unwrap_or(path)
        } else {
            path
        };
        ensure!(path.split('/').count() <= 64);
        let path = OutputPath::try_from(path.to_owned()).map_err(anyhow::Error::msg)?;
        let target = dest.join(path.as_str());
        if kind.is_dir() {
            fs::create_dir_all(target)?;
        } else {
            fs::create_dir_all(target.parent().unwrap())?;
            let exec = entry.header().mode()? & 0o111 != 0;
            let mut out = File::options()
                .create_new(true)
                .write(true)
                .mode(if exec { 0o700 } else { 0o600 })
                .open(target)?;
            ensure!(io::copy(&mut entry, &mut out)? == size);
            out.sync_all()?;
        }
    }
    ensure!(len.is_multiple_of(512) && len >= end + 1024);
    let mut file = archive.into_inner();
    file.seek(io::SeekFrom::Start(end))?;
    use io::Read;
    let mut buf = [0; 8192];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ensure!(buf[..n].iter().all(|&b| b == 0));
    }
    // Paths have at most 64 components. Sync even implicit parents and
    // empty directories before the rename makes the tree visible.
    fn sync_tree(dir: &Path, sync: &mut impl FnMut(&Path) -> io::Result<()>) -> io::Result<()> {
        for item in fs::read_dir(dir)? {
            let item = item?;
            if item.file_type()?.is_dir() {
                sync_tree(&item.path(), sync)?;
            }
        }
        sync(dir)
    }
    File::open(dest)?.set_modified(SystemTime::now())?;
    sync_tree(dest, &mut sync)?;
    Ok(())
}

// The caller holds launch.lock. Never wait here for a digest uploader.
// Only worker-created digest paths can be removed.
pub(super) fn expire(
    root: &Path,
    keep: Option<&std::collections::BTreeSet<&str>>,
    retention: u32,
    now: SystemTime,
) {
    let dir = root.join("artifacts");
    let Ok(items) = fs::read_dir(&dir) else {
        return;
    };
    for item in items.flatten() {
        let name = item.file_name();
        let Some(name) = name.to_str() else { continue };
        let hash = name
            .strip_suffix(".part")
            .or_else(|| name.strip_suffix(".unpacking"))
            .unwrap_or(name);
        let published = name == hash;
        if !crate::input::valid_digest(hash)
            || (published && keep.is_none_or(|hashes| hashes.contains(hash)))
        {
            continue;
        }
        let Ok(lock) = File::options()
            .read(true)
            .write(true)
            .open(dir.join(format!("{hash}.lock")))
        else {
            continue;
        };
        if lock.try_lock().is_err() {
            continue;
        }
        let _guard = DigestLock(lock);
        let ttl = retention.max(60);
        let Ok(modified) = item.metadata().and_then(|m| m.modified()) else {
            continue;
        };
        if now
            .duration_since(modified)
            .is_ok_and(|d| d.as_secs() >= u64::from(ttl))
        {
            if name.ends_with(".part") {
                let _ = fs::remove_file(item.path());
            } else {
                let _ = fs::remove_dir_all(item.path());
            }
        }
    }
}

#[test]
fn worker_expiry_is_inclusive_at_the_exact_grace_or_retention_cutoff() {
    use std::time::{Duration, UNIX_EPOCH};
    for retention in [0u32, 180] {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("artifacts");
        fs::create_dir(&dir).unwrap();
        let hash = "a".repeat(64);
        File::create(dir.join(format!("{hash}.lock"))).unwrap();
        let tree = dir.join(&hash);
        let part = dir.join(format!("{hash}.part"));
        let unpack = dir.join(format!("{hash}.unpacking"));
        fs::create_dir(&tree).unwrap();
        fs::create_dir(&unpack).unwrap();
        File::create(&part).unwrap();
        for item in [&tree, &part, &unpack] {
            File::open(item).unwrap().set_modified(UNIX_EPOCH).unwrap();
        }
        let cutoff = UNIX_EPOCH + Duration::from_secs(retention.max(60).into());
        let keep = std::collections::BTreeSet::new();
        expire(
            root.path(),
            Some(&keep),
            retention,
            cutoff - Duration::from_nanos(1),
        );
        assert!(tree.exists() && part.exists() && unpack.exists());
        expire(root.path(), Some(&keep), retention, cutoff);
        assert!(!tree.exists() && !part.exists() && !unpack.exists());
    }
}

#[test]
fn sweep_can_reacquire_a_digest_even_with_an_inherited_descriptor() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("artifacts");
    fs::create_dir(&dir).unwrap();
    let hash = "a".repeat(64);
    let tree = dir.join(&hash);
    fs::create_dir(&tree).unwrap();
    File::open(&tree)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH)
        .unwrap();
    let guard = DigestLock(super::operation_lock(&dir.join(format!("{hash}.lock"))).unwrap());
    let inherited = guard.0.try_clone().unwrap();
    let sweep = || expire(root.path(), Some(&Default::default()), 0, SystemTime::now());
    sweep();
    assert!(tree.exists());
    drop(guard);
    sweep();
    assert!(!tree.exists());
    drop(inherited);
}

#[test]
fn unpack_syncs_implicit_and_empty_directories_before_their_parents() {
    let mut tar = tar::Builder::new(tempfile::tempfile().unwrap());
    for (name, kind) in [
        ("a/b/c/data", tar::EntryType::Regular),
        ("a/empty", tar::EntryType::Directory),
    ] {
        let mut header = tar::Header::new_ustar();
        header.set_size(0);
        header.set_mode(0o755);
        header.set_entry_type(kind);
        tar.append_data(&mut header, name, io::empty()).unwrap();
    }
    let mut file = tar.into_inner().unwrap();
    file.rewind().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut synced = Vec::new();
    unpack(file, root.path(), |dir| {
        synced.push(dir.strip_prefix(root.path()).unwrap().to_owned());
        File::open(dir)?.sync_all()
    })
    .unwrap();
    assert_eq!(synced.len(), 5, "{synced:?}");
    let index = |name: &str| synced.iter().position(|p| p == Path::new(name)).unwrap();
    for (child, parent) in [("a/b/c", "a/b"), ("a/b", "a"), ("a/empty", "a"), ("a", "")] {
        assert!(index(child) < index(parent));
    }
}
