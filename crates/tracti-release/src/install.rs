//! Stage a verified app or CLI release beside this installation. The UI decides
//! whether to commit it, so turning off automatic updates cancels a download
//! even if the worker has already finished.
use anyhow::{Context, Result, ensure};
use flate2::read::GzDecoder;
use rustix::fs::{CWD, RenameFlags, renameat_with};
use semver::Version;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;
use tracti_model::{Release, UpdateChannel};

mod local;
pub use local::install_desktop;

pub const APP_ID: &str = "io.github.anthonylu23.tracti";

const CLI: &str = "tracti";
const BINARY: &str = "tracti-desktop";
const BUNDLE: &str = "tracti.app";
const MAC_EXE: &str = "tracti.app/Contents/MacOS/tracti-desktop";
const MAC_FILES: [&str; 4] = [
    MAC_EXE,
    "tracti.app/Contents/Info.plist",
    "tracti.app/Contents/Resources/AppIcon.icns",
    "tracti.app/Contents/_CodeSignature/CodeResources",
];
const ARCHIVE_LIMIT: u64 = 128 << 20;
const UNPACK_LIMIT: u64 = 512 << 20;

#[derive(Clone, Copy, Debug)]
enum Package {
    Cli,
    Linux,
    Mac,
}

impl Package {
    fn name(self) -> &'static str {
        match self {
            Self::Linux => BINARY,
            Self::Cli => CLI,
            Self::Mac => BUNDLE,
        }
    }

    fn target(self) -> &'static str {
        match self {
            Self::Cli if cfg!(target_os = "macos") => "aarch64-apple-darwin",
            Self::Cli | Self::Linux => "x86_64-unknown-linux-gnu",
            Self::Mac => "aarch64-apple-darwin",
        }
    }
}

/// Record the original executable before any network request. A manual
/// replacement while Tracti is running must take precedence.
#[derive(Clone)]
pub struct Installation {
    package: Package,
    version: Version,
    path: PathBuf,
    executable: PathBuf,
    identity: (u64, u64, i64, i64),
}

