//! Route by durable worker identity, even after removal and re-enrollment.
use super::*;
use crate::input::valid_digest;

impl Orchestrator {
    pub(super) fn retained_call(
        &self,
        id: AttemptId,
        command: AgentCommand,
    ) -> ApiResult<AgentReply> {
        let node = self.store.read(|db| {
            let record = db.get(id.job)?;
            let a = record
                .attempts
                .iter()
                .find(|a| a.id == id)
                .ok_or_else(|| ApiError::not_found("unknown attempt"))?;
            db.nodes()?
                .into_iter()
                .find(|n| n.worker_id == a.worker_id)
                .ok_or_else(|| ApiError::unavailable("worker is no longer enrolled").into())
        })?;
        let _slot = self.worker_slot(&node.ssh)?;
        self.call(&node, command)
            .map_err(|_| ApiError::unavailable("worker request failed"))
    }

    pub(super) fn manifest(&self, attempt: AttemptId) -> ApiResult<OutputManifest> {
        match self.retained_call(attempt, AgentCommand::OutputManifest { attempt })? {
            AgentReply::OutputManifest(m)
                if m.attempt == attempt
                    && m.files.len() <= 4096
                    && m.files
                        .iter()
                        .all(|f| f.sha256.as_deref().is_none_or(valid_digest)) =>
            {
                Ok(m)
            }
            AgentReply::SecretWithheld => Err(ApiError::forbidden(
                "worker withheld the manifest because a path contains a literal secret",
            )),
            AgentReply::NotFound => Err(ApiError::not_found("no retained outputs")),
            _ => Err(ApiError::unavailable("invalid worker manifest")),
        }
    }

    pub(super) fn output(&self, attempt: AttemptId, query: &OutputQuery) -> ApiResult<OutputChunk> {
        if !(1..=MAX_CHUNK_BYTES).contains(&query.limit)
            || query.path.as_str().len() > MAX_FRAME_BYTES / 2
        {
            return Err(ApiError::invalid("output request out of range"));
        }
        let cmd = AgentCommand::ReadOutput {
            attempt,
            path: query.path.clone(),
            offset: query.offset,
            limit: query.limit,
        };
        match self.retained_call(attempt, cmd)? {
            AgentReply::OutputChunk(c) if c.valid_for(query) => Ok(c),
            AgentReply::SecretWithheld => Err(ApiError::forbidden(
                "worker withheld output containing a literal secret",
            )),
            AgentReply::NotFound => Err(ApiError::not_found("no such retained output")),
            _ => Err(ApiError::unavailable("invalid worker output chunk")),
        }
    }

    // Only the last attempt can have created a container. Its predecessors
    // were never sent or fenced before launch. Collect also retires outputs.
    pub(super) fn collect_job(&self, id: JobId) -> ApiResult<()> {
        self.collect_bound(id, None)
    }
    fn collect_bound(&self, id: JobId, expected: Option<&JobNode>) -> ApiResult<()> {
        let (record, state, route) = self.store.read(|db| {
            let record = db.get(id)?;
            let nodes = db.nodes()?;
            let node = record
                .attempts
                .last()
                .and_then(|a| nodes.into_iter().find(|n| n.worker_id == a.worker_id));
            if let Some(n) = expected
                && (!db.current(n)? || node.as_ref().is_none_or(|r| r.generation != n.generation))
            {
                return Err(ApiError::unavailable("collection enrollment changed").into());
            }
            Ok((record, db.collection(id)?, node))
        })?;
        if !terminal(record.job.state) || record.attempts.iter().any(|a| a.fence_pending) {
            return Err(ApiError::invalid(
                "job has not finished or has a pending fence",
            ));
        }
        if state == Collection::Collected {
            return Ok(());
        }
        let mut result = Collection::Collected;
        if let Some(a) = record.attempts.last()
            && a.refusal.is_none()
            && a.state != AttemptState::NotSent
        {
            let cmd = AgentCommand::Collect {
                attempt: a.id,
                digest: a.digest.clone(),
            };
            let node = route
                .as_ref()
                .ok_or_else(|| ApiError::unavailable("worker no longer enrolled"))?;
            match self
                .call(node, cmd)
                .map_err(|_| ApiError::unavailable("collection unconfirmed"))?
            {
                AgentReply::Collected => (),
                AgentReply::OutputCleanupFailed { attempt, errno } if attempt == a.id => {
                    result = Collection::OutputCleanupFailed { errno }
                }
                _ => return Err(ApiError::unavailable("collection unconfirmed")),
            }
        }
        self.store.tx(|db| {
            if let Some(n) = route
                && !db.current(&n)?
            {
                return Err(ApiError::unavailable("obsolete collection reply").into());
            }
            db.set_collection(id, result)?;
            if result == Collection::Collected && db.removing(id)? {
                db.remove(id)?;
            }
            Ok(())
        })?;
        if result != Collection::Collected {
            return Err(ApiError::unavailable(
                "worker output cleanup failed, will retry",
            ));
        }
        Ok(())
    }

    pub(super) fn expire(
        &self,
        node: Option<&JobNode>,
        parallel: bool,
        mut pending: Option<&mut Pending>,
    ) -> ApiResult<()> {
        let Some(retention) = self.retention_secs else {
            return Ok(());
        };
        let cutoff = (self.clock)()
            .timestamp_millis()
            .saturating_sub(i64::from(retention) * 1000);
        for id in self.store.read(|db| db.expired(cutoff))? {
            if self.stopping() {
                break;
            }
            if parallel {
                let route = self.store.read(|db| {
                    Ok(db
                        .batch_record(id)?
                        .and_then(|r| r.attempts.last().cloned())
                        .filter(|a| a.refusal.is_none() && a.state != AttemptState::NotSent)
                        .map(|a| a.worker_id))
                })?;
                if route.as_deref() != node.map(|n| n.worker_id.as_str()) {
                    continue;
                }
                if node.is_some_and(|n| !self.current(n)) {
                    break;
                }
            }
            // A disconnected worker or an ongoing cleanup cannot prevent
            // reconciliation and dispatch of other jobs.
            if let Some(tasks) = &mut pending {
                tasks.add(Action::Collect(id), move |q, route| {
                    q.collect_bound(id, Some(route))
                });
            } else if self.collect_bound(id, node).is_err() {
                eprintln!("tracti jobs: collection pending for job {}", id.0);
            }
        }
        Ok(())
    }
}
