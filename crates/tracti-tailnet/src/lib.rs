//! Bounded local daemon queries. Jobs use stricter identity rules than usage.
pub mod child;
use child::SpawnManaged;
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
    Lookup::default().read(program, args, deadline, || {})
}

/// A single bounded lookup whose owner can interrupt its process group.
/// Hold the lock only for spawn, nonblocking reap and cancellation.
#[cfg(unix)]
#[derive(Default)]
pub struct Lookup(std::sync::Mutex<Slot>);

#[cfg(unix)]
#[derive(Default)]
enum Slot {
    #[default]
    Idle,
    Running(child::ManagedChild),
    Stopped,
}

#[cfg(unix)]
impl Slot {
    fn cancel(&mut self) {
        use rustix::process::{Pid, Signal, kill_process_group};
        if let Self::Running(child) = self {
            if let Some(pid) = Pid::from_raw(child.id() as i32) {
                let _ = kill_process_group(pid, Signal::KILL);
            }
            let _ = child.kill();
            *self = Self::Idle;
        }
    }
}

#[cfg(unix)]
impl Lookup {
    pub fn stop(&self) {
        let mut slot = self.0.lock().unwrap();
        slot.cancel();
        *slot = Slot::Stopped;
    }

    pub fn read(
        &self,
        program: &Path,
        args: &[&str],
        deadline: Instant,
        mut tick: impl FnMut(),
    ) -> Option<serde_json::Value> {
        use std::os::unix::process::CommandExt;
        let mut stdout = {
            let mut slot = self.0.lock().unwrap();
            if !matches!(*slot, Slot::Idle) || Instant::now() >= deadline {
                return None;
            }
            let mut child = Command::new(program)
                .args(args)
                .process_group(0)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .stdout(Stdio::piped())
                .spawn_managed()
                .ok()?;
            let stdout = child.stdout.take().expect("piped stdout");
            *slot = Slot::Running(child);
            stdout
        };
        let result = (|| {
            fcntl_setfl(&stdout, OFlags::NONBLOCK).ok()?;
            let mut data = Vec::new();
            let mut buf = [0; 16384];
            let mut done = false;
            while Instant::now() < deadline {
                tick();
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
                if done {
                    let mut slot = self.0.lock().unwrap();
                    let Slot::Running(child) = &mut *slot else {
                        return None;
                    };
                    // Pin the group leader until the last signal. After try_wait
                    // its PID could already belong to another process.
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    {
                        use rustix::process::{
                            Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid,
                        };
                        let pid = Pid::from_raw(child.id() as i32)?;
                        let flags =
                            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
                        if waitid(WaitId::Pid(pid), flags).ok()?.is_none() {
                            drop(slot);
                            std::thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        let _ = kill_process_group(pid, Signal::KILL);
                    }
                    if let Some(status) = child.try_wait().ok()? {
                        // Unregister under the same lock as reap, before PID reuse.
                        *slot = Slot::Idle;
                        return Some((status, data));
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            None
        })();
        if result.is_none() {
            self.0.lock().unwrap().cancel();
        }
        let (status, data) = result?;
        status
            .success()
            .then(|| serde_json::from_slice(&data).ok())
            .flatten()
    }
}

#[cfg(not(unix))]
pub fn read(program: &Path, args: &[&str], deadline: Instant) -> Option<serde_json::Value> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn_managed()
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

    #[test]
    fn direct_peer_pins_status_address_and_checks_whois() {
        let cli = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/identity.sh");
        for name in ["peer", "peer.test", "PEER.TeSt", "100.64.1.2"] {
            assert_eq!(destination(&cli, name), Some("100.64.1.2".parse().unwrap()));
        }
        for (name, ip) in [
            ("fd7a:115c:a1e0::2", "fd7a:115c:a1e0::2"),
            ("same.first", "100.64.1.7"),
            ("Same.Second", "100.64.1.8"),
        ] {
            assert_eq!(destination(&cli, name), Some(ip.parse().unwrap()));
        }
        for name in [
            "self",
            "self.test",
            "100.64.1.1",
            "shared",
            "100.64.1.5",
            "tagged.test",
            "100.64.1.6",
            "same",
            "PEER.test.",
            "peer.foreign",
            "100.64.1.3",
            "other.test",
        ] {
            assert_eq!(destination(&cli, name), None);
        }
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

#[cfg(all(test, target_os = "linux"))]
#[test]
fn normal_exit_terminates_a_descendant_that_closed_stdout() {
    let pid = read(
        Path::new("/bin/sh"),
        &["-c", "sleep 3 >/dev/null & echo $!"],
        deadline(),
    )
    .unwrap()
    .as_u64()
    .unwrap();
    let end = Instant::now() + Duration::from_millis(500);
    while let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        if stat.contains(") Z ") || stat.contains(") X ") {
            return;
        }
        assert!(Instant::now() < end, "lookup descendant survived");
        std::thread::sleep(Duration::from_millis(5));
    }
}
