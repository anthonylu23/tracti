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
            .map(|f| f.client)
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
/// is an atomic rename within the same directory.
#[cfg(unix)]
pub fn save_remote(config: &Path, url: &str, input: impl std::io::Read) -> ApiResult<()> {
    use std::{io::Write, os::unix::fs::DirBuilderExt};
    let dest = crate::JobsClient::token_path(url, config)?;
    let token = crate::JobToken::from_reader(input)?;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let save = || -> std::io::Result<()> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        let mut file = tempfile::Builder::new()
            .prefix(".jobs-token-")
            .tempfile_in(parent)?;
        writeln!(file, "{}", token.expose())?;
        file.as_file().sync_all()?;
        file.persist(&dest)?;
        fs::File::open(parent)?.sync_all()
    };
    save().map_err(|_| ApiError::unavailable("could not save orchestrator credential"))
}
