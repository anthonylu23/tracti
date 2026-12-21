//! User input. Job files and the API share one strict vocabulary.
use crate::{ApiError, api::ApiResult};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobSpec {
    pub name: String,
    pub project: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub image: String,
    #[serde(default)]
    pub source: Source,
    pub command: Vec<String>,
    #[serde(default)]
    pub env: Environment,
    #[serde(default)]
    pub secrets: Vec<SecretName>,
    pub resources: Resources,
    #[serde(default)]
    pub placement: Placement,
    #[serde(default)]
    pub priority: Priority,
    #[serde(default)]
    pub volumes: Vec<Volume>,
    #[serde(default = "outputs")]
    pub outputs: String,
    #[serde(default)]
    pub network: Network,
    /// Seconds between termination and forced stop.
    #[serde(default = "grace_period")]
    pub grace_period: u32,
}

fn outputs() -> String {
    "/outputs".into()
}
pub const MAX_GRACE_SECONDS: u32 = 300;

fn grace_period() -> u32 {
    30
}
pub(super) fn read_only() -> bool {
    true
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Source {
    pub mode: SourceMode,
    pub include: Vec<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SourceMode {
    #[default]
    Worktree,
    Head,
    None,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Placement {
    pub nodes: Vec<String>,
}

#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    High,
    #[default]
    Normal,
    Low,
    Idle,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Network {
    #[default]
    On,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Volume {
    pub name: String,
    pub target: String,
    #[serde(default = "read_only")]
    pub read_only: bool,
}

/// All sizes in bytes. Burst relaxes only the CPU ceiling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    pub cpus: u32,
    #[serde(deserialize_with = "bytes")]
    pub memory: u64,
    /// Defaults to a quarter of memory capped at 2 GiB.
    #[serde(default, deserialize_with = "optional_bytes")]
    pub shm: Option<u64>,
    #[serde(default)]
    pub gpus: u32,
    #[serde(default)]
    pub burst: bool,
    #[serde(default, deserialize_with = "bytes")]
    pub min_free_vram: u64,
}

// The wire representation is always numeric. Accept common binary units
// on input so a job file can say 8GiB without rounding via floating point.
#[derive(Deserialize)]
struct Size(#[serde(deserialize_with = "bytes")] u64);

fn bytes<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    struct Bytes;
    impl serde::de::Visitor<'_> for Bytes {
        type Value = u64;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("bytes or an integer with a binary size suffix")
        }

        fn visit_u64<E>(self, n: u64) -> Result<u64, E> {
            Ok(n)
        }

        fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<u64, E> {
            let (n, unit) = text.split_at(
                text.find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(text.len()),
            );
            let scale = match unit {
                "" | "B" => 1,
                "Ki" | "KiB" => 1 << 10,
                "Mi" | "MiB" => 1 << 20,
                "Gi" | "GiB" => 1 << 30,
                "Ti" | "TiB" => 1 << 40,
                _ => return Err(E::custom("unknown size unit")),
            };
            n.parse::<u64>()
                .ok()
                .and_then(|n| n.checked_mul(scale))
                .ok_or_else(|| E::custom("invalid size"))
        }
    }
    d.deserialize_any(Bytes)
}

fn optional_bytes<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    Ok(Option::<Size>::deserialize(d)?.map(|size| size.0))
}

impl Resources {
    /// Accept the same binary units in CLI overrides and job files.
    pub fn parse_size(text: &str) -> Result<u64, String> {
        bytes(serde::de::value::StrDeserializer::<serde::de::value::Error>::new(text))
            .map_err(|e| e.to_string())
    }

    pub fn shm_bytes(&self) -> u64 {
        self.shm.unwrap_or_else(|| (self.memory / 4).min(2 << 30))
    }
}

fn variable(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// A reference to a worker-local secret. Assignments and paths are invalid.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String")]
pub struct SecretName(String);

impl TryFrom<String> for SecretName {
    type Error = &'static str;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        if variable(&name) {
            Ok(Self(name))
        } else {
            Err("expected a secret name")
        }
    }
}

impl SecretName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Public, serialized parameters only. Reject common credential variables at
/// construction, before an invalid environment can be serialized or logged.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "BTreeMap<String, String>")]
pub struct Environment(BTreeMap<String, String>);

impl Environment {
    pub fn values(&self) -> &BTreeMap<String, String> {
        &self.0
    }
}

impl TryFrom<BTreeMap<String, String>> for Environment {
    type Error = String;

