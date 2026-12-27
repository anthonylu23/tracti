//! Submitter-side packaging. Git lists names and supplies raw committed
//! blobs. Only descriptor-relative opens read working tree contents.
use crate::input::sha256;
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, BufReader, Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    process::{ChildStdout, Command, Stdio},
    time::{Duration, Instant},
};
use tracti_model::jobs::*;
use tracti_tailnet::child::{ManagedChild as Child, SpawnManaged};

pub struct Snapshot {
    pub artifact: SourceArtifact,
    pub archive: Vec<u8>,
}

pub fn job_file(path: &Path) -> Result<String> {
    let fd = openat2(
        CWD,
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )
    .context("cannot open job file without following links")?;
    let file = File::from(fd);
    ensure!(file.metadata()?.is_file(), "expected regular job file");
    let bytes = file.take(MAX_FRAME_BYTES as u64 + 1);
    Ok(io::read_to_string(bytes)?)
}

fn git(root: &Path) -> Command {
    let mut cmd =
        Command::new(std::env::var_os("TRACTI_GIT").unwrap_or_else(|| "/usr/bin/git".into()));
    cmd.current_dir(root)
        .env("GIT_ALLOW_PROTOCOL", "")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(["--no-replace-objects", "-c", "core.fsmonitor=false"])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

fn metadata(root: &Path, args: &[&str]) -> Result<(std::process::ExitStatus, Vec<u8>)> {
    let limit = if matches!(args.first(), Some(&"ls-files" | &"ls-tree")) {
        8 << 20
    } else {
        16384
    };
    crate::docker::process::output(
        git(root).args(args),
        Instant::now() + Duration::from_secs(60),
        limit,
    )
    .context("Git metadata unavailable or exceeds time or output limit")
}

// Explicit outside-Git packaging is allowed only when discovery found
// no repository marker, including a broken worktree link.
fn outside_git(directory: &Path) -> Result<bool> {
    let ceiling = std::env::var_os("GIT_CEILING_DIRECTORIES").unwrap_or_default();
    for parent in directory.ancestors() {
        if parent != directory && std::env::split_paths(&ceiling).any(|p| p == parent) {
            break;
        }
        match parent.join(".git").symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
            Ok(_) => return Ok(false),
        }
    }
    Ok(true)
}

fn query(root: &Path, args: &[&str]) -> Result<String> {
    let (status, out) = metadata(root, args)?;
    ensure!(status.success(), "cannot read Git snapshot metadata");
    String::from_utf8(out).context("Git paths must be UTF-8")
}

#[derive(PartialEq, Eq)]
struct Entry {
    size: u64,
    executable: bool,
    oid: Option<String>,
}
type Entries = BTreeMap<String, Entry>;

fn validate_path(path: &str) -> Result<()> {
    ensure!(
        OutputPath::try_from(path.to_owned()).is_ok()
            && path.split('/').count() <= 64
            && !path.split('/').any(|c| c == ".git"),
        "invalid snapshot path {:?}",
        path
    );
    Ok(())
}

fn committed(root: &Path, commit: &str, strict: bool) -> Result<Entries> {
    let listing = query(root, &["ls-tree", "-r", "-l", "-z", commit])?;
    let mut entries = Entries::new();
    for line in listing.split_terminator('\0') {
        let (meta, path) = line.split_once('\t').context("invalid Git listing")?;
        let fields: Vec<_> = meta.split_ascii_whitespace().collect();
        let [mode, kind, oid, size] = fields.as_slice() else {
            bail!("invalid Git entry")
        };
        if *kind != "blob" || !matches!(*mode, "100644" | "100755") {
            ensure!(!strict, "symlink, submodule or special file {path:?}");
            // A deleted link is a change, even if all other entries match.
            entries.insert(
                path.into(),
                Entry {
                    size: u64::MAX,
                    executable: false,
                    oid: None,
                },
            );
            continue;
        }
        if strict {
            validate_path(path)?;
        }
        entries.insert(
            path.into(),
            Entry {
                size: size.parse()?,
                executable: *mode == "100755",
                oid: Some(oid.to_string()),
            },
        );
    }
    Ok(entries)
}

fn open_source(root: &File, path: &str) -> io::Result<File> {
    Ok(openat2(
        root,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )?
    .into())
}

