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

pub(super) fn token(
    dir: &Path,
    rotate: bool,
    rotate_tls: bool,
    emit: impl FnOnce(&str) -> Result<()>,
) -> Result<()> {
    let lock = File::open(dir)?;
    lock.lock()?;
    let path = dir.join(TOKEN);
    if rotate_tls {
        JobToken::read(&path).context("check the existing jobs bearer before rotating TLS")?;
    }
    let existing = path.try_exists()?;
    let mut staged = None;
    let mut tls_changed = false;
    let mut bearer_published = false;
    let result = (|| -> Result<()> {
        if rotate || !existing {
            let tmp = dir.join(format!(".token-{}", super::submit::nonce()?));
            #[cfg(test)]
            tests::inject("create")?;
            let mut file = File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            staged = Some(tmp);
            #[cfg(test)]
            tests::inject("restrict")?;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            #[cfg(test)]
            tests::inject("write")?;
            writeln!(
                file,
                "{}{}",
                super::submit::nonce()?,
                super::submit::nonce()?
            )?;
            #[cfg(test)]
            tests::inject("file_sync")?;
            file.sync_all()?;
        }

        #[cfg(test)]
        tests::inject("tls")?;
        let pin = super::tls::provision(&lock, dir, rotate_tls, || {
            tls_changed = true;
            #[cfg(test)]
            tests::before_tls_sync(dir, rotate_tls).context(SYNC_ERROR)?;
            lock.sync_all().context(SYNC_ERROR)
        })?;
        if let Some(tmp) = &staged {
            #[cfg(test)]
            tests::inject("rename")?;
            fs::rename(tmp, &path)?;
            bearer_published = true;
        }
        // A plain retry must also confirm durability after a previous
        // directory sync failure, even if both files are already present.
        if bearer_published || !tls_changed {
            #[cfg(test)]
            tests::inject("parent_sync").context(SYNC_ERROR)?;
            lock.sync_all().context(SYNC_ERROR)?;
        }
        #[cfg(test)]
        tests::inject("read")?;
        let bearer = JobToken::read(&path)?;
        drop(lock);
        emit(&format!("tj1.{}.{pin}", bearer.expose()))
    })();
    if let Some(tmp) = staged
        && !bearer_published
    {
        let _ = fs::remove_file(tmp);
    }
    if tls_changed || bearer_published {
        return result.with_context(|| {
            let identity = if tls_changed && !existing {
                "The TLS identity has been created. "
            } else if tls_changed {
                "The TLS identity has already changed. "
            } else {
                ""
            };
            let (state, retry) = if bearer_published {
                ("The new bearer is in place", "tracti jobs token")
            } else if !existing {
                ("There is no bearer", "tracti jobs token")
            } else if rotate {
                (
                    "The old bearer is still in place",
                    "tracti jobs token --rotate",
                )
            } else {
                ("The existing bearer is unchanged", "tracti jobs token")
            };
            format!("{identity}{state}. Fix the error and run `{retry}` before registering clients")
        });
    }
    result
}

const SYNC_ERROR: &str = "directory sync failed and durability is uncertain";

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

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        static FAILURE: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") };
    }

    pub(super) fn inject(step: &str) -> Result<()> {
        ensure!(FAILURE.get() != step, "injected {step} failure");
        Ok(())
    }

    pub(super) fn before_tls_sync(dir: &Path, rotate: bool) -> Result<()> {
        if rotate && FAILURE.get() == "tls_sync" {
            assert!(
                dir.read_dir()?.any(|e| {
                    let path = e.unwrap().path();
                    path.file_name()
                        .unwrap()
                        .as_encoded_bytes()
                        .starts_with(b".tls-")
                        && path.join("key.der").exists()
                        && path.join("cert.der").exists()
                }),
                "old pair removed before the TLS directory sync"
            );
        }
        inject("tls_sync")
    }

    fn publication_failure(step: &'static str, first: bool) {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        if !first {
            token(dir, false, false, |_| Ok(())).unwrap();
        }
        let read = |name: &str| fs::read(dir.join(name)).ok();
        let (key, cert, bearer) = (read("tls/key.der"), read("tls/cert.der"), read(TOKEN));
        FAILURE.set(step);
        let error = token(dir, !first, !first, |_| inject("output")).unwrap_err();
        FAILURE.set("");
        let message = format!("{error:#}");
        assert!(
            message.contains(&format!("injected {step} failure")),
            "{message}"
        );
        let mut staged = dir
            .read_dir()
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap().as_encoded_bytes().starts_with(b"."));
        if step == "tls_sync" && !first {
            let old = staged
                .next()
                .expect("keep the old TLS pair until parent sync succeeds");
            assert!(fs::read(old.join("key.der")).ok() == key);
            assert!(fs::read(old.join("cert.der")).ok() == cert);
            super::super::tls::load(dir).unwrap();
        }
        assert!(staged.next().is_none());
        let changed = matches!(
            step,
            "tls_sync" | "rename" | "parent_sync" | "read" | "output"
        );
        let published = matches!(step, "parent_sync" | "read" | "output");
        assert_eq!(read("tls/key.der") != key, changed, "{step}");
        assert_eq!(read("tls/cert.der") != cert, changed, "{step}");
        assert_eq!(read(TOKEN) != bearer, published, "{step}");
        if !changed {
            return;
        }
        assert!(
            message.contains(if first {
                "TLS identity has been created"
            } else {
                "TLS identity has already changed"
            }),
            "{message}"
        );
        let state = if published {
            "new bearer is in place"
        } else if first {
            "no bearer"
        } else {
            "old bearer"
        };
        assert!(message.contains(state), "{message}");
        if step.ends_with("_sync") {
            assert!(message.contains("durability is uncertain"), "{message}");
        }
        let retry = !published && !first;
        assert!(
            message.contains(if retry {
                "`tracti jobs token --rotate`"
            } else {
                "`tracti jobs token`"
            }),
            "{message}"
        );
        let pair = read("tls/cert.der");
        token(dir, retry, false, |_| Ok(())).unwrap();
        assert!(read("tls/cert.der") == pair);
        assert!(read(TOKEN).is_some() && read(TOKEN) != bearer);
    }

    macro_rules! failures {
        ($($step:ident),*) => {$(
            #[test]
            fn $step() {
                for first in [false, true] {
                    publication_failure(stringify!($step), first);
                }
            }
        )*};
    }
    failures!(
        create,
        restrict,
        write,
        file_sync,
        tls,
        rename,
        parent_sync,
        read,
        output
    );

    #[test]
    fn failed_tls_sync_preserves_the_previous_pair_and_allows_recovery() {
        for first in [false, true] {
            publication_failure("tls_sync", first);
        }
    }
}
