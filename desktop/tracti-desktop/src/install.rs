//! Stage a verified desktop release beside this installation. The UI decides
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
use tracti_model::Release;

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
    Linux,
    Mac,
}

impl Package {
    fn name(self) -> &'static str {
        match self {
            Self::Linux => BINARY,
            Self::Mac => BUNDLE,
        }
    }

    fn target(self) -> &'static str {
        match self {
            Self::Linux => "x86_64-unknown-linux-gnu",
            Self::Mac => "aarch64-apple-darwin",
        }
    }
}

/// Record the original executable before any network request. A manual
/// replacement while Tracti is running must take precedence.
#[derive(Clone)]
pub struct Installation {
    package: Package,
    path: PathBuf,
    executable: PathBuf,
    identity: (u64, u64, i64, i64),
}

fn identity(path: &Path) -> Result<(u64, u64, i64, i64)> {
    let m = fs::symlink_metadata(path)?;
    ensure!(m.is_file(), "expected a regular executable");
    Ok((m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
}

impl Installation {
    pub fn current() -> Result<Self> {
        let package = match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") if cfg!(target_env = "gnu") => Package::Linux,
            ("macos", "aarch64") => Package::Mac,
            _ => anyhow::bail!("No desktop package for this system"),
        };
        let exe = std::env::current_exe()?.canonicalize()?;
        ensure!(
            !cfg!(debug_assertions)
                && !exe
                    .ancestors()
                    .any(|p| p.join(".rustc_info.json").is_file()),
            "Install a release outside the Cargo build directory"
        );
        Self::at(package, exe)
    }

    fn at(package: Package, executable: PathBuf) -> Result<Self> {
        ensure!(
            executable.ends_with(match package {
                Package::Linux => BINARY,
                Package::Mac => MAC_EXE,
            }),
            "Install the standard desktop package first"
        );
        let path = match package {
            Package::Linux => executable.clone(),
            Package::Mac => executable.ancestors().nth(3).unwrap().to_owned(),
        };
        let identity = identity(&executable)?;
        Ok(Self {
            package,
            path,
            executable,
            identity,
        })
    }

    pub fn prepare(&self, release: &Release) -> Result<Prepared> {
        let tag = &release.tag;
        let v = Version::parse(tag.strip_prefix('v').context("invalid release tag")?)?;
        ensure!(
            v.pre.is_empty()
                && v.build.is_empty()
                && v > Version::parse(env!("CARGO_PKG_VERSION"))?,
            "expected a newer stable release"
        );
        let base = format!("{}/releases/download/{tag}", env!("CARGO_PKG_REPOSITORY"));
        let name = format!("tracti-desktop-{tag}-{}.tar.gz", self.package.target());
        let sums = download(&format!("{base}/SHA256SUMS"), 64 * 1024)?;
        let digest = checksum(std::str::from_utf8(&sums)?, &name)?;
        let archive = download(&format!("{base}/{name}"), ARCHIVE_LIMIT)?;
        self.stage(&archive, digest)
    }

    fn stage(&self, bytes: &[u8], expected: &str) -> Result<Prepared> {
        ensure!(
            format!("{:x}", Sha256::digest(bytes)) == expected,
            "archive checksum mismatch"
        );
        let dir = tempfile::Builder::new()
            .prefix(".tracti-update-")
            .tempdir_in(self.path.parent().context("missing install directory")?)
            .context("cannot write to the install directory")?;
        unpack(self.package, bytes, dir.path())?;
        #[cfg(target_os = "macos")]
        if matches!(self.package, Package::Mac) {
            let status = std::process::Command::new("/usr/bin/codesign")
                .args(["--verify", "--strict"])
                .arg(dir.path().join(BUNDLE))
                .status()?;
            ensure!(status.success(), "invalid app signature");
        }
        Ok(Prepared {
            dir,
            original: self.clone(),
        })
    }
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
            .context("unexpected file in desktop package")?;
        ensure!(
            kind.is_file() && entry.size() > 0 && entry.size() < UNPACK_LIMIT,
            "invalid package entry"
        );
        let dest = dir.join(name);
        fs::create_dir_all(dest.parent().unwrap())?;
        let mut file = File::create_new(dest)?;
        let copied = io::copy(&mut entry, &mut file)?;
        ensure!(copied == entry.size(), "incomplete desktop package");
        file.set_permissions(fs::Permissions::from_mode(if name == exe {
            0o755
        } else {
            0o644
        }))?;
        file.sync_all()?;
    }
    ensure!(
        files.iter().all(|name| dir.join(name).is_file()),
        "incomplete desktop package"
    );
    Ok(())
}

pub struct Prepared {
    dir: TempDir,
    original: Installation,
}

impl Prepared {
    pub fn install(self) -> Result<()> {
        let old = &self.original;
        ensure!(
            identity(&old.executable)? == old.identity,
            "installation changed, restart Tracti"
        );
        // Atomic for nonempty macOS bundles too. On failure the original
        // stays put. On success the old copy is in the disposable directory.
        renameat_with(
            CWD,
            self.dir.path().join(old.package.name()),
            CWD,
            &old.path,
            RenameFlags::EXCHANGE,
        )
        .context("cannot replace the installed desktop app")?;
        Ok(())
    }
}

#[cfg(test)]
impl Installation {
    pub fn fixture(root: &Path) -> Self {
        let exe = root.join(BINARY);
        fs::write(&exe, b"old").unwrap();
        Self::at(Package::Linux, exe).unwrap()
    }

    pub fn fixture_update(&self) -> Prepared {
        let bytes = tests::archive(BINARY, tar::EntryType::Regular);
        self.stage(&bytes, &format!("{:x}", Sha256::digest(&bytes)))
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};

    pub(super) fn archive(name: &str, kind: tar::EntryType) -> Vec<u8> {
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_size(3);
        h.set_cksum();
        builder.append_data(&mut h, name, &b"new"[..]).unwrap();
        builder.into_inner().unwrap().finish().unwrap()
    }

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
            assert!(old.prepare(&Release { tag: tag.into() }).is_err());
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
    fn exchanges_the_whole_mac_bundle_including_resources() {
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
        Prepared { dir, original }.install().unwrap();
        for file in MAC_FILES {
            assert_eq!(fs::read(root.path().join(file)).unwrap(), b"new");
        }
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