fn identity(path: &Path) -> Result<(u64, u64, i64, i64)> {
    let m = fs::symlink_metadata(path)?;
    ensure!(m.is_file(), "expected a regular executable");
    Ok((m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
}

/// A Cargo run must not steal the installed app's single-instance claim or preferences.
pub fn development_build(exe: &Path) -> bool {
    if cfg!(debug_assertions)
        || exe
            .ancestors()
            .any(|p| p.join(".rustc_info.json").is_file())
    {
        return true;
    }
    // A developer bundle copied out of target/ keeps its separate identity.
    #[cfg(target_os = "macos")]
    if exe.ends_with(MAC_EXE) {
        return check_identifier(exe.ancestors().nth(3).unwrap()).is_err();
    }
    false
}

impl Installation {
    pub fn current_desktop() -> Result<Self> {
        let package = match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") if cfg!(target_env = "gnu") => Package::Linux,
            ("macos", "aarch64") => Package::Mac,
            _ => anyhow::bail!("No Tracti package for this system"),
        };
        let exe = std::env::current_exe()?.canonicalize()?;
        ensure!(
            !development_build(&exe),
            "Install a release outside the Cargo build directory"
        );
        Self::at(package, exe)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn version(&self) -> &Version {
        &self.version
    }

    pub fn needs(&self, release: &Release, channel: UpdateChannel) -> bool {
        release.tag.starts_with('v')
            && crate::is_newer(&release.tag, &self.version.to_string(), channel)
    }

    /// The terminal can replace only its own supported installation.
    pub fn current_cli() -> Result<Self> {
        let exe = std::env::current_exe()?;
        ensure!(
            !cfg!(debug_assertions) && cli_paths().contains(&exe),
            "in-app updates require a user installation in Cargo bin or ~/.local/bin"
        );
        check_cli_path(&exe)?;
        Self::at(Package::Cli, exe)
    }

    /// Run on the check worker. A missing or unsupported CLI never blocks
    /// desktop updates. Do not search the working directory or run a shell.
    pub fn find_cli() -> Option<Self> {
        let paths = cli_paths();
        let path = select_cli(&paths, std::env::var_os("PATH").as_deref())?;
        check_cli_path(path).ok()?;
        let mut cli = Self::at(Package::Cli, path.to_owned()).ok()?;
        cli.version = cli_version(path).ok()?;
        Some(cli)
    }

    fn at(package: Package, executable: PathBuf) -> Result<Self> {
        ensure!(
            executable.ends_with(match package {
                Package::Linux => BINARY,
                Package::Cli => CLI,
                Package::Mac => MAC_EXE,
            }),
            "Install the standard Tracti package first"
        );
        let path = match package {
            Package::Linux | Package::Cli => executable.clone(),
            Package::Mac => executable.ancestors().nth(3).unwrap().to_owned(),
        };
        if matches!(package, Package::Mac) {
            check_bundle_dirs(&path)?;
        }
        let identity = identity(&executable)?;
        Ok(Self {
            package,
            version: Version::parse(crate::VERSION)?,
            path,
            executable,
            identity,
        })
    }

    pub fn prepare(&self, release: &Release, channel: UpdateChannel) -> Result<Prepared> {
        let tag = &release.tag;
        ensure!(
            self.needs(release, channel),
            "expected a newer release on this channel"
        );
        let component = if matches!(self.package, Package::Cli) {
            CLI
        } else {
            BINARY
        };
        let base = format!(
            "{}/releases/download/{}",
            env!("CARGO_PKG_REPOSITORY"),
            release.github_tag()
        );
        let name = format!("{component}-{tag}-{}.tar.gz", self.package.target());
        let manifest = match channel {
            UpdateChannel::Stable => "SHA256SUMS".to_owned(),
            UpdateChannel::Development => format!("SHA256SUMS-{tag}"),
        };
        let sums = download(&format!("{base}/{manifest}"), 64 * 1024)?;
        let digest = checksum(std::str::from_utf8(&sums)?, &name)?;
        let archive = download(&format!("{base}/{name}"), ARCHIVE_LIMIT)?;
        self.stage(&archive, digest)
    }

    fn stage(&self, bytes: &[u8], expected: &str) -> Result<Prepared> {
        ensure!(
            format!("{:x}", Sha256::digest(bytes)) == expected,
            "archive checksum mismatch"
        );
        let dir = staging_dir(&self.path)?;
        unpack(self.package, bytes, dir.path())?;
        if matches!(self.package, Package::Mac) {
            verify_bundle(&dir.path().join(BUNDLE))?;
        }
        Ok(Prepared {
            dir,
            original: self.clone(),
        })
    }
}

fn staging_dir(path: &Path) -> Result<TempDir> {
    tempfile::Builder::new()
        .prefix(".tracti-update-")
        .tempdir_in(path.parent().context("missing install directory")?)
        .context("cannot write to the install directory")
}

fn check_bundle_dirs(bundle: &Path) -> Result<()> {
    for dir in [
        bundle.to_owned(),
        bundle.join("Contents"),
        bundle.join("Contents/MacOS"),
    ] {
        ensure!(
            fs::symlink_metadata(dir)?.is_dir(),
            "expected a real app directory"
        );
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn check_identifier(bundle: &Path) -> Result<()> {
    let id = std::process::Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleIdentifier", "raw", "-o", "-"])
        .arg(bundle.join("Contents/Info.plist"))
        .output()?;
    ensure!(
        id.status.success() && std::str::from_utf8(&id.stdout)?.trim() == APP_ID,
        "unexpected app identifier"
    );
    Ok(())
}

fn verify_bundle(bundle: &Path) -> Result<()> {
    check_bundle_dirs(bundle)?;
    #[cfg(target_os = "macos")]
    {
        use std::process::Command;
        check_identifier(bundle)?;
        let status = Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict"])
            .arg(bundle)
            .status()?;
        ensure!(status.success(), "invalid app signature");
    }
    Ok(())
}

/// Cargo and the per-user binary directory are the install locations
/// documented by Tracti. Finder launches often have neither on PATH.
fn cli_paths() -> Vec<PathBuf> {
    let Some(home) = std::env::home_dir() else {
        return vec![];
    };
    let cargo = std::env::var_os("CARGO_INSTALL_ROOT")
        .or_else(|| std::env::var_os("CARGO_HOME"))
        .map_or_else(|| home.join(".cargo"), PathBuf::from);
    vec![cargo.join("bin/tracti"), home.join(".local/bin/tracti")]
}

fn select_cli<'a>(paths: &'a [PathBuf], search: Option<&std::ffi::OsStr>) -> Option<&'a PathBuf> {
    if let Some(search) = search {
        for dir in std::env::split_paths(search).filter(|p| p.is_absolute()) {
            let candidate = dir.join(CLI);
            if candidate.is_file() {
                return paths.iter().find(|p| **p == candidate);
            }
        }
    }
    let mut found = paths.iter().filter(|p| p.is_absolute() && p.is_file());
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

fn check_cli_path(path: &Path) -> Result<()> {
    ensure!(
        cfg!(any(
            all(
                target_os = "linux",
                target_arch = "x86_64",
                target_env = "gnu"
            ),
            all(target_os = "macos", target_arch = "aarch64")
        )),
        "unsupported CLI platform"
    );
    ensure!(
        path.is_absolute() && path.canonicalize()? == path,
        "linked CLI path"
    );
    let uid = rustix::process::geteuid().as_raw();
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.mode() & 0o100 != 0
            && meta.mode() & 0o6000 == 0,
        "unsupported CLI file"
    );
    for p in [path, path.parent().context("no CLI directory")?] {
        let m = fs::symlink_metadata(p)?;
        ensure!(
            m.uid() == uid && m.mode() & (if m.is_dir() { 0o002 } else { 0o022 }) == 0,
            "not a private user installation"
        );
    }
    let mut magic = [0; 4];
    File::open(path)?.read_exact(&mut magic)?;
    ensure!(
        magic == *b"\x7fELF" || magic == [0xcf, 0xfa, 0xed, 0xfe],
        "not a native executable"
    );
    Ok(())
}

fn cli_version(path: &Path) -> Result<Version> {
    use std::io::Seek;
    use std::process::{Command, Stdio};
    let mut output = tempfile::tempfile()?;
    let mut child = Command::new(path)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(Stdio::null())
        .spawn()?;
    let start = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "CLI version check failed");
            break;
        }
        if start.elapsed() > Duration::from_secs(3) {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("CLI version check timed out");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    output.rewind()?;
    let mut version = String::new();
    output.take(256).read_to_string(&mut version)?;
    Ok(Version::parse(
        version
            .trim_end()
            .strip_prefix("tracti ")
            .context("unexpected CLI")?,
    )?)
}

fn download(url: &str, limit: u64) -> Result<Vec<u8>> {
    let mut res = ureq::get(url)
        .config()
        .https_only(true)
        .max_redirects(4)
        .timeout_global(Some(Duration::from_secs(120)))
        .user_agent("tracti")
        .build()
        .call()
        .context("release download failed")?;
    ensure!(res.status().is_success(), "release download failed");
    res.body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .context("cannot read release download")
}

fn checksum<'a>(manifest: &'a str, name: &str) -> Result<&'a str> {
    let mut matches = manifest
        .lines()
        .filter_map(|line| line.split_once("  "))
        .filter(|(_, file)| *file == name);
    let (hash, _) = matches.next().context("no checksum for this package")?;
    ensure!(
        matches.next().is_none() && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid release checksum"
    );
    Ok(hash)
}

