//! Plan usage from the providers' own endpoints (the numbers behind
//! Claude Code's `/usage` and Codex's rate-limit display).
//!
//! - Claude: `GET https://api.anthropic.com/api/oauth/usage` with the
//!   Claude Code OAuth login (`~/.claude/.credentials.json`).
//! - Codex: `GET https://chatgpt.com/backend-api/wham/usage` with the Codex
//!   CLI's ChatGPT login (`~/.codex/auth.json`).
//! - Antigravity: no request of ours; `agy usage --json` is run instead
//!   ([`antigravity`]), so tracti never handles its login.
//!
//! Both endpoints are undocumented and may change without notice, so the
//! clients follow these safety rules:
//!
//! - Credentials are read, never written or refreshed (the tools own them;
//!   rotating a refresh token would log the user out). Tokens live only in
//!   a [`Request`]'s headers, whose `Debug` output hides them.
//! - Failures are fixed, credential-free codes ([`Failure`]), never error
//!   text from a library (which could quote a header).
//! - No redirects (the request carries a bearer token), no proxy, HTTPS
//!   only, bounded time and body, JSON without NaN/Infinity.
//! - A window whose value or reset time is implausible is left out rather
//!   than stored as a guess.

pub mod antigravity;
pub mod claude;
pub mod codex;

use crate::Roots;
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;
use std::io::Read;
use std::path::Path;
use std::time::Duration;
use tracti_model::{MeterReading, Provider};

/// Largest response body accepted.
pub const MAX_BODY: u64 = 1024 * 1024;
/// Largest credentials file read.
const MAX_CREDENTIALS: u64 = 1024 * 1024;
/// Longest backoff after failures, and the cap on a server's Retry-After.
pub const MAX_BACKOFF_SECS: u64 = 900;
/// Slack allowed past a window's length when checking its reset time.
const RESET_SLACK: TimeDelta = TimeDelta::hours(1);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const OVERALL_TIMEOUT: Duration = Duration::from_secs(20);

/// A failed poll, as a fixed code that never carries credential material:
/// `http-<status>`, `network`, `timeout`, `too-large`, `bad-json`,
/// `bad-response`, `credentials`, `token-expired`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub code: String,
    /// Seconds the server asked us to wait (`Retry-After`), capped.
    pub retry_after: Option<u64>,
}

impl Failure {
    pub fn new(code: &str) -> Failure {
        Failure {
            code: code.to_string(),
            retry_after: None,
        }
    }
}

/// One GET to a usage endpoint. `Debug` shows header names only.
pub struct Request {
    pub url: &'static str,
    pub headers: Vec<(&'static str, String)>,
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.headers.iter().map(|(n, _)| *n).collect();
        f.debug_struct("Request")
            .field("url", &self.url)
            .field("headers", &names)
            .finish()
    }
}

/// What came back from the endpoint.
#[derive(Debug, Clone, PartialEq)]
pub struct HttpResponse {
    pub status: u16,
    /// The raw `Retry-After` header, if any.
    pub retry_after: Option<String>,
    pub body: Vec<u8>,
}

/// The network. [`Https`] is the real one; tests answer from memory.
pub trait Transport {
    /// Perform `req`. Transport-level failures are [`Failure`]s
    /// (`network`, `timeout`, `too-large`); any HTTP status is a response.
    fn get(&self, req: &Request) -> Result<HttpResponse, Failure>;
}

/// HTTPS with `ureq`: no redirects, no proxy, 5 s to connect, 20 s in
/// all, at most [`MAX_BODY`] bytes.
pub struct Https {
    agent: ureq::Agent,
}

impl Default for Https {
    fn default() -> Self {
        let agent = ureq::Agent::config_builder()
            .https_only(true)
            .max_redirects(0)
            .proxy(None)
            .http_status_as_error(false)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(OVERALL_TIMEOUT))
            .user_agent(concat!("tracti/", env!("CARGO_PKG_VERSION")))
            .build()
            .new_agent();
        Https { agent }
    }
}

impl Transport for Https {
    fn get(&self, req: &Request) -> Result<HttpResponse, Failure> {
        let mut r = self.agent.get(req.url);
        for (name, value) in &req.headers {
            r = r.header(*name, value);
        }
        // Library errors are mapped to codes, never formatted: their text
        // could quote the request.
        let mut resp = r.call().map_err(transport_failure)?;
        let status = resp.status().as_u16();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let body = resp
            .body_mut()
            .with_config()
            .limit(MAX_BODY)
            .read_to_vec()
            .map_err(transport_failure)?;
        Ok(HttpResponse {
            status,
            retry_after,
            body,
        })
    }
}

