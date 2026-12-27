//! Immutable content-addressed archives. Publication follows verification and fsync.
use super::*;
use crate::input::valid_digest;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Seek},
};

fn publication_lock(dir: &Path) -> anyhow::Result<File> {
    use std::time::{Duration, Instant};
    let file = File::open(dir)?;
    let end = Instant::now() + Duration::from_secs(1);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
            Err(_) if Instant::now() >= end => {
                return Err(ApiError::unavailable("snapshot spool busy").into());
            }
            Err(_) => std::thread::sleep(Duration::from_millis(2)),
        }
    }
}

fn verify(file: &mut File, sha256: &str, check: &dyn Fn(&[u8]) -> bool) -> anyhow::Result<()> {
    file.rewind()?;
    anyhow::ensure!(
        file.metadata()?.len() <= MAX_ARTIFACT_BYTES,
        "oversized archive"
    );
    let mut hash = Sha256::new();
    // Keep the overlap even across short reads.
    let mut window = vec![0; MAX_CHUNK_BYTES as usize + 63];
    let mut carry = 0;
    loop {
        let n = file.read(&mut window[carry..])?;
        if n == 0 {
            break;
        }
        let end = carry + n;
        if !check(&window[..end]) {
            return Err(ApiError::invalid("archive contains a private credential").into());
        }
        hash.update(&window[carry..end]);
        carry = end.min(63);
        window.copy_within(end - carry..end, 0);
    }
    if format!("{:x}", hash.finalize()) != sha256 {
        return Err(ApiError::invalid("artifact SHA-256 mismatch").into());
    }
    Ok(())
}

impl Orchestrator {
    // Always screen under this request's credential. No durable token
    // identifier, no trust in a previous publisher or a pre-rotation check.
    pub(super) fn screen_archive(
        &self,
        hash: &str,
        check: &dyn Fn(&[u8]) -> bool,
    ) -> ApiResult<File> {
        let dir = self.directory.join("snapshots");
        let screen = || -> anyhow::Result<File> {
            let guard = publication_lock(&dir)?;
            let mut file = File::open(dir.join(hash))
                .map_err(|_| ApiError::invalid("snapshot expired, retry submission"))?;
            verify(&mut file, hash, check)?;
            Ok(guard)
        };
        screen().map_err(|e| e.downcast::<ApiError>().unwrap_or_else(ApiError::internal))
    }

