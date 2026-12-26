//! Keep Inspect atomic across bounded protocol frames. The continuation
//! names immutable bytes, never a cursor into a fresh Docker listing.
use crate::input::sha256;
use anyhow::{Result, ensure};
use std::io::{Read, Seek, SeekFrom};
use tracti_model::jobs::*;

pub const KEEP: usize = 4;

pub fn reply(
    inv: Inventory,
    save: impl FnOnce(String, Vec<u8>) -> Result<()>,
) -> Result<AgentReply> {
    let bytes = serde_json::to_vec(&inv)?;
    // Leave space for the response envelope, including the worker clock.
    if bytes.len() <= MAX_FRAME_BYTES - 256 {
        return Ok(AgentReply::Inventory(inv));
    }
    let snapshot = sha256(&bytes);
    let first = page(snapshot.clone(), 0, std::io::Cursor::new(&bytes))?;
    save(snapshot, bytes)?;
    Ok(first)
}

pub fn page(snapshot: String, offset: u64, mut source: impl Read + Seek) -> Result<AgentReply> {
    let total = source.seek(SeekFrom::End(0))?;
    ensure!(offset < total && offset.is_multiple_of(INVENTORY_PAGE_BYTES as u64));
    let mut bytes = vec![0; (total - offset).min(INVENTORY_PAGE_BYTES as u64) as usize];
    source.seek(SeekFrom::Start(offset))?;
    source.read_exact(&mut bytes)?;
    Ok(AgentReply::InventoryPage {
        snapshot,
        offset,
        total,
        bytes,
    })
}

// Called under launch.lock. Snapshots are disposable, including on crash.
// Overlapping plans may evict one, in which case the reader fails closed.
#[cfg(target_os = "linux")]
pub fn publish(root: &std::path::Path, snapshot: String, bytes: Vec<u8>) -> Result<()> {
    use std::{fs, io::Write, os::unix::fs::OpenOptionsExt};
    let dir = root.join("inventory");
    fs::create_dir_all(&dir)?;
    let tmp = dir.join("new");
    if tmp.try_exists()? {
        fs::remove_file(&tmp)?;
    }
    fs::File::options()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?
        .write_all(&bytes)?;
    fs::rename(tmp, dir.join(&snapshot))?;
    let mut older = vec![];
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|n| n != snapshot && crate::input::valid_digest(n))
        {
            older.push((entry.metadata()?.modified()?, entry.path()));
        }
    }
    older.sort_unstable();
    while older.len() >= KEEP {
        fs::remove_file(older.remove(0).1)?;
    }
    Ok(())
}
