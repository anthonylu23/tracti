//! A forced loss needs affirmative failure evidence, independent of launch
//! delivery. No SSH diagnostic, key material or remote text enters an event.
use super::*;
use crate::docker::process::output;
use LossEvidence::*;
use std::net::{IpAddr, SocketAddr, TcpStream};

const MIN_CONNECT: Duration = Duration::from_millis(500);
const AUTH: &[u8] = b"tracti-probe-authenticated\n";
const DIAGNOSTICS: usize = 16 * 1024;

enum Tcp {
    Connected,
    Failed(LossEvidence),
}

pub(super) fn destination(host: &str, deadline: Instant) -> Option<Vec<SocketAddr>> {
    // Integration builds use an ephemeral loopback listener even when
    // testing an unresolved synthetic SSH name.
    #[cfg(feature = "test-deadlines")]
    if let Some(addr) = std::env::var_os("TRACTI_TEST_SSH_TCP") {
        let addr: SocketAddr = addr.to_str()?.parse().ok()?;
        return addr.ip().is_loopback().then_some(vec![addr]);
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Some(vec![SocketAddr::new(ip, 22)]);
    }
    let (status, data) = output(
        Command::new("/usr/bin/getent").args(["ahosts", host]),
        deadline,
        65536,
    )
    .ok()?;
    if status.code() == Some(2) && data.is_empty() {
        return Some(Vec::new());
    }
    if !status.success() {
        return None;
    }
    let mut addresses = Vec::new();
    for line in std::str::from_utf8(&data).ok()?.lines() {
        let mut fields = line.split_ascii_whitespace();
        let ip = fields.next()?.parse().ok()?;
        if fields.next()? == "STREAM" {
            addresses.push(SocketAddr::new(ip, 22));
        }
    }
    (!addresses.is_empty()).then_some(addresses)
}

fn tcp(addresses: Vec<SocketAddr>, end: Instant) -> Option<Tcp> {
    connect(addresses, end, |addr, timeout| {
        TcpStream::connect_timeout(addr, timeout).map(drop)
    })
}

fn connect(
    mut addresses: Vec<SocketAddr>,
    end: Instant,
    mut dial: impl FnMut(&SocketAddr, Duration) -> io::Result<()>,
) -> Option<Tcp> {
    let mut failure = NameUnresolved;
    let mut seen = std::collections::HashSet::new();
    addresses.retain(|a| seen.insert(*a));
    let mut remaining = addresses.into_iter();
    while let Some(addr) = remaining.next() {
        let left = end.checked_duration_since(Instant::now())?;
        let share = left.checked_div(u32::try_from(remaining.len() + 1).ok()?)?;
        if share < MIN_CONNECT {
            return None;
        }
        let err = match dial(&addr, share) {
            Ok(_) => return Some(Tcp::Connected),
            Err(e) => e.kind(),
        };
        failure = match err {
            io::ErrorKind::TimedOut => ConnectionTimeout,
            io::ErrorKind::ConnectionRefused => ConnectionRefused,
            io::ErrorKind::NetworkUnreachable | io::ErrorKind::HostUnreachable => {
                NetworkUnreachable
            }
            _ => return None,
        };
    }
    Some(Tcp::Failed(failure))
}

impl Endpoint {
    pub(super) fn probe(&self, hello: AgentRequest) -> Option<LossEvidence> {
        let end = Instant::now() + Duration::from_secs(25);
        if !valid(&self.destination) || !private_key(&self.identity) || self.revoked() {
            return None;
        }
        // Validate the private key locally before even a failed TCP dial
        // can qualify. Never prompt or retain ssh-keygen's public output.
        let program = std::env::var_os("TRACTI_SSH_KEYGEN").unwrap_or_else(|| "ssh-keygen".into());
        let (status, key) = output(
            Command::new(program)
                .args(["-y", "-P", "", "-f"])
                .arg(&self.identity),
            Instant::now() + Duration::from_secs(3),
            4096,
        )
        .ok()?;
        if !status.success() || !key.starts_with(b"ssh-ed25519 ") {
            return None;
        }
        let host = self.destination.split_once('@')?.1;
        let addresses = destination(host, Instant::now() + Duration::from_secs(3))?;
        if self.revoked() {
            return None;
        }
        if let Tcp::Failed(e) = tcp(addresses, Instant::now() + Duration::from_secs(5))? {
            return (!self.revoked()).then_some(e);
        }
        let mut bytes = serde_json::to_vec(&hello).ok()?;
        bytes.push(b'\n');
        let mut child = self.spawn_for(Mode::Loss).ok()?;
        let result = self.observe(
            &mut child,
            &bytes,
            host,
            end.min(Instant::now() + Duration::from_secs(15)),
        );
        drop(child);
        result.ok().flatten().filter(|_| !self.revoked())
    }

