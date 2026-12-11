//! Trying a peer over SSH: the same command a pull runs, asked only to say
//! who it is ([`ExportRequest::probe`]). What SSH or the peer printed tells
//! why a peer cannot be pulled.

use super::ssh::ssh_command;
use crate::config::PeerConfig;
use chrono::Utc;
use serde::Deserialize;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::Stdio;
use std::sync::mpsc;
use std::time::Duration;
use tracti_model::{ExportRequest, MachineInfo, Probe, ProbeState, SYNC_PROTOCOL};

/// How long a probe may take before it is given up.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// The parts of a [`tracti_model::SyncBatch`] a probe reads (a peer too
/// old to know probes answers with a full batch; the rows are ignored).
#[derive(Deserialize)]
struct Hello {
    protocol: u32,
    machine: MachineInfo,
}

/// Try `peer`. `tailnet`: the destination is a node on this machine's
/// tailnet, whose identity WireGuard already vouches for, so an unknown
/// host key is accepted (and remembered) instead of failing.
pub fn probe(program: &OsStr, peer: &PeerConfig, tailnet: bool, timeout: Duration) -> Probe {
    let extra: &[&str] = if tailnet {
        &["-o", "StrictHostKeyChecking=accept-new"]
    } else {
        &[]
    };
    let mut cmd = ssh_command(program, peer, extra);
    let mut child = match cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return failed(
                ProbeState::Failed,
                format!("running {}: {e}", program.to_string_lossy()),
            );
        }
    };
    let request = ExportRequest {
        protocol: SYNC_PROTOCOL,
        probe: true,
        ..Default::default()
    };
    if let Some(mut stdin) = child.stdin.take() {
        let mut line = serde_json::to_vec(&request).unwrap_or_default();
        line.push(b'\n');
        // A peer that fails before reading shows up in its exit status.
        let _ = stdin.write_all(&line);
    }
    let mut stderr = child.stderr.take().expect("piped stderr");
    let (etx, errors) = mpsc::channel();
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.by_ref().take(64 * 1024).read_to_string(&mut text);
        let _ = etx.send(text);
    });
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let got = BufReader::new(stdout).read_line(&mut line).ok();
        let _ = tx.send(got.filter(|n| *n > 0).map(|_| line));
    });

    let first = rx.recv_timeout(timeout);
    // Hang up whatever happened: a peer that predates probes would go on
    // exporting everything.
    let timed_out = first.is_err();
    if timed_out || matches!(first, Ok(Some(_))) {
        let _ = child.kill();
    }
    let status = child.wait().ok();
    // Something the program started may still hold stderr open.
    let stderr = errors
        .recv_timeout(Duration::from_secs(1))
        .unwrap_or_default();

    if let Ok(Some(line)) = first {
        return match serde_json::from_str::<Hello>(line.trim()) {
            Ok(h) => answered(h),
            Err(_) => failed(
                ProbeState::Failed,
                "the peer answered something other than tracti sync data".into(),
            ),
        };
    }
    classify(status.and_then(|s| s.code()), &stderr, timed_out)
}

fn answered(h: Hello) -> Probe {
    let ok = h.protocol == SYNC_PROTOCOL;
    Probe {
        state: if ok {
            ProbeState::Ready
        } else {
            ProbeState::Incompatible
        },
        machine: Some(h.machine.name).filter(|m| !m.is_empty()),
        version: Some(h.machine.version).filter(|v| !v.is_empty()),
        protocol: Some(h.protocol),
        detail: (!ok).then(|| {
            format!(
                "it speaks sync protocol {}, this machine {SYNC_PROTOCOL} (tracti {}): install the same version on both",
                h.protocol,
                crate::VERSION
            )
        }),
        at: Utc::now(),
    }
}

fn failed(state: ProbeState, detail: String) -> Probe {
    Probe {
        state,
        machine: None,
        version: None,
        protocol: None,
        detail: Some(detail),
        at: Utc::now(),
    }
}

