//! Direct peer verification for jobs. The usage allow list is never consulted.
use rustix::fs::{OFlags, fcntl_setfl};
use std::{
    io::Read,
    net::IpAddr,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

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
