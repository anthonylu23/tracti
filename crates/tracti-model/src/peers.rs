//! Finding, checking and listing the machines this one pulls from.
//!
//! Peers are managed on the machine that pulls them: these calls read the
//! local tailnet and `~/.ssh/config`, try SSH, and edit the local
//! `config.toml`. `tracti serve` does not serve them; over `--remote` they
//! answer `Forbidden`.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// What [`crate::TractiApi::discover_peers`] looks for.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DiscoverQuery {
    /// Try each online candidate over SSH (in parallel, a few seconds at
    /// most). Without it candidates come back unprobed.
    #[serde(default)]
    pub probe: bool,
    /// Also list tailnet nodes shared with you or tagged (not owned by your
    /// login), and offline nodes.
    #[serde(default)]
    pub all: bool,
}

/// Where a candidate was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CandidateSource {
    /// Already a `[[peers]]` entry in `config.toml`.
    Configured,
    /// A node on this machine's tailnet.
    Tailscale,
    /// A `Host` alias in `~/.ssh/config`.
    SshConfig,
}

/// A tailnet node, as this machine's Tailscale sees it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TailnetNode {
    /// MagicDNS name, without the trailing dot (`laptop.tail1234.ts.net`).
    pub dns_name: String,
    /// The node's own host name.
    pub host_name: String,
    pub os: String,
    pub online: bool,
    /// Owned by the same Tailscale login as this machine (and not tagged).
    pub owned: bool,
    #[serde(default)]
    pub tags: Vec<String>,
    /// The node runs Tailscale SSH (it advertises SSH host keys).
    pub tailscale_ssh: bool,
}

/// A machine this one could pull from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PeerCandidate {
    /// The SSH destination a `[[peers]]` entry would use (`ssh = …`).
    pub target: String,
    /// A short name to show: the machine name it reported, else the
    /// tailnet host name, else the target.
    pub label: String,
    pub sources: Vec<CandidateSource>,
    /// Already listed in `config.toml`.
    pub configured: bool,
    /// `command` of its `[[peers]]` entry, when configured with one.
    #[serde(default)]
    pub command: Option<String>,
    /// The tailnet node behind the target, when there is one.
    #[serde(default)]
    pub tailnet: Option<TailnetNode>,
    /// The SSH check, when one was asked for.
    #[serde(default)]
    pub probe: Option<Probe>,
}

/// The outcome of trying a peer over SSH.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProbeState {
    /// SSH works without a prompt and the peer's `tracti` answers in the
    /// same sync protocol: it can be pulled.
    Ready,
    /// The peer's `tracti` speaks another sync protocol: install the same
    /// version on both machines.
    Incompatible,
    /// SSH works but `tracti` is not on the peer's non-interactive `PATH`.
    NotInstalled,
    /// The peer refused every key offered (none without a passphrase, or
    /// none in the agent).
    NeedsKey,
    /// This machine has never connected to the peer and has no host key
    /// for it: run `ssh HOST` once.
    UnknownHostKey,
    /// Tailscale SSH asks for a browser sign-in (check mode).
    NeedsSignIn,
    /// The machine answers but nothing listens for SSH (Remote Login off,
    /// no `sshd`, no Tailscale SSH).
    NoSsh,
    /// Not reachable: asleep, offline, or the name does not resolve.
    Offline,
    /// Anything else; `detail` says what.
    Failed,
}

impl ProbeState {
    pub fn label(self) -> &'static str {
        match self {
            ProbeState::Ready => "ready",
            ProbeState::Incompatible => "incompatible",
            ProbeState::NotInstalled => "tracti not installed",
            ProbeState::NeedsKey => "needs a key",
            ProbeState::UnknownHostKey => "unknown host key",
            ProbeState::NeedsSignIn => "needs sign-in",
            ProbeState::NoSsh => "no SSH server",
            ProbeState::Offline => "offline",
            ProbeState::Failed => "failed",
        }
    }
}

/// What one SSH check found.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Probe {
    pub state: ProbeState,
    /// The name the peer records its usage under.
    #[serde(default)]
    pub machine: Option<String>,
    /// The peer's `tracti` version.
    #[serde(default)]
    pub version: Option<String>,
    /// The peer's sync protocol.
    #[serde(default)]
    pub protocol: Option<u32>,
    /// What went wrong, in a line (SSH's own message when there is one).
    #[serde(default)]
    pub detail: Option<String>,
    pub at: DateTime<Utc>,
}

/// A peer to check or add.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PeerInput {
    /// SSH destination: `host`, `user@host` or a `~/.ssh/config` alias.
    pub ssh: String,
    /// Command to run on the peer instead of the default `tracti sync export`.
    #[serde(default)]
    pub command: Option<String>,
}

/// A configured peer, by its SSH destination.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PeerKey {
    pub ssh: String,
}
