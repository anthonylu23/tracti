//! Finding the machines this one could pull from, checking them over SSH,
//! and editing `[[peers]]` (see [`tracti_model::peers`]).
//!
//! Candidates come from three places: the configured peers, the nodes on
//! this machine's tailnet (`tailscale status`) and the `Host` aliases of
//! `~/.ssh/config`. One machine found in several places is one candidate:
//! an alias or configured destination that names a tailnet node is matched
//! to it. Nothing is announced or listened for; probing is a real,
//! non-interactive SSH attempt, made only when asked.

pub mod config_edit;
pub mod probe;
pub mod ssh;
pub mod ssh_config;

use crate::config::PeerConfig;
use crate::tailnet::{self, Tailnet};
use ssh_config::SshHost;
use std::ffi::OsStr;
use std::time::Duration;
use tracti_model::api::ApiResult;
use tracti_model::{
    ApiError, CandidateSource, DiscoverQuery, PeerCandidate, PeerInput, Probe, ProbeState,
    TailnetNode,
};

/// Operating systems `tracti` cannot run on: their nodes are never listed.
const NO_TRACTI_OS: [&str; 3] = ["ios", "android", "tvos"];

/// SSH hosts that are code forges, not machines: their aliases are skipped.
const FORGES: [&str; 6] = [
    "github.com",
    "gitlab.com",
    "bitbucket.org",
    "codeberg.org",
    "ssh.dev.azure.com",
    "vs-ssh.visualstudio.com",
];

/// Everything discovery found, before merging.
#[derive(Debug, Clone, Default)]
pub struct Found {
    pub configured: Vec<PeerConfig>,
    pub tailnet: Option<Tailnet>,
    pub ssh_hosts: Vec<SshHost>,
    /// Names of this machine (its host name), never a candidate.
    pub me: Vec<String>,
}

/// A candidate while it is being built: the host names its destination
/// reaches, and whether one of them is a MagicDNS name.
#[derive(Debug, Clone)]
struct Building {
    c: PeerCandidate,
    hosts: Vec<String>,
    magic: bool,
}

/// The host of an SSH destination: `user@host` → `host`, lowercased.
fn host_of(target: &str) -> String {
    target
        .rsplit_once('@')
        .map_or(target, |(_, h)| h)
        .to_ascii_lowercase()
}

fn node_names(n: &TailnetNode) -> (Vec<String>, Vec<String>) {
    let dns = n.dns_name.to_ascii_lowercase();
    let magic = vec![dns.clone(), tailnet::dns_label(&dns).unwrap_or_default()];
    let mut all = magic.clone();
    if !n.host_name.is_empty() {
        all.push(n.host_name.to_ascii_lowercase());
    }
    (magic, all)
}

fn is_forge(h: &SshHost) -> bool {
    h.user.as_deref() == Some("git")
        || [Some(h.alias.as_str()), h.hostname.as_deref()]
            .into_iter()
            .flatten()
            .any(|n| {
                let n = n.to_ascii_lowercase();
                FORGES
                    .iter()
                    .any(|f| n == *f || n.ends_with(&format!(".{f}")))
            })
}

fn is_me(hosts: &[String], found: &Found) -> bool {
    let mut me: Vec<String> = found.me.iter().map(|m| m.to_ascii_lowercase()).collect();
    me.extend(["localhost".into(), "127.0.0.1".into(), "::1".into()]);
    if let Some(t) = &found.tailnet {
        let dns = t.me.to_ascii_lowercase();
        me.extend(tailnet::dns_label(&dns));
        me.push(dns);
    }
    hosts.iter().any(|h| me.contains(h))
}

