//! A single writer under lock. Replace the journal atomically and sync both
//! file and parent before returning a fence or handing a create to Docker.
use anyhow::{Result, ensure};
use rustix::process::geteuid;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{ErrorKind, Read},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::Path,
};
use tracti_model::jobs::*;

#[derive(Serialize, Deserialize)]
pub(super) struct Journal {
    pub worker_id: String,
    pub controller: Option<String>,
    pub attempts: BTreeMap<String, Record>,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Record {
    Fenced {
        accepted: Option<String>,
    },
    Accepted {
        digest: String,
        reservation: Reservation,
        secrets: Vec<SecretName>,
        store: Option<super::files::StoreVersion>,
        stopped: bool,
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

impl Record {
    pub fn digest(&self) -> Option<&str> {
        match self {
            Self::Fenced { accepted } => accepted.as_deref(),
            Self::Accepted { digest, .. }
            | Self::Collecting { digest, .. }
            | Self::CleanupFailed { digest, .. }
            | Self::Collected { digest } => Some(digest),
        }
    }
}

impl Journal {
    pub fn lock(root: &Path) -> Result<(File, Self)> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)?;
        let meta = root.symlink_metadata()?;
        ensure!(
            meta.is_dir() && meta.uid() == geteuid().as_raw(),
            "invalid worker directory"
        );
        ensure!(meta.mode() & 0o077 == 0, "worker directory must be private");
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join("launch.lock"))?;
        lock.lock()?;
        let state = match File::open(root.join("journal.json")) {
            Ok(file) => serde_json::from_reader(file)?,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let mut bytes = [0; 16];
                File::open("/dev/urandom")?.read_exact(&mut bytes)?;
                let state = Self {
                    worker_id: format!("{:032x}", u128::from_be_bytes(bytes)),
                    controller: None,
                    attempts: BTreeMap::new(),
                };
                state.save(root)?;
                state
            }
            Err(e) => return Err(e.into()),
        };
        Ok((lock, state))
    }

    pub fn save(&self, root: &Path) -> Result<()> {
        let tmp = root.join("journal.tmp");
        let file = File::create(&tmp)?;
        serde_json::to_writer(&file, self)?;
        file.sync_all()?;
        fs::rename(tmp, root.join("journal.json"))?;
        File::open(root)?.sync_all()?;
        Ok(())
    }
}
