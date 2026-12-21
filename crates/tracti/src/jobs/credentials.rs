//! Local setup commands. No private material crosses the worker protocol.
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::{
    fs::{self, File},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    process::{Command, Stdio},
};
use tracti_client::JobToken;

pub(super) const TOKEN: &str = "jobs.token";

pub(super) fn token(dir: &Path, rotate: bool, rotate_tls: bool) -> Result<String> {
    let lock = File::open(dir)?;
    lock.lock()?;
    let path = dir.join(TOKEN);
    if rotate_tls {
        JobToken::read(&path).context("check the existing jobs bearer before rotating TLS")?;
    }
    let pin = super::tls::provision(&lock, dir, rotate_tls)?;
    if rotate || !path.try_exists()? {
        let tmp = dir.join(format!(".token-{}", super::submit::nonce()?));
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        let publish = (|| -> Result<()> {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            writeln!(
                file,
                "{}{}",
                super::submit::nonce()?,
                super::submit::nonce()?
            )?;
            file.sync_all()?;
            fs::rename(&tmp, &path)?;
            Ok(())
        })();
        if let Err(error) = publish {
            let _ = fs::remove_file(&tmp);
            return Err(error);
        }
        lock.sync_all()?;
    }
    Ok(format!("tj1.{}.{pin}", JobToken::read(&path)?.expose()))
}

pub(super) fn key(dir: &Path) -> Result<String> {
    let lock = File::open(dir)?;
    lock.lock()?;
    let path = dir.join("jobs_ed25519");
    let public = dir.join("jobs_ed25519.pub");
    if !path.try_exists()? && !public.try_exists()? {
        let program = std::env::var_os("TRACTI_SSH_KEYGEN").unwrap_or_else(|| "ssh-keygen".into());
        let status = Command::new(program)
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "tracti-jobs", "-f"])
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        ensure!(status.success(), "jobs key generation failed");
        File::open(&path)?.sync_all()?;
        File::open(&public)?.sync_all()?;
        lock.sync_all()?;
    }
    ensure!(path.is_file(), "missing jobs private key");
    let text = fs::read_to_string(public)?;
    public_key(text.trim_end())
}

// Discard the comment. Never interpolate caller-supplied options or text
// into authorized_keys, even if a pasted key contains multiple lines.
fn public_key(text: &str) -> Result<String> {
    let invalid = || anyhow::anyhow!("expected one ssh-ed25519 public key");
    ensure!(!text.contains(char::is_control), "invalid public key");
    let mut parts = text.split_ascii_whitespace();
    let Some("ssh-ed25519") = parts.next() else {
        return Err(invalid());
    };
    let data = parts.next().ok_or_else(invalid)?;
    let blob = STANDARD.decode(data).map_err(|_| invalid())?;
    if blob.len() != 51 || !blob.starts_with(b"\0\0\0\x0bssh-ed25519\0\0\0\x20") {
        return Err(invalid());
    }
    Ok(format!("ssh-ed25519 {} tracti-jobs", STANDARD.encode(blob)))
}

fn literal(path: &Path) -> Result<String> {
    let p = path.to_str().context("expected UTF-8 path")?;
    ensure!(
        path.is_absolute() && !p.contains(char::is_control),
        "expected an absolute path without control characters"
    );
    Ok(format!("'{}'", p.replace('\'', "'\\''")))
}

pub(super) fn authorize(key: &str, config: Option<&Path>, state: Option<&Path>) -> Result<String> {
    let key = public_key(key)?;
    let mut command = format!(
        "{} jobs agent --forced",
        literal(&std::env::current_exe()?)?
    );
    for (arg, path) in [("--config", config), ("--state", state)] {
        if let Some(path) = path {
            command.push_str(&format!(" {arg} {}", literal(path)?));
        }
    }
    // The outer authorized_keys quoting is distinct from the login shell's.
    ensure!(
        !command.contains(['"', '\\']),
        "paths with double quotes, backslashes or apostrophes need a different install location"
    );
    Ok(format!("restrict,command=\"{command}\" {key}"))
}

pub(super) fn save_remote(url: &str, config: &Path) -> Result<()> {
    use std::io::IsTerminal;
    ensure!(
        !std::io::stdin().is_terminal(),
        "redirect the registration line into stdin from a private source"
    );
    Ok(tracti_client::jobs_config::save_remote(
        config,
        url,
        std::io::stdin().lock(),
    )?)
}