/// One candidate per machine, configured peers first. `all` keeps tailnet
/// nodes that are shared, tagged or offline.
fn merge(found: &Found, all: bool) -> Vec<Building> {
    let mut out: Vec<Building> = Vec::new();
    for p in &found.configured {
        if out.iter().any(|b| b.c.target == p.ssh) {
            continue;
        }
        out.push(Building {
            c: PeerCandidate {
                target: p.ssh.clone(),
                label: p.ssh.clone(),
                sources: vec![CandidateSource::Configured],
                configured: true,
                command: p.command.clone(),
                tailnet: None,
                probe: None,
            },
            hosts: vec![host_of(&p.ssh)],
            magic: false,
        });
    }
    for h in &found.ssh_hosts {
        let mut hosts = vec![h.alias.to_ascii_lowercase()];
        hosts.extend(h.hostname.as_deref().map(str::to_ascii_lowercase));
        // A configured alias, or a configured `user@alias` (ssh applies
        // the alias's settings to it): the same machine.
        if let Some(b) = out
            .iter_mut()
            .find(|b| b.c.target == h.alias || b.hosts.first() == hosts.first())
        {
            b.c.sources.push(CandidateSource::SshConfig);
            b.hosts.extend(hosts);
            continue;
        }
        if is_forge(h) || is_me(&hosts, found) {
            continue;
        }
        out.push(Building {
            c: PeerCandidate {
                target: h.alias.clone(),
                label: h.alias.clone(),
                sources: vec![CandidateSource::SshConfig],
                configured: false,
                command: None,
                tailnet: None,
                probe: None,
            },
            hosts,
            magic: false,
        });
    }
    for n in found.tailnet.iter().flat_map(|t| &t.nodes) {
        if NO_TRACTI_OS.contains(&n.os.to_ascii_lowercase().as_str()) {
            continue;
        }
        let (magic, names) = node_names(n);
        let label = tailnet::dns_label(&n.dns_name).unwrap_or_else(|| n.dns_name.clone());
        let mut matched = false;
        for b in out.iter_mut().filter(|b| b.c.tailnet.is_none()) {
            if b.hosts.iter().any(|h| names.contains(h)) {
                b.c.sources.push(CandidateSource::Tailscale);
                b.c.tailnet = Some(n.clone());
                b.magic = b.hosts.iter().any(|h| magic.contains(h));
                b.c.label = label.clone();
                matched = true;
            }
        }
        if matched || !(all || (n.owned && n.online)) {
            continue;
        }
        out.push(Building {
            c: PeerCandidate {
                target: n.dns_name.clone(),
                label,
                sources: vec![CandidateSource::Tailscale],
                configured: false,
                command: None,
                tailnet: Some(n.clone()),
                probe: None,
            },
            hosts: magic,
            magic: true,
        });
    }
    // Aliases that turned out to be shared or offline tailnet nodes are
    // kept: the user named them.
    out
}

/// Probe every candidate at once. A node the tailnet reports offline is
/// not tried.
fn probe_all(program: &OsStr, cands: &mut [Building], timeout: Duration) {
    std::thread::scope(|scope| {
        for b in cands.iter_mut() {
            if b.c.tailnet.as_ref().is_some_and(|n| !n.online) {
                b.c.probe = Some(Probe {
                    state: ProbeState::Offline,
                    machine: None,
                    version: None,
                    protocol: None,
                    detail: Some("offline on the tailnet".into()),
                    at: chrono::Utc::now(),
                });
                continue;
            }
            scope.spawn(move || {
                let peer = PeerConfig {
                    ssh: b.c.target.clone(),
                    command: b.c.command.clone(),
                };
                let p = probe::probe(program, &peer, b.magic, timeout);
                if let Some(m) = &p.machine {
                    b.c.label = m.clone();
                }
                b.c.probe = Some(p);
            });
        }
    });
}

fn rank(c: &PeerCandidate) -> (bool, u8, String) {
    let state = match c.probe.as_ref().map(|p| p.state) {
        Some(ProbeState::Ready) => 0,
        None => 1,
        Some(ProbeState::Offline | ProbeState::NoSsh) => 3,
        Some(_) => 2,
    };
    (!c.configured, state, c.label.to_ascii_lowercase())
}

/// Merge what was found and probe it when asked.
pub fn discover(
    found: &Found,
    q: &DiscoverQuery,
    program: &OsStr,
    timeout: Duration,
) -> Vec<PeerCandidate> {
    let mut cands = merge(found, q.all);
    if q.probe {
        probe_all(program, &mut cands, timeout);
    }
    let mut out: Vec<PeerCandidate> = cands.into_iter().map(|b| b.c).collect();
    out.sort_by_key(rank);
    out
}

