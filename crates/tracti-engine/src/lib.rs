//! `tracti-engine`: the local implementation of [`tracti_model::TractiApi`].
//!
//! [`Engine`] owns the store, the configuration and the price book. It
//! scans this machine's agent logs incrementally ([`Engine::scan`]),
//! attributes usage to accounts and projects, prices it, and answers API
//! queries. Usage pulled from other machines is stored and queried the same
//! way ([`Engine::ingest`]).

mod alloc;
pub mod config;
mod efficiency;
mod forecast;
pub mod meters;
mod misc;
pub mod peers;
pub mod pricing;
mod resets;
mod scan;
mod shared;
pub mod spool;
mod sync;
pub mod tailnet;
mod views;

pub use config::Config;
pub use meters::MeterPollReport;
pub use pricing::PriceBook;
pub use scan::ScanReport;
pub use shared::SharedEngine;
pub use sync::{DEFAULT_PAGE, VERSION};

use anyhow::{Context, Result};
use std::path::PathBuf;
use tracti_collect::Roots;
use tracti_collect::project::{Resolver, Rule};
use tracti_model::ResolveMethod;
use tracti_store::Store;

/// How to open an [`Engine`].
#[derive(Debug, Clone, Default)]
pub struct EngineOptions {
    /// Database path (default: [`config::default_db_path`]).
    pub db: Option<PathBuf>,
    /// Config path (default: [`config::default_config_path`]).
    pub config: Option<PathBuf>,
    /// Agent log roots (default: [`Roots::from_env`]).
    pub roots: Option<Roots>,
    /// Machine name (default: config, else the Tailscale name recorded in
    /// the database, else the current Tailscale name, else the hostname).
    pub machine: Option<String>,
}

pub struct Engine {
    store: Store,
    config: Config,
    pricing: PriceBook,
    roots: Roots,
    resolver: Resolver,
    machine: String,
    hostname: String,
    db_path: PathBuf,
    config_path: Option<PathBuf>,
    db_id: String,
    source: tracti_model::DataSource,
}

const PRICING_FP_KEY: &str = "pricing_fingerprint";
const RULES_FP_KEY: &str = "rules_fingerprint";
const MACHINE_KEY: &str = "machine_name";
/// Bump when project resolution logic changes, to re-resolve stored directories.
const RESOLVER_VERSION: u32 = 3;
/// Meta key prefix of the parser version a provider's cursors were made with.
const PARSER_VERSION_KEY: &str = "parser_version:";

/// What an engine is built from besides its store.
struct Parts {
    roots: Roots,
    config: Config,
    pricing: PriceBook,
    resolver: Resolver,
    hostname: String,
    db_path: PathBuf,
    config_path: Option<PathBuf>,
}

impl Parts {
    fn load(opts: &EngineOptions) -> Result<Parts> {
        let roots = match &opts.roots {
            Some(r) => r.clone(),
            None => Roots::from_env().context("cannot determine the home directory")?,
        };
        let config_path = opts.config.clone().or_else(config::default_config_path);
        let config = match &config_path {
            Some(p) => Config::load(p)?,
            None => Config::default(),
        };

        let mut pricing = PriceBook::builtin();
        if let Some(file) = &config.pricing.file {
            let path = config::expand_home(file, &roots.home);
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading pricing overrides {}", path.display()))?;
            pricing
                .add_toml(&text)
                .with_context(|| format!("in {}", path.display()))?;
        }

        let rules = config
            .rules
            .iter()
            .map(|r| {
                Rule::new(&r.path, &r.project, r.name.as_deref(), &roots.home)
                    .with_context(|| format!("invalid rule path `{}`", r.path))
            })
            .collect::<Result<Vec<_>>>()?;
        let resolver = Resolver::new(rules, Some(roots.home.clone()));

        let hostname = gethostname::gethostname().to_string_lossy().into_owned();

        let db_path = match &opts.db {
            Some(p) => p.clone(),
            None => {
                config::default_db_path().context("cannot determine a data directory; pass --db")?
            }
        };
        Ok(Parts {
            roots,
            config,
            pricing,
            resolver,
            hostname,
            db_path,
            config_path,
        })
    }

    fn into_engine(self, store: Store, machine: String, db_id: String) -> Engine {
        Engine {
            store,
            config: self.config,
            pricing: self.pricing,
            roots: self.roots,
            resolver: self.resolver.with_machine(&machine),
            machine,
            hostname: self.hostname,
            db_path: self.db_path,
            config_path: self.config_path,
            db_id,
            source: tracti_model::DataSource::Local,
        }
    }
}

