//! Bearer credentials are deliberately neither Debug nor serializable.
use std::{
    fs::File,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
use tracti_model::{ApiError, api::ApiResult};

pub struct JobToken([u8; 64]);

impl JobToken {
    /// Pin the inode before checking permissions. Never follow a link or
    /// block opening a pipe. Accept one trailing newline from shell setup.
    pub fn read(path: &Path) -> ApiResult<Self> {
        Self::from_reader(private_file(path, || {})?)
    }

    pub fn from_reader(input: impl Read) -> ApiResult<Self> {
        let denied = || {
            ApiError::invalid("expected one jobs credential (64 lowercase hexadecimal characters)")
        };
        let mut bytes = Vec::new();
        input
            .take(66)
            .read_to_end(&mut bytes)
            .map_err(|_| denied())?;
        if bytes.last() == Some(&b'\n') {
            bytes.pop();
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(denied());
        }
        Ok(Self(bytes.try_into().map_err(|_| denied())?))
    }

    pub fn as_bytes(&self) -> &[u8; 64] {
        &self.0
    }
    pub fn expose(&self) -> &str {
        std::str::from_utf8(&self.0).expect("validated hexadecimal")
    }
}

fn private_file(path: &Path, mut opened: impl FnMut()) -> ApiResult<File> {
    let denied =
        || ApiError::forbidden("expected a private jobs token file (owned by you, mode 0600)");
    // A concurrent atomic replacement can unlink our pinned inode
    // before fstat. Reopen the path, reapplying every check each time.
    for _ in 0..3 {
        let file = File::options()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            )
            .open(path)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    ApiError::not_found("no credential saved for this endpoint")
                } else {
                    denied()
                }
            })?;
        opened();
        let m = file.metadata().map_err(|_| denied())?;
        if !m.is_file()
            || m.uid() != rustix::process::geteuid().as_raw()
            || m.mode() & 0o7777 != 0o600
            || m.nlink() > 1
        {
            return Err(denied());
        }
        if m.nlink() == 1 {
            return Ok(file);
        }
    }
    Err(denied())
}

/// Exactly one bounded ASCII line. Keep the pin out of Debug along with the bearer.
pub(crate) struct Registration {
    pub token: JobToken,
    pub pin: [u8; 32],
}
impl Registration {
    pub fn read(path: &Path) -> ApiResult<Self> {
        Self::parse(private_file(path, || {})?)
    }
    pub fn parse(input: impl Read) -> ApiResult<Self> {
        let bad = || ApiError::invalid("expected the registration line from tracti jobs token");
        let mut buf = Vec::with_capacity(135);
        input.take(135).read_to_end(&mut buf).map_err(|_| bad())?;
        let text = std::str::from_utf8(&buf).map_err(|_| bad())?;
        let text = text.strip_suffix('\n').unwrap_or(text);
        let (token, pin) = text
            .strip_prefix("tj1.")
            .and_then(|s| s.split_once('.'))
            .ok_or_else(bad)?;
        if token.len() != 64
            || pin.len() != 64
            || !pin
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(bad());
        }
        let mut digest = [0; 32];
        for (i, b) in digest.iter_mut().enumerate() {
            *b = u8::from_str_radix(&pin[i * 2..i * 2 + 2], 16).map_err(|_| bad())?;
        }
        Ok(Self {
            token: JobToken::from_reader(token.as_bytes()).map_err(|_| bad())?,
            pin: digest,
        })
    }
    pub fn pin_hex(&self) -> String {
        self.pin.iter().map(|b| format!("{b:02x}")).collect()
    }
}

#[cfg(test)]
pub(crate) fn synthetic(ch: &str) -> String {
    format!("tj1.{}.{}", ch.repeat(64), "f".repeat(64))
}

#[test]
fn read_across_atomic_replacement_reopens_the_unlinked_inode() {
    use crate::{
        JobsClient,
        jobs_config::{credential_saved, save_remote},
    };
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("jobs.toml");
    let url = "https://127.0.0.1:1234";
    let path = JobsClient::token_path(url, &config).unwrap();
    save_remote(&config, url, synthetic("a").as_bytes()).unwrap();
    let mut opens = 0;
    let token = private_file(&path, || {
        opens += 1;
        if opens == 1 {
            std::thread::scope(|s| {
                s.spawn(|| save_remote(&config, url, synthetic("b").as_bytes()).unwrap());
            });
        }
    })
    .unwrap();
    assert_eq!(opens, 2);
    assert!(Registration::parse(token).unwrap().token.as_bytes() == &[b'b'; 64]);
    assert!(credential_saved(&config, url).unwrap());
    let mut retries = 0;
    let error = private_file(&path, || {
        retries += 1;
        assert!(retries <= 3);
        save_remote(&config, url, synthetic("c").as_bytes()).unwrap();
    })
    .err()
    .unwrap();
    assert_eq!(error.kind, tracti_model::ApiErrorKind::Forbidden);
    assert_eq!(retries, 3);
}

#[test]
fn registration_consumes_one_exact_line() {
    let valid = synthetic("a");
    for line in [&valid, &format!("{valid}\n")] {
        assert!(Registration::parse(line.as_bytes()).is_ok());
    }
    for bad in [
        format!("{valid}x"),
        format!("{valid}\n{valid}"),
        format!("{valid}\r\n"),
        valid.replace(".f", "..f"),
        valid.replacen('a', "", 1),
        synthetic("A"),
        valid.replace('f', "F"),
        valid.replacen("aa", "é", 1),
        valid.replacen('f', "\0", 1),
    ] {
        assert!(Registration::parse(bad.as_bytes()).is_err());
    }
}
