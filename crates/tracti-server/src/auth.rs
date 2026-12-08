//! Who may call `tracti serve`.
//!
//! Loopback callers are trusted (they are on this machine already). Every
//! other caller is identified with Tailscale WhoIs: it must be a tailnet
//! node owned by an allowed login.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracti_engine::tailnet::{self, Caller};
use tracti_model::ApiError;

/// Identifies the tailnet node at an address (`None`: not a tailnet peer).
/// In production this is [`tailnet::whois`]; tests inject a fake.
pub type Identify = Arc<dyn Fn(IpAddr) -> Option<Caller> + Send + Sync>;

/// How long a WhoIs answer is reused.
const KNOWN_TTL: Duration = Duration::from_secs(10 * 60);
/// How long an unknown address stays unknown (a new node may join).
const UNKNOWN_TTL: Duration = Duration::from_secs(30);

/// An admitted caller.
#[derive(Debug, Clone, PartialEq)]
pub enum Access {
    /// A process on this machine itself.
    Loopback,
    /// A tailnet node owned by an allowed login.
    Tailnet(Caller),
}

/// Is `ip` this machine (IPv4-mapped addresses included)?
pub fn is_loopback(ip: IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

/// The admission decision for a caller at `ip` that WhoIs identified as
/// `caller`. `allowed` are the permitted owner logins (empty: nobody but
/// loopback).
pub fn decide(ip: IpAddr, caller: Option<Caller>, allowed: &[String]) -> Result<Access, ApiError> {
    if is_loopback(ip) {
        return Ok(Access::Loopback);
    }
    let Some(caller) = caller else {
        return Err(forbidden(format!("{ip} is not a known tailnet node")));
    };
    match caller.login.as_deref() {
        Some(login) if allowed.iter().any(|a| a == login) => Ok(Access::Tailnet(caller)),
        Some(login) => Err(forbidden(format!(
            "{} ({ip}) belongs to {login}, which may not use this server",
            caller.machine
        ))),
        None => Err(forbidden(format!(
            "{} ({ip}) has no owner login (tagged node?)",
            caller.machine
        ))),
    }
}

/// Refusals are `Forbidden` (HTTP 403); the CLI then falls back to local data.
fn forbidden(message: String) -> ApiError {
    ApiError::forbidden(message)
}

/// Admission control with a per-address WhoIs cache.
pub struct Gate {
    identify: Identify,
    allowed: Vec<String>,
    cache: Mutex<HashMap<IpAddr, (Instant, Option<Caller>)>>,
}

impl Gate {
    pub fn new(identify: Identify, allowed: Vec<String>) -> Gate {
        Gate {
            identify,
            allowed,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Identify callers with the local Tailscale daemon.
    pub fn tailscale(allowed: Vec<String>) -> Gate {
        Gate::new(Arc::new(tailnet::whois), allowed)
    }

    /// Logins allowed to call.
    pub fn allowed(&self) -> &[String] {
        &self.allowed
    }

    /// Admit or refuse a caller. May block on WhoIs (run it off the async
    /// executor).
    pub fn check(&self, ip: IpAddr) -> Result<Access, ApiError> {
        let ip = ip.to_canonical();
        if is_loopback(ip) {
            return Ok(Access::Loopback);
        }
        let caller = self.lookup(ip);
        decide(ip, caller, &self.allowed)
    }

    fn lookup(&self, ip: IpAddr) -> Option<Caller> {
        let now = Instant::now();
        {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, c)) = cache.get(&ip) {
                let ttl = if c.is_some() { KNOWN_TTL } else { UNKNOWN_TTL };
                if now.duration_since(*at) < ttl {
                    return c.clone();
                }
            }
        }
        let caller = (self.identify)(ip);
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|_, (at, _)| now.duration_since(*at) < KNOWN_TTL);
        cache.insert(ip, (now, caller.clone()));
        caller
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tracti_model::ApiErrorKind;

    fn caller(machine: &str, login: Option<&str>) -> Caller {
        Caller {
            machine: machine.into(),
            login: login.map(Into::into),
        }
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn loopback_is_trusted_and_keeps_the_claimed_name() {
        let allowed = vec!["me@github".to_string()];
        for a in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            assert_eq!(decide(ip(a), None, &allowed), Ok(Access::Loopback), "{a}");
        }
    }

    #[test]
    fn tailnet_callers_need_an_allowed_login() {
        let allowed = vec!["me@github".to_string()];
        let peer = ip("100.64.0.7");

        let ok = decide(peer, Some(caller("laptop-2", Some("me@github"))), &allowed).unwrap();
        assert!(matches!(ok, Access::Tailnet(c) if c.machine == "laptop-2"));

        for denied in [
            decide(peer, Some(caller("evil", Some("other@github"))), &allowed),
            decide(peer, Some(caller("tagged", None)), &allowed),
            decide(peer, None, &allowed),
            // No allowed logins at all: only loopback gets in.
            decide(peer, Some(caller("laptop-2", Some("me@github"))), &[]),
        ] {
            let e = denied.unwrap_err();
            assert_eq!(e.kind, ApiErrorKind::Forbidden);
        }
    }

    #[test]
    fn gate_caches_whois_per_address() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let gate = Gate::new(
            Arc::new(move |ip: IpAddr| {
                counter.fetch_add(1, Ordering::SeqCst);
                (ip == "100.64.0.7".parse::<IpAddr>().unwrap())
                    .then(|| caller("laptop-2", Some("me@github")))
            }),
            vec!["me@github".into()],
        );
        assert!(matches!(
            gate.check(ip("100.64.0.7")),
            Ok(Access::Tailnet(_))
        ));
        assert!(matches!(
            gate.check(ip("100.64.0.7")),
            Ok(Access::Tailnet(_))
        ));
        // IPv4-mapped form of the same address shares the cache entry.
        assert!(matches!(
            gate.check(ip("::ffff:100.64.0.7")),
            Ok(Access::Tailnet(_))
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(gate.check(ip("100.64.0.9")).is_err());
        assert_eq!(gate.check(ip("127.0.0.1")), Ok(Access::Loopback));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