impl Engine {
    pub fn open(opts: EngineOptions) -> Result<Engine> {
        let p = Parts::load(&opts)?;
        let mut store = Store::open(&p.db_path)?;
        let db_id = store.db_id()?;

        // The machine name is detected once and remembered, so usage keeps
        // its machine even if Tailscale is down later. A database from
        // before names were remembered keeps the name its rows already use.
        let machine = match opts.machine.or_else(|| p.config.machine.name.clone()) {
            Some(m) => m,
            None => match store.meta_get(MACHINE_KEY)? {
                Some(m) => m,
                None => {
                    let existing = store.machines()?;
                    let m = match existing.as_slice() {
                        [only] => only.name.clone(),
                        _ => tailnet::self_node()
                            .map(|n| n.name)
                            .unwrap_or_else(|| p.hostname.clone()),
                    };
                    store.meta_set(MACHINE_KEY, &m)?;
                    m
                }
            },
        };

        let mut engine = p.into_engine(store, machine, db_id);
        engine.refresh_derived()?;
        Ok(engine)
    }

    /// Open an existing database for reading only (e.g. from a hook that
    /// must not contend with a scan): nothing is migrated, repriced,
    /// re-resolved or remembered, and SQLite refuses writes, so API calls
    /// that write (`put_allocation`, `scan`, …) fail. Fails when the
    /// database is missing, locked for longer than `busy`, or of another
    /// schema version. Answers reflect the last scan.
    pub fn open_read_only(opts: EngineOptions, busy: std::time::Duration) -> Result<Engine> {
        let p = Parts::load(&opts)?;
        let store = Store::open_read_only(&p.db_path, busy)?;
        let db_id = store.meta_get("db_id")?.unwrap_or_default();
        let machine = match opts.machine.or_else(|| p.config.machine.name.clone()) {
            Some(m) => m,
            None => store
                .meta_get(MACHINE_KEY)?
                .unwrap_or_else(|| p.hostname.clone()),
        };
        Ok(p.into_engine(store, machine, db_id))
    }

    /// The project a working directory on this machine resolves to now
    /// (config rules, then git on disk, …), as a scan would map it.
    pub fn resolve_dir(&self, cwd: &str) -> Option<tracti_model::Project> {
        self.resolver.resolve(cwd, None).project
    }

    /// The project a working directory on this machine belongs to: its
    /// stored mapping (as usage is attributed), else resolved now (rules,
    /// git on disk) without storing anything.
    pub fn project_for_dir(&self, cwd: &str) -> Result<Option<tracti_model::Project>> {
        let stored = self.store.project_mappings(&self.machine)?;
        if let Some((Some(id), _)) = stored.get(cwd) {
            return self.store.project(id);
        }
        Ok(self.resolve_dir(cwd))
    }

    pub fn machine(&self) -> &str {
        &self.machine
    }

    pub fn db_path(&self) -> &std::path::Path {
        &self.db_path
    }

