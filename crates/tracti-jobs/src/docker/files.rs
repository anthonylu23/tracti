//! Worker-owned inputs and container-writable outputs have different trust
//! boundaries. Resolve every output lookup from a pinned directory fd.
use anyhow::{Result, ensure};
use rustix::{
    fs::{Dir, Mode, OFlags, ResolveFlags, openat2},
    process::geteuid,
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read, Seek},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
use tracti_model::jobs::*;

pub(super) type Secrets = BTreeMap<String, String>;

// A changed store cannot screen old logs. Bind reads to the file
// incarnation used at create, without retaining any secret-derived data.
#[derive(serde::Serialize, serde::Deserialize, Copy, Clone, PartialEq, Eq)]
pub(super) struct StoreVersion {
    device: u64,
    inode: u64,
    seconds: i64,
    nanos: i64,
}

impl From<std::fs::Metadata> for StoreVersion {
    fn from(meta: std::fs::Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            seconds: meta.ctime(),
            nanos: meta.ctime_nsec(),
        }
    }
}

pub(super) fn secrets(
    root: &Path,
    names: &[SecretName],
) -> Result<(Secrets, Option<StoreVersion>)> {
    let mut selected = Secrets::new();
    if names.is_empty() {
        return Ok((selected, None));
    }
    let file = File::options()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(root.join("secrets.toml"))?;
    let meta = file.metadata()?;
    ensure!(meta.is_file() && meta.uid() == geteuid().as_raw() && meta.mode() & 0o7777 == 0o600);
    ensure!(meta.len() <= MAX_FRAME_BYTES as u64);
    let version = StoreVersion::from(meta);
    let text = io::read_to_string((&file).take(MAX_FRAME_BYTES as u64 + 1))?;
    ensure!(text.len() <= MAX_FRAME_BYTES);
    let mut store: Secrets =
        toml::from_str(&text).map_err(|_| anyhow::anyhow!("invalid secret store"))?;
    for name in names {
        let key = name.as_str();
        // These values become part of the CLI's own environment. Never let
        // them change its endpoint, config, program lookup or loader.
        let upper = key.to_ascii_uppercase();
        ensure!(
            !matches!(
                upper.as_str(),
                "PATH"
                    | "HOME"
                    | "ENV"
                    | "BASH_ENV"
                    | "TMPDIR"
                    | "GODEBUG"
                    | "GOTRACEBACK"
                    | "GCONV_PATH"
                    | "GLIBC_TUNABLES"
                    | "LOCPATH"
                    | "NLSPATH"
                    | "LANG"
                    | "LANGUAGE"
                    | "HOSTALIASES"
                    | "MALLOC_TRACE"
                    | "HTTP_PROXY"
                    | "HTTPS_PROXY"
                    | "ALL_PROXY"
                    | "NO_PROXY"
                    | "LOCALDOMAIN"
                    | "RES_OPTIONS"
            ) && ![
                "DOCKER_", "LD_", "XDG_", "COMPOSE_", "DYLD_", "LC_", "OTEL_"
            ]
            .iter()
            .any(|p| upper.starts_with(p))
        );
        let value = store
            .remove(key)
            .ok_or_else(|| anyhow::anyhow!("missing secret"))?;
        ensure!(
            !value.is_empty() && !value.contains('\0') && value.len() <= MAX_CHUNK_BYTES as usize
        );
        selected.insert(key.into(), value);
    }
    ensure!(StoreVersion::from(file.metadata()?) == version);
    Ok((selected, Some(version)))
}