    fn observe(
        &self,
        child: &mut Child,
        hello: &[u8],
        host: &str,
        end: Instant,
    ) -> io::Result<Option<LossEvidence>> {
        let mut input = child.stdin.take().unwrap();
        let mut out = child.stdout.take().unwrap();
        let mut err = child.stderr.take().unwrap();
        fcntl_setfl(&input, OFlags::NONBLOCK)?;
        fcntl_setfl(&out, OFlags::NONBLOCK)?;
        fcntl_setfl(&err, OFlags::NONBLOCK)?;
        let state = self.progress();
        let delivered = match state.write(|| input.write(hello)) {
            Ok(n) => n == hello.len(),
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => false,
            Err(e) => return Err(e),
        };
        drop(input);
        let mut diagnostics = Vec::new();
        let mut marker = Vec::new();
        let mut buf = [0; 4096];
        loop {
            if self.revoked() {
                return Ok(None);
            }
            let read = |pipe: &mut dyn Read, data: &mut Vec<u8>, max: usize| -> io::Result<bool> {
                let mut buf = [0; 4096];
                loop {
                    match pipe.read(&mut buf) {
                        Ok(0) => return Ok(true),
                        Ok(n) if data.len() + n <= max => data.extend_from_slice(&buf[..n]),
                        Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                        Err(e) => return Err(e),
                    }
                }
            };
            let eof = read(&mut out, &mut marker, AUTH.len())?;
            let finished = read(&mut err, &mut diagnostics, DIAGNOSTICS)?;
            if !AUTH.starts_with(&marker) {
                return Ok(None);
            }
            if eof
                && finished
                && let Some(status) = child.try_wait()?
            {
                return Ok((marker.is_empty()
                    && status.code() == Some(255)
                    && host_key_failure(&diagnostics, host))
                .then_some(HostKeyFailure));
            }
            if state.expired(end) {
                // OpenSSH runs the fixed LocalCommand only after successful
                // authentication. Require the whole marker, a live session
                // and no other stdout, including bytes queued at expiry.
                if let Some(_status) = child.try_wait()? {
                    return Ok(None);
                }
                return Ok((delivered
                    && !eof
                    && marker == AUTH
                    && out
                        .read(&mut buf)
                        .is_err_and(|e| e.kind() == io::ErrorKind::WouldBlock))
                .then_some(AuthenticatedTimeout));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

pub(super) fn host_key_failure(err: &[u8], expected: &str) -> bool {
    let Ok(text) = std::str::from_utf8(err) else {
        return false;
    };
    let mut lines = text.lines().rev();
    text.ends_with('\n')
        && lines.next() == Some("Host key verification failed.")
        && lines
            .next()
            .and_then(|line| line.strip_prefix("Host key for "))
            .and_then(|line| {
                line.strip_suffix(" has changed and you have requested strict checking.")
            })
            .is_some_and(|host| host.eq_ignore_ascii_case(expected))
        && lines.any(|line| line == "@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn require_the_exact_final_openssh_diagnostic() {
        let check = |bytes: &[u8]| host_key_failure(bytes, "one");
        let changed = concat!(
            "@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\r\n",
            "Offending ED25519 key in /fixture/known_hosts:1\r\n",
            "Host key for one has changed and you have requested strict checking.\r\n",
            "Host key verification failed.\r\n"
        );
        assert!(check(changed.as_bytes()));
        assert!(!check(b"No ED25519 host key is known for one and you have requested strict checking.\r\nHost key verification failed.\r\n"));
        assert!(!check(b"Host key verification failed.\n"));
        assert!(!check(
            changed.replace("has changed", "was revoked").as_bytes()
        ));
        assert!(!check(changed.replace("WARNING", "NOTICE").as_bytes()));
        for msg in [
            "",
            "Permission denied (publickey).\n",
            "Load key: invalid format\n",
            "Host key verification failed.\nPermission denied\n",
            "prefix Host key verification failed.\n",
        ] {
            assert!(!check(msg.as_bytes()));
        }
    }

    #[test]
    fn changed_key_must_name_the_port_22_target() {
        for (expected, reported, matches) in [
            ("ONE", "one", true),
            ("192.0.2.1", "192.0.2.1", true),
            ("2001:db8::a", "2001:DB8::A", true),
            ("one", "two", false),
            ("one", "one.example", false),
            ("one", "192.0.2.1", false),
            ("one", "[one]:2222", false),
            ("192.0.2.1", "[192.0.2.1]:22", false),
            ("2001:db8::a", "[2001:db8::a]:2222", false),
        ] {
            let diagnostic = format!(
                "@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n\
                 Host key for {reported} has changed and you have requested strict checking.\n\
                 Host key verification failed.\n"
            );
            assert_eq!(
                host_key_failure(diagnostic.as_bytes(), expected),
                matches,
                "{reported} for {expected}"
            );
        }
    }

    #[test]
    fn one_address_gets_the_whole_connect_budget() {
        let addr = "192.0.2.1:22".parse().unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        let result = connect(vec![addr], end, |a, timeout| {
            assert_eq!(*a, addr);
            assert!((Duration::from_secs(4)..=Duration::from_secs(5)).contains(&timeout));
            Err(io::ErrorKind::TimedOut.into())
        });
        assert!(matches!(result, Some(Tcp::Failed(ConnectionTimeout))));
    }

    #[test]
    fn late_first_dial_leaves_no_evidence() {
        let a = "[2001:db8::1]:22".parse().unwrap();
        let b = "192.0.2.1:22".parse().unwrap();
        let end = Instant::now() + Duration::from_millis(1500);
        let mut calls = vec![];
        let result = connect(vec![a, b], end, |addr, _| {
            calls.push(*addr);
            thread::sleep(
                end.saturating_duration_since(Instant::now())
                    .saturating_sub(Duration::from_millis(400)),
            );
            Err(io::ErrorKind::TimedOut.into())
        });
        assert_eq!(calls, [a]);
        assert!(result.is_none());
    }

    #[test]
    fn too_many_distinct_addresses_skip_even_the_first_dial() {
        let addresses = (1..=11)
            .map(|i| SocketAddr::from(([192, 0, 2, i], 22)))
            .collect();
        let end = Instant::now() + Duration::from_secs(5);
        assert!(connect(addresses, end, |_, _| panic!("dial with a short share")).is_none());
    }

    #[test]
    fn nearly_spent_budget_cannot_justify_a_dial() {
        let addr = "192.0.2.1:22".parse().unwrap();
        let end = Instant::now() + Duration::from_millis(499);
        assert!(connect(vec![addr], end, |_, _| panic!("dial with a short budget")).is_none());
    }

    #[test]
    fn share_remaining_budget_among_distinct_addresses() {
        let a = "[::1]:22".parse().unwrap();
        let b = "127.0.0.1:22".parse().unwrap();
        let mut calls = Vec::new();
        let result = connect(
            vec![a, a, b, a, b],
            Instant::now() + Duration::from_secs(5),
            |addr, timeout| {
                calls.push((*addr, timeout));
                if *addr == b {
                    Ok(())
                } else {
                    Err(io::ErrorKind::TimedOut.into())
                }
            },
        );
        assert!(matches!(result, Some(Tcp::Connected)));
        assert_eq!(calls.iter().map(|p| p.0).collect::<Vec<_>>(), [a, b]);
        assert!((Duration::from_secs(2)..=Duration::from_millis(2500)).contains(&calls[0].1));
        assert!(calls[1].1 > Duration::from_secs(4));
    }

    #[test]
    fn classified_tcp_outcomes() {
        let end = Instant::now() + Duration::from_secs(60);
        assert!(matches!(
            tcp(Vec::new(), end),
            Some(Tcp::Failed(NameUnresolved))
        ));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(matches!(tcp(vec![addr], end), Some(Tcp::Connected)));
        for (error, evidence) in [
            (io::ErrorKind::ConnectionRefused, ConnectionRefused),
            (io::ErrorKind::HostUnreachable, NetworkUnreachable),
            (io::ErrorKind::NetworkUnreachable, NetworkUnreachable),
            (io::ErrorKind::TimedOut, ConnectionTimeout),
        ] {
            assert!(matches!(
                connect(vec![addr], end, |_, _| Err(error.into())),
                Some(Tcp::Failed(e)) if e == evidence
            ));
        }
        assert!(
            connect(vec![addr], end, |_, _| Err(
                io::ErrorKind::PermissionDenied.into()
            ))
            .is_none()
        );
    }
}
