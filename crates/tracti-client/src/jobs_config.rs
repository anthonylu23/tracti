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

/// Check the local credential for this endpoint without resolving a host,
/// contacting Tailscale or opening a network connection. A missing file
/// returns false. An unsafe or malformed file returns an error.
#[cfg(unix)]
pub fn credential_saved(config: &Path, url: &str) -> ApiResult<bool> {
    let path = crate::JobsClient::token_path(url, config)?;
    match crate::jobs::registration(url, &path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind == tracti_model::ApiErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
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

#[cfg(unix)]
// Correct a restrictive umask on each new component before descending.
// Never change permissions on an existing directory, including a race.
fn create_private_dirs(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let missing: Vec<_> = path
        .ancestors()
        .take_while(|p| !p.as_os_str().is_empty() && !p.is_dir())
        .collect();
    for dir in missing.into_iter().rev() {
        match fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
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
    sync: impl Fn(&fs::File) -> std::io::Result<()>,
) -> ApiResult<()> {
    use std::{io::Write, os::unix::fs::PermissionsExt};
    let dest = crate::JobsClient::token_path(url, config)?;
    let line = crate::token::Registration::parse(input)
        .map_err(|e| crate::jobs::registration_error(url, e))?;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let save = || -> std::io::Result<fs::File> {
        create_private_dirs(parent)?;
        let directory = fs::File::open(parent)?;
        directory.lock()?;
        // NamedTempFile owns just this staging file, including on a
        // failed persist. Never infer ownership from directory entries.
        let mut file = tempfile::Builder::new()
            .prefix(".tracti-jobs-credential-")
            .suffix(".tmp")
            .rand_bytes(16)
            .tempfile_in(parent)?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        writeln!(file, "tj1.{}.{}", line.token.expose(), line.pin_hex())?;
        sync(file.as_file())?;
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
    use crate::token::{Registration, synthetic};
    const URL: &str = "https://127.0.0.1:1234";

    #[test]
    fn unrelated_private_config_matching_old_temp_pattern_survives() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("jobs.toml");
        let other = dir.path().join(".jobs-token-aB12cD");
        fs::write(&other, b"[client]\n").unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o600)).unwrap();
        save_remote(&config, URL, synthetic("b").as_bytes()).unwrap();
        assert_eq!(fs::read(other).unwrap(), b"[client]\n");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn overlapping_saves_publish_whole_credentials_and_leave_no_temps() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("jobs.toml");
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for ch in ["a", "b", "c", "d"] {
                let (start, config) = (&start, &config);
                scope.spawn(move || {
                    start.wait();
                    save_remote(config, URL, synthetic(ch).as_bytes()).unwrap();
                    let path = crate::JobsClient::token_path(URL, config).unwrap();
                    let bytes = fs::read(path).unwrap();
                    assert_eq!(bytes.len(), 134);
                    assert_eq!(bytes[133], b'\n');
                    assert!(
                        bytes[4..68].iter().all(|b| *b == bytes[4])
                            && Registration::parse(bytes.as_slice()).is_ok()
                    );
                });
            }
        });
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn file_sync_failure_keeps_old_credential_and_removes_temp() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("jobs.toml");
        save_remote(&config, URL, synthetic("a").as_bytes()).unwrap();
        let err = save_with_sync(&config, URL, synthetic("b").as_bytes(), |file| {
            if file.metadata()?.is_file() {
                return Err(std::io::Error::other("injected"));
            }
            file.sync_all()
        })
        .unwrap_err();
        assert_eq!(err.kind, tracti_model::ApiErrorKind::Unavailable);
        let path = crate::JobsClient::token_path(URL, &config).unwrap();
        assert!(Registration::read(&path).unwrap().token.expose() == "a".repeat(64));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn directory_sync_failure_reports_published_credential() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("jobs.toml");
        save_remote(&config, URL, synthetic("a").as_bytes()).unwrap();
        let token = "b".repeat(64);
        let err = save_with_sync(&config, URL, synthetic("b").as_bytes(), |file| {
            if file.metadata()?.is_dir() {
                return Err(std::io::Error::other("injected"));
            }
            file.sync_all()
        })
        .unwrap_err();
        let path = crate::JobsClient::token_path(URL, &config).unwrap();
        assert!(Registration::read(&path).unwrap().token.expose() == token);
        assert_eq!(err.kind, tracti_model::ApiErrorKind::Internal);
        assert!(err.message.contains("in place"));
    }

    #[test]
    fn saved_status_needs_no_endpoint_lookup_and_rejects_invalid_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("jobs.toml");
        let url = "https://unresolvable.invalid:443";
        assert!(!credential_saved(&config, url).unwrap());
        assert!(credential_saved(&config, "not a URL").is_err());
        let invalid = crate::JobToken::from_reader(b"bad".as_slice())
            .err()
            .unwrap();
        assert!(!invalid.message.contains("stdin"));
        save_remote(&config, url, synthetic("a").as_bytes()).unwrap();
        assert!(credential_saved(&config, "https://unresolvable.invalid").unwrap());
        assert!(!credential_saved(&config, "https://unresolvable.invalid:444").unwrap());
        let path = crate::JobsClient::token_path(url, &config).unwrap();
        fs::write(&path, b"bad").unwrap();
        assert_eq!(
            credential_saved(&config, url).unwrap_err().kind,
            tracti_model::ApiErrorKind::InvalidArgument
        );
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            credential_saved(&config, url).unwrap_err().kind,
            tracti_model::ApiErrorKind::Forbidden
        );
    }
}
