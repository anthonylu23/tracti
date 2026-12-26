//! Compute jobs have their own authority and client, independent of usage.
mod agent;
mod payload;
mod spec;
mod stats;
pub mod text;
pub use stats::*;

pub use agent::*;
pub use spec::*;

use crate::api::ApiResult;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A pinned jobs certificate identifies the service independently of the dialed address.
pub const JOBS_TLS_NAME: &str = "tracti-jobs.invalid";

/// The [client] table of jobs.toml, shared by hosts and remote-only clients.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct JobClientSettings {
    pub orchestrator: Option<String>,
    pub allow_unverified: Vec<String>,
}

impl JobClientSettings {
    pub fn endpoint<'a>(&'a self, selected: Option<&'a str>) -> Option<&'a str> {
        // An explicit invalid URL must fail, never fall back to another queue.
        selected.or_else(|| {
            self.orchestrator
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty())
        })
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
pub struct JobId(pub u64);

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct AttemptId {
    pub job: JobId,
    pub number: u32,
}

impl AttemptId {
    pub fn container_name(self) -> String {
        format!("tracti-{}-a{}", self.job.0, self.number)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubmissionContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<SubmissionTransport>,
    pub submitter: String,
    pub machine: String,
    pub project: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub session: Option<String>,
    pub rex_pane: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceArtifact {
    pub sha256: String,
    pub git_commit: String,
    pub dirty: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubmitJob {
    pub spec: JobSpec,
    pub idempotency_key: String,
    pub artifact: Option<SourceArtifact>,
    pub context: SubmissionContext,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolvedJob {
    pub spec: JobSpec,
    pub artifact: Option<SourceArtifact>,
    pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JobPlan {
    pub resolved: ResolvedJob,
    pub candidates: Vec<String>,
    #[serde(default)]
    pub excluded: std::collections::BTreeMap<String, PendingReason>,
    pub pending: Option<PendingReason>,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Dispatching,
    Running,
    Uncertain,
    CancelRequested,
    Cancelled,
    Succeeded,
    Failed,
    ManuallyLost,
    ForcedLost,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AttemptState {
    Dispatching,
    NotSent,
    Running,
    Uncertain,
    CancelRequested,
    Cancelled,
    Succeeded,
    Failed,
    ManuallyLost,
    ForcedLost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PendingReason {
    AwaitingTick,
    NoEligibleNode,
    Disabled,
    Draining,
    Unreachable,
    ControllerMismatch,
    ProtocolMismatch,
    InventoryConflict,
    Policy,
    Pressured,
    CpuPool,
    MemoryPool,
    FreeMemory,
    GpuEvidence,
    GpuBusy,
    SubmitterLimit,
    BypassLimit,
    ArtifactMissing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Job {
    pub id: JobId,
    pub resolved: ResolvedJob,
    pub context: SubmissionContext,
    pub submitted_at: DateTime<Utc>,
    pub state: JobState,
    pub pending: Option<PendingReason>,
    pub bypasses: u32,
    /// Populated on queue reads. Older servers leave it absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<Box<JobSummary>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JobSummary {
    pub last_attempt: Option<Attempt>,
    pub finished_at: Option<DateTime<Utc>>,
    pub cancel_requested: bool,
    pub removal_requested: bool,
    pub resolution_requested: Option<AttemptId>,
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct JobListQuery {
    pub states: Vec<JobState>,
    pub finished_limit: Option<u32>,
    pub newest_first: bool,
}

impl JobListQuery {
    /// Also applied by clients of servers that ignore the optional query.
    pub fn filter(&self, mut jobs: Vec<Job>) -> Vec<Job> {
        jobs.retain(|job| self.states.is_empty() || self.states.contains(&job.state));
        if let Some(limit) = self.finished_limit {
            let mut ends: Vec<_> = jobs
                .iter()
                .filter(|j| j.state.finished())
                .map(|j| {
                    (
                        j.summary
                            .as_ref()
                            .and_then(|s| s.finished_at)
                            .unwrap_or(j.submitted_at),
                        j.id,
                    )
                })
                .collect();
            ends.sort_unstable();
            let keep = ends
                .into_iter()
                .rev()
                .take(limit as usize)
                .map(|(_, id)| id)
                .collect::<std::collections::BTreeSet<_>>();
            jobs.retain(|j| !j.state.finished() || keep.contains(&j.id));
        }
        if self.newest_first {
            jobs.sort_unstable_by_key(|j| std::cmp::Reverse((j.submitted_at, j.id)));
        }
        jobs
    }
}

impl JobState {
    pub fn finished(self) -> bool {
        use JobState::*;
        matches!(
            self,
            Cancelled | Succeeded | Failed | ManuallyLost | ForcedLost
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Attempt {
    pub id: AttemptId,
    pub node: String,
    pub worker_id: String,
    pub digest: String,
    pub reservation: Reservation,
    pub state: AttemptState,
    pub refusal: Option<PendingReason>,
    /// A forced loss blocks the node until the worker confirms its fence.
    pub fence_pending: bool,
    pub dispatched_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub exit: Option<ExitStatus>,
}

impl Attempt {
    /// The queue can prove non-execution on a refusal or non-delivery.
    /// A cancellation or loss on its own says nothing about execution.
    pub fn execution(&self) -> Execution {
        if self.started_at.is_some() || self.exit.is_some() {
            Execution::Started
        } else if self.state == AttemptState::NotSent || self.refusal.is_some() {
            Execution::NeverStarted
        } else {
            Execution::Unknown
        }
    }
}

#[derive(Serialize, JsonSchema)]
struct AttemptDetail<'a> {
    #[serde(flatten)]
    attempt: &'a Attempt,
    execution: Execution,
}

fn attempt_details<S: serde::Serializer>(
    attempts: &[Attempt],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(attempts.iter().map(|attempt| AttemptDetail {
        attempt,
        execution: attempt.execution(),
    }))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LossEvidence {
    ConnectionRefused,
    NetworkUnreachable,
    ConnectionTimeout,
    NameUnresolved,
    HostKeyFailure,
    AuthenticatedTimeout,
    TransportUnreachable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JobEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loss_evidence: Option<LossEvidence>,
    pub at: DateTime<Utc>,
    pub state: JobState,
    pub attempt: Option<AttemptId>,
    pub reason: Option<PendingReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JobDetail {
    pub job: Job,
    #[serde(serialize_with = "attempt_details")]
    #[schemars(with = "Vec<AttemptDetail>")]
    pub attempts: Vec<Attempt>,
    pub events: Vec<JobEvent>,
    #[serde(default)]
    pub collection: Collection,
    #[serde(default)]
    pub removal_requested: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution_requested: Option<AttemptId>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Collection {
    #[default]
    Retained,
    OutputCleanupFailed {
        errno: Option<i32>,
    },
    Collected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobNodeInput {
    pub name: String,
    pub ssh: String,
    pub command: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NodeCapacity {
    pub cpus: u32,
    pub memory: u64,
    pub gpus: Vec<NodeGpu>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NodeGpu {
    /// A device in the hardware inventory may be excluded from scheduling.
    #[serde(default)]
    pub in_pool: bool,
    pub uuid: String,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JobNode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<NodeCapacity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserved: Option<Reservation>,
    #[serde(default)]
    pub fence_pending: bool,
    /// Changes on every new enrollment, even for an identical destination.
    #[serde(default)]
    pub generation: i64,
    /// The last scheduler inventory, or live diagnostics on an explicit probe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<NodeProbe>,
    pub name: String,
    pub worker_id: String,
    pub ssh: String,
    pub command: Option<String>,
    pub draining: bool,
    pub last_contact: Option<DateTime<Utc>>,
    pub blocked: Option<PendingReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LogQuery {
    /// Attempt number. The job id is supplied by the route.
    pub attempt: u32,
    pub offset: u64,
    pub limit: u32,
}

impl LogQuery {
    /// Ask only for the optional log length. At the largest representable
    /// offset every log is at EOF, so even an older worker sends no bytes.
    /// Subtract the desired tail size from `LogChunk::total` with saturation.
    pub fn length(attempt: u32) -> Self {
        Self {
            attempt,
            offset: u64::MAX,
            limit: 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LogChunk {
    /// Byte length at the worker read, before any rotation or further writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(with = "payload")]
    #[schemars(with = "String", extend("contentEncoding" = "base64"))]
    pub bytes: Vec<u8>,
    pub next_offset: u64,
    pub eof: bool,
}

impl LogChunk {
    /// Rotation can leave the requested offset past the end of this read.
    pub fn valid_for(&self, query: &LogQuery) -> bool {
        (1..=MAX_CHUNK_BYTES).contains(&query.limit)
            && self.bytes.len() <= query.limit as usize
            && query.offset.checked_add(self.bytes.len() as u64) == Some(self.next_offset)
            && if self.bytes.is_empty() {
                self.eof
            } else {
                self.total.is_none_or(|total| self.next_offset <= total)
            }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactChunk {
    pub sha256: String,
    pub offset: u64,
    #[serde(with = "payload")]
    #[schemars(with = "String", extend("contentEncoding" = "base64"))]
    pub bytes: Vec<u8>,
    pub last: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OutputQuery {
    pub path: OutputPath,
    pub offset: u64,
    pub limit: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionTransport {
    Local,
    Loopback,
    Tailnet,
}

pub const OWNER: &str = "owner";

pub trait JobsApi {
    /// HTTP may reuse local or older publications. Require a fresh check
    /// before enqueue, even when this client never uploaded a chunk.
    fn submit_screened(&self, request: &SubmitJob, _: &dyn Fn(&[u8]) -> bool) -> ApiResult<Job> {
        if request.artifact.is_some() {
            return Err(crate::ApiError::unavailable(
                "archive screening unavailable",
            ));
        }
        self.submit(request)
    }
    /// Require complete-archive screening at the point of publication.
    fn put_screened(&self, _: &ArtifactChunk, _: &dyn Fn(&[u8]) -> bool) -> ApiResult<()> {
        Err(crate::ApiError::unavailable("screened uploads unavailable"))
    }
    /// Live probes may initialize worker state. Never do this on a listing.
    fn probe_nodes(&self) -> ApiResult<Vec<JobNode>> {
        self.nodes()
    }

    /// Check admission before uploading bytes. A matching retry returns its job.
    /// Submission repeats the checks atomically.
    fn preflight(&self, request: &SubmitJob) -> ApiResult<Option<Job>>;
    fn put_artifact(&self, chunk: &ArtifactChunk) -> ApiResult<()>;
    fn output_manifest(&self, attempt: AttemptId) -> ApiResult<OutputManifest>;
    fn read_output(&self, attempt: AttemptId, query: &OutputQuery) -> ApiResult<OutputChunk>;
    fn remove(&self, id: JobId) -> ApiResult<()>;
    fn submit(&self, request: &SubmitJob) -> ApiResult<Job>;
    fn plan(&self, request: &SubmitJob) -> ApiResult<JobPlan>;
    fn stats(&self, _: &JobStatsQuery) -> ApiResult<JobStats> {
        Err(crate::ApiError::unavailable("job accounting unavailable"))
    }
    fn list(&self) -> ApiResult<Vec<Job>>;
    fn list_filtered(&self, filter: &JobListQuery) -> ApiResult<Vec<Job>> {
        Ok(filter.filter(self.list()?))
    }
    fn get(&self, id: JobId) -> ApiResult<JobDetail>;
    fn cancel(&self, id: JobId) -> ApiResult<Job>;
    /// Owner resolution after a matching worker fence acknowledgement.
    fn resolve_lost(&self, attempt: AttemptId) -> ApiResult<Job>;
    /// Probe only. The mutating call repeats the probe after confirmation.
    fn loss_evidence(&self, _: AttemptId) -> ApiResult<LossEvidence> {
        Err(crate::ApiError::unavailable("loss probe unavailable"))
    }
    fn confirm_loss(&self, _: AttemptId, _: LossEvidence) -> ApiResult<Job> {
        Err(crate::ApiError::unavailable(
            "loss confirmation unavailable",
        ))
    }
    /// Owner override requiring an unreachable worker at the time of the call.
    fn force_resolve_lost(&self, attempt: AttemptId) -> ApiResult<Job>;
    fn logs(&self, id: JobId, query: &LogQuery) -> ApiResult<LogChunk>;
    fn nodes(&self) -> ApiResult<Vec<JobNode>>;
    fn add_node(&self, input: &JobNodeInput) -> ApiResult<JobNode>;
    fn remove_node(&self, name: &str) -> ApiResult<()>;
    fn drain(&self, name: &str) -> ApiResult<JobNode>;
    fn resume(&self, name: &str) -> ApiResult<JobNode>;
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NodeProbe {
    /// Queue receipt time for a stored inventory. Absent for a live probe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<DateTime<Utc>>,
    /// Fixed, owner-facing explanation, never worker or SSH output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
    /// True only when status identifies one SSH-advertising peer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tailscale_ssh: bool,
    pub reachable: bool,
    pub protocol: Option<u32>,
    pub enabled: Option<bool>,
    pub enrolled: Option<bool>,
    pub docker: Option<bool>,
    pub nvidia_runtime_registered: Option<bool>,
}

impl NodeProbe {
    pub const TAILSCALE_NOTICE: &'static str = "This worker uses Tailscale SSH. The tailnet's SSH rules control access. The dedicated key and authorized_keys forced command do not apply. The login shell finds tracti on PATH and the agent uses default config and state paths.";
    pub const AGENT_ERROR: &'static str = "SSH connected but tracti jobs agent could not run or returned an unexpected reply (wrong version or not installed)";
}

/// Job HTTP endpoints, separate from the usage API.
pub mod routes {
    /// GET list, POST submit.
    pub const STATS: &str = "/v1/jobs/stats";
    pub const JOBS: &str = "/v1/jobs";
    pub const PREFLIGHT: &str = "/v1/jobs/preflight";
    pub const ARTIFACT: &str = "/v1/jobs/artifact";
    pub const MANIFEST: &str = "/v1/jobs/{id}/attempts/{number}/outputs";
    pub const OUTPUT: &str = "/v1/jobs/{id}/attempts/{number}/output";
    pub const PLAN: &str = "/v1/jobs/plan";
    pub const JOB: &str = "/v1/jobs/{id}";
    pub const CANCEL: &str = "/v1/jobs/{id}/cancel";
    /// POST, owner only.
    pub const RESOLVE_LOST: &str = "/v1/jobs/{id}/attempts/{number}/resolve-lost";
    /// POST, owner only.
    pub const LOSS_EVIDENCE: &str = "/v1/jobs/{id}/attempts/{number}/loss-evidence";
    pub const FORCE_RESOLVE_LOST: &str = "/v1/jobs/{id}/attempts/{number}/force-resolve-lost";
    pub const LOGS: &str = "/v1/jobs/{id}/logs";
    pub const PROBE: &str = "/v1/jobs/probe-nodes";
    pub const NODES: &str = "/v1/jobs/nodes";
    /// PUT add, DELETE remove.
    pub const NODE: &str = "/v1/jobs/nodes/{name}";
    pub const DRAIN: &str = "/v1/jobs/nodes/{name}/drain";
    pub const RESUME: &str = "/v1/jobs/nodes/{name}/resume";
}
