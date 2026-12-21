//! Where the app's answers come from: this machine's database (scanned
//! before refreshes, peers pulled and plan meters polled in the
//! background, as `tracti tui` does) or another machine's `tracti serve`.

use anyhow::{Context, Result};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use tracti_model::{TractiApi, UpdateEvent};
use tracti_sync::background::SyncNow;
use tracti_view::RefreshHook;

/// The command line (a subset of `tracti`'s global flags).
#[derive(Debug, Clone, Default)]
pub struct Args {
    /// Another machine's `tracti serve` (`box2`, `http://host:7878`).
    pub remote: Option<String>,
    pub db: Option<PathBuf>,
    pub config: Option<PathBuf>,
    pub no_scan: bool,
    pub no_pull: bool,
    pub no_poll: bool,
    /// The jobs orchestrator for this run (`--jobs URL`), over the
    /// Settings choice. `--remote` never selects it.
    pub jobs: Option<String>,
    /// A headless run (`--snap`, `--tree`, `--script`, …): no background
    /// threads; scenes load data synchronously.
    pub headless: bool,
}

impl Args {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Args {
        let mut a = Args::default();
        let mut it = args.into_iter().skip(1);
        while let Some(arg) = it.next() {
            let (flag, inline) = match arg.split_once('=') {
                Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
                _ => (arg.clone(), None),
            };
            let value = |it: &mut dyn Iterator<Item = String>| inline.clone().or_else(|| it.next());
            match flag.as_str() {
                "--remote" => a.remote = value(&mut it),
                "--db" => a.db = value(&mut it).map(PathBuf::from),
                "--config" => a.config = value(&mut it).map(PathBuf::from),
                "--jobs" => a.jobs = value(&mut it),
                "--no-scan" => a.no_scan = true,
                "--no-pull" => a.no_pull = true,
                "--no-poll" => a.no_poll = true,
                "--snap" | "--tree" | "--script" | "--strip" | "--video" | "--list-scenes"
                | "--playground" => a.headless = true,
                _ => {}
            }
        }
        a
    }
}

/// An open backend, handed to the app state at startup.
pub struct Backend {
    pub api: Arc<dyn TractiApi + Send + Sync>,
    /// Run on the worker before a refresh asks for it (local rescan).
    pub hook: Option<RefreshHook>,
    /// Peer pulls and meter polls (local), or the server's events (remote).
    pub events: Option<Receiver<UpdateEvent>>,
    /// Runs a peer pull and meter poll now (local, with peers or meters).
    pub sync: Option<SyncNow>,
    /// Where the data lives, for Settings: a database path or a server.
    pub source: String,
}

impl Backend {
    pub fn open(args: &Args) -> Result<Backend> {
        if let Some(url) = &args.remote {
            let client = tracti_client::HttpClient::new(url)
                .map_err(|e| anyhow::anyhow!(e.message))
                .with_context(|| format!("connecting to {url}"))?;
            let events = if args.headless {
                None
            } else {
                client.subscribe().ok()
            };
            return Ok(Backend {
                api: Arc::new(client),
                hook: None,
                events,
                sync: None,
                source: url.clone(),
            });
        }
        let opts = tracti_engine::EngineOptions {
            db: args.db.clone(),
            config: args.config.clone(),
            roots: None,
            machine: None,
        };
        let engine = tracti_engine::Engine::open(opts.clone())?;
        use tracti_sync::background::PeerSource;
        // The config file, read again each pass: peers added or removed in
        // Settings are pulled without a restart.
        let peers = match engine.config_path() {
            Some(p) => PeerSource::File(p.to_path_buf()),
            None => PeerSource::Fixed(engine.config().peers.clone()),
        };
        let background = tracti_sync::background::Background {
            peers,
            pull: !args.no_pull,
            poll: !args.no_poll,
            every: tracti_sync::background::PULL_EVERY,
            sample: true,
        };
        let source = engine.db_path().display().to_string();
        let shared = tracti_engine::SharedEngine::new(engine);
        let running = if args.headless || background.is_idle() {
            None
        } else {
            // A connection of its own, so a slow peer never holds the UI's.
            background.spawn(tracti_engine::Engine::open(opts)?)?
        };
        let (events, sync) = match running {
            Some(r) => (Some(r.events), Some(r.sync)),
            None => (None, None),
        };
        let hook: Option<RefreshHook> = if args.no_scan || args.headless {
            None
        } else {
            let scanner = shared.clone();
            Some(Box::new(move || {
                Ok(scanner.lock().scan(false)?.rows_stored())
            }))
        };
        Ok(Backend {
            api: Arc::new(shared),
            hook,
            events,
            sync,
            source,
        })
    }
}