// Only write the known files from the release workflow. Never restore paths,
// links, ownership or permission bits supplied by an archive.
fn unpack(package: Package, bytes: &[u8], dir: &Path) -> Result<()> {
    let (files, exe): (&[&str], _) = match package {
        Package::Linux => (&[BINARY], BINARY),
        Package::Cli => (&[CLI], CLI),
        Package::Mac => (&MAC_FILES, MAC_EXE),
    };
    let mut archive = tar::Archive::new(GzDecoder::new(bytes).take(UNPACK_LIMIT));
    for entry in archive.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            continue;
        }
        let path = entry.path()?;
        let name = files
            .iter()
            .copied()
            .find(|name| path == Path::new(name))
            .context("unexpected file in Tracti package")?;
        ensure!(
            kind.is_file() && entry.size() > 0 && entry.size() < UNPACK_LIMIT,
            "invalid package entry"
        );
        let dest = dir.join(name);
        fs::create_dir_all(dest.parent().unwrap())?;
        let mut file = File::create_new(dest)?;
        let copied = io::copy(&mut entry, &mut file)?;
        ensure!(copied == entry.size(), "incomplete Tracti package");
        file.set_permissions(fs::Permissions::from_mode(if name == exe {
            0o755
        } else {
            0o644
        }))?;
        file.sync_all()?;
    }
    ensure!(
        files.iter().all(|name| dir.join(name).is_file()),
        "incomplete Tracti package"
    );
    Ok(())
}

