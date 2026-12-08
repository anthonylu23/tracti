//! Tailscale helpers: this machine's tailnet name and caller identity.
//!
//! Uses the `tailscale` CLI (`status --json`, `whois --json`), which talks
//! to the local daemon. Every function returns `None` when Tailscale is not
//! installed or not running, so callers can fall back gracefully.

use serde::Deserialize;
use std::path::PathBuf;
use std::process::Command;

/// The `tailscale` CLI, if installed.
pub fn tailscale_bin() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("TRACTI_TAILSCALE") {
        return Some(PathBuf::from(p));
    }
    let candidates = [
        "/usr/bin/tailscale",
        "/usr/local/bin/tailscale",
        "/opt/homebrew/bin/tailscale",
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    ];
    if let Some(p) = candidates.iter().map(PathBuf::from).find(|p| p.exists()) {
        return Some(p);
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join("tailscale"))
            .find(|p| p.is_file())
    })
}

fn run_json(args: &[&str]) -> Option<serde_json::Value> {
    let out = Command::new(tailscale_bin()?).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

/// First label of a MagicDNS name: `box1.tail1234.ts.net.` → `box1`.
pub fn dns_label(dns_name: &str) -> Option<String> {
    let label = dns_name.trim_end_matches('.').split('.').next()?;
    (!label.is_empty()).then(|| label.to_string())
}

/// This node on the tailnet.
#[derive(Debug, Clone, PartialEq)]
pub struct SelfNode {
    /// MagicDNS label, used as the machine name.
    pub name: String,
    pub ips: Vec<std::net::IpAddr>,
    /// Login of the node's owner, e.g. `someone@github`.
    pub login: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StatusJson {
    #[serde(rename = "Self")]
    self_: Option<PeerJson>,
    #[serde(default)]
    user: std::collections::HashMap<String, ProfileJson>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PeerJson {
    #[serde(rename = "DNSName", default)]
    dns_name: String,
    #[serde(rename = "TailscaleIPs", default)]
    tailscale_ips: Vec<std::net::IpAddr>,
    #[serde(rename = "UserID", default)]
    user_id: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ProfileJson {
    #[serde(default)]
    login_name: String,
}

/// This machine's tailnet identity.
pub fn self_node() -> Option<SelfNode> {
    parse_status(run_json(&["status", "--json"])?)
}

fn parse_status(v: serde_json::Value) -> Option<SelfNode> {
    let st: StatusJson = serde_json::from_value(v).ok()?;
    let me = st.self_?;
    Some(SelfNode {
        name: dns_label(&me.dns_name)?,
        ips: me.tailscale_ips,
        login: st
            .user
            .get(&me.user_id.to_string())
            .map(|u| u.login_name.clone())
            .filter(|l| !l.is_empty()),
    })
}

/// Who is calling from a tailnet address.
#[derive(Debug, Clone, PartialEq)]
pub struct Caller {
    /// MagicDNS label of the calling node.
    pub machine: String,
    /// Login of the calling node's owner.
    pub login: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WhoisJson {
    node: WhoisNode,
    user_profile: Option<ProfileJson>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WhoisNode {
    #[serde(default)]
    name: String,
    #[serde(default)]
    computed_name: String,
}

/// Identify the tailnet node at `ip` (`None` if it is not a tailnet peer).
pub fn whois(ip: std::net::IpAddr) -> Option<Caller> {
    parse_whois(run_json(&["whois", "--json", &ip.to_string()])?)
}

fn parse_whois(v: serde_json::Value) -> Option<Caller> {
    let w: WhoisJson = serde_json::from_value(v).ok()?;
    let machine = dns_label(&w.node.name)
        .or_else(|| (!w.node.computed_name.is_empty()).then(|| w.node.computed_name.clone()))?;
    Some(Caller {
        machine,
        login: w
            .user_profile
            .map(|u| u.login_name)
            .filter(|l| !l.is_empty()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_status_and_whois() {
        let st = serde_json::json!({
            "Self": {"DNSName": "box.tail0.ts.net.", "TailscaleIPs": ["100.64.0.1"], "UserID": 7, "HostName": "Box (2)"},
            "User": {"7": {"ID": 7, "LoginName": "me@github"}}
        });
        let me = parse_status(st).unwrap();
        assert_eq!(me.name, "box");
        assert_eq!(me.login.as_deref(), Some("me@github"));
        assert_eq!(
            me.ips,
            vec!["100.64.0.1".parse::<std::net::IpAddr>().unwrap()]
        );

        let w = serde_json::json!({
            "Node": {"Name": "my-laptop-2.tail0.ts.net.", "ComputedName": "my-laptop-2", "Hostinfo": {"Hostname": "My Laptop (2)"}},
            "UserProfile": {"ID": 7, "LoginName": "me@github"},
            "CapMap": null
        });
        assert_eq!(
            parse_whois(w),
            Some(Caller {
                machine: "my-laptop-2".into(),
                login: Some("me@github".into())
            })
        );
    }
}