/// `tracti-desktop jobs …` is never a jobs command (in particular never a
/// worker agent): `main` refuses it before anything else.
pub fn refuses(first: Option<&std::ffi::OsStr>) -> bool {
    first == Some(std::ffi::OsStr::new("jobs"))
}

/// Resolve the default only for interactive runs without an explicit URL.
/// Headless sample scenes and usage endpoints are independent of jobs.toml.
fn jobs_path() -> Result<PathBuf, tracti_view::jobs::Problem> {
    tracti_client::jobs_config::config_path().ok_or_else(|| {
        tracti_view::jobs::Problem::Failed("cannot determine the jobs settings directory".into())
    })
}

pub fn default_jobs_url() -> Result<Option<String>, tracti_view::jobs::Problem> {
    let settings = tracti_client::jobs_config::load(&jobs_path()?)
        .map_err(|e| tracti_view::jobs::Problem::failed(&e))?;
    Ok(settings.orchestrator.filter(|url| !url.trim().is_empty()))
}

/// How the Jobs view reaches its orchestrator: always over HTTP through
/// `tracti_client::JobsClient`, built on the jobs worker thread. The app
/// never opens the jobs database, runs a scheduler or starts an agent.
/// The credential is the one `tracti jobs remote add URL` saved; the app
/// never reads it except through the client. Whether one is saved is a
/// separate, offline check: opening the client can ask Tailscale or DNS
/// about the orchestrator.
pub fn jobs_access(url: Option<String>) -> tracti_view::jobs::Access {
    let url = url
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
        .ok_or(tracti_view::jobs::Problem::NotConfigured);
    let checked = url.clone();
    tracti_view::jobs::Access::new(
        move || open_jobs(url.as_deref().map_err(Clone::clone)?),
        move || credential_saved(checked.as_deref().map_err(Clone::clone)?),
    )
}

#[cfg(unix)]
fn open_jobs(
    url: &str,
) -> Result<Box<dyn tracti_model::jobs::JobsApi>, tracti_view::jobs::Problem> {
    open_jobs_at(url, &jobs_path()?)
}

#[cfg(unix)]
fn credential_saved(url: &str) -> Result<(), tracti_view::jobs::Problem> {
    credential_saved_at(url, &jobs_path()?)
}

/// Whether a usable credential for `url` is saved beside `config`, from
/// that file alone: no name lookup and no connection.
#[cfg(unix)]
pub(crate) fn credential_saved_at(
    url: &str,
    config: &std::path::Path,
) -> Result<(), tracti_view::jobs::Problem> {
    use tracti_view::jobs::{Problem, clean};
    match tracti_client::jobs_config::credential_saved(config, url) {
        Ok(true) => Ok(()),
        Ok(false) => Err(Problem::NoCredential { url: clean(url) }),
        Err(e) => Err(Problem::failed(&e)),
    }
}

/// The client for `url`, with credentials keyed beside `config`.
#[cfg(unix)]
pub(crate) fn open_jobs_at(
    url: &str,
    config: &std::path::Path,
) -> Result<Box<dyn tracti_model::jobs::JobsApi>, tracti_view::jobs::Problem> {
    use tracti_client::jobs_config;
    use tracti_view::jobs::{Problem, clean};
    let settings = jobs_config::load(config).map_err(|e| Problem::failed(&e))?;
    let client = jobs_config::open_remote(config, url, &settings).map_err(|e| {
        if e.kind == tracti_model::ApiErrorKind::NotFound {
            Problem::NoCredential { url: clean(url) }
        } else {
            Problem::failed(&e)
        }
    })?;
    Ok(Box::new(client))
}

#[cfg(not(unix))]
fn open_jobs(_: &str) -> Result<Box<dyn tracti_model::jobs::JobsApi>, tracti_view::jobs::Problem> {
    Err(tracti_view::jobs::Problem::Failed(
        "the jobs client needs macOS or Linux".into(),
    ))
}

#[cfg(not(unix))]
fn credential_saved(_: &str) -> Result<(), tracti_view::jobs::Problem> {
    Err(tracti_view::jobs::Problem::Failed(
        "the jobs client needs macOS or Linux".into(),
    ))
}

/// Settings › Jobs › Credential: store the registration `line` for the
/// orchestrator `url` with the shared library's save, and nothing else.
/// The app keeps no copy: the caller clears its field whatever happens.
/// Errors are the library's, escaped, and never contain the line.
pub fn save_credential(url: &str, line: &str) -> Result<(), tracti_view::jobs::Problem> {
    save_credential_at(&jobs_path()?, url, line)
}

