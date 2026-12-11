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
    }
}