fn transport_failure(e: ureq::Error) -> Failure {
    Failure::new(match e {
        ureq::Error::Timeout(_) => "timeout",
        ureq::Error::BodyExceedsLimit(_) => "too-large",
        _ => "network",
    })
}

/// `Retry-After` in seconds (the HTTP-date form is ignored), capped at
/// [`MAX_BACKOFF_SECS`].
fn retry_after_secs(v: &str) -> Option<u64> {
    let s: f64 = v.trim().parse().ok()?;
    (s.is_finite() && s >= 0.0).then(|| (s.ceil() as u64).min(MAX_BACKOFF_SECS))
}

/// GET `req` and parse a successful JSON body.
pub fn fetch_json(transport: &dyn Transport, req: &Request) -> Result<Value, Failure> {
    let resp = transport.get(req)?;
    if !(200..300).contains(&resp.status) {
        return Err(Failure {
            code: format!("http-{}", resp.status),
            retry_after: resp.retry_after.as_deref().and_then(retry_after_secs),
        });
    }
    if resp.body.len() as u64 > MAX_BODY {
        return Err(Failure::new("too-large"));
    }
    // serde_json rejects NaN/Infinity and bounds nesting depth.
    serde_json::from_slice(&resp.body).map_err(|_| Failure::new("bad-json"))
}

/// The login a machine can poll with, read from a tool's credentials file.
pub struct Credentials {
    pub provider: Provider,
    pub account_id: String,
    /// Plan label from the login (Claude: "Max 5x"; Codex: `plus`).
    pub plan: Option<String>,
    /// When the access token expires, if known.
    pub expires_at: Option<DateTime<Utc>>,
    token: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("provider", &self.provider)
            .field("account_id", &self.account_id)
            .field("plan", &self.plan)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl Credentials {
    /// `provider:account`, as reported in errors.
    pub fn key(&self) -> String {
        format!("{}:{}", self.provider.as_str(), self.account_id)
    }

    /// The request to the provider's usage endpoint.
    pub fn request(&self) -> Request {
        match self.provider {
            Provider::Codex => codex::request(self),
            _ => claude::request(self),
        }
    }

    /// Readings from a usage response, observed at `observed`.
    pub fn parse(&self, payload: &Value, observed: DateTime<Utc>) -> Vec<MeterReading> {
        match self.provider {
            Provider::Codex => {
                codex::parse(payload, &self.account_id, self.plan.as_deref(), observed)
            }
            _ => claude::parse(payload, &self.account_id, self.plan.as_deref(), observed),
        }
    }
}

/// This machine's login for `provider`: `Ok(None)` when there is none (no
/// file, or no subscription login in it), `Err` when it is unusable.
pub fn credentials(provider: Provider, roots: &Roots) -> Result<Option<Credentials>, Failure> {
    match provider {
        Provider::Claude => claude::credentials(roots),
        Provider::Codex => codex::credentials(roots),
        _ => Ok(None),
    }
}

/// Poll `creds`' endpoint once, at `now`. A response that yields no
/// reading at all is `bad-response` unless the provider reported its
/// windows as unlimited (Claude `null`), which is an empty success.
pub fn poll(
    creds: &Credentials,
    transport: &dyn Transport,
    now: DateTime<Utc>,
) -> Result<Vec<MeterReading>, Failure> {
    // Only Claude and Codex poll over HTTP; Antigravity has no
    // `Credentials` (see [`antigravity::poll`]).
    if !matches!(creds.provider, Provider::Claude | Provider::Codex) {
        return Err(Failure::new("credentials"));
    }
    if creds.expires_at.is_some_and(|t| t <= now) {
        return Err(Failure::new("token-expired"));
    }
    let payload = fetch_json(transport, &creds.request())?;
    let valid = match creds.provider {
        Provider::Codex => codex::looks_valid(&payload),
        _ => claude::looks_valid(&payload),
    };
    if !valid {
        return Err(Failure::new("bad-response"));
    }
    Ok(creds.parse(&payload, now))
}

/// A credentials file: `Ok(None)` if absent, `credentials` if unreadable,
/// oversized or not JSON. Opened read-only.
fn read_json_file(path: &Path) -> Result<Option<Value>, Failure> {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Failure::new("credentials")),
    };
    let mut bytes = Vec::new();
    file.take(MAX_CREDENTIALS + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Failure::new("credentials"))?;
    if bytes.len() as u64 > MAX_CREDENTIALS {
        return Err(Failure::new("credentials"));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| Failure::new("credentials"))
}

/// A bearer token safe to put in a header.
fn valid_token(t: &str) -> bool {
    (8..=8192).contains(&t.len())
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~+/=-".contains(&b))
}