#[cfg(unix)]
pub(crate) fn save_credential_at(
    config: &std::path::Path,
    url: &str,
    line: &str,
) -> Result<(), tracti_view::jobs::Problem> {
    tracti_client::jobs_config::save_remote(config, url, line.trim().as_bytes())
        .map_err(|e| tracti_view::jobs::Problem::failed(&e))
}

#[cfg(not(unix))]
pub(crate) fn save_credential_at(
    _: &std::path::Path,
    _: &str,
    _: &str,
) -> Result<(), tracti_view::jobs::Problem> {
    Err(tracti_view::jobs::Problem::Failed(
        "the jobs client needs macOS or Linux".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Args {
        Args::parse(
            std::iter::once("tracti-desktop".to_string())
                .chain(s.split_whitespace().map(String::from)),
        )
    }

    #[test]
    fn flags_parse_with_and_without_equals() {
        let a = parse("--remote box2 --db=/tmp/x.db --no-pull --snap out.png");
        assert_eq!(a.remote.as_deref(), Some("box2"));
        assert_eq!(a.db, Some(PathBuf::from("/tmp/x.db")));
        assert!(a.no_pull && a.headless && !a.no_poll);
        assert_eq!(a.jobs, None, "--remote never selects the orchestrator");
        let a = parse("--remote box2 --jobs=https://q:7879");
        assert_eq!(a.jobs.as_deref(), Some("https://q:7879"));
    }

    #[test]
    fn a_jobs_argument_is_refused_before_anything_else() {
        use std::ffi::OsStr;
        assert!(refuses(Some(OsStr::new("jobs"))));
        assert!(!refuses(Some(OsStr::new("--jobs"))));
        assert!(!refuses(None));
    }

    #[test]
    fn access_reports_no_orchestrator_and_a_missing_credential() {
        use tracti_view::jobs::{Link, Problem, Request};
        for url in [None, Some("  ".to_string())] {
            let mut link = Link::new(jobs_access(url));
            for request in [Request::Board, Request::Credential] {
                assert_eq!(link.run(&request), Err(Problem::NotConfigured));
            }
        }
        // No credential saved beside this config: the view shows the
        // command that saves one, for the URL as typed.
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("jobs.toml");
        match open_jobs_at("https://127.0.0.1:7879", &config) {
            Err(Problem::NoCredential { url }) => assert_eq!(url, "https://127.0.0.1:7879"),
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("opened without a credential"),
        }
        assert_eq!(
            credential_saved_at("https://127.0.0.1:7879", &config),
            Err(Problem::NoCredential {
                url: "https://127.0.0.1:7879".into()
            })
        );
        // An invalid address, or one from before TLS, is an error line, not
        // a missing credential.
        for url in ["https://q:7879/path", "http://q:7878"] {
            assert!(matches!(
                open_jobs_at(url, &config),
                Err(Problem::Failed(_))
            ));
            assert!(matches!(
                credential_saved_at(url, &config),
                Err(Problem::Failed(_))
            ));
        }
    }

    #[test]
    fn a_saved_credential_is_private_and_opens_the_client() {
        use std::os::unix::fs::PermissionsExt;
        use tracti_view::jobs::Problem;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("sub").join("jobs.toml");
        let url = "https://127.0.0.1:7879";
        let line = format!("tj1.{}.{}", "0123456789abcdef".repeat(4), "a".repeat(64));
        // Refused by the library's validation: nothing written, and the
        // error (escaped) does not repeat what was typed.
        for bad in ["short", "\u{202e}secret", &line.to_uppercase()] {
            match save_credential_at(&config, url, bad) {
                Err(Problem::Failed(m)) => {
                    assert!(!m.contains(bad) && !m.contains('\u{202e}'), "{m}")
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(!dir.path().join("sub").exists());
        match save_credential_at(&config, "https://q:7879/\u{1b}path", &line) {
            Err(Problem::Failed(m)) => assert!(!m.contains('\u{1b}'), "{m}"),
            other => panic!("{other:?}"),
        }
        // Pasted with surrounding blanks.
        save_credential_at(&config, url, &format!("  {line}\n")).unwrap();
        let path = tracti_client::JobsClient::token_path(url, &config).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700, "{dir_mode:o}");
        assert!(
            open_jobs_at(url, &config).is_ok(),
            "the client opens with it"
        );
        assert_eq!(credential_saved_at(url, &config), Ok(()));
        // Only the credential file was written beside the config.
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![path.file_name().unwrap().to_owned()]);
    }
}
