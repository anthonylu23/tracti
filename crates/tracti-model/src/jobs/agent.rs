//! Versioned, transport-independent worker messages. Sizes are bytes.
use super::{AttemptId, LogChunk, PendingReason, ResolvedJob, payload};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const JOBS_AGENT_PROTOCOL: u32 = 1;
pub const MAX_FRAME_BYTES: usize = 1 << 20;
/// UTF-8 bytes per worker id, node name or GPU device id.
pub const MAX_IDENTIFIER_BYTES: usize = 128;
/// Even fully escaped, 512 device ids leave room for the 512 KiB spec.
pub const MAX_GPU_DEVICES: usize = 512;
/// Leave space for base64 expansion and the page envelope.
pub const INVENTORY_PAGE_BYTES: usize = 768 * 1024 - 1024;
pub const MAX_CHUNK_BYTES: u32 = 64 << 10;
pub const MAX_ARTIFACT_BYTES: u64 = 50 << 20;
pub const MAX_WAIT_MS: u32 = 5_000;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct WorkerPolicy {
    pub enabled: bool,
    pub pool: ResourcePool,
    pub reserve: u64,
    /// Logical name to local mapping. Never supplied by the submitter.
    pub volumes: BTreeMap<String, WorkerVolume>,
    pub allowed_images: BTreeSet<String>,
    pub gpu_devices: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerVolume {
    pub path: String,
    #[serde(default = "super::spec::read_only")]
    pub read_only: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResourcePool {
    pub cpus: u32,
    pub memory: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OrchestratorSettings {
    pub controller_id: String,
    pub max_queued_per_submitter: u32,
    pub max_running_per_submitter: u32,
    pub bypass_limit: u32,
    /// Number of fenced capacity refusals a job may survive.
    pub max_launch_refusals: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Capabilities {
    /// Optional diagnostics supplied by Hello. Absent on older agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrolled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nvidia_registered: Option<bool>,
    /// Stable across enrollment and route changes.
    pub worker_id: String,
    pub enabled: bool,
    pub docker: bool,
    pub pool: ResourcePool,
    pub reserve: u64,
    pub allowed_images: BTreeSet<String>,
    /// Logical volume name to read-only flag. Host paths stay local.
    pub volumes: BTreeMap<String, bool>,
    pub gpu_devices: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GpuEvidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub uuid: String,
    pub nvidia_runtime: Option<bool>,
    pub outside_cuda: Option<bool>,
    pub total_vram: Option<u64>,
    pub free_vram: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AdmissionEvidence {
    pub free_memory: u64,
    pub pressured: bool,
    pub devices: Vec<GpuEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Reservation {
    pub cpus: u32,
    pub memory: u64,
    pub devices: Vec<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OomEvidence {
    #[default]
    Unknown,
    Inspect,
    Event,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExitStatus {
    pub code: i32,
    /// Positive evidence only. False cannot exclude an OOM kill.
    pub oom: bool,
    #[serde(default)]
    pub oom_evidence: OomEvidence,
    pub finished_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Container {
    pub attempt: AttemptId,
    pub name: String,
    pub digest: String,
    pub reservation: Reservation,
    pub resident: Option<u64>,
    /// Docker reported an indeterminate state. Never infer a start or exit from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unconfirmed_status: Option<String>,
    /// None when a start cannot be confirmed.
    pub started_at: Option<DateTime<Utc>>,
    pub exit: Option<ExitStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Inventory {
    pub capabilities: Capabilities,
    pub evidence: AdmissionEvidence,
    /// All owned containers, including exited ones. Never truncate.
    pub containers: Vec<Container>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Launch {
    pub attempt: AttemptId,
    pub resolved: ResolvedJob,
    pub reservation: Reservation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentRequest {
    pub protocol: u32,
    pub request_id: u64,
    pub controller_id: String,
    /// Omitted only for initial Hello. Reject a different target before acting.
    pub worker_id: Option<String>,
    pub command: AgentCommand,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentCommand {
    Hello,
    Enroll,
    Inspect,
    /// Continue a single immutable Inspect snapshot by its SHA-256.
    InventoryPage {
        snapshot: String,
        offset: u64,
    },
    /// Admit with fresh evidence, create and start under one worker lock.
    Launch(Box<Launch>),
    Wait {
        attempt: AttemptId,
        timeout_ms: u32,
    },
    /// Fence delayed launches even if the container has never been seen.
    Stop {
        attempt: AttemptId,
        digest: String,
        grace_period: u32,
    },
    /// Stop or confirm absence, including disappearance after a start.
    /// Acknowledging this command permanently fences the attempt.
    Fence {
        attempt: AttemptId,
        digest: String,
        grace_period: u32,
    },
    Logs {
        attempt: AttemptId,
        offset: u64,
        limit: u32,
    },
    OutputManifest {
        attempt: AttemptId,
    },
    ReadOutput {
        attempt: AttemptId,
        path: OutputPath,
        offset: u64,
        limit: u32,
    },
    HasArtifact {
        sha256: String,
    },
    PutArtifact {
        sha256: String,
        offset: u64,
        #[serde(with = "payload")]
        #[schemars(with = "String", extend("contentEncoding" = "base64"))]
        bytes: Vec<u8>,
        last: bool,
    },
    /// Acknowledgement after durable terminal observation and retention.
    Collect {
        attempt: AttemptId,
        digest: String,
    },
}

/// Nonempty slash-separated components under the attempt's output directory.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String")]
pub struct OutputPath(String);

impl TryFrom<String> for OutputPath {
    type Error = &'static str;

    fn try_from(path: String) -> Result<Self, Self::Error> {
        if path.contains(['\0', '\\'])
            || path.split('/').any(|part| matches!(part, "" | "." | ".."))
        {
            return Err("expected a relative output path");
        }
        Ok(Self(path))
    }
}

impl OutputPath {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OutputFile {
    /// Relative to this job's output directory.
    pub path: OutputPath,
    pub size: u64,
    /// Omitted when the file or call exceeds the hashing budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OutputManifest {
    pub attempt: AttemptId,
    pub files: Vec<OutputFile>,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OutputChunk {
    #[serde(with = "payload")]
    #[schemars(with = "String", extend("contentEncoding" = "base64"))]
    pub bytes: Vec<u8>,
    pub next_offset: u64,
    pub eof: bool,
}

impl OutputChunk {
    pub fn valid_for(&self, query: &super::OutputQuery) -> bool {
        (1..=MAX_CHUNK_BYTES).contains(&query.limit)
            && self.bytes.len() <= query.limit as usize
            && (!self.bytes.is_empty() || self.eof)
            && query.offset.checked_add(self.bytes.len() as u64) == Some(self.next_offset)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentResponse {
    pub protocol: u32,
    pub request_id: u64,
    /// Worker clock sampled when preparing a reply with container evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_now: Option<DateTime<Utc>>,
    pub reply: AgentReply,
}

/// Evidence of execution is independent of a confirmed stop or fence.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Execution {
    NeverStarted,
    #[default]
    Unknown,
    Started,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentReply {
    Hello(Capabilities),
    Enrolled,
    Inventory(Inventory),
    /// Compact Inventory JSON, split only when it cannot fit a single frame.
    InventoryPage {
        snapshot: String,
        offset: u64,
        total: u64,
        #[serde(
            serialize_with = "payload::serialize",
            deserialize_with = "payload::inventory"
        )]
        #[schemars(with = "String", extend("contentEncoding" = "base64"))]
        bytes: Vec<u8>,
    },
    Launched {
        container: Container,
        evidence: AdmissionEvidence,
    },
    Observed(Container),
    Stopped {
        attempt: AttemptId,
        execution: Execution,
        oom_evidence: OomEvidence,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started_at: Option<DateTime<Utc>>,
        exit: Option<ExitStatus>,
    },
    Fenced {
        attempt: AttemptId,
        execution: Execution,
        oom_evidence: OomEvidence,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started_at: Option<DateTime<Utc>>,
        digest: String,
        /// A recorded exit survives removal. None means no known exit.
        exit: Option<ExitStatus>,
    },
    Logs(LogChunk),
    OutputManifest(OutputManifest),
    OutputChunk(OutputChunk),
    Artifact {
        present: bool,
    },
    Collected,
    /// Docker removal succeeded. Retry collection after resolving the filesystem error.
    OutputCleanupFailed {
        attempt: AttemptId,
        errno: Option<i32>,
    },
    NotFound,
    /// A literal secret matched a requested read. Never include match details.
    SecretWithheld,
    /// The worker could not durably confirm a Stop or Fence.
    StorageFull,
    Refused(PendingReason),
    Invalid,
}

/// Local diagnostic returned by `jobs worker`. No local paths or secret names.
/// A registered NVIDIA runtime alone is insufficient proof of usability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerStatus {
    #[serde(flatten)]
    pub capabilities: Capabilities,
    pub controller_id: Option<String>,
    pub cpu_count: Option<u32>,
    pub nvidia_runtime_registered: Option<bool>,
    pub nvidia_runtime: Option<bool>,
    pub evidence: AdmissionEvidence,
}