    pub(super) fn upload(
        &self,
        chunk: &ArtifactChunk,
        check: &dyn Fn(&[u8]) -> bool,
    ) -> ApiResult<()> {
        let ArtifactChunk {
            sha256,
            offset,
            bytes,
            last,
        } = chunk;
        if !valid_digest(sha256)
            || bytes.len() > MAX_CHUNK_BYTES as usize
            || offset.saturating_add(bytes.len() as u64) > MAX_ARTIFACT_BYTES
        {
            return Err(ApiError::invalid("invalid artifact digest, size or offset"));
        }
        let upload = || -> anyhow::Result<()> {
            let dir = self.directory.join("snapshots");
            fs::create_dir_all(&dir)?;
            let _lock = publication_lock(&dir)?;
            let dest = dir.join(sha256);
            if dest.try_exists()? {
                if *last {
                    let mut file = File::open(dest)?;
                    verify(&mut file, sha256, check)?;
                    file.set_modified((self.clock)().into())?;
                }
                return Ok(());
            }
            let partial = dir.join(format!("{sha256}.part"));
            let mut file = File::options()
                .create(*offset == 0)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&partial)?;
            if !crate::spool::append(&mut file, *offset, bytes, *last)? {
                return Err(
                    ApiError::invalid("unexpected artifact offset or conflicting bytes").into(),
                );
            }
            #[cfg(all(target_os = "linux", feature = "test-deadlines"))]
            crate::pause_fixture("upload");
            if *last {
                if let Err(e) = verify(&mut file, sha256, check) {
                    fs::remove_file(partial)?;
                    return Err(e);
                }
                file.set_modified((self.clock)().into())?;
                file.sync_all()?;
                fs::rename(partial, dest)?;
                File::open(dir)?.sync_all()?;
            } else {
                file.set_modified((self.clock)().into())?;
            }
            Ok(())
        };
        upload().map_err(|e| e.downcast::<ApiError>().unwrap_or_else(ApiError::internal))
    }

    // Only the scheduler runs this before staging. Lock out chunk publication,
    // then recheck references under the same writer lock that admits jobs.
    pub(super) fn expire_archives(&self) -> ApiResult<()> {
        let Some(retention) = self.retention_secs else {
            return Ok(());
        };
        let dir = self.directory.join("snapshots");
        let lock = match File::open(&dir) {
            Ok(lock) => lock,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(ApiError::internal(e)),
        };
        if lock.try_lock().is_err() {
            return Ok(());
        }
        let now = (self.clock)();
        let mut expired = vec![];
        for item in fs::read_dir(&dir).map_err(ApiError::internal)? {
            if self.stopping() {
                return Ok(());
            }
            let item = item.map_err(ApiError::internal)?;
            let name = item.file_name().to_string_lossy().into_owned();
            let hash = name.strip_suffix(".part").unwrap_or(&name);
            if valid_digest(hash)
                && let Ok(time) = item.metadata().and_then(|m| m.modified())
            {
                let ttl = retention.max(60);
                if now
                    .signed_duration_since(chrono::DateTime::<chrono::Utc>::from(time))
                    .num_seconds()
                    >= i64::from(ttl)
                {
                    expired.push(name);
                }
            }
        }
        if expired.is_empty() {
            return Ok(());
        }
        self.store.tx(|db| {
            let mut keep = BTreeSet::new();
            for r in db.records()? {
                if let Some(a) = r.job.resolved.artifact
                    && db.collection(r.job.id)? != Collection::Collected
                {
                    keep.insert(a.sha256);
                }
            }
            for name in expired {
                if self.stopping() {
                    break;
                }
                if !keep.contains(&name) {
                    fs::remove_file(dir.join(name))?;
                }
            }
            Ok(())
        })
    }

    fn stage(&self, node: &JobNode, hash: &str) -> Result<(), PendingReason> {
        use PendingReason::{ArtifactMissing, ProtocolMismatch};
        let call = |cmd| self.call(node, cmd);
        match call(AgentCommand::HasArtifact {
            sha256: hash.into(),
        })? {
            AgentReply::Artifact { present: true } => return Ok(()),
            AgentReply::Artifact { present: false } => (),
            _ => return Err(ProtocolMismatch),
        }
        let mut file =
            File::open(self.directory.join("snapshots").join(hash)).map_err(|_| ArtifactMissing)?;
        let size = file.metadata().map_err(|_| ArtifactMissing)?.len();
        if size > MAX_ARTIFACT_BYTES || size == 0 {
            return Err(ArtifactMissing);
        }
        let mut offset = 0;
        while offset < size {
            if self.stopping() {
                return Err(PendingReason::AwaitingTick);
            }
            let n = (size - offset).min(MAX_CHUNK_BYTES.into());
            let mut bytes = vec![0; n as usize];
            file.read_exact(&mut bytes).map_err(|_| ArtifactMissing)?;
            let last = offset + n == size;
            match call(AgentCommand::PutArtifact {
                sha256: hash.into(),
                offset,
                bytes,
                last,
            })? {
                AgentReply::Artifact { present } if present == last => offset += n,
                _ => return Err(ProtocolMismatch),
            }
        }
        Ok(())
    }

    // Do this before committing Dispatching. Even an interruption halfway
    // through the upload must leave no attempt to reconcile.
    pub(super) fn stage_queued(
        &self,
        fleet: &mut Fleet,
        mut pending: Option<&mut Pending>,
    ) -> ApiResult<()> {
        let (records, nodes) = self.store.read(|db| Ok((db.records()?, db.nodes()?)))?;
        retain_current(fleet, &nodes);
        if let Some(tasks) = &mut pending {
            let queued: BTreeSet<_> = records
                .iter()
                .filter(|r| r.job.state == JobState::Queued)
                .filter_map(|r| r.job.resolved.artifact.as_ref().map(|a| &a.sha256))
                .collect();
            tasks.staged.retain(|hash, _| queued.contains(hash));
        }
        for record in &records {
            if self.stopping() {
                break;
            }
            if record.job.state != JobState::Queued {
                continue;
            }
            let Some(artifact) = &record.job.resolved.artifact else {
                continue;
            };
            let hash = &artifact.sha256;
            // A resource wait earns bypass protection only if the snapshot
            // is ready on that worker too.
            let options =
                schedule::options(&record.job.resolved.spec, &nodes, fleet, &records, None);
            for node in options
                .fits
                .into_iter()
                .map(|(node, _)| node)
                .chain(options.can_drain)
            {
                let Some(sample) = fleet.get_mut(&node.name) else {
                    continue;
                };
                sample.artifacts.entry(hash.clone()).or_insert_with(|| {
                    let Some(tasks) = &mut pending else {
                        return self.stage(node, hash);
                    };
                    let last = tasks.staged.get(hash).copied();
                    let hash = hash.clone();
                    tasks.actions.insert(
                        Action::Stage(hash.clone()),
                        Box::new(move |q, n| q.stage(n, &hash)),
                    );
                    last.unwrap_or(Err(PendingReason::AwaitingTick))
                });
            }
        }
        Ok(())
    }
}