pub struct Prepared {
    dir: TempDir,
    original: Installation,
}

impl Prepared {
    pub fn install(self) -> Result<()> {
        let _lock = self.lock()?;
        self.exchange()
    }

    /// Commit a staged CLI first. Its previous binary stays in the staging
    /// directory until the desktop exchange succeeds, so we can undo it.
    pub fn install_with_cli(self, cli: Prepared) -> Result<()> {
        let _app = self.lock()?;
        let _cli = cli.lock()?;
        // The lock on the old CLI follows it into staging. Also hold the
        // replacement through rollback so a second updater can't take it.
        let replacement = File::open(cli.dir.path().join(CLI))?;
        replacement.try_lock()?;
        cli.exchange()?;
        if let Err(e) = self.check().and_then(|()| self.exchange()) {
            if cli.rollback_cli(&replacement).is_err() {
                let backup = cli.dir.keep();
                anyhow::bail!(
                    "desktop install failed and CLI rollback failed. Backup in {}",
                    backup.display()
                );
            }
            return Err(e);
        }
        Ok(())
    }

    fn rollback_cli(&self, replacement: &File) -> Result<()> {
        let current = fs::symlink_metadata(&self.original.path)?;
        let expected = replacement.metadata()?;
        ensure!(
            (current.dev(), current.ino()) == (expected.dev(), expected.ino()),
            "CLI replaced separately"
        );
        self.exchange()
    }

    fn lock(&self) -> Result<File> {
        let old = &self.original;
        // The Mac bundle directory survives each upgrade. Serialize source
        // installs with background commits, then recheck the executable.
        if matches!(old.package, Package::Mac) {
            check_bundle_dirs(&old.path)?;
        }
        let file = File::open(&old.path)?;
        file.try_lock()
            .context("another installation is in progress")?;
        self.check()?;
        Ok(file)
    }

    fn check(&self) -> Result<()> {
        let old = &self.original;
        ensure!(
            identity(&old.executable)? == old.identity,
            "installation changed, restart Tracti"
        );
        Ok(())
    }

    fn exchange(&self) -> Result<()> {
        let old = &self.original;
        let staged = self.dir.path().join(old.package.name());
        // Keep the directory referenced by Finder aliases and Dock bookmarks.
        // Contents is the complete signed unit, including resources and plist.
        let (from, to) = match old.package {
            Package::Mac => (staged.join("Contents"), old.path.join("Contents")),
            _ => (staged, old.path.clone()),
        };
        renameat_with(CWD, from, CWD, to, RenameFlags::EXCHANGE)
            .context("cannot replace the installed package")?;
        Ok(())
    }
}

#[cfg(any(test, feature = "test-fixtures"))]
impl Installation {
    pub fn fixture(root: &Path) -> Self {
        let exe = root.join(BINARY);
        fs::write(&exe, b"old").unwrap();
        Self::at(Package::Linux, exe).unwrap()
    }