    pub fn pricing(&self) -> &PriceBook {
        &self.pricing
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Random, stable id of this engine's database.
    pub fn db_id(&self) -> &str {
        &self.db_id
    }

    /// Mark this engine as serving `tracti serve` (reported by `status`).
    pub fn set_source(&mut self, source: tracti_model::DataSource) {
        self.source = source;
    }

    pub fn store_mut(&mut self) -> &mut Store {
        &mut self.store
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The config file this engine was opened with (it may not exist).
    pub fn config_path(&self) -> Option<&std::path::Path> {
        self.config_path.as_deref()
    }

    pub fn hostname(&self) -> &str {
        &self.hostname
    }

    pub fn roots(&self) -> &Roots {
        &self.roots
    }

    /// Reprice or re-resolve stored data when price tables or rules changed.
    fn refresh_derived(&mut self) -> Result<()> {
        self.store.tx(|tx| tx.update_session_roots())?;
        // A parser fix re-reads that provider's files on the next scan.
        for p in tracti_model::Provider::ALL {
            let key = format!("{PARSER_VERSION_KEY}{p}");
            let want = tracti_collect::parser_version(p);
            let have: u32 = self
                .store
                .meta_get(&key)?
                .and_then(|v| v.parse().ok())
                .unwrap_or(1);
            if have != want {
                self.store.tx(|tx| {
                    tx.clear_provider_cursors(p)?;
                    tx.meta_set(&key, &want.to_string())
                })?;
            }
        }
        let fp = self.pricing.fingerprint();
        if self.store.meta_get(PRICING_FP_KEY)?.as_deref() != Some(fp.as_str()) {
            self.reprice()?;
            self.store.meta_set(PRICING_FP_KEY, &fp)?;
        }
        let rules_fp = format!(
            "v{RESOLVER_VERSION}:{:?}",
            self.config
                .rules
                .iter()
                .map(|r| (&r.path, &r.project, &r.name))
                .collect::<Vec<_>>()
        );
        if self.store.meta_get(RULES_FP_KEY)?.as_deref() != Some(rules_fp.as_str()) {
            self.reresolve()?;
            self.store.meta_set(RULES_FP_KEY, &rules_fp)?;
        }
        Ok(())
    }

    /// Recompute every stored event's cost from the current price book.
    pub fn reprice(&mut self) -> Result<usize> {
        let mut updates = Vec::new();
        self.store.for_each_event(|key, model, tokens| {
            let provider = key
                .split(':')
                .next()
                .and_then(|p| p.parse().ok())
                .unwrap_or(tracti_model::Provider::Claude);
            updates.push((key.to_string(), self.pricing.cost(provider, model, &tokens)));
        })?;
        let n = updates.len();
        self.store.tx(|tx| {
            for (key, cost) in &updates {
                tx.set_event_cost(key, *cost)?;
            }
            Ok(())
        })?;
        Ok(n)
    }

    /// Re-run project resolution for every known working directory.
    ///
    /// This machine's directories are resolved on disk. A mapping backed by
    /// git evidence survives its directory: when a worktree is deleted, the
    /// earlier `git` (or tool-metadata, heuristic) resolution is kept rather
    /// than downgraded. Rules always apply, and a mapping that came from a
    /// rule is recomputed when rules change.
    ///
    /// Other machines' directories (pulled from them) cannot be
    /// inspected here: they keep what their machine reported, unless one of
    /// this machine's rules matches.
    pub fn reresolve(&mut self) -> Result<usize> {
        let machine = self.machine.clone();
        let dirs = self.store.session_dirs(&machine)?;
        let previous = self.store.project_mappings(&machine)?;
        let remote = self.store.reported_mappings(&machine)?;
        let resolver = &self.resolver;
        // Evidence the disk now contradicts: a repository without a remote
        // (`local:[<machine>:]<root>`, this machine's) whose root still
        // exists but is in no repository (an empty `.git` once taken for one).
        let refuted = |id: &str| {
            let Some(rest) = id.strip_prefix("local:") else {
                return false;
            };
            let root = match tracti_model::project_machine(id) {
                Some(m) if m == machine => &rest[m.len() + 1..],
                Some(_) => return false,
                None => rest,
            };
            let root = std::path::Path::new(root);
            root.is_absolute()
                && root.exists()
                && tracti_collect::project::repo_root(root).is_none()
        };
        // Resolve first, outside the write transaction: resolving reads git
        // configs, and a file open can block (a network mount, or a macOS
        // privacy prompt for a folder), which must not hold the database
        // lock that other processes and peers' exports wait on.
        let local: Vec<_> = dirs
            .iter()
            .filter_map(|(cwd, hint)| {
                let r = resolver.resolve(cwd, hint.as_deref());
                let keep_previous = r.method != ResolveMethod::Rule
                    && !std::path::Path::new(cwd).exists()
                    && matches!(
                        previous.get(cwd),
                        Some((Some(id), m)) if *m != ResolveMethod::Rule
                            && rank(*m) > rank(r.method)
                            && !refuted(id)
                    );
                (!keep_previous).then_some((cwd, r))
            })
            .collect();
        self.store.tx(|tx| {
            for (cwd, r) in &local {
                // A directory project is derived, not evidence: it is
                // reported (exported) as unresolved, and each store derives
                // it again.
                let reported = if r.method == ResolveMethod::Directory {
                    (None, ResolveMethod::Unresolved)
                } else {
                    (r.project.as_ref(), r.method)
                };
                tx.set_mapping(&machine, cwd, reported, (r.project.as_ref(), r.method))?;
            }
            for m in &remote {
                let effective =
                    effective_mapping(resolver, &m.machine, &m.cwd, m.project.as_ref(), m.method);
                tx.set_mapping(
                    &m.machine,
                    &m.cwd,
                    (m.project.as_ref(), m.method),
                    (effective.0.as_ref(), effective.1),
                )?;
            }
            tx.prune_projects()?;
            Ok(())
        })?;
        Ok(dirs.len() + remote.len())
    }

    fn account_label(&self, provider: tracti_model::Provider, account_id: &str) -> Option<String> {
        self.config
            .accounts
            .get(&format!("{provider}:{account_id}"))
            .and_then(|a| a.label.clone())
    }
}

/// How much evidence a resolution method carries (higher is stronger).
pub(crate) fn rank(m: ResolveMethod) -> u8 {
    match m {
        ResolveMethod::Rule => 5,
        ResolveMethod::Git => 4,
        ResolveMethod::ToolMetadata => 3,
        ResolveMethod::Heuristic => 2,
        ResolveMethod::Directory => 1,
        ResolveMethod::Unresolved => 0,
    }
}

/// The mapping this store uses for another machine's directory: a rule of
/// this store's if one matches, else what that machine reported, else (in
/// no repository there) the directory itself.
pub(crate) fn effective_mapping(
    resolver: &Resolver,
    machine: &str,
    cwd: &str,
    reported: Option<&tracti_model::Project>,
    method: ResolveMethod,
) -> (Option<tracti_model::Project>, ResolveMethod) {
    if let Some(r) = resolver.resolve_rule(cwd) {
        return (r.project, r.method);
    }
    if let Some(p) = reported {
        return (Some(p.clone()), method);
    }
    match tracti_collect::project::directory_project(machine, cwd, None) {
        Some(p) => (Some(p), ResolveMethod::Directory),
        None => (None, ResolveMethod::Unresolved),
    }
}

#[cfg(test)]
mod launch_tests;
#[cfg(test)]
mod misc_tree_tests;
#[cfg(test)]
mod tests;
