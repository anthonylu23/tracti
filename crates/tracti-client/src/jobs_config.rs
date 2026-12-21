//! Jobs client configuration and endpoint credentials. Independent of the
//! usage engine, worker and jobs database, including on macOS.
use serde::Deserialize;
use std::{
    fs,
    path::{Path, PathBuf},
};
pub use tracti_model::jobs::{
    JobClientSettings,
    text::{clean, escape_into},
};
use tracti_model::{ApiError, api::ApiResult};

fn path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(Into::into)
}

pub fn config_path() -> Option<PathBuf> {
    path("TRACTI_JOBS_CONFIG")
        .or_else(|| path("TRACTI_CONFIG").map(|p| p.with_file_name("jobs.toml")))
        .or_else(|| {
            let dir =
                path("XDG_CONFIG_HOME").or_else(|| dirs::home_dir().map(|h| h.join(".config")))?;
            Some(dir.join("tracti/jobs.toml"))
        })
}

pub fn state_path() -> Option<PathBuf> {
    path("TRACTI_JOBS_STATE")
        .or_else(|| path("TRACTI_DB").map(|p| p.with_file_name("worker")))
        .or_else(|| {
            let dir = path("XDG_DATA_HOME")
                .or_else(|| dirs::home_dir().map(|h| h.join(".local/share")))?;
            Some(dir.join("tracti/worker"))
        })
}

/// Read only the client table. The host additionally validates its own
/// worker and scheduler sections using this same client type.
pub fn load(config: &Path) -> ApiResult<JobClientSettings> {
    #[derive(Deserialize)]
    struct File {
        #[serde(default)]
        client: JobClientSettings,
    }
    match fs::read_to_string(config) {
        Ok(text) => toml::from_str::<File>(&text)
            .map(|mut f| {
                f.client.orchestrator = f.client.endpoint(None).map(str::to_owned);
                f.client
            })
            .map_err(|_| ApiError::invalid("invalid jobs.toml")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(JobClientSettings::default()),
        Err(_) => Err(ApiError::unavailable("cannot read jobs.toml")),
    }
}

/// An absent credential returns NotFound. Invalid or unsafe credentials
/// fail separately. Endpoint verification happens before a connection.
#[cfg(unix)]
pub fn open_remote(
    config: &Path,
    url: &str,
    client: &JobClientSettings,
) -> ApiResult<crate::JobsClient> {
    crate::JobsClient::configured(
        url,
        config,
        &client.allow_unverified,
        tracti_tailnet::tailscale_bin().as_deref(),
    )
}

/// Validate one credential before touching the destination. Replacement
/// is an atomic rename within the same directory. An Internal error
/// means the new credential is visible but its durability is unknown.
#[cfg(unix)]
pub fn save_remote(config: &Path, url: &str, input: impl std::io::Read) -> ApiResult<()> {
    save_with_sync(config, url, input, fs::File::sync_all)
}

#[cfg(unix)]
fn save_with_sync(
    config: &Path,
    url: &str,
    input: impl std::io::Read,
    sync: impl FnOnce(&fs::File) -> std::io::Result<()>,
) -> ApiResult<()> {
    use std::{
        io::Write,
        os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    };
    const PREFIX: &str = ".jobs-token-";
    const RANDOM: usize = 6;
    let dest = crate::JobsClient::token_path(url, config)?;
    let token = crate::JobToken::from_reader(input)?;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let save = || -> std::io::Result<fs::File> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        // Serialize cleanup and publication, including saves for other
        // endpoints sharing this private directory. A crash drops the lock.
        let directory = fs::File::open(parent)?;
        directory.lock()?;
        for entry in fs::read_dir(parent)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(suffix) = name.to_str().and_then(|n| n.strip_prefix(PREFIX)) else {
                continue;
            };
            if suffix.len() != RANDOM || !suffix.bytes().all(|b| b.is_ascii_alphanumeric()) {
                continue;
            }
            let m = entry.metadata()?;
            if m.is_file()
                && m.uid() == rustix::process::geteuid().as_raw()
                && m.nlink() == 1
                && m.mode() & 0o7177 == 0
                && m.len() <= 65
                && config.file_name() != Some(&name)
            {
                fs::remove_file(entry.path())?;
            }
        }
        let mut file = tempfile::Builder::new()
            .prefix(PREFIX)
            .rand_bytes(RANDOM)
            .tempfile_in(parent)?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        writeln!(file, "{}", token.expose())?;
        file.as_file().sync_all()?;
        file.persist(&dest)?;
        Ok(directory)
    };
    let dir =
        save().map_err(|_| ApiError::unavailable("could not save orchestrator credential"))?;
    sync(&dir).map_err(|_| ApiError::internal(
        "orchestrator credential is in place, but directory sync failed and durability is uncertain"
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    const URL: &str = "http://127.0.0.1:1234";

    #[test]
    fn stale_save_is_cleaned_without_removing_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("jobs.toml");
        let stale = tempfile::Builder::new()
            .prefix(".jobs-token-")
            .tempfile_in(dir.path())
            .unwrap()
            .into_temp_path()
            .keep()
            .unwrap();
        let other = dir.path().join(".jobs-token-not-a-temp-file");
        fs::write(&other, b"keep").unwrap();
        save_remote(&config, URL, "b".repeat(64).as_bytes()).unwrap();
        assert!(!stale.exists());
        assert!(other.exists());
    }

    #[test]
    fn directory_sync_failure_reports_published_credential() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("jobs.toml");
        save_remote(&config, URL, "a".repeat(64).as_bytes()).unwrap();
        let token = "b".repeat(64);
        let err = save_with_sync(&config, URL, token.as_bytes(), |_| {
            Err(std::io::Error::other("injected"))
        })
        .unwrap_err();
        let path = crate::JobsClient::token_path(URL, &config).unwrap();
        assert!(crate::JobToken::read(&path).unwrap().expose() == token);
        assert_eq!(err.kind, tracti_model::ApiErrorKind::Internal);
        assert!(err.message.contains("in place"));
    }
}
