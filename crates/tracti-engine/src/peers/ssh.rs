//! How a peer is reached: the system `ssh`, never interactive. Pulls
//! (`tracti-sync`) and probes build their command here, so both connect
//! the same way.

use crate::config::PeerConfig;
use std::ffi::{OsStr, OsString};
use std::process::Command;

/// The command run on a peer unless its config gives one. Non-interactive
/// SSH sessions often lack the PATH a terminal has, so the usual install
/// locations (cargo, `~/.local/bin`, Homebrew) are added.
pub const DEFAULT_REMOTE_COMMAND: &str = "PATH=\"$HOME/.cargo/bin:$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:$PATH\" tracti sync export";

/// The SSH program: `$TRACTI_SSH`, else `ssh`.
pub fn ssh_program() -> OsString {
    std::env::var_os("TRACTI_SSH").unwrap_or_else(|| "ssh".into())
}

/// `ssh` to `peer` running its export command, without a prompt (keys,
/// the agent or Tailscale SSH must already work). `extra` are more `-o`
/// style options, placed before the destination.
pub fn ssh_command(program: &OsStr, peer: &PeerConfig, extra: &[&str]) -> Command {
    let remote = peer.command.as_deref().unwrap_or(DEFAULT_REMOTE_COMMAND);
    let mut cmd = Command::new(program);
    cmd.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=5",
        "-o",
        "ServerAliveInterval=10",
        "-o",
        "ServerAliveCountMax=3",
        "-o",
        "Compression=yes",
    ])
    .args(extra)
    .arg("--")
    .arg(&peer.ssh)
    .arg(remote);
    cmd
}
