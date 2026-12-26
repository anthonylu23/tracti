//! A single writer under lock. Replace the journal atomically and sync both
//! file and parent before returning a fence or handing a create to Docker.
use anyhow::{Result, ensure};
use rustix::process::geteuid;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{ErrorKind, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};
use tracti_model::jobs::*;

const FORMAT_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Journal {
    version: u32,
    pub worker_id: String,
    pub controller: Option<String>,
    pub attempts: BTreeMap<String, Record>,
    // Full IDs survive state changes through cleanup. A lost create
    // response can leave only the deterministic name to inspect.
    #[serde(default)]
    pub container_ids: BTreeMap<String, String>,
    // Accepted create with no known ID when fenced. Keep through collection.
    pub late_creates: BTreeSet<String>,
    // Independent of removal and collection. Insert Unknown with start intent.
    pub runs: BTreeMap<String, Run>,
    // Retire the container without erasing the protection of files it left behind.
    retired: BTreeMap<String, Protection>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Protection {
    pub secrets: Vec<SecretName>,
    pub store: Option<super::files::StoreVersion>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(super) enum Record {
    Fenced,
    Removed {
        digest: String,
    },
    Accepted {
        digest: String,
        reservation: Reservation,
        #[serde(flatten)]
        protection: Protection,
        // None is a legacy record with unknown mounts. Empty means image only.
        #[serde(default)]
        snapshot: Option<String>,
        stopping: bool,
    },
    Collecting {
        digest: String,
        reservation: Reservation,
    },
    CleanupFailed {
        digest: String,
        errno: Option<i32>,
    },
    Collected {
        digest: String,
    },
}

#[derive(Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Run {
    pub execution: Execution,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub exit: Option<ExitStatus>,
    // A dead or removing row can supply times without proving quiescence.
    // Keep the exact confirmed status separately for inventory replay.
    pub confirmed_exit: Option<(AttemptId, ExitStatus)>,
    pub oom_evidence: OomEvidence,
}

impl Run {
    // Never replace first endpoints with approximate event times. Positive
    // evidence always wins over a missing or expired event stream.
    pub fn merge(&mut self, other: Self) {
        self.started_at = self.started_at.or(other.started_at);
        self.exit = self.exit.take().or(other.exit);
        if self.oom_evidence == OomEvidence::Unknown {
            self.oom_evidence = other.oom_evidence;
        }
        if let Some(exit) = &mut self.exit
            && self.oom_evidence != OomEvidence::Unknown
        {
            exit.oom_evidence = self.oom_evidence;
            exit.oom = true;
        }
        if self.started_at.is_some()
            || self.exit.is_some()
            || self.oom_evidence != OomEvidence::Unknown
            || other.execution == Execution::Started
        {
            self.execution = Execution::Started;
        } else if self.execution == Execution::Unknown {
            self.execution = other.execution;
        }
    }
}

impl Record {
    pub fn digest(&self) -> Option<&str> {
        match self {
            Self::Fenced => None,
            Self::Removed { digest, .. }
            | Self::Accepted { digest, .. }
            | Self::Collecting { digest, .. }
            | Self::CleanupFailed { digest, .. }
            | Self::Collected { digest } => Some(digest),
        }
    }
}

impl Journal {
    fn prepare(root: &Path) -> Result<()> {
        crate::host::create_private_dirs(root)?;
        let meta = root.symlink_metadata()?;
        ensure!(
            meta.is_dir() && meta.uid() == geteuid().as_raw(),
            "invalid worker directory"
        );
        ensure!(
            meta.mode() & 0o7777 == 0o700,
            "worker directory must be private (0700)"
        );
        Ok(())
    }

    // A rename publishes one complete version. A reader never opens
    // journal.tmp or creates an identity without the writer lock.
    fn read(root: &Path) -> Result<Option<Self>> {
        let state: Self = match File::open(root.join("journal.json")) {
            Ok(file) => serde_json::from_reader(file)?,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        ensure!(
            state.version == FORMAT_VERSION,
            "unsupported worker journal format"
        );
        Ok(Some(state))
    }

    pub fn snapshot(root: &Path) -> Result<Self> {
        Self::prepare(root)?;
        match Self::read(root)? {
            Some(journal) => Ok(journal),
            None => Ok(Self::lock(root)?.1),
        }
    }

    pub fn lock(root: &Path) -> Result<(File, Self)> {
        Self::prepare(root)?;
        let path = root.join("launch.lock");
        let lock = match File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(lock) => {
                lock.set_permissions(fs::Permissions::from_mode(0o600))?;
                lock
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                File::options().read(true).write(true).open(path)?
            }
            Err(e) => return Err(e.into()),
        };
        lock.lock()?;
        let state = match Self::read(root)? {
            Some(journal) => journal,
            None => {
                let mut bytes = [0; 16];
                File::open("/dev/urandom")?.read_exact(&mut bytes)?;
                let state = Self {
                    version: FORMAT_VERSION,
                    worker_id: format!("{:032x}", u128::from_be_bytes(bytes)),
                    controller: None,
                    attempts: BTreeMap::new(),
                    container_ids: BTreeMap::new(),
                    late_creates: BTreeSet::new(),
                    runs: BTreeMap::new(),
                    retired: BTreeMap::new(),
                };
                state.save(root)?;
                state
            }
        };
        Ok((lock, state))
    }

    pub fn exited(&self, name: &str) -> bool {
        self.runs
            .get(name)
            .is_some_and(|r| r.confirmed_exit.is_some())
    }

    pub fn missing_exits(&self, listed: &super::Containers) -> impl Iterator<Item = Container> {
        self.attempts.iter().filter_map(|(name, record)| {
            let Record::Accepted {
                digest,
                reservation,
                ..
            } = record
            else {
                return None;
            };
            let run = self.runs.get(name)?;
            let (attempt, exit) = run.confirmed_exit.as_ref()?;
            if listed.contains_key(attempt) || attempt.container_name() != *name {
                return None;
            }
            Some(Container {
                attempt: *attempt,
                name: name.clone(),
                digest: digest.clone(),
                reservation: reservation.clone(),
                resident: None,
                unconfirmed_status: None,
                started_at: run.started_at,
                exit: Some(exit.clone()),
            })
        })
    }

    pub fn observe(&mut self, owned: &mut super::cli::Owned) -> bool {
        let c = &mut owned.container;
        if c.started_at.is_none() && c.exit.is_none() && !owned.oom_killed {
            return false;
        }
        let run = self.runs.entry(c.name.clone()).or_default();
        let before = run.clone();
        let same_exit = run
            .exit
            .as_ref()
            .zip(c.exit.as_ref())
            .is_none_or(|(a, b)| a.code == b.code && a.finished_at == b.finished_at);
        run.merge(Run {
            started_at: c.started_at,
            exit: c.exit.clone(),
            confirmed_exit: None,
            oom_evidence: if !same_exit {
                OomEvidence::Unknown
            } else if owned.oom_killed {
                OomEvidence::Inspect
            } else {
                c.exit.as_ref().map(|e| e.oom_evidence).unwrap_or_default()
            },
            execution: Execution::Started,
        });
        if let Some(exit) = &mut c.exit
            && same_exit
            && run.oom_evidence != OomEvidence::Unknown
        {
            exit.oom = true;
            exit.oom_evidence = run.oom_evidence;
        }
        if c.unconfirmed_status.is_none()
            && let Some(exit) = &c.exit
        {
            let (_, saved) = run
                .confirmed_exit
                .get_or_insert_with(|| (c.attempt, exit.clone()));
            if saved.code == exit.code && saved.finished_at == exit.finished_at && exit.oom {
                *saved = exit.clone();
            }
        }
        before != *run
    }

    pub fn replace(&mut self, attempt: AttemptId, record: Record) {
        let name = attempt.container_name();
        if let Some(Record::Accepted { protection, .. }) =
            self.attempts.insert(name.clone(), record)
            && !protection.secrets.is_empty()
        {
            self.retired.insert(name, protection);
        }
    }

    // A log or output read can span a newly observed exit. Its container
    // identity and the protections of every writer must still match.
    pub fn same_read_sources(&self, other: &Self, job: JobId) -> bool {
        let prefix = format!("tracti-{}-a", job.0);
        self.worker_id == other.worker_id
            && self.controller == other.controller
            && same_entries(&self.attempts, &other.attempts, &prefix)
            && same_entries(&self.container_ids, &other.container_ids, &prefix)
            && same_entries(&self.retired, &other.retired, &prefix)
    }

    pub fn same_job(&self, other: &Self, job: JobId) -> bool {
        let prefix = format!("tracti-{}-a", job.0);
        self.same_read_sources(other, job)
            && same_entries(&self.runs, &other.runs, &prefix)
            && self
                .late_creates
                .iter()
                .filter(|k| k.starts_with(&prefix))
                .eq(other.late_creates.iter().filter(|k| k.starts_with(&prefix)))
    }

    pub fn writers(&self, job: JobId) -> impl Iterator<Item = &Protection> {
        let prefix = format!("tracti-{}-a", job.0);
        self.attempts
            .iter()
            .filter_map(|(key, record)| match record {
                Record::Accepted { protection, .. } => Some((key, protection)),
                _ => None,
            })
            .chain(&self.retired)
            .filter(move |(key, _)| key.starts_with(&prefix))
            .map(|(_, protection)| protection)
    }

    pub fn save(&self, root: &Path) -> Result<()> {
        #[cfg(test)]
        if root.join("full").exists() {
            return Err(std::io::Error::from(ErrorKind::StorageFull).into());
        }
        let tmp = root.join("journal.tmp");
        // Discard a leftover stage from an interrupted or older writer.
        // Never reopen it with inherited permissions.
        match fs::remove_file(&tmp) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        serde_json::to_writer(&file, self)?;
        file.sync_all()?;
        fs::rename(tmp, root.join("journal.json"))?;
        File::open(root)?.sync_all()?;
        Ok(())
    }
}

fn same_entries<T: Eq>(a: &BTreeMap<String, T>, b: &BTreeMap<String, T>, prefix: &str) -> bool {
    let belongs = |(key, _): &(&String, &T)| key.starts_with(prefix);
    a.range(prefix.to_owned()..)
        .take_while(belongs)
        .eq(b.range(prefix.to_owned()..).take_while(belongs))
}
