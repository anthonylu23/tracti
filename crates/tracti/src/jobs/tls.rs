//! Only the local token command can create or replace an identity.
//! The caller holds the orchestrator directory lock through publication.
use anyhow::{Context, Result, ensure};
use rustix::fs::{Mode, OFlags, RenameFlags, openat, renameat_with};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};
use tracti_model::jobs::JOBS_TLS_NAME;
use tracti_server::JobIdentity;

const DIR: &str = "tls";
const KEY: &str = "key.der";
const CERT: &str = "cert.der";

fn directory(parent: &File, name: &str) -> Result<File> {
    let dir = File::from(openat(
        parent,
        name,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let meta = dir.metadata()?;
    ensure!(
        meta.mode() & 0o7777 == 0o700 && meta.uid() == rustix::process::geteuid().as_raw(),
        "expected a private jobs TLS directory (0700)"
    );
    Ok(dir)
}

fn read(dir: &File, name: &str) -> Result<Vec<u8>> {
    let file = File::from(openat(
        dir,
        name,
        OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.mode() & 0o7777 == 0o600
            && meta.uid() == rustix::process::geteuid().as_raw(),
        "expected private jobs TLS files (0600)"
    );
    let mut bytes = Vec::new();
    file.take(16385).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 16384, "oversized jobs TLS file");
    Ok(bytes)
}

fn config(dir: &File) -> Result<(JobIdentity, String)> {
    let cert = read(dir, CERT)?;
    let pin = format!("{:x}", Sha256::digest(&cert));
    Ok((
        JobIdentity::new(cert, read(dir, KEY)?, dir.try_clone()?)?,
        pin,
    ))
}

/// Open and lock the same directory that rotation exchanges, before
/// releasing the parent lock. A listener never provisions its own key.
pub(super) fn load(root: &Path) -> Result<JobIdentity> {
    let parent = File::open(root)?;
    parent.lock_shared()?;
    let dir = directory(&parent, DIR)?;
    dir.lock_shared()?;
    config(&dir).map(|(identity, _)| identity)
}

fn generate(path: &Path) -> Result<()> {
    let now = time::OffsetDateTime::now_utc();
    let mut params = rcgen::CertificateParams::new(vec![JOBS_TLS_NAME.to_owned()])?;
    params.not_before = now - time::Duration::minutes(5);
    params.not_after = now + time::Duration::days(3650);
    params.distinguished_name = rcgen::DistinguishedName::new();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, JOBS_TLS_NAME);
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
    let cert = params.self_signed(&key)?;
    for (name, bytes) in [(KEY, key.serialized_der()), (CERT, cert.der().as_ref())] {
        let mut out = File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(path.join(name))?;
        out.set_permissions(fs::Permissions::from_mode(0o600))?;
        out.write_all(bytes)?;
        out.sync_all()?;
    }
    Ok(())
}

/// After a successful rename, let the caller record publication and sync
/// the parent before cleaning up the old pair.
pub(super) fn provision(
    parent: &File,
    root: &Path,
    rotate: bool,
    sync_published: impl FnOnce() -> Result<()>,
) -> Result<String> {
    let exists = match fs::symlink_metadata(root.join(DIR)) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    let _held = if exists {
        let old = directory(parent, DIR)?;
        if !rotate {
            return config(&old).map(|(_, pin)| pin).map_err(|_| {
                anyhow::anyhow!(
                    "invalid jobs TLS identity. Check permissions or replace with tracti jobs token --rotate-tls"
                )
            });
        }
        old.try_lock()
            .context("stop the jobs listener before replacing its TLS identity")?;
        Some(old)
    } else {
        None
    };
    let stage = format!(".tls-{}", super::submit::nonce()?);
    let path = root.join(&stage);
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    let result = (|| {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        generate(&path)?;
        let dir = directory(parent, &stage)?;
        let (_, pin) = config(&dir)?;
        dir.sync_all()?;
        let flags = if exists {
            RenameFlags::EXCHANGE
        } else {
            RenameFlags::NOREPLACE
        };
        renameat_with(parent, stage.as_str(), parent, DIR, flags)?;
        Ok(pin)
    })();
    if result.is_ok() {
        // If the exchange isn't durable yet, a crash could restore the
        // old directory under its original name. Keep both files intact.
        sync_published()?;
    }
    // After exchange the exact staging path holds our previous pair.
    // Do not traverse or remove unrelated files from an invalid identity.
    for name in [KEY, CERT] {
        let _ = fs::remove_file(path.join(name));
    }
    let _ = fs::remove_dir(path);
    result
}