fn working(root: &File, tracked: &str, include: &[String]) -> Result<Entries> {
    let extra: BTreeSet<_> = include.iter().map(String::as_str).collect();
    let mut entries = Entries::new();
    for path in tracked.split_terminator('\0').chain(extra.iter().copied()) {
        validate_path(path)?;
        let file = match open_source(root, path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && !extra.contains(path) => continue,
            result => {
                result.with_context(|| format!("cannot open {path:?} without following links"))?
            }
        };
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "expected regular file {path:?}");
        entries.insert(
            path.into(),
            Entry {
                size: meta.len(),
                executable: meta.mode() & 0o111 != 0,
                oid: None,
            },
        );
    }
    Ok(entries)
}

// One batch reader avoids a process per file and never passes a pathname
// or a blob on argv. Pin every read to the original commit's object ids.
struct TimedReader(ChildStdout, Instant);
impl Read for TimedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while Instant::now() < self.1 {
            match self.0.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1))
                }
                r => return r,
            }
        }
        Err(io::ErrorKind::TimedOut.into())
    }
}
struct Blobs(Option<Child>, BufReader<TimedReader>);
impl Blobs {
    fn new(root: &Path) -> Result<Self> {
        let mut child = git(root)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn_managed()?;
        let stdout = child.stdout.take().unwrap();
        let batch = Self(
            Some(child),
            BufReader::new(TimedReader(
                stdout,
                Instant::now() + Duration::from_secs(120),
            )),
        );
        use rustix::fs::fcntl_setfl;
        fcntl_setfl(&batch.1.get_ref().0, OFlags::NONBLOCK)?;
        fcntl_setfl(
            batch.0.as_ref().unwrap().stdin.as_ref().unwrap(),
            OFlags::NONBLOCK,
        )?;
        Ok(batch)
    }
    fn read(&mut self, oid: &str, n: u64) -> Result<Vec<u8>> {
        ensure!(
            oid.len() <= 64 && oid.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid Git object id"
        );
        self.0
            .as_mut()
            .unwrap()
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("{oid}\n").as_bytes())?;
        let expected = format!("{oid} blob {n}\n");
        let mut header = vec![0; expected.len()];
        self.1.read_exact(&mut header)?;
        ensure!(
            header == expected.as_bytes(),
            "missing or inconsistent Git blob"
        );
        let mut bytes = vec![0; n as usize];
        self.1.read_exact(&mut bytes)?;
        let mut newline = [0];
        self.1.read_exact(&mut newline)?;
        ensure!(newline[0] == b'\n', "incomplete Git blob");
        Ok(bytes)
    }
}
impl Drop for Blobs {
    fn drop(&mut self) {
        let mut child = self.0.take().unwrap();
        drop(child.stdin.take());
        let _ = child.kill();
        drop(child);
    }
}

fn check_limits(entries: &Entries) -> Result<()> {
    let size = entries.values().fold(1024u128, |n, e| {
        n + 512 + u128::from(e.size).next_multiple_of(512)
    });
    if entries.len() > 16384 || size > u128::from(MAX_ARTIFACT_BYTES) {
        let mut largest: Vec<_> = entries.iter().collect();
        largest.sort_by_key(|(_, e)| std::cmp::Reverse(e.size));
        let paths = largest
            .iter()
            .take(5)
            .map(|(path, e)| format!("{path:?} ({} bytes)", e.size))
            .collect::<Vec<_>>()
            .join(", ");
        bail!("snapshot exceeds 50 MiB or 16384 entries. Largest files: {paths}");
    }
    Ok(())
}

fn read_file(root: &File, path: &str, entry: &Entry) -> Result<Vec<u8>> {
    use std::os::fd::AsRawFd;
    let pin = open_source(root, path)?;
    let meta = pin.metadata()?;
    ensure!(
        meta.is_file()
            && meta.len() == entry.size
            && (meta.mode() & 0o111 != 0) == entry.executable,
        "file changed during packaging"
    );
    let mut data = Vec::new();
    // Reopen the pinned regular inode, never the possibly replaced path.
    File::open(format!("/proc/self/fd/{}", pin.as_raw_fd()))?
        .take(entry.size + 1)
        .read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 == entry.size,
        "file changed during packaging"
    );
    Ok(data)
}

fn warn_credential(path: &str, bytes: &[u8]) {
    let leaf = path.rsplit('/').next().unwrap().to_ascii_lowercase();
    if matches!(
        leaf.as_str(),
        ".env" | "id_rsa" | "id_ed25519" | "id_ecdsa" | "id_dsa" | "secrets.toml" | ".netrc"
    ) || leaf.starts_with(".env.")
        || leaf.ends_with(".pem")
        || leaf.ends_with(".key")
        || (bytes.starts_with(b"-----BEGIN ")
            && bytes[..bytes.len().min(100)]
                .windows(11)
                .any(|s| s == b"PRIVATE KEY"))
    {
        eprintln!("tracti jobs: warning, possible credential file in snapshot {path:?}");
    }
}

