//! Resolve each output below pinned directories. Publish a fresh verified
//! inode, never truncate a pre-existing file (which may be a hard link).
use anyhow::{Context, Result, bail, ensure};
use rustix::{
    fs::{
        AtFlags, Mode, OFlags, RenameFlags, ResolveFlags, mkdirat, openat, openat2, renameat_with,
        unlinkat,
    },
    io::Errno,
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::File,
    io::Write,
    path::{Component, Path},
};
use tracti_model::jobs::*;

fn directory(parent: &File, name: &std::ffi::OsStr, beneath: bool) -> Result<File> {
    match mkdirat(parent, name, Mode::RWXU) {
        Ok(()) | Err(Errno::EXIST) => (),
        Err(e) => return Err(e.into()),
    }
    let mut resolve = ResolveFlags::NO_SYMLINKS;
    if beneath {
        resolve |= ResolveFlags::BENEATH | ResolveFlags::NO_XDEV;
    }
    let fd = openat2(
        parent,
        name,
        OFlags::DIRECTORY | OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        resolve,
    )
    .context("unsafe or unavailable output directory")?;
    Ok(fd.into())
}

fn root(target: &Path) -> Result<File> {
    let mut dir = File::open(if target.is_absolute() { "/" } else { "." })?;
    for part in target.components() {
        if matches!(part, Component::Normal(_) | Component::ParentDir) {
            dir = directory(&dir, part.as_os_str(), false)?;
        }
    }
    Ok(dir)
}

fn parent<'a>(root: &File, path: &'a OutputPath) -> Result<(File, &'a str)> {
    let mut dir = root.try_clone()?;
    let mut parts = path.as_str().split('/');
    let name = parts.next_back().unwrap();
    for part in parts {
        dir = directory(&dir, part.as_ref(), true)?;
    }
    Ok((dir, name))
}

fn transfer(
    api: &dyn JobsApi,
    attempt: AttemptId,
    item: &OutputFile,
    out: &mut File,
) -> Result<()> {
    let mut hash = Sha256::new();
    let mut offset = 0;
    loop {
        let chunk = api.read_output(
            attempt,
            &OutputQuery {
                path: item.path.clone(),
                offset,
                limit: MAX_CHUNK_BYTES,
            },
        )?;
        ensure!(
            chunk.bytes.len() <= MAX_CHUNK_BYTES as usize
                && offset.checked_add(chunk.bytes.len() as u64) == Some(chunk.next_offset)
                && chunk.next_offset <= item.size
                && (chunk.eof || !chunk.bytes.is_empty()),
            "output size changed"
        );
        hash.update(&chunk.bytes);
        out.write_all(&chunk.bytes)?;
        offset = chunk.next_offset;
        if chunk.eof {
            break;
        }
    }
    ensure!(offset == item.size, "incomplete output");
    if let Some(expected) = &item.sha256 {
        ensure!(
            format!("{:x}", hash.finalize()) == *expected,
            "output SHA-256 mismatch"
        );
    }
    Ok(())
}

pub(super) fn download(
    api: &dyn JobsApi,
    id: JobId,
    target: &Path,
    force: bool,
    max_size: u64,
) -> Result<OutputManifest> {
    let detail = api.get(id)?;
    let attempt = detail
        .attempts
        .last()
        .context("no attempt with outputs")?
        .id;
    let manifest = api.output_manifest(attempt)?;
    ensure!(
        manifest.attempt == attempt && manifest.files.len() <= 4096,
        "invalid manifest"
    );
    ensure!(!manifest.truncated, "worker output manifest is truncated");
    let total = manifest
        .files
        .iter()
        .map(|f| u128::from(f.size))
        .sum::<u128>();
    ensure!(
        total <= u128::from(max_size),
        "outputs total {total} bytes, above --max-size {max_size} bytes"
    );
    let root = root(target)?;
    let mut paths = BTreeSet::new();
    for item in &manifest.files {
        ensure!(paths.insert(&item.path), "duplicate output path");
        let (dir, name) = parent(&root, &item.path)?;
        match openat(
            &dir,
            name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(_) if !force => bail!(
                "output \"{}\" exists, pass --force to overwrite",
                item.path.as_str().escape_default()
            ),
            Ok(fd) => ensure!(
                File::from(fd).metadata()?.is_file(),
                "refusing to replace a link or non-file"
            ),
            Err(Errno::NOENT) => (),
            Err(e) => return Err(e.into()),
        }
    }
    for item in &manifest.files {
        let (dir, name) = parent(&root, &item.path)?;
        let temp = format!(".tracti-{}", super::submit::nonce()?);
        let mut file = File::from(openat(
            &dir,
            temp.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        let mut publish = || -> Result<()> {
            transfer(api, attempt, item, &mut file)?;
            file.sync_all()?;
            let flags = if force {
                RenameFlags::empty()
            } else {
                RenameFlags::NOREPLACE
            };
            renameat_with(&dir, temp.as_str(), &dir, name, flags)?;
            Ok(())
        };
        if let Err(e) = publish() {
            let _ = unlinkat(&dir, temp.as_str(), AtFlags::empty());
            return Err(e);
        }
    }
    Ok(manifest)
}
