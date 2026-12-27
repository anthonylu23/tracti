//! Worker-owned inputs and container-writable outputs have different trust
//! boundaries. Resolve every output lookup from a pinned directory fd.
use anyhow::{Result, ensure};
use rustix::{
    fs::{AtFlags, Dir, Mode, OFlags, ResolveFlags, openat2, unlinkat},
    process::geteuid,
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::{CStr, CString},
    fs::{self, File},
    io::{self, Read, Seek},
    os::{
        fd::{AsFd, AsRawFd},
        unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::Path,
};
use tracti_model::jobs::*;

#[derive(Debug)]
pub(super) struct LiteralSecret;
impl std::fmt::Display for LiteralSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("literal secret")
    }
}
impl std::error::Error for LiteralSecret {}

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
        .open(root.join("secrets.toml"))
        .map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound
                || e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())
            {
                anyhow::anyhow!("missing or linked secret store")
            } else {
                e.into()
            }
        })?;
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

const CONTAINED: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_XDEV);
const DIRECTORY: OFlags = OFlags::DIRECTORY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);

pub(super) fn outputs(state: &Path, job: JobId) -> io::Result<File> {
    Ok(openat2(
        File::open(state)?,
        format!("outputs/{}", job.0),
        OFlags::RDONLY | DIRECTORY,
        Mode::empty(),
        CONTAINED,
    )?
    .into())
}

fn open(root: &File, path: &OutputPath) -> io::Result<File> {
    Ok(openat2(
        root,
        path.as_str(),
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
        CONTAINED,
    )?
    .into())
}

// O_PATH pins even a mode-000 directory. chmod via our own descriptor
// works on kernels without fchmodat2(AT_EMPTY_PATH). No guest path is
// resolved again after checking the type, owner and mount.
fn pin(parent: impl AsFd, name: &CStr) -> io::Result<File> {
    Ok(openat2(
        parent,
        name,
        OFlags::PATH | DIRECTORY,
        Mode::empty(),
        CONTAINED,
    )?
    .into())
}

fn repair(pinned: File, proc_fd: &Path) -> io::Result<Dir> {
    let meta = pinned.metadata()?;
    if meta.uid() == geteuid().as_raw() && meta.mode() & 0o700 != 0o700 {
        fs::set_permissions(
            proc_fd.join(pinned.as_raw_fd().to_string()),
            fs::Permissions::from_mode(0o700),
        )?;
    }
    Ok(Dir::new(openat2(
        pinned,
        ".",
        OFlags::RDONLY | DIRECTORY,
        Mode::empty(),
        CONTAINED,
    )?)?)
}

// Keep ancestor names, not open directories. On ascent reopen from the
// trusted parent, never via "..". Each completed unlink survives a retry.
pub(super) fn clean(state: &Path, job: JobId) -> io::Result<()> {
    clean_at(state, job, Path::new("/proc/self/fd"), File::sync_all)
}

