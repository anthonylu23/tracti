//! Sequential writes to a private spool. Only a completely verified tree
//! can appear at the path used by HasArtifact and by the mount builder.
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Seek, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};
use tracti_model::jobs::*;

pub(super) fn upload(
    root: &Path,
    hash: &str,
    offset: u64,
    bytes: &[u8],
    last: bool,
) -> Result<AgentReply> {
    let dir = root.join("artifacts");
    fs::create_dir_all(&dir)?;
    let lock = super::operation_lock(&dir.join(format!("{hash}.lock")))?;
    let spool = dir.join(format!("{hash}.part"));
    if offset != 0 && !spool.try_exists()? {
        return Ok(AgentReply::Invalid);
    }
    let mut file = File::options()
        .create(offset == 0)
        .truncate(offset == 0)
        .read(true)
        .write(true)
        .open(&spool)?;
    if file.metadata()?.len() != offset {
        return Ok(AgentReply::Invalid);
    }
    file.seek(io::SeekFrom::Start(offset))?;
    file.write_all(bytes)?;
    if last {
        fs::remove_file(spool)?;
        file.rewind()?;
        let mut digest = Sha256::new();
        io::copy(&mut file, &mut digest)?;
        if format!("{:x}", digest.finalize()) != hash {
            return Ok(AgentReply::Invalid);
        }
        let dest = dir.join(hash);
        if !dest.is_dir() {
            let tmp = dir.join(format!("{hash}.unpacking"));
            if tmp.exists() {
                fs::remove_dir_all(&tmp)?;
            }
            fs::create_dir(&tmp)?;
            file.rewind()?;
            if unpack(file, &tmp).is_err() {
                fs::remove_dir_all(tmp)?;
                return Ok(AgentReply::Invalid);
            }
            fs::rename(tmp, dest)?;
            File::open(dir)?.sync_all()?;
        }
    }
    drop(lock);
    Ok(AgentReply::Artifact { present: last })
}

fn unpack(file: File, dest: &Path) -> Result<()> {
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
    File::open(dest)?.sync_all()?;
    Ok(())
}