    pub fn fixture_cli(root: &Path, version: &str) -> Self {
        let exe = root.join(CLI);
        fs::write(&exe, b"old").unwrap();
        let mut cli = Self::at(Package::Cli, exe).unwrap();
        cli.version = Version::parse(version).unwrap();
        cli
    }

    pub fn fixture_update(&self) -> Prepared {
        let bytes = archive(self.package.name(), tar::EntryType::Regular);
        self.stage(&bytes, &format!("{:x}", Sha256::digest(&bytes)))
            .unwrap()
    }
}

#[cfg(any(test, feature = "test-fixtures"))]
fn archive(name: &str, kind: tar::EntryType) -> Vec<u8> {
    use flate2::{Compression, write::GzEncoder};
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(kind);
    h.set_size(3);
    h.set_cksum();
    builder.append_data(&mut h, name, &b"new"[..]).unwrap();
    builder.into_inner().unwrap().finish().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checksum_is_for_exactly_one_named_package() {
        let hash = "a".repeat(64);
        let sums = format!("{hash}  desktop.tar.gz\n");
        assert_eq!(checksum(&sums, "desktop.tar.gz").unwrap(), hash);
        for bad in [
            sums.repeat(2),
            sums.replace("desktop", "other"),
            "oops  desktop.tar.gz".into(),
        ] {
            assert!(checksum(&bad, "desktop.tar.gz").is_err());
        }
    }

    #[test]
    fn rejects_corrupt_wrong_and_linked_files_without_touching_install() {
        let dir = tempfile::tempdir().unwrap();
        let old = Installation::fixture(dir.path());
        for tag in ["v0.1.0", "v1.2.0-beta", "v9.9.9/invalid", "v1.2.3+test"] {
            assert!(
                old.prepare(&Release { tag: tag.into() }, UpdateChannel::Stable)
                    .is_err()
            );
        }
        assert!(
            old.stage(&archive(BINARY, tar::EntryType::Regular), "bad")
                .is_err()
        );
        for bytes in [
            archive("other", tar::EntryType::Regular),
            archive(BINARY, tar::EntryType::Symlink),
            vec![0; 5],
        ] {
            assert!(
                old.stage(&bytes, &format!("{:x}", Sha256::digest(&bytes)))
                    .is_err()
            );
        }
        assert_eq!(fs::read(&old.path).unwrap(), b"old");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn mac_upgrade_keeps_bundle_identity_and_exchanges_all_signed_contents() {
        let root = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir_in(root.path()).unwrap();
        for (base, content) in [(root.path(), b"old"), (dir.path(), b"new")] {
            for file in MAC_FILES {
                let path = base.join(file);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, content).unwrap();
            }
        }
        let original = Installation::at(Package::Mac, root.path().join(MAC_EXE)).unwrap();
        let bundle = root.path().join(BUNDLE);
        let id = fs::metadata(&bundle).unwrap().ino();
        let contents = fs::metadata(bundle.join("Contents")).unwrap().ino();
        fs::write(bundle.join("Contents/obsolete"), b"old").unwrap();
        Prepared { dir, original }.install().unwrap();
        assert_eq!(fs::metadata(&bundle).unwrap().ino(), id);
        assert_ne!(
            fs::metadata(bundle.join("Contents")).unwrap().ino(),
            contents
        );
        assert!(!bundle.join("Contents/obsolete").exists());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        for file in MAC_FILES {
            assert_eq!(fs::read(root.path().join(file)).unwrap(), b"new");
        }
    }

    #[test]
    fn a_competing_commit_cannot_install_a_stale_download() {
        let dir = tempfile::tempdir().unwrap();
        let original = Installation::fixture(dir.path());
        let one = original.fixture_update();
        let second = original.fixture_update();
        let lock = one.lock().unwrap();
        assert!(second.lock().is_err());
        drop(lock);
        one.install().unwrap();
        assert!(second.install().is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn replaces_only_the_original_installation() {
        let dir = tempfile::tempdir().unwrap();
        let old = Installation::fixture(dir.path());
        let prepared = old.fixture_update();
        assert_eq!(fs::read(&old.path).unwrap(), b"old");
        prepared.install().unwrap();
        assert_eq!(fs::read(&old.path).unwrap(), b"new");
        assert_ne!(
            fs::metadata(&old.path).unwrap().permissions().mode() & 0o111,
            0
        );
        let stale = old.fixture_update();
        fs::write(&old.path, b"manual update").unwrap();
        assert!(stale.install().is_err());
        assert_eq!(fs::read(&old.path).unwrap(), b"manual update");
    }
}

#[cfg(test)]
mod pair_tests {
    use super::*;

    #[test]
    fn paired_install_rolls_back_if_desktop_exchange_fails() {
        for fail in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let app = Installation::fixture(dir.path());
            let cli = Installation::fixture_cli(dir.path(), "0.1.0");
            let desktop = app.fixture_update();
            let terminal = cli.fixture_update();
            if fail {
                fs::remove_file(desktop.dir.path().join(BINARY)).unwrap();
            }
            assert_eq!(desktop.install_with_cli(terminal).is_err(), fail);
            for target in [app, cli] {
                assert_eq!(
                    fs::read(target.path()).unwrap(),
                    if fail { b"old" } else { b"new" }
                );
            }
        }
    }

    #[test]
    fn rollback_leaves_an_independent_cli_replacement_alone() {
        let dir = tempfile::tempdir().unwrap();
        let cli = Installation::fixture_cli(dir.path(), "0.1.0");
        let update = cli.fixture_update();
        let replacement = File::open(update.dir.path().join(CLI)).unwrap();
        update.exchange().unwrap();
        fs::rename(dir.path().join(CLI), dir.path().join("other")).unwrap();
        fs::write(cli.path(), b"installed elsewhere").unwrap();
        assert!(update.rollback_cli(&replacement).is_err());
        assert_eq!(fs::read(cli.path()).unwrap(), b"installed elsewhere");
        assert_eq!(fs::read(update.dir.path().join(CLI)).unwrap(), b"old");
    }

    #[test]
    fn stale_cli_blocks_both_installations_and_never_downgrades() {
        let dir = tempfile::tempdir().unwrap();
        let app = Installation::fixture(dir.path());
        let cli = Installation::fixture_cli(dir.path(), "2.0.0");
        for tag in ["v1.9.9", "v2.0.0", "v3.0.0-beta", "v3.0.0+build"] {
            assert!(!cli.needs(&Release { tag: tag.into() }, UpdateChannel::Stable));
        }
        let terminal = cli.fixture_update();
        fs::write(cli.path(), b"upgraded separately").unwrap();
        assert!(app.fixture_update().install_with_cli(terminal).is_err());
        assert_eq!(fs::read(app.path()).unwrap(), b"old");
        assert_eq!(fs::read(cli.path()).unwrap(), b"upgraded separately");
    }

    #[test]
    fn finds_only_unambiguous_user_installs_and_rejects_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let paths = [
            root.join(".cargo/bin/tracti"),
            root.join(".local/bin/tracti"),
        ];
        for path in &paths {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        assert!(select_cli(&paths, None).is_none());
        fs::write(&paths[0], b"stub").unwrap();
        assert_eq!(select_cli(&paths, None), Some(&paths[0]));
        std::os::unix::fs::symlink(&paths[0], &paths[1]).unwrap();
        assert!(check_cli_path(&paths[1]).is_err());
        assert!(select_cli(&paths, None).is_none());
        let path =
            std::env::join_paths([root.join(".local/bin"), root.join(".cargo/bin")]).unwrap();
        assert_eq!(select_cli(&paths, Some(&path)), Some(&paths[1]));
        fs::write(root.join(CLI), b"other").unwrap();
        assert!(select_cli(&paths, Some(root.as_os_str())).is_none());
    }
}