pub fn package(file: &Path, source: &Source) -> Result<Option<Snapshot>> {
    if source.mode == SourceMode::None {
        return Ok(None);
    }
    let directory = file
        .canonicalize()?
        .parent()
        .context("missing job file directory")?
        .to_owned();
    let head = source.mode == SourceMode::Head;
    let (status, location) = metadata(&directory, &["rev-parse", "--show-toplevel"])?;
    let (root, commit, tracked) = if status.success() {
        let path = String::from_utf8(location)?;
        let root = Path::new(path.strip_suffix('\n').context("invalid Git root")?).to_owned();
        ensure!(directory.starts_with(&root), "job file outside repository");
        let commit = match query(&root, &["rev-parse", "--verify", "HEAD^{commit}"]) {
            Ok(id) => id,
            Err(_)
                if !head
                    && query(&root, &["symbolic-ref", "-q", "HEAD"]).is_ok()
                    && metadata(
                        &root,
                        &["show-ref", "--head", "--verify", "--quiet", "HEAD"],
                    )?
                    .0
                    .code()
                        == Some(1) =>
            {
                "unborn".into()
            }
            Err(e) => return Err(e.context("snapshot requires a reproducible Git commit")),
        };
        let tracked = if head {
            String::new()
        } else {
            query(&root, &["ls-files", "--cached", "-z"])?
        };
        (root, commit.trim().to_owned(), tracked)
    } else {
        ensure!(
            status.code() == Some(128) && outside_git(&directory)?,
            "Git repository discovery failed"
        );
        ensure!(
            !head && !source.include.is_empty(),
            "outside Git, specify source.include files or use source.mode: none"
        );
        (directory, "no-git".into(), String::new())
    };
    let root_fd = File::from(openat2(
        CWD,
        &root,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?);
    let no_commit = matches!(commit.as_str(), "no-git" | "unborn");
    let tree = if no_commit {
        Entries::new()
    } else {
        committed(&root, &commit, head)?
    };
    let files;
    let entries = if head {
        &tree
    } else {
        files = working(&root_fd, &tracked, &source.include)?;
        &files
    };
    check_limits(entries)?;
    let mut dirty = no_commit || entries.len() != tree.len();
    let mut blobs = (!dirty).then(|| Blobs::new(&root)).transpose()?;
    let mut tar = tar::Builder::new(Vec::new());
    for (path, entry) in entries {
        let bytes = if head {
            blobs
                .as_mut()
                .unwrap()
                .read(entry.oid.as_ref().unwrap(), entry.size)?
        } else {
            let data =
                read_file(&root_fd, path, entry).with_context(|| format!("reading {path:?}"))?;
            if !dirty {
                dirty = match tree.get(path) {
                    Some(old) if old.size == entry.size && old.executable == entry.executable => {
                        blobs
                            .as_mut()
                            .unwrap()
                            .read(old.oid.as_ref().context("invalid Git blob")?, entry.size)?
                            != data
                    }
                    _ => true,
                };
            }
            data
        };
        warn_credential(path, &bytes);
        let mut h = tar::Header::new_ustar();
        h.set_path(path)
            .with_context(|| format!("cannot encode ustar path {path:?}"))?;
        h.set_mode(if entry.executable { 0o755 } else { 0o644 });
        h.set_uid(0);
        h.set_gid(0);
        h.set_mtime(0);
        h.set_size(entry.size);
        h.set_entry_type(tar::EntryType::Regular);
        h.set_cksum();
        tar.append(&h, &bytes[..])?;
    }
    let archive = tar.into_inner()?;
    Ok(Some(Snapshot {
        artifact: SourceArtifact {
            sha256: sha256(&archive),
            git_commit: commit,
            dirty,
        },
        archive,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        time::SystemTime,
    };

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let out = git(dir.path())
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=t@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success());
        };
        run(&["init", "-q"]);
        fs::write(dir.path().join("one"), "first").unwrap();
        fs::write(dir.path().join("two"), "second").unwrap();
        run(&["add", "one", "two"]);
        run(&["commit", "-qm", "initial"]);
        fs::write(dir.path().join("job.yaml"), "ignored").unwrap();
        dir
    }

    #[test]
    fn expired_git_batch_is_killed_and_reaped() {
        let dir = repo();
        let mut blobs = Blobs::new(dir.path()).unwrap();
        let pid = blobs.0.as_ref().unwrap().id();
        blobs.1.get_mut().1 = Instant::now();
        let err = blobs.read(&"a".repeat(40), 0).unwrap_err();
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::TimedOut
        );
        drop(blobs);
        while Path::new(&format!("/proc/{pid}")).exists() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn broken_git_discovery_and_excessive_metadata_fail_closed() {
        let dir = repo();
        let output = "x".repeat(20000);
        assert!(metadata(dir.path(), &["rev-parse", "--", &output]).is_err());
        fs::remove_dir_all(dir.path().join(".git")).unwrap();
        fs::write(dir.path().join(".git"), "gitdir: broken").unwrap();
        let source = Source {
            include: vec!["one".into()],
            ..Default::default()
        };
        assert!(package(&dir.path().join("job.yaml"), &source).is_err());
    }

    #[test]
    fn snapshots_pin_blobs_include_changes_and_ignore_mtimes() {
        let repo = repo();
        let job = repo.path().join("job.yaml");
        let source = Source::default();
        let head = Source {
            mode: SourceMode::Head,
            ..Default::default()
        };
        let snap = |s| package(&job, s).unwrap().unwrap();
        let first = snap(&source);
        assert!(!first.artifact.dirty);
        assert_eq!(snap(&head).archive, first.archive);
        let file = repo.path().join("one");
        File::open(&file)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        assert_eq!(snap(&source).artifact, first.artifact);
        fs::write(&file, "other").unwrap();
        assert!(snap(&source).artifact.dirty);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_file(repo.path().join("two")).unwrap();
        assert_eq!(snap(&head).artifact, first.artifact);
        let dirty = snap(&source);
        assert!(dirty.artifact.dirty);
        let mut tar = tar::Archive::new(&dirty.archive[..]);
        let mut entries = tar.entries().unwrap();
        let mut entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap().as_ref(), Path::new("one"));
        assert_eq!(entry.header().mode().unwrap(), 0o755);
        assert_eq!(io::read_to_string(&mut entry).unwrap(), "other");
        assert!(entries.next().is_none());
        let included = snap(&Source {
            include: vec!["job.yaml".into()],
            ..source
        });
        assert_ne!(dirty.artifact.sha256, included.artifact.sha256);
    }

    #[test]
    fn links_special_files_git_metadata_and_large_paths_are_refused() {
        let repo = repo();
        let job = repo.path().join("job.yaml");
        let blocked = |path: &str| {
            let result = package(
                &job,
                &Source {
                    include: vec![path.into()],
                    ..Default::default()
                },
            );
            format!("{:#}", result.err().unwrap())
        };
        assert!(blocked(".git/config").contains(".git"));
        symlink(repo.path(), repo.path().join("link")).unwrap();
        assert!(blocked("link/one").contains("link/one"));
        assert!(blocked("link").contains("link"));
        rustix::fs::mkfifoat(CWD, repo.path().join("s"), Mode::RUSR).unwrap();
        assert!(blocked("s").contains("regular file"));
        File::create(repo.path().join("large"))
            .unwrap()
            .set_len(MAX_ARTIFACT_BYTES)
            .unwrap();
        let message = blocked("large");
        assert!(message.contains("50 MiB") && message.contains("large"));
        let files = (0..16385)
            .map(|i| {
                (
                    format!("path{i}"),
                    Entry {
                        size: 0,
                        executable: false,
                        oid: None,
                    },
                )
            })
            .collect();
        assert!(
            check_limits(&files)
                .unwrap_err()
                .to_string()
                .contains("path0")
        );
    }
}

#[test]
fn unborn_worktree_includes_the_index_but_cannot_reproduce_head() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("job.yaml");
    std::fs::write(&path, "example").unwrap();
    for args in [["init", "-q"], ["add", "job.yaml"]] {
        assert!(git(dir.path()).args(args).status().unwrap().success());
    }
    let work = package(&path, &Source::default()).unwrap().unwrap();
    assert_eq!(work.artifact.git_commit, "unborn");
    assert!(work.artifact.dirty);
    assert!(
        package(
            &path,
            &Source {
                mode: SourceMode::Head,
                ..Default::default()
            }
        )
        .is_err()
    );
}
