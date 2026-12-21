//! User configuration (`~/.config/tracti/config.toml`) and default paths.
//!
//! ```toml
//! [machine]
//! name = "box1"                 # default: hostname
//!
//! [privacy]
//! session_titles = true         # store AI/user session titles (derived from prompts)
//!
//! [[rules]]                     # map directories to projects; first match wins
//! path = "~/work/myproj"        # glob; also matches everything below
//! project = "github.com/me/my-project"
//! name = "myproj"               # optional display name
//!
//! [accounts."claude:fa5e…"]     # "<provider>:<account id>"
//! label = "personal"
//!
//! [pricing]
//! auto_refresh = true                 # check models.dev hourly
//! file = "~/.config/tracti/pricing.toml"   # optional overrides, same format as pricing/*.toml
//!
//! [[peers]]                     # machines to pull usage from, over SSH
//! ssh = "you@box2"              # ssh destination
//!
//! [meters]                      # polling the providers' plan-usage endpoints
//! claude = true                 # with ~/.claude/.credentials.json, if present
//! codex = true                  # with ~/.codex/auth.json, if present
//! min_interval_secs = 300       # skip when the newest reading is younger
//! ```

use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub machine: MachineConfig,
    #[serde(default)]
    pub privacy: PrivacyConfig,
    #[serde(default)]
    pub rules: Vec<RuleConfig>,
    #[serde(default)]
    pub accounts: BTreeMap<String, AccountConfig>,
    #[serde(default)]
    pub pricing: PricingConfig,
    #[serde(default)]
    pub peers: Vec<PeerConfig>,
    #[serde(default)]
    pub serve: ServeConfig,
    #[serde(default)]
    pub meters: MetersConfig,
}

/// `[meters]`: polling the providers' plan-usage endpoints. A machine
/// polls an account only if it holds that account's credentials and the
/// newest reading of it (from any machine) is older than
/// `min_interval_secs`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetersConfig {
    #[serde(default = "yes")]
    pub claude: bool,
    #[serde(default = "yes")]
    pub codex: bool,
    /// Run `agy usage --json` for Antigravity's quota.
    #[serde(default = "yes")]
    pub antigravity: bool,
    #[serde(default = "default_meter_interval")]
    pub min_interval_secs: u64,
}

impl Default for MetersConfig {
    fn default() -> Self {
        MetersConfig {
            claude: true,
            codex: true,
            antigravity: true,
            min_interval_secs: default_meter_interval(),
        }
    }
}

fn default_meter_interval() -> u64 {
    300
}

/// `[[peers]]`: another machine whose usage this one pulls (over SSH).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerConfig {
    /// SSH destination, e.g. `you@box2` or a `~/.ssh/config` host.
    pub ssh: String,
    /// Command run there (default: `tracti sync export`, with `~/.cargo/bin`,
    /// `~/.local/bin` and Homebrew on the PATH).
    pub command: Option<String>,
}

/// `[serve]`: how `tracti serve` listens.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServeConfig {
    /// Addresses to listen on (default: this machine's tailnet addresses
    /// and 127.0.0.1, port 7878).
    #[serde(default)]
    pub listen: Vec<String>,
    /// Tailscale logins allowed to call it (default: this node's owner).
    #[serde(default)]
    pub allow_logins: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MachineConfig {
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrivacyConfig {
    #[serde(default = "yes")]
    pub session_titles: bool,
}

impl Default for PrivacyConfig {
    fn default() -> Self {
        PrivacyConfig {
            session_titles: true,
        }
    }
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleConfig {
    pub path: String,
    pub project: String,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountConfig {
    pub label: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PricingConfig {
    pub file: Option<String>,
    #[serde(default = "yes")]
    pub auto_refresh: bool,
}

impl Default for PricingConfig {
    fn default() -> Self {
        Self {
            file: None,
            auto_refresh: true,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }
}

/// Expand a leading `~/`.
pub fn expand_home(p: &str, home: &Path) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(p),
    }
}

fn xdg(var: &str, fallback: &[&str]) -> Option<PathBuf> {
    if let Some(v) = std::env::var_os(var).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    let mut p = dirs::home_dir()?;
    for part in fallback {
        p.push(part);
    }
    Some(p)
}

/// `$TRACTI_CONFIG`, else `$XDG_CONFIG_HOME/tracti/config.toml`, else `~/.config/tracti/config.toml`
/// (the same on macOS, as for most command-line tools).
pub fn default_config_path() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("TRACTI_CONFIG").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    Some(
        xdg("XDG_CONFIG_HOME", &[".config"])?
            .join("tracti")
            .join("config.toml"),
    )
}

/// `$TRACTI_DB`, else `$XDG_DATA_HOME/tracti/tracti.db`, else `~/.local/share/tracti/tracti.db`.
pub fn default_db_path() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("TRACTI_DB").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    Some(
        xdg("XDG_DATA_HOME", &[".local", "share"])?
            .join("tracti")
            .join("tracti.db"),
    )
}

/// The launch spool next to a database: `tracti hook session-start` appends one
/// JSON line ([`tracti_model::SessionLaunch`]) per session start, and scans
/// ingest it.
pub fn launch_spool_path(db: &Path) -> PathBuf {
    db.with_file_name(LAUNCH_SPOOL)
}

/// File name of the launch spool.
pub const LAUNCH_SPOOL: &str = "launches.jsonl";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_example_and_rejects_typos() {
        let c: Config = toml::from_str(
            r#"
            [machine]
            name = "box1"
            [privacy]
            session_titles = false
            [[rules]]
            path = "~/.local/share/myproj"
            project = "github.com/me/myproj"
            name = "myproj"
            [accounts."claude:abc"]
            label = "personal"
            [pricing]
            file = "~/p.toml"
            "#,
        )
        .unwrap();
        assert_eq!(c.machine.name.as_deref(), Some("box1"));
        assert!(!c.privacy.session_titles);
        assert_eq!(c.rules.len(), 1);
        assert_eq!(c.accounts["claude:abc"].label.as_deref(), Some("personal"));
        assert!(toml::from_str::<Config>("[machine]\nnmae = \"x\"\n").is_err());
        assert!(Config::default().privacy.session_titles);
    }
}
