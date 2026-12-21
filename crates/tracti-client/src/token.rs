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
        let denied =
            || ApiError::forbidden("expected a private jobs token file (owned by you, mode 0600)");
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
        let m = file.metadata().map_err(|_| denied())?;
        if !m.is_file()
            || m.uid() != rustix::process::geteuid().as_raw()
            || m.mode() & 0o7777 != 0o600
            || m.nlink() != 1
        {
            return Err(denied());
        }
        Self::from_reader(file)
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