    fn try_from(vars: BTreeMap<String, String>) -> Result<Self, Self::Error> {
        for (name, value) in &vars {
            if !variable(name) || value.contains('\0') {
                return Err("env: invalid environment variable".into());
            }
            let upper = name.to_ascii_uppercase();
            // Match whole credential names or suffixes on a word boundary.
            // TOKEN and KEY alone occur throughout public compute settings.
            let credential = [
                "API_KEY",
                "ACCESS_KEY",
                "PRIVATE_KEY",
                "SECRET_KEY",
                "PASSWORD",
                "PASSWD",
                "SECRET",
                "TOKEN",
                "SESSION_COOKIE",
                "CREDENTIALS",
                "CREDENTIAL",
                "AUTH_CONFIG",
            ]
            .iter()
            .any(|key| {
                upper
                    .strip_suffix(key)
                    .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('_'))
            });
            if credential
                || matches!(upper.as_str(), "AUTH" | "COOKIE")
                || ["sk-", "ghp_", "hf_", "Bearer ", "-----BEGIN "]
                    .iter()
                    .any(|p| value.starts_with(p))
            {
                return Err(format!("env.{name}: credential detected, use secrets"));
            }
        }
        Ok(Self(vars))
    }
}

pub fn valid_node_name(name: &str) -> bool {
    name.len() <= super::MAX_IDENTIFIER_BYTES && valid_name(name)
}

pub fn valid_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

fn relative(path: &str) -> bool {
    !path.contains(['\0', '\\', '*', '?', '[', ']'])
        && path
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".." | ".git"))
}

fn overlaps(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b).is_some_and(|s| s.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|s| s.starts_with('/'))
}

impl JobSpec {
    /// Report all semantic errors in one pass. Never quote user values.
    pub fn validate(&self) -> ApiResult<()> {
        let mut errors = Vec::new();
        let mut check = |valid: bool, field: &str, why: &str| {
            if !valid {
                errors.push(format!("{field}: {why}"));
            }
        };
        check(!self.name.trim().is_empty(), "name", "required");
        check(
            self.project.as_ref().is_none_or(|p| !p.trim().is_empty()),
            "project",
            "empty",
        );
        for (i, tag) in self.tags.iter().enumerate() {
            check(!tag.trim().is_empty(), &format!("tags[{i}]"), "empty");
        }
        check(
            !self.image.is_empty()
                && !self.image.starts_with('-')
                && !self.image.contains(char::is_whitespace)
                && !self.image.contains('\0'),
            "image",
            "expected image reference",
        );
        check(
            self.command.first().is_some_and(|s| !s.trim().is_empty()),
            "command",
            "expected argv",
        );
        for (i, arg) in self.command.iter().enumerate() {
            check(
                !arg.contains('\0'),
                &format!("command[{i}]"),
                "contains NUL",
            );
        }
        check(
            self.source.mode == SourceMode::Worktree || self.source.include.is_empty(),
            "source.include",
            "requires worktree mode",
        );
        for (i, path) in self.source.include.iter().enumerate() {
            check(
                relative(path),
                &format!("source.include[{i}]"),
                "expected explicit relative path",
            );
        }
        let mut seen = BTreeSet::new();
        for (i, name) in self.secrets.iter().enumerate() {
            check(
                seen.insert(name),
                &format!("secrets[{i}]"),
                "duplicate name",
            );
            check(
                !self.env.values().contains_key(name.as_str()),
                &format!("secrets[{i}]"),
                "also in env",
            );
        }
        check(
            self.grace_period <= MAX_GRACE_SECONDS,
            "grace_period",
            "maximum is 300 seconds",
        );
        let r = &self.resources;
        check(r.cpus > 0, "resources.cpus", "must be positive");
        check(r.memory > 0, "resources.memory", "must be positive");
        check(
            r.shm_bytes() > 0 && r.shm_bytes() < r.memory,
            "resources.shm",
            "must be positive and below memory",
        );
        check(
            r.gpus > 0 || r.min_free_vram == 0,
            "resources.min_free_vram",
            "requires GPUs",
        );
        for (i, node) in self.placement.nodes.iter().enumerate() {
            check(
                valid_node_name(node),
                &format!("placement.nodes[{i}]"),
                "invalid node",
            );
        }
        let mut mounts = vec![String::from("/work"), String::from("/run/secrets")];
        let mut target = |path: &str| {
            let valid = path.strip_prefix('/').is_some_and(relative)
                && !mounts.iter().any(|p| overlaps(path, p));
            if valid {
                mounts.push(path.to_owned());
            }
            valid
        };
        check(
            target(&self.outputs),
            "outputs",
            "invalid or overlapping mount",
        );
        for (i, volume) in self.volumes.iter().enumerate() {
            check(
                valid_name(&volume.name),
                &format!("volumes[{i}].name"),
                "expected logical name",
            );
            check(
                target(&volume.target),
                &format!("volumes[{i}].target"),
                "invalid or overlapping mount",
            );
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(ApiError::invalid(errors.join(", ")))
        }
    }
}