fn clean_at(
    state: &Path,
    job: JobId,
    proc_fd: &Path,
    sync: impl FnOnce(&File) -> io::Result<()>,
) -> io::Result<()> {
    let parent = openat2(
        File::open(state)?,
        "outputs",
        OFlags::RDONLY | DIRECTORY,
        Mode::empty(),
        CONTAINED,
    )?;
    let parent = File::from(parent);
    let name = CString::new(job.0.to_string()).unwrap();
    // Only the initial anchored lookup can establish absence. In
    // particular, ENOENT while repairing an existing root is an error.
    let root = match pin(&parent, &name) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return sync(&parent),
        other => other?,
    };
    let mut dir = repair(root, proc_fd)?;
    #[cfg(feature = "test-deadlines")]
    crate::pause_fixture("cleanup");
    let mut path = vec![name];
    loop {
        if let Some(entry) = dir.next() {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            match unlinkat(dir.fd()?, name, AtFlags::empty()) {
                Ok(()) => {}
                Err(rustix::io::Errno::ISDIR) => {
                    dir = repair(pin(dir.fd()?, name)?, proc_fd)?;
                    path.push(name.to_owned());
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            let name = path.pop().unwrap();
            if path.is_empty() {
                unlinkat(&parent, name.as_c_str(), AtFlags::REMOVEDIR)?;
                break;
            }
            let mut at = pin(&parent, &path[0])?;
            for component in &path[1..] {
                at = pin(at, component)?;
            }
            unlinkat(&at, name.as_c_str(), AtFlags::REMOVEDIR)?;
            dir = repair(at, proc_fd)?;
        }
    }
    // The journal lives in another directory. Its own sync cannot order
    // this unlink, including when a retry found an already absent root.
    sync(&parent)
}

pub(super) fn manifest(root: &File, attempt: AttemptId, secrets: &Secrets) -> Result<AgentReply> {
    let mut list = crate::manifest::Listing::new(attempt);
    let mut dirs = vec![None];
    while let Some(prefix) = dirs.pop() {
        let (prefix, dir) = match prefix {
            None => (String::new(), Dir::read_from(root)?),
            Some(path) => (
                format!("{}/", OutputPath::as_str(&path)),
                Dir::new(open(root, &path)?)?,
            ),
        };
        for item in dir {
            let item = item?;
            let name = item.file_name().to_str()?;
            if matches!(name, "." | "..") {
                continue;
            }
            if !list.visit() {
                return Ok(list.finish());
            }
            let path = format!("{prefix}{name}");
            ensure!(!secrets.values().any(|s| path.contains(s)), LiteralSecret);
            let path = OutputPath::try_from(path).map_err(anyhow::Error::msg)?;
            let file = open(root, &path)?;
            let meta = file.metadata()?;
            if meta.is_dir() {
                dirs.push(Some(path));
                continue;
            }
            ensure!(meta.is_file() && meta.nlink() == 1);
            if !list.add(path, meta.len(), || {
                let mut hash = Sha256::new();
                ensure!(io::copy(&mut file.take(meta.len()), &mut hash)? == meta.len());
                Ok(format!("{:x}", hash.finalize()))
            })? {
                return Ok(list.finish());
            }
        }
    }
    Ok(list.finish())
}

pub(super) fn read_output(
    root: &File,
    path: OutputPath,
    offset: u64,
    limit: u32,
    secrets: &Secrets,
) -> Result<AgentReply> {
    let Ok(mut file) = open(root, &path) else {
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
                .any(|part| part == value.as_bytes()),
            LiteralSecret
        );
    }
    Ok(LogChunk {
        total: None,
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
    // Docker already drains the full stream. Count that read, including
    // the secret-screening overlap, without retaining the skipped bytes.
    let mut counted = reader.by_ref().take(u64::MAX);
    io::copy(&mut counted.by_ref().take(skip), &mut io::sink())?;
    let result = chunk(&mut counted, offset, limit, secrets);
    io::copy(&mut counted, &mut io::sink())?;
    let mut result = result?;
    // Only the requested band and its overlap were screened.
    result.total = secrets.is_empty().then(|| u64::MAX - counted.limit());
    Ok(result)
}

#[test]
fn missing_proc_fd_during_repair_is_not_an_absent_root() {
    let tmp = tempfile::tempdir().unwrap();
    let job = tmp.path().join("outputs/1");
    fs::create_dir_all(&job).unwrap();
    fs::set_permissions(&job, fs::Permissions::from_mode(0o500)).unwrap();
    let result = clean_at(
        tmp.path(),
        JobId(1),
        &tmp.path().join("missing"),
        File::sync_all,
    );
    assert!(job.exists());
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
}

#[test]
fn cleanup_syncs_the_pinned_parent_even_after_an_absence_only_retry() {
    let tmp = tempfile::tempdir().unwrap();
    let outputs = tmp.path().join("outputs");
    let job = outputs.join("1");
    fs::create_dir_all(&job).unwrap();
    let parent = outputs.metadata().unwrap().ino();
    for _ in 0..2 {
        let err = clean_at(tmp.path(), JobId(1), Path::new("/proc/self/fd"), |file| {
            assert_eq!(file.metadata()?.ino(), parent);
            assert!(!job.exists());
            Err(io::Error::from_raw_os_error(5))
        })
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(5));
    }
    clean(tmp.path(), JobId(1)).unwrap();
}