/// Probe one destination (configured or not), matched with the tailnet
/// and `~/.ssh/config` like a discovered one.
pub fn probe_one(found: &Found, peer: &PeerConfig, program: &OsStr, timeout: Duration) -> Probe {
    let only = Found {
        configured: vec![peer.clone()],
        tailnet: found.tailnet.clone(),
        ssh_hosts: found
            .ssh_hosts
            .iter()
            .filter(|h| h.alias == peer.ssh)
            .cloned()
            .collect(),
        me: Vec::new(),
    };
    let mut cands = merge(&only, false);
    cands.truncate(1);
    probe_all(program, &mut cands, timeout);
    cands
        .pop()
        .and_then(|b| b.c.probe)
        .expect("one candidate, probed")
}

/// Look around: the tailnet and `~/.ssh/config` (each alias resolved with
/// `ssh -G`). `ssh_aliases`: only these aliases (all when `None`).
pub fn gather(
    configured: Vec<PeerConfig>,
    home: &std::path::Path,
    program: &OsStr,
    hostname: &str,
    ssh_aliases: Option<&[&str]>,
) -> Found {
    let aliases = ssh_config::aliases(home);
    let ssh_hosts = aliases
        .iter()
        .filter(|a| ssh_aliases.is_none_or(|only| only.contains(&a.as_str())))
        .map(|a| ssh_config::resolve(program, a))
        .collect();
    Found {
        configured,
        tailnet: tailnet::tailnet(),
        ssh_hosts,
        me: vec![hostname.to_string()],
    }
}

impl crate::Engine {
    /// The config file peers are edited in.
    pub(crate) fn config_file(&self) -> ApiResult<&std::path::Path> {
        self.config_path().ok_or_else(|| {
            ApiError::unavailable("no config file: cannot determine the home directory")
        })
    }

    /// The configured peers as the file says now (it may have changed
    /// since this engine opened), and what is around. `alias`: resolve only
    /// that `~/.ssh/config` alias.
    pub(crate) fn peers_found(&self, alias: Option<&str>) -> ApiResult<Found> {
        let configured = match self.config_path() {
            Some(p) => {
                crate::Config::load(p)
                    .map_err(|e| ApiError::invalid(format!("{e:#}")))?
                    .peers
            }
            None => Vec::new(),
        };
        let only = alias.map(|a| [a]);
        Ok(gather(
            configured,
            &self.roots().home,
            &ssh::ssh_program(),
            self.hostname(),
            only.as_ref().map(|o| &o[..]),
        ))
    }
}

