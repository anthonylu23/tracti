//! Immutable, content-addressed archives. No SQLite or scheduler lock is
//! required by an uploader. Publication follows verification and fsync.
use super::*;
use crate::input::valid_digest;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Seek, Write},
};

impl Orchestrator {
    pub(super) fn upload(&self, chunk: &ArtifactChunk) -> ApiResult<()> {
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
            let lock = File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(dir.join(format!("{sha256}.lock")))?;
            lock.lock()?;
            let dest = dir.join(sha256);
            if dest.try_exists()? {
                return Ok(());
            }
            let partial = dir.join(format!("{sha256}.part"));
            let mut file = File::options()
                .create(*offset == 0)
                .truncate(*offset == 0)
                .read(true)
                .write(true)
                .open(&partial)?;
            if file.seek(io::SeekFrom::End(0))? != *offset {
                return Err(ApiError::invalid("unexpected artifact offset").into());
            }
            file.write_all(bytes)?;
            if *last {
                file.rewind()?;
                let mut hash = Sha256::new();
                io::copy(&mut file, &mut hash)?;
                if format!("{:x}", hash.finalize()) != *sha256 {
                    fs::remove_file(partial)?;
                    return Err(ApiError::invalid("artifact SHA-256 mismatch").into());
                }
                file.sync_all()?;
                fs::rename(partial, dest)?;
                File::open(dir)?.sync_all()?;
            }
            Ok(())
        };
        upload().map_err(|e| e.downcast::<ApiError>().unwrap_or_else(ApiError::internal))
    }

    fn stage(&self, node: &JobNode, hash: &str) -> Result<(), PendingReason> {
        use PendingReason::{ArtifactMissing, ProtocolMismatch};
        let call = |cmd| self.call(&node.name, Some(&node.worker_id), cmd);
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
