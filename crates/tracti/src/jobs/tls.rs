//! Only the local token command can create or replace an identity.
//! The caller holds the orchestrator directory lock through publication.
use anyhow::{Context, Result, ensure};
use rustix::fs::{Mode, OFlags, RenameFlags, openat, renameat_with};
use rustls::{
    RootCertStore, ServerConfig,
    client::{WebPkiServerVerifier, danger::ServerCertVerifier},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, UnixTime},
};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};
use tracti_model::jobs::JOBS_TLS_NAME;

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

fn config(dir: &File) -> Result<(ServerConfig, String)> {
    let cert = CertificateDer::from(read(dir, CERT)?);
    let key = PrivatePkcs8KeyDer::from(read(dir, KEY)?);
    let pin = format!("{:x}", Sha256::digest(&cert));
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut roots = RootCertStore::empty();
    roots.add(cert.clone())?;
    WebPkiServerVerifier::builder_with_provider(roots.into(), provider.clone())
        .build()?
        .verify_server_cert(&cert, &[], &JOBS_TLS_NAME.try_into()?, &[], UnixTime::now())?;
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key.into())?;
    config.send_tls13_tickets = 0;
    config.session_storage = std::sync::Arc::new(rustls::server::NoServerSessionStorage {});
    config.max_early_data_size = 0;
    Ok((config, pin))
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

pub(super) fn provision(parent: &File, root: &Path, rotate: bool) -> Result<String> {
    let exists = match fs::symlink_metadata(root.join(DIR)) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    let _held = if exists {
        let old = directory(parent, DIR)?;
        if !rotate {
            return config(&old).map(|(_,pin)|pin).map_err(|_|anyhow::anyhow!(
                "invalid jobs TLS identity. Check permissions or replace with tracti jobs token --rotate-tls"));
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
        parent
            .sync_all()
            .context("jobs TLS identity published but directory sync failed")?;
        Ok(pin)
    })();
    // After exchange the exact staging path holds our previous pair.
    // Do not traverse or remove unrelated files from an invalid identity.
    for name in [KEY, CERT] {
        let _ = fs::remove_file(path.join(name));
    }
    let _ = fs::remove_dir(path);
    result
}
