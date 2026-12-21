//! Bounded local daemon queries. Jobs use stricter identity rules than usage.
#[cfg(unix)]
use rustix::fs::{OFlags, fcntl_setfl};
use std::path::PathBuf;
use std::{
    io::Read,
    net::IpAddr,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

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

/// Limit stdout and elapsed time even when a daemon or a CLI gets stuck.
#[cfg(unix)]
pub fn read(program: &Path, args: &[&str], deadline: Instant) -> Option<serde_json::Value> {
    use std::os::unix::process::CommandExt;
    if Instant::now() >= deadline {
        return None;
    }
    let mut child = Command::new(program)
        .args(args)
        .process_group(0)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let result = (|| {
        let mut stdout = child.stdout.take()?;
        fcntl_setfl(&stdout, OFlags::NONBLOCK).ok()?;
        let mut data = Vec::new();
        let mut buf = [0; 16384];
        let mut done = false;
        while Instant::now() < deadline {
            if !done {
                match stdout.read(&mut buf) {
                    Ok(0) => done = true,
                    Ok(n) if data.len() + n <= 4 * 1024 * 1024 => {
                        data.extend_from_slice(&buf[..n]);
                        continue;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => (),
                    _ => return None,
                }
            }
            if done && let Some(status) = child.try_wait().ok()? {
                return Some((status, data));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        None
    })();
    if let Some((status, data)) = result {
        return status
            .success()
            .then(|| serde_json::from_slice(&data).ok())
            .flatten();
    }
    use rustix::process::{Pid, Signal, kill_process_group};
    if let Some(pid) = Pid::from_raw(child.id() as i32) {
        let _ = kill_process_group(pid, Signal::KILL);
    }
    let _ = child.kill();
    let _ = std::thread::Builder::new().spawn(move || {
        let _ = child.wait();
    });
    None
}

#[cfg(not(unix))]
pub fn read(program: &Path, args: &[&str], deadline: Instant) -> Option<serde_json::Value> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let result = (|| {
        let stdout = child.stdout.take()?;
        let reader = std::thread::Builder::new()
            .spawn(move || {
                let mut data = Vec::new();
                stdout
                    .take(4 * 1024 * 1024 + 1)
                    .read_to_end(&mut data)
                    .ok()?;
                (data.len() <= 4 * 1024 * 1024).then_some(data)
            })
            .ok()?;
        while Instant::now() < deadline && !reader.is_finished() {
            std::thread::sleep(Duration::from_millis(2));
        }
        if reader.is_finished() {
            let data = reader.join().ok()??;
            while Instant::now() < deadline {
                if let Some(status) = child.try_wait().ok()? {
                    return status.success().then_some(data);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        None
    })();
    if result.is_none() {
        let _ = child.kill();
    }
    serde_json::from_slice(&result?).ok()
}

pub fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(3)
}

/// Resolve a peer from the daemon's snapshot, then verify that very address.
pub fn destination(program: &Path, host: &str) -> Option<IpAddr> {
    let end = deadline();
    let status = read(program, &["status", "--json"], end)?;
    let literal = host.parse::<IpAddr>().ok().map(|ip| ip.to_canonical());
    let mut matches = status["Peer"].as_object()?.values().filter_map(|node| {
        let name = node["DNSName"].as_str()?.trim_end_matches('.');
        let by_name = literal.is_none()
            && (name.eq_ignore_ascii_case(host)
                || name.split('.').next()?.eq_ignore_ascii_case(host));
        node["TailscaleIPs"]
            .as_array()?
            .iter()
            .filter_map(|v| v.as_str()?.parse::<IpAddr>().ok())
            .find(|ip| by_name || literal == Some(*ip))
    });
    let ip = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    owner(
        ip,
        &status,
        &read(program, &["whois", "--json", &ip.to_string()], end)?,
    )?;
    Some(ip)
}
pub fn owner(
    ip: IpAddr,
    status: &serde_json::Value,
    who: &serde_json::Value,
) -> Option<(String, String)> {
    let me = &status["Self"];
    let id = me["UserID"].as_u64().filter(|i| *i != 0)?;
    let login = status["User"][id.to_string()]["LoginName"].as_str()?;
    let node = &who["Node"];
    let name = node["Name"].as_str()?;
    let peer = status["Peer"].as_object()?.values().find(|p| {
        p["DNSName"].as_str() == Some(name)
            && p["TailscaleIPs"].as_array().is_some_and(|ips| {
                ips.iter()
                    .any(|v| v.as_str().and_then(|s| s.parse::<IpAddr>().ok()) == Some(ip))
            })
    })?;
    for n in [me, peer, node] {
        if !(n["Tags"].is_null() || n["Tags"].as_array().is_some_and(Vec::is_empty))
            || !(n["Sharer"].is_null() || n["Sharer"].as_u64() == Some(0))
            || ["Shared", "ShareeNode", "Tagged"]
                .iter()
                .any(|k| !n[*k].is_null() && n[*k].as_bool() != Some(false))
        {
            return None;
        }
    }
    if login.is_empty()
        || peer["UserID"].as_u64() != Some(id)
        || node["User"].as_u64() != Some(id)
        || who["UserProfile"]["ID"].as_u64() != Some(id)
        || who["UserProfile"]["LoginName"].as_str() != Some(login)
    {
        return None;
    }
    Some((
        login.into(),
        name.split('.').next().filter(|s| !s.is_empty())?.into(),
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn direct_peer_pins_status_address_and_checks_whois() {
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("synthetic");
        let script = r#"#!/bin/sh
case "$*" in
"status --json") echo '{"Self":{"UserID":7},"User":{"7":{"LoginName":"owner"}},"Peer":{"a":{"DNSName":"peer.test.","UserID":7,"TailscaleIPs":["100.64.1.2"]}}}' ;;
"whois --json 100.64.1.2") echo '{"Node":{"Name":"peer.test.","User":7},"UserProfile":{"ID":7,"LoginName":"owner"}}' ;;
*) exit 1 ;;
esac
"#;
        std::fs::write(&cli, script).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
        for name in ["peer", "peer.test", "100.64.1.2"] {
            assert_eq!(destination(&cli, name), Some("100.64.1.2".parse().unwrap()));
        }
        for name in ["peer.foreign", "100.64.1.3"] {
            assert_eq!(destination(&cli, name), None);
        }
        std::fs::write(&cli, script.replace(r#""ID":7"#, r#""ID":8"#)).unwrap();
        assert_eq!(destination(&cli, "peer"), None);
    }

    #[test]
    fn even_valid_json_must_fit_in_output_and_time_limits() {
        let sh = Path::new("/bin/sh");
        assert_eq!(
            read(sh, &["-c", "echo true"], deadline()),
            Some(true.into())
        );
        assert!(
            read(
                sh,
                &[
                    "-c",
                    "echo true; head -c 4194304 /dev/zero | tr '\\000' ' '"
                ],
                deadline()
            )
            .is_none()
        );
        assert!(
            read(
                sh,
                &["-c", "echo true; sleep 1"],
                Instant::now() + Duration::from_millis(50)
            )
            .is_none()
        );
    }
}
