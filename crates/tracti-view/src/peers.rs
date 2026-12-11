//! How peer candidates and probes read, the same in the CLI and the
//! desktop app.

use tracti_model::{CandidateSource, PeerCandidate, Probe, ProbeState};

/// What to do about a probe's outcome, in a sentence (`None` when there is
/// nothing to do, or nothing better to say than the probe's own detail).
pub fn hint(state: ProbeState, target: &str) -> Option<String> {
    Some(match state {
        ProbeState::Ready | ProbeState::Failed => return None,
        ProbeState::Incompatible => "install the same tracti version on both machines".into(),
        ProbeState::NotInstalled => {
            "install tracti there, or set the peer's `command` to where it is".into()
        }
        ProbeState::NeedsKey => {
            "give it a key it accepts without a prompt (see “A key that can only export” in docs/multi-machine.md)".into()
        }
        ProbeState::UnknownHostKey => format!("run `ssh {target}` once to accept its host key"),
        ProbeState::NeedsSignIn => {
            format!("run `ssh {target}` once and finish the Tailscale sign-in in the browser")
        }
        ProbeState::NoSsh => {
            "turn on SSH there (Remote Login on macOS, sshd, or Tailscale SSH)".into()
        }
        ProbeState::Offline => "wake it or bring it online, then check again".into(),
    })
}

/// The probe's state, with the peer's version when it answered.
pub fn state(p: &Probe) -> String {
    match (&p.version, p.state) {
        (Some(v), ProbeState::Ready | ProbeState::Incompatible) => {
            format!("{} (tracti {v})", p.state.label())
        }
        _ => p.state.label().to_string(),
    }
}

/// Where a candidate was found: `config, tailnet`.
pub fn sources(c: &PeerCandidate) -> String {
    c.sources
        .iter()
        .map(|s| match s {
            CandidateSource::Configured => "config",
            CandidateSource::Tailscale => "tailnet",
            CandidateSource::SshConfig => "ssh config",
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// What to do next, else what went wrong (the full detail is in the
/// probe).
pub fn note(c: &PeerCandidate) -> String {
    let Some(p) = &c.probe else {
        return String::new();
    };
    hint(p.state, &c.target)
        .or_else(|| p.detail.clone())
        .unwrap_or_default()
}