/// Why a probe got no answer, from the exit code and what was printed.
pub(crate) fn classify(code: Option<i32>, stderr: &str, timed_out: bool) -> Probe {
    let text = stderr.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| text.contains(n));
    let detail = last_line(stderr);
    let state = if has(&["tailscale ssh requires", "login.tailscale.com"]) {
        ProbeState::NeedsSignIn
    } else if has(&["remote host identification has changed"]) {
        // Never accepted on its own: someone should look.
        ProbeState::Failed
    } else if has(&["host key verification failed"]) {
        ProbeState::UnknownHostKey
    } else if has(&["permission denied", "too many authentication failures"]) {
        ProbeState::NeedsKey
    } else if has(&["speaks sync protocol"]) {
        ProbeState::Incompatible
    } else if code == Some(127) || has(&["command not found", "tracti: not found"]) {
        ProbeState::NotInstalled
    } else if has(&["connection refused"]) {
        ProbeState::NoSsh
    } else if timed_out
        || has(&[
            "could not resolve",
            "timed out",
            "no route to host",
            "network is unreachable",
            "host is down",
            "name or service not known",
        ])
    {
        ProbeState::Offline
    } else {
        ProbeState::Failed
    };
    let detail = match (state, detail) {
        (_, Some(d)) => d,
        (ProbeState::Offline, None) => "no answer".into(),
        (_, None) => match code {
            Some(c) => format!("exited with status {c}"),
            None => "ended without an answer".into(),
        },
    };
    let mut p = failed(state, detail);
    // The peer's own mismatch message names its version.
    if state == ProbeState::Incompatible {
        p.version = peer_version(stderr);
    }
    p
}

/// The last non-empty line, shortened.
fn last_line(text: &str) -> Option<String> {
    let line = text
        .lines()
        .map(|l| l.trim().trim_start_matches("Error:").trim())
        .rfind(|l| !l.is_empty())?;
    Some(if line.chars().count() > 200 {
        format!("{}…", line.chars().take(199).collect::<String>())
    } else {
        line.to_string()
    })
}

/// `…this machine (box, tracti 0.1.0) speaks…` → `0.1.0`.
fn peer_version(stderr: &str) -> Option<String> {
    let rest = &stderr[stderr.find(", tracti ")? + ", tracti ".len()..];
    let v: String = rest.chars().take_while(|c| *c != ')').collect();
    (!v.is_empty() && v.len() < 40).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_what_ssh_says() {
        let c = |code, err: &str| classify(Some(code), err, false).state;
        assert_eq!(
            c(255, "user@box: Permission denied (publickey)."),
            ProbeState::NeedsKey
        );
        assert_eq!(
            c(255, "Host key verification failed."),
            ProbeState::UnknownHostKey
        );
        assert_eq!(
            c(
                255,
                "@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @\nHost key verification failed."
            ),
            ProbeState::Failed
        );
        assert_eq!(
            c(
                255,
                "ssh: Could not resolve hostname nope: Name or service not known"
            ),
            ProbeState::Offline
        );
        assert_eq!(
            c(
                255,
                "ssh: connect to host box port 22: Connection timed out"
            ),
            ProbeState::Offline
        );
        assert_eq!(
            c(127, "bash: line 1: tracti: command not found"),
            ProbeState::NotInstalled
        );
        assert_eq!(
            c(255, "ssh: connect to host box port 22: Connection refused"),
            ProbeState::NoSsh
        );
        assert_eq!(c(1, "something odd"), ProbeState::Failed);
        let p = classify(
            Some(1),
            "Error: the puller speaks sync protocol 5, this machine (box, tracti 0.0.9) speaks 4: install the same tracti version on both",
            false,
        );
        assert_eq!(p.state, ProbeState::Incompatible);
        assert_eq!(p.version.as_deref(), Some("0.0.9"));
        assert!(p.detail.unwrap().starts_with("the puller speaks"));

        // Tailscale SSH check mode waits for a browser sign-in.
        let p = classify(
            None,
            "# Tailscale SSH requires an additional check.\n# To authenticate, visit: https://login.tailscale.com/a/abc\n",
            true,
        );
        assert_eq!(p.state, ProbeState::NeedsSignIn);
        let p = classify(None, "", true);
        assert_eq!(p.state, ProbeState::Offline);
        assert_eq!(p.detail.as_deref(), Some("no answer"));
    }

    #[test]
    fn reads_a_hello() {
        let p = answered(Hello {
            protocol: SYNC_PROTOCOL,
            machine: MachineInfo {
                name: "box".into(),
                hostname: "box".into(),
                os: "linux".into(),
                version: "1.2.3".into(),
            },
        });
        assert_eq!(p.state, ProbeState::Ready);
        assert_eq!(p.machine.as_deref(), Some("box"));
        assert_eq!(p.version.as_deref(), Some("1.2.3"));
        assert_eq!(p.detail, None);
        let p = answered(Hello {
            protocol: SYNC_PROTOCOL + 1,
            machine: MachineInfo::default(),
        });
        assert_eq!(p.state, ProbeState::Incompatible);
        assert_eq!(p.machine, None);
    }
}
