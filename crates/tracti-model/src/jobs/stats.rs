//! Queue accounting at the same millisecond precision as jobs.db.
use super::*;
use std::collections::BTreeMap;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct JobStatsQuery {
    pub since: Option<DateTime<Utc>>,
    /// Exclusive. Defaults to the orchestrator's current time.
    pub until: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct JobStats {
    pub since: Option<DateTime<Utc>>,
    pub until: DateTime<Utc>,
    pub projects: BTreeMap<String, JobTotals>,
    pub nodes: BTreeMap<String, JobTotals>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct JobTotals {
    pub jobs: BTreeMap<JobState, u64>,
    pub attempts: BTreeMap<AttemptState, u64>,
    pub queue_wait_ms: u64,
    #[serde(with = "decimal")]
    #[schemars(with = "String")]
    pub core_ms: u128,
    #[serde(with = "decimal")]
    #[schemars(with = "String")]
    pub memory_byte_ms: u128,
    #[serde(with = "decimal")]
    #[schemars(with = "String")]
    pub gpu_ms: u128,
    pub core_hours: f64,
    pub memory_gib_hours: f64,
    pub gpu_hours: f64,
}

// Byte-milliseconds routinely exceed JSON consumers' exact integer range.
mod decimal {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(value: &u128, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u128, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}