fn open(root: &File, path: &OutputPath) -> io::Result<File> {
    Ok(openat2(
        root,
        path.as_str(),
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?
    .into())
}

pub(super) fn manifest(root: &Path, attempt: AttemptId, secrets: &Secrets) -> Result<AgentReply> {
    let root = File::open(root)?;
    let mut dirs = vec![(String::new(), root.try_clone()?)];
    let mut files = Vec::new();
    let mut budget = MAX_FRAME_BYTES;
    while let Some((prefix, dir)) = dirs.pop() {
        for item in Dir::read_from(dir)? {
            let item = item?;
            let name = item.file_name().to_str()?;
            if matches!(name, "." | "..") {
                continue;
            }
            let path = format!("{prefix}{name}");
            ensure!(!secrets.values().any(|s| path.contains(s)));
            let path = OutputPath::try_from(path).map_err(anyhow::Error::msg)?;
            let file = open(&root, &path)?;
            let meta = file.metadata()?;
            if meta.is_dir() {
                ensure!(dirs.len() < 4096);
                dirs.push((format!("{}/", path.as_str()), file));
                continue;
            }
            ensure!(meta.is_file() && meta.nlink() == 1);
            // A growing file must not keep the agent hashing forever.
            let mut hash = Sha256::new();
            let size = io::copy(&mut file.take(meta.len()), &mut hash)?;
            ensure!(size == meta.len());
            let entry = OutputFile {
                path,
                size,
                sha256: format!("{:x}", hash.finalize()),
            };
            let Some(left) = budget.checked_sub(serde_json::to_vec(&entry)?.len()) else {
                return Ok(AgentReply::Invalid);
            };
            budget = left;
            files.push(entry);
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(AgentReply::OutputManifest(OutputManifest {
        attempt,
        files,
    }))
}

pub(super) fn read_output(
    root: &Path,
    path: OutputPath,
    offset: u64,
    limit: u32,
    secrets: &Secrets,
) -> Result<AgentReply> {
    let Ok(mut file) = open(&File::open(root)?, &path) else {
        return Ok(AgentReply::NotFound);
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Ok(AgentReply::NotFound);
    }
    if offset > meta.len() {
        return Ok(AgentReply::Invalid);
    }
    file.seek(io::SeekFrom::Start(offset.saturating_sub(context(secrets))))?;
    let chunk = chunk(&mut file, offset, limit, secrets)?;
    Ok(AgentReply::OutputChunk(OutputChunk {
        bytes: chunk.bytes,
        next_offset: chunk.next_offset,
        eof: chunk.eof,
    }))
}

fn context(secrets: &Secrets) -> u64 {
    secrets
        .values()
        .map(|s| s.len() as u64)
        .max()
        .unwrap_or(0)
        .saturating_sub(1)
}

// Include adjacent bytes so even a literal credential split across two
// requested chunks fails closed. Do not silently change output bytes.
pub(super) fn chunk(
    reader: &mut impl Read,
    offset: u64,
    limit: u32,
    secrets: &Secrets,
) -> Result<LogChunk> {
    let margin = context(secrets);
    let before = margin.min(offset);
    let mut data = Vec::new();
    reader
        .take(before + u64::from(limit) + margin + 1)
        .read_to_end(&mut data)?;
    let start = data.len().min(before as usize);
    let end = data.len().min(start + limit as usize);
    for value in secrets.values() {
        if start == end {
            break;
        }
        let overlap = value.len() - 1;
        let band = start.saturating_sub(overlap)..(end + overlap).min(data.len());
        ensure!(
            !data[band]
                .windows(value.len())
                .any(|part| part == value.as_bytes())
        );
    }
    Ok(LogChunk {
        bytes: data[start..end].to_vec(),
        next_offset: offset
            .checked_add((end - start) as u64)
            .ok_or_else(|| anyhow::anyhow!("invalid offset"))?,
        eof: end == data.len(),
    })
}

pub(super) fn logs(
    mut reader: impl Read,
    offset: u64,
    limit: u32,
    secrets: &Secrets,
) -> Result<LogChunk> {
    let skip = offset.saturating_sub(context(secrets));
    io::copy(&mut reader.by_ref().take(skip), &mut io::sink())?;
    let result = chunk(&mut reader, offset, limit, secrets);
    io::copy(&mut reader, &mut io::sink())?;
    result
}