/// A [`PeerInput`] as config: trimmed, with an empty command as none.
pub(crate) fn peer_config(p: &PeerInput) -> ApiResult<PeerConfig> {
    let ssh = p.ssh.trim();
    if ssh.is_empty() {
        return Err(ApiError::invalid("no SSH destination given"));
    }
    Ok(PeerConfig {
        ssh: ssh.to_string(),
        command: p
            .command
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(String::from),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(dns: &str, host: &str, os: &str, online: bool, owned: bool) -> TailnetNode {
        TailnetNode {
            dns_name: dns.into(),
            host_name: host.into(),
            os: os.into(),
            online,
            owned,
            tags: Vec::new(),
            tailscale_ssh: false,
        }
    }

    fn alias(a: &str, host: &str, user: &str) -> SshHost {
        SshHost {
            alias: a.into(),
            hostname: Some(host.into()),
            user: Some(user.into()),
        }
    }

    fn found() -> Found {
        Found {
            configured: vec![
                PeerConfig {
                    ssh: "me@desktop".into(),
                    command: None,
                },
                PeerConfig {
                    ssh: "mac".into(),
                    command: Some("/opt/tracti sync export".into()),
                },
            ],
            tailnet: Some(Tailnet {
                me: "box.tail0.ts.net".into(),
                nodes: vec![
                    node("desktop.tail0.ts.net", "desktop", "linux", true, true),
                    node(
                        "macbook.tail0.ts.net",
                        "Anthonys-MacBook",
                        "macOS",
                        true,
                        true,
                    ),
                    node("gpu.tail0.ts.net", "gpu", "linux", true, true),
                    node("sleepy.tail0.ts.net", "sleepy", "linux", false, true),
                    node("friend.other.ts.net", "friend", "linux", true, false),
                    node("phone.tail0.ts.net", "localhost", "iOS", true, true),
                ],
            }),
            ssh_hosts: vec![
                alias("mac", "macbook.tail0.ts.net", "me"),
                alias("github.com", "github.com", "git"),
                alias("work", "work.example.com", "me"),
                alias("self", "box", "me"),
                alias("desktop", "desktop", "me"),
            ],
            me: vec!["box".into()],
        }
    }

    fn targets(c: &[Building]) -> Vec<&str> {
        c.iter().map(|b| b.c.target.as_str()).collect()
    }

    #[test]
    fn one_candidate_per_machine() {
        let c = merge(&found(), false);
        assert_eq!(
            targets(&c),
            ["me@desktop", "mac", "work", "gpu.tail0.ts.net"]
        );
        // A configured user@host, with the alias it goes through, matched
        // to its tailnet node by name.
        assert_eq!(
            c[0].c.sources,
            [
                CandidateSource::Configured,
                CandidateSource::SshConfig,
                CandidateSource::Tailscale
            ]
        );
        assert_eq!(c[0].c.label, "desktop");
        assert!(c[0].magic);
        // A configured alias, resolved through ~/.ssh/config to a node.
        assert_eq!(
            c[1].c.sources,
            [
                CandidateSource::Configured,
                CandidateSource::SshConfig,
                CandidateSource::Tailscale
            ]
        );
        assert_eq!(c[1].c.command.as_deref(), Some("/opt/tracti sync export"));
        assert_eq!(
            c[1].c.tailnet.as_ref().unwrap().host_name,
            "Anthonys-MacBook"
        );
        assert!(c[1].magic);
        // An alias not on the tailnet: not trusted as one.
        assert!(c[2].c.tailnet.is_none() && !c[2].magic);
        assert_eq!(c[3].c.label, "gpu");
        assert!(c[3].magic && !c[3].c.configured);
    }

    #[test]
    fn all_adds_shared_and_offline_nodes() {
        let c = merge(&found(), true);
        assert_eq!(
            targets(&c),
            [
                "me@desktop",
                "mac",
                "work",
                "gpu.tail0.ts.net",
                "sleepy.tail0.ts.net",
                "friend.other.ts.net"
            ]
        );
    }

    #[test]
    fn matches_by_host_name_without_trusting_it() {
        let f = Found {
            configured: vec![PeerConfig {
                ssh: "you@Anthonys-MacBook".into(),
                command: None,
            }],
            ..found()
        };
        let c = merge(&f, false);
        assert_eq!(c[0].c.label, "macbook");
        // The OS host name may resolve on the LAN, not through MagicDNS.
        assert!(!c[0].magic);
    }

    #[test]
    fn offline_nodes_are_not_tried() {
        let f = Found {
            configured: vec![PeerConfig {
                ssh: "sleepy".into(),
                command: None,
            }],
            ssh_hosts: Vec::new(),
            ..found()
        };
        // `false` as the program would fail if it were run.
        let p = probe_one(
            &f,
            &f.configured[0],
            OsStr::new("false"),
            Duration::from_secs(1),
        );
        assert_eq!(p.state, ProbeState::Offline);
        assert_eq!(p.detail.as_deref(), Some("offline on the tailnet"));
    }

    #[test]
    fn ranks_configured_then_ready() {
        let mut found = found();
        found.tailnet = None;
        found.ssh_hosts.clear();
        let q = DiscoverQuery::default();
        let c = discover(&found, &q, OsStr::new("false"), Duration::from_secs(1));
        assert_eq!(
            c.iter().map(|c| c.target.as_str()).collect::<Vec<_>>(),
            ["mac", "me@desktop"]
        );
        assert!(c.iter().all(|c| c.probe.is_none()));
    }
}
