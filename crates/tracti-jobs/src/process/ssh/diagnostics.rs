//! Best-effort explanations for an explicit enrollment or probe. No
//! diagnostic influences routing, retry, fencing or loss classification.
use super::*;
use std::net::{IpAddr, SocketAddr};

fn address_class(ip: IpAddr) -> &'static str {
    match ip.to_canonical() {
        ip if ip.is_loopback() => "loopback",
        IpAddr::V4(v4) if v4.is_private() => "private IPv4",
        IpAddr::V4(v4) if v4.is_link_local() => "link-local IPv4",
        IpAddr::V4(v4) if v4.octets()[0] == 100 && (64..128).contains(&v4.octets()[1]) => {
            "shared IPv4"
        }
        IpAddr::V4(_) => "IPv4",
        IpAddr::V6(v6) if v6.is_unique_local() => "private IPv6",
        IpAddr::V6(v6) if v6.is_unicast_link_local() => "link-local IPv6",
        IpAddr::V6(_) => "IPv6",
    }
}

fn peer_ssh(status: &serde_json::Value, addresses: &[SocketAddr]) -> Option<bool> {
    // A bare DNS label can also yield LAN addresses. Only make a claim
    // when every possible address belongs to the very same peer.
    if addresses.is_empty() {
        return None;
    }
    let mut peers = status["Peer"].as_object()?.values().filter(|peer| {
        peer["TailscaleIPs"].as_array().is_some_and(|ips| {
            addresses.iter().all(|addr| {
                ips.iter().any(|v| {
                    v.as_str()
                        .and_then(|s| s.parse::<IpAddr>().ok())
                        .is_some_and(|ip| ip.to_canonical() == addr.ip().to_canonical())
                })
            })
        })
    });
    let peer = peers.next()?;
    if peers.next().is_some() {
        return None;
    }
    Some(peer["sshHostKeys"].as_array().is_some_and(|keys| {
        keys.iter()
            .any(|k| k.as_str().is_some_and(|s| !s.trim().is_empty()))
    }))
}

fn classify(destination: &str, stderr: &[u8], class: &str) -> Option<String> {
    let host = destination.split_once('@')?.1;
    if probe::host_key_failure(stderr, host) {
        return Some("SSH host key changed. Verify it independently before reconnecting".into());
    }
    let text = std::str::from_utf8(stderr).ok()?;
    let mut lines = text.lines().rev();
    let last = lines.next()?;
    if last == "Host key verification failed."
        && let Some(previous) = lines.next()
        && previous.starts_with("No ")
        && previous.ends_with(&format!(
            " host key is known for {host} and you have requested strict checking."
        ))
    {
        return Some(
            "SSH host key is not known under this exact name. Verify the known_hosts entry".into(),
        );
    }
    if last.starts_with(&format!("ssh: Could not resolve hostname {host}:")) {
        return Some("SSH destination name does not resolve".into());
    }
    if last.starts_with(&format!("{destination}: Permission denied"))
        || last.starts_with("Permission denied (")
    {
        return Some("SSH authentication was refused".into());
    }
    let reason = last.strip_prefix(&format!("ssh: connect to host {host} port 22: "))?;
    let kind = match reason {
        "No route to host" | "Network is unreachable" | "Host is unreachable" => {
            "no route to worker"
        }
        "Connection refused" => "connection refused",
        "Connection timed out" | "Operation timed out" => "connection timed out",
        _ => return None,
    };
    Some(format!("SSH {kind} ({class} address)"))
}

impl Endpoint {
    pub(super) fn describe(
        &self,
        frame: &Frame,
        state: &ExchangeState<'_>,
        result: &Reply,
        info: &mut NodeProbe,
    ) {
        if !frame.hello && result.is_ok() {
            return;
        }
        let Some((_, host)) = self.destination.split_once('@') else {
            return;
        };
        let end = Instant::now() + Duration::from_secs(1);
        let addresses = probe::destination(host, end).unwrap_or_default();
        let peer = tracti_tailnet::tailscale_bin().and_then(|program| {
            if addresses.is_empty() || self.shutdown.is_stopped() {
                return None;
            }
            let lookup = tracti_tailnet::Lookup::default();
            let status = lookup.read(&program, &["status", "--json"], end, || {
                if self.shutdown.is_stopped() {
                    lookup.stop();
                }
            })?;
            peer_ssh(&status, &addresses)
        });
        info.tailscale_ssh = peer == Some(true);
        if result.is_ok() {
            return;
        }
        let class = if peer.is_some() {
            "tailnet"
        } else if let Some(first) = addresses.first() {
            let class = address_class(first.ip());
            if addresses.iter().all(|a| address_class(a.ip()) == class) {
                class
            } else {
                "mixed"
            }
        } else {
            "unconfirmed"
        };
        info.diagnostic = match state.status.and_then(|s| s.code()) {
            Some(255) => classify(&self.destination, &state.diagnostics, class),
            Some(_) => Some(NodeProbe::AGENT_ERROR.into()),
            None if Instant::now() >= frame.deadline => Some(format!(
                "SSH worker did not answer before timeout ({class} address)"
            )),
            None => None,
        };
    }
}

#[test]
fn mixed_dns_is_not_enough_for_an_ssh_advisory() {
    let status = serde_json::json!({"Peer":{"one":{"TailscaleIPs":["100.64.0.1","fd7a:115c:a1e0::1"],"sshHostKeys":["ssh-ed25519 synthetic"]}}});
    let ips =
        ["100.64.0.1:22", "[fd7a:115c:a1e0::1]:22", "192.168.0.3:22"].map(|s| s.parse().unwrap());
    assert_eq!(peer_ssh(&status, &ips[..2]), Some(true));
    assert_eq!(peer_ssh(&status, &ips), None);
    assert_eq!(peer_ssh(&status, &ips[2..]), None);
    assert_eq!(address_class(ips[2].ip()), "private IPv4");
}
