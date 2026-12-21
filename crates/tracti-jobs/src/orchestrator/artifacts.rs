//! Immutable content-addressed archives. Publication follows verification and fsync.
use super::*;
use crate::input::valid_digest;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Seek},
};

impl Orchestrator {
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
            let lock = File::open(&dir)?;
            lock.lock()?;
            let dest = dir.join(sha256);
            if dest.try_exists()? {
                if *last {
                    File::open(dest)?.set_modified((self.clock)().into())?;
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
            if *last {
                file.rewind()?;
                let mut hash = Sha256::new();
                // Retain 63 bytes between reads to cover every 64-byte bearer
                // across both transport and file buffer boundaries.
                let mut window = vec![0; MAX_CHUNK_BYTES as usize + 63];
                let mut carry = 0;
                loop {
                    let n = file.read(&mut window[carry..])?;
                    if n == 0 {
                        break;
                    }
                    let end = carry + n;
                    if !check(&window[..end]) {
                        fs::remove_file(partial)?;
                        return Err(
                            ApiError::invalid("archive contains a private credential").into()
                        );
                    }
                    hash.update(&window[carry..end]);
                    carry = end.min(63);
                    window.copy_within(end - carry..end, 0);
                }
                if format!("{:x}", hash.finalize()) != *sha256 {
                    fs::remove_file(partial)?;
                    return Err(ApiError::invalid("artifact SHA-256 mismatch").into());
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
    pub(super) fn stage_queued(&self, fleet: &mut Fleet) -> ApiResult<()> {
        let (records, nodes) = self.store.read(|db| Ok((db.records()?, db.nodes()?)))?;
        retain_current(fleet, &nodes);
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
            for (node, _) in
                schedule::options(&record.job.resolved.spec, &nodes, fleet, &records).fits
            {
                let Some(sample) = fleet.get_mut(&node.name) else {
                    continue;
                };
                sample
                    .artifacts
                    .entry(hash.clone())
                    .or_insert_with(|| self.stage(node, hash));
            }
        }
        Ok(())
    }
}
