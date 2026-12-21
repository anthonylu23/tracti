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
        Self::read_with(path, || {})
    }

    fn read_with(path: &Path, mut opened: impl FnMut()) -> ApiResult<Self> {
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
                return Self::from_reader(file);
            }
        }
        Err(denied())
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

#[test]
fn read_across_atomic_replacement_reopens_the_unlinked_inode() {
    use crate::{
        JobsClient,
        jobs_config::{credential_saved, save_remote},
    };
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("jobs.toml");
    let url = "http://127.0.0.1:1234";
    let path = JobsClient::token_path(url, &config).unwrap();
    save_remote(&config, url, &[b'a'; 64][..]).unwrap();
    let mut opens = 0;
    let token = JobToken::read_with(&path, || {
        opens += 1;
        if opens == 1 {
            std::thread::scope(|s| {
                s.spawn(|| save_remote(&config, url, &[b'b'; 64][..]).unwrap());
            });
        }
    })
    .unwrap();
    assert_eq!(opens, 2);
    assert!(token.as_bytes() == &[b'b'; 64]);
    assert!(credential_saved(&config, url).unwrap());
    let mut retries = 0;
    let error = JobToken::read_with(&path, || {
        retries += 1;
        assert!(retries <= 3);
        save_remote(&config, url, &[b'c'; 64][..]).unwrap();
    })
    .err()
    .unwrap();
    assert_eq!(error.kind, tracti_model::ApiErrorKind::Forbidden);
    assert_eq!(retries, 3);
}