/// An account id safe to put in a header and a database key.
fn valid_account(a: &str) -> bool {
    (1..=256).contains(&a.len())
        && a.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// A short printable label (model names, surface keys) for a scope.
fn valid_label(s: &str) -> bool {
    (1..=64).contains(&s.chars().count()) && !s.chars().any(char::is_control)
}

/// A utilisation percentage, clamped to 0–100; `None` unless a plausible
/// finite number (up to 10× over).
fn pct(v: Option<&Value>) -> Option<f64> {
    let v = v?.as_f64()?;
    (v.is_finite() && (0.0..=1000.0).contains(&v)).then(|| v.min(100.0))
}

/// A reset time is plausible when it lies after the observation and at
/// most one window length (plus slack) ahead. A reset in the past describes
/// a window that has already ended.
fn plausible_reset(resets: Option<DateTime<Utc>>, observed: DateTime<Utc>, minutes: u64) -> bool {
    match resets {
        None => true,
        Some(r) => r > observed && r <= observed + TimeDelta::minutes(minutes as i64) + RESET_SLACK,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Answers every request with one canned response and records the
    /// requests' `Debug` output.
    pub(crate) struct Canned {
        pub answer: Result<HttpResponse, Failure>,
        pub seen: RefCell<Vec<String>>,
    }

    impl Canned {
        pub(crate) fn status(status: u16, body: &str) -> Canned {
            Canned {
                answer: Ok(HttpResponse {
                    status,
                    retry_after: Some("120".into()),
                    body: body.as_bytes().to_vec(),
                }),
                seen: RefCell::default(),
            }
        }
    }

    impl Transport for Canned {
        fn get(&self, req: &Request) -> Result<HttpResponse, Failure> {
            self.seen.borrow_mut().push(format!("{req:?}"));
            self.answer.clone()
        }
    }

    fn code(status: u16, body: &str) -> String {
        let req = Request {
            url: "https://example.invalid/",
            headers: vec![("Authorization", "Bearer SECRET-TOKEN".into())],
        };
        let t = Canned::status(status, body);
        let e = fetch_json(&t, &req).unwrap_err();
        assert!(!format!("{e:?} {:?}", t.seen.borrow()).contains("SECRET"));
        e.code
    }

    #[test]
    fn statuses_and_bodies_become_fixed_codes() {
        assert_eq!(code(429, "{}"), "http-429");
        assert_eq!(code(302, ""), "http-302");
        assert_eq!(code(200, "{nope"), "bad-json");
        assert_eq!(code(200, r#"{"a": NaN}"#), "bad-json");
        let big = format!(r#"{{"a":"{}"}}"#, "x".repeat(MAX_BODY as usize));
        assert_eq!(code(200, &big), "too-large");

        let req = Request {
            url: "https://example.invalid/",
            headers: vec![],
        };
        let e = fetch_json(&Canned::status(429, ""), &req).unwrap_err();
        assert_eq!(e.retry_after, Some(120));
        assert!(fetch_json(&Canned::status(200, "{}"), &req).is_ok());
    }

    #[test]
    fn retry_after_is_seconds_and_capped() {
        assert_eq!(retry_after_secs("30"), Some(30));
        assert_eq!(retry_after_secs(" 1.5 "), Some(2));
        assert_eq!(retry_after_secs("99999"), Some(MAX_BACKOFF_SECS));
        assert_eq!(retry_after_secs("-1"), None);
        assert_eq!(retry_after_secs("inf"), None);
        assert_eq!(retry_after_secs("Wed, 21 Oct 2026 07:28:00 GMT"), None);
    }

    #[test]
    fn token_and_label_checks() {
        assert!(valid_token("abcDEF012._~+/=-"));
        assert!(!valid_token("short"));
        assert!(!valid_token("has space in it"));
        assert!(!valid_token("line\r\nInjected: x"));
        assert!(valid_account("a1b2-c3d4"));
        assert!(!valid_account(""));
        assert!(!valid_account("a b"));
        assert!(valid_label("Fable"));
        assert!(!valid_label("bad\nlabel"));
        assert_eq!(pct(Some(&serde_json::json!(39.6))), Some(39.6));
        assert_eq!(pct(Some(&serde_json::json!(140))), Some(100.0));
        assert_eq!(pct(Some(&serde_json::json!(-1))), None);
        assert_eq!(pct(Some(&serde_json::json!(5000))), None);
        assert_eq!(pct(Some(&serde_json::json!("40"))), None);
        assert_eq!(pct(Some(&serde_json::json!(true))), None);
        assert_eq!(pct(None), None);
    }

    #[test]
    fn credentials_debug_hides_the_token() {
        let c = Credentials {
            provider: Provider::Claude,
            account_id: "acct".into(),
            plan: None,
            expires_at: None,
            token: "SECRET-TOKEN-VALUE".into(),
        };
        assert!(!format!("{c:?} {:?}", c.request()).contains("SECRET"));
    }
}
