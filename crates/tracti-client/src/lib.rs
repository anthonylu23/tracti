//! `tracti-client`: an HTTP implementation of [`TractiApi`] that talks to another
//! machine's `tracti serve` (blocking, no async runtime).
//!
//! `GET` endpoints send their query as a flat query string
//! (`serde_html_form`, lists as repeated keys).
//! Errors come back as [`ApiError`]: transport failures are
//! `ApiErrorKind::Unavailable`, so callers can fall back to local data.

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::io::{BufRead, BufReader};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;
use tracti_model::api::{ApiResult, RangeQuery, routes};
use tracti_model::{
    Account, Allocation, AllocationInput, AllocationKey, ApiError, CheckQuery, CheckResult,
    EfficiencyQuery, EfficiencyTable, ForecastQuery, Machine, MachineSystem, MeterHistoryQuery,
    MeterSeries, MeterWindow, MiscEstimate, MiscQuery, ProjectSummary, Provider, Session,
    SessionQuery, Status, SystemQuery, TractiApi, TreeNode, TreeQuery, UnresolvedDir, UpdateEvent,
    UsageQuery, UsageTable, WindowForecast,
};
use ureq::Agent;
use ureq::http::{Response, StatusCode};

/// Time allowed to establish a connection.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Default overall time for one call.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
/// An event stream that is silent this long is considered dead (the server
/// sends keep-alives every 15 s).
pub const EVENTS_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Largest response body accepted.
const MAX_RESPONSE: u64 = 512 * 1024 * 1024;

/// A `tracti serve` at a base URL, e.g. `http://box2:7878`.
#[derive(Debug, Clone)]
pub struct HttpClient {
    base: String,
    timeout: Duration,
    agent: Agent,
}

impl HttpClient {
    /// A client for the server at `base_url`. A bare host (`box2`) means
    /// `http://box2:7878`.
    pub fn new(base_url: &str) -> ApiResult<HttpClient> {
        Ok(HttpClient {
            base: normalize_base(base_url)?,
            timeout: DEFAULT_TIMEOUT,
            agent: agent(None),
        })
    }

    /// Per-request timeout (default 10 s).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// Follow `GET /v1/events` on a background thread. The channel closes
    /// when the connection drops; the thread also exits once the receiver
    /// is dropped (noticed at the next event).
    pub fn subscribe(&self) -> ApiResult<Receiver<UpdateEvent>> {
        let resp = agent(Some(EVENTS_READ_TIMEOUT))
            .get(&self.url(routes::EVENTS))
            .header("Accept", "text/event-stream")
            .call()
            .map_err(transport)?;
        if !resp.status().is_success() {
            return Err(failure(resp));
        }
        let reader = BufReader::new(resp.into_body().into_reader());
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("tracti-server-events".into())
            .spawn(move || read_events(reader, &tx))
            .map_err(|e| ApiError::internal(format!("cannot start event thread: {e}")))?;
        Ok(rx)
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> ApiResult<T> {
        self.fetch(self.url(path))
    }

    fn get_with<T: DeserializeOwned, Q: Serialize>(&self, path: &str, query: &Q) -> ApiResult<T> {
        self.fetch(self.query_url(path, query)?)
    }

    fn query_url<Q: Serialize>(&self, path: &str, query: &Q) -> ApiResult<String> {
        let qs = serde_html_form::to_string(query)
            .map_err(|e| ApiError::invalid(format!("cannot encode query: {e}")))?;
        let mut url = self.url(path);
        if !qs.is_empty() {
            url.push('?');
            url.push_str(&qs);
        }
        Ok(url)
    }

    fn put_json<T: DeserializeOwned, B: Serialize>(&self, path: &str, body: &B) -> ApiResult<T> {
        let body = serde_json::to_vec(body)
            .map_err(|e| ApiError::invalid(format!("cannot encode request: {e}")))?;
        let resp = self
            .agent
            .put(&self.url(path))
            .config()
            .timeout_global(Some(self.timeout))
            .build()
            .header("Content-Type", "application/json")
            .send(&body[..]);
        decode(resp)
    }

    fn delete_with<Q: Serialize>(&self, path: &str, query: &Q) -> ApiResult<()> {
        let resp = self
            .agent
            .delete(&self.query_url(path, query)?)
            .config()
            .timeout_global(Some(self.timeout))
            .build()
            .call();
        let resp = resp.map_err(transport)?;
        if !resp.status().is_success() {
            return Err(failure(resp));
        }
        Ok(())
    }

    fn fetch<T: DeserializeOwned>(&self, url: String) -> ApiResult<T> {
        let resp = self
            .agent
            .get(&url)
            .config()
            .timeout_global(Some(self.timeout))
            .build()
            .call();
        decode(resp)
    }
}

/// `http://host:port` without a trailing slash.
fn normalize_base(base_url: &str) -> ApiResult<String> {
    let raw = base_url.trim();
    let s = raw.trim_end_matches('/');
    let base = if raw.contains("://") {
        s.to_string()
    } else if s.is_empty() {
        return Err(ApiError::invalid("empty server URL"));
    } else {
        // Bare `host` or `host:port`: plain HTTP over the tailnet.
        let has_port = s
            .rsplit_once(':')
            .is_some_and(|(h, p)| !h.ends_with(':') && p.chars().all(|c| c.is_ascii_digit()));
        if has_port {
            format!("http://{s}")
        } else {
            format!("http://{s}:{}", routes::DEFAULT_PORT)
        }
    };
    let uri: ureq::http::Uri = base
        .parse()
        .map_err(|e| ApiError::invalid(format!("invalid server URL `{base_url}`: {e}")))?;
    match (uri.scheme_str(), uri.host()) {
        (Some("http" | "https"), Some(h)) if !h.is_empty() => Ok(base),
        _ => Err(ApiError::invalid(format!(
            "invalid server URL `{base_url}` (expected e.g. http://host:{})",
            routes::DEFAULT_PORT
        ))),
    }
}

fn agent(read_timeout: Option<Duration>) -> Agent {
    Agent::config_builder()
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_per_read(read_timeout)
        .http_status_as_error(false)
        // The server is reached directly over the tailnet, never via a proxy.
        .proxy(None)
        .user_agent(concat!("tracti/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

/// A transport failure: the server could not be reached or stopped answering.
fn transport(e: ureq::Error) -> ApiError {
    match e {
        ureq::Error::BadUri(_) | ureq::Error::Http(_) => {
            ApiError::invalid(format!("invalid request: {e}"))
        }
        ureq::Error::BodyExceedsLimit(_) => ApiError::internal(format!("server response: {e}")),
        e => ApiError::unavailable(format!("server unreachable: {e}")),
    }
}

/// The error a non-2xx response carries.
fn failure(mut resp: Response<ureq::Body>) -> ApiError {
    let status = resp.status();
    let body = resp
        .body_mut()
        .with_config()
        .limit(1024 * 1024)
        .read_to_vec()
        .unwrap_or_default();
    error_body(status, &body)
}

fn error_body(status: StatusCode, body: &[u8]) -> ApiError {
    serde_json::from_slice::<ApiError>(body).unwrap_or_else(|_| {
        let text = String::from_utf8_lossy(body);
        let text: String = text.trim().chars().take(200).collect();
        ApiError::internal(format!("server answered {status}: {text}"))
    })
}

fn decode<T: DeserializeOwned>(resp: Result<Response<ureq::Body>, ureq::Error>) -> ApiResult<T> {
    let mut resp = resp.map_err(transport)?;
    let status = resp.status();
    let body = resp
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE)
        .read_to_vec()
        .map_err(transport)?;
    if !status.is_success() {
        return Err(error_body(status, &body));
    }
    serde_json::from_slice(&body)
        .map_err(|e| ApiError::internal(format!("invalid response from server: {e}")))
}

/// Percent-encode one path segment (ids are opaque strings).
fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Read a server-sent event stream, forwarding each event's JSON `data`
/// as a [`UpdateEvent`]. Returns when the stream ends or fails, or when the
/// receiver is gone.
fn read_events(mut reader: impl BufRead, tx: &Sender<UpdateEvent>) {
    let mut data = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let l = line.trim_end_matches(['\r', '\n']);
        if l.is_empty() {
            if !data.is_empty() {
                match serde_json::from_str::<UpdateEvent>(&data) {
                    Ok(ev) => {
                        if tx.send(ev).is_err() {
                            return;
                        }
                    }
                    Err(e) => tracing::debug!("ignoring malformed server event: {e}"),
                }
                data.clear();
            }
            continue;
        }
        // Comments (keep-alives), `event:`, `id:` and `retry:` are ignored.
        if let Some(v) = l.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(v.strip_prefix(' ').unwrap_or(v));
        }
    }
}

impl TractiApi for HttpClient {
    fn available_update(
        &self,
        current: &str,
        channel: tracti_model::UpdateChannel,
    ) -> ApiResult<Option<tracti_model::Release>> {
        tracti_release::available_update(current, channel)
    }

    fn usage(&self, q: &UsageQuery) -> ApiResult<UsageTable> {
        self.get_with(routes::USAGE, q)
    }
    fn sessions(&self, q: &SessionQuery) -> ApiResult<Vec<Session>> {
        self.get_with(routes::SESSIONS, q)
    }
    fn session(&self, provider: Provider, session_id: &str) -> ApiResult<Session> {
        self.get(&routes::session(provider, &encode_segment(session_id)))
    }
    fn tree(&self, q: &TreeQuery) -> ApiResult<TreeNode> {
        self.get_with(routes::TREE, q)
    }
    fn accounts(&self) -> ApiResult<Vec<Account>> {
        self.get(routes::ACCOUNTS)
    }
    fn machines(&self) -> ApiResult<Vec<Machine>> {
        self.get(routes::MACHINES)
    }
    fn projects(&self, q: &RangeQuery) -> ApiResult<Vec<ProjectSummary>> {
        self.get_with(routes::PROJECTS, q)
    }
    fn unresolved(&self, q: &RangeQuery) -> ApiResult<Vec<UnresolvedDir>> {
        self.get_with(routes::UNRESOLVED, q)
    }
    fn meters(&self) -> ApiResult<Vec<MeterWindow>> {
        self.get(routes::METERS)
    }
    fn pricing(&self) -> ApiResult<Vec<tracti_model::PricingTable>> {
        self.get(routes::PRICING)
    }
    fn status(&self) -> ApiResult<Status> {
        self.get(routes::STATUS)
    }
    fn meter_history(&self, q: &MeterHistoryQuery) -> ApiResult<Vec<MeterSeries>> {
        self.get_with(routes::METER_HISTORY, q)
    }
    fn forecast(&self, q: &ForecastQuery) -> ApiResult<Vec<WindowForecast>> {
        self.get_with(routes::FORECAST, q)
    }
    fn resets(&self, q: &tracti_model::ResetsQuery) -> ApiResult<tracti_model::Resets> {
        self.get_with(routes::RESETS, q)
    }
    fn misc(&self, q: &MiscQuery) -> ApiResult<Vec<MiscEstimate>> {
        self.get_with(routes::MISC, q)
    }
    fn efficiency(&self, q: &EfficiencyQuery) -> ApiResult<EfficiencyTable> {
        self.get_with(routes::EFFICIENCY, q)
    }
    fn allocations(&self) -> ApiResult<Vec<Allocation>> {
        self.get(routes::ALLOCATIONS)
    }
    fn put_allocation(&self, a: &AllocationInput) -> ApiResult<Allocation> {
        self.put_json(routes::ALLOCATIONS, a)
    }
    fn delete_allocation(&self, k: &AllocationKey) -> ApiResult<()> {
        self.delete_with(routes::ALLOCATIONS, k)
    }
    fn check(&self, q: &CheckQuery) -> ApiResult<CheckResult> {
        self.get_with(routes::CHECK, q)
    }
    fn system(&self, q: &SystemQuery) -> ApiResult<Vec<MachineSystem>> {
        self.get_with(routes::SYSTEM, q)
    }
    // Peers are found and edited on the machine that pulls them: `tracti
    // serve` does not offer them.
    fn discover_peers(
        &self,
        _q: &tracti_model::DiscoverQuery,
    ) -> ApiResult<Vec<tracti_model::PeerCandidate>> {
        Err(peers_are_local())
    }
    fn probe_peer(&self, _p: &tracti_model::PeerInput) -> ApiResult<tracti_model::Probe> {
        Err(peers_are_local())
    }
    fn add_peer(&self, _p: &tracti_model::PeerInput) -> ApiResult<tracti_model::PeerCandidate> {
        Err(peers_are_local())
    }
    fn remove_peer(&self, _k: &tracti_model::PeerKey) -> ApiResult<()> {
        Err(peers_are_local())
    }
}

fn peers_are_local() -> ApiError {
    ApiError::forbidden(
        "peers are managed on the machine that pulls them, not over --remote: run this there",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracti_model::{ApiErrorKind, UpdateKind};

    fn round_trip<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(q: &T) -> String {
        let qs = serde_html_form::to_string(q).unwrap();
        let back: T = serde_html_form::from_str(&qs).unwrap();
        assert_eq!(&back, q, "{qs}");
        qs
    }

    #[test]
    fn query_strings_round_trip() {
        let q: UsageQuery = serde_json::from_value(serde_json::json!({
            "from": "2026-12-01T00:00:00Z",
            "to": "2026-12-02T12:30:00Z",
            "group_by": ["project", "model", "machine"],
            "filter": ["proj:github.com/me/repo", "acct:claude:CL-1", "machine:my box"],
            "bucket": "day",
            "tz_offset_secs": -21600,
            "limit": 5
        }))
        .unwrap();
        let qs = round_trip(&q);
        assert!(qs.contains("group_by=project&group_by=model"), "{qs}");

        // One list element, and absent options.
        let q = UsageQuery {
            group_by: vec![tracti_model::Dim::Provider],
            ..Default::default()
        };
        assert_eq!(round_trip(&q), "group_by=provider&tz_offset_secs=0");
        round_trip(&UsageQuery::default());

        let s: SessionQuery = serde_json::from_value(serde_json::json!({
            "from": "2026-12-01T00:00:00Z",
            "filter": ["provider:codex"],
            "live": true,
            "include_children": true,
            "limit": 10
        }))
        .unwrap();
        round_trip(&s);
        let t: TreeQuery = serde_json::from_value(serde_json::json!({
            "root": "acct:codex:OA-1",
            "to": "2026-12-03T00:00:00Z",
            "depth": 2
        }))
        .unwrap();
        round_trip(&t);
        round_trip(&RangeQuery::default());
    }

    #[test]
    fn base_urls_are_normalized() {
        let n = |s: &str| normalize_base(s).unwrap();
        assert_eq!(n("http://box2:7878/"), "http://box2:7878");
        assert_eq!(n("box2"), "http://box2:7878");
        assert_eq!(n("box2:9000"), "http://box2:9000");
        assert_eq!(n("100.64.0.1"), "http://100.64.0.1:7878");
        assert_eq!(n("https://hub.example"), "https://hub.example");
        for bad in ["", "ftp://x", "http://"] {
            assert_eq!(
                normalize_base(bad).unwrap_err().kind,
                ApiErrorKind::InvalidArgument,
                "{bad}"
            );
        }
    }

    #[test]
    fn session_ids_are_path_safe() {
        assert_eq!(encode_segment("0a1b-2C_3.d~"), "0a1b-2C_3.d~");
        assert_eq!(encode_segment("a/b c"), "a%2Fb%20c");
    }

    #[test]
    fn sse_lines_become_events() {
        let stream = concat!(
            ": keep-alive\n\n",
            "data: {\"kind\":\"pull\",\"machine\":\"laptop\",\"rows\":3,\"at\":\"2026-12-01T00:00:00Z\"}\n\n",
            "event: other\r\ndata:not json\r\n\r\n",
            "data:{\"kind\":\"scan\",\"machine\":\"hub\",\n",
            "data:\"rows\":1,\"at\":\"2026-12-01T00:00:01Z\"}\n\n",
            "data: {\"kind\":\"scan\"" // truncated: never dispatched
        );
        let (tx, rx) = mpsc::channel();
        read_events(std::io::Cursor::new(stream), &tx);
        drop(tx);
        let got: Vec<UpdateEvent> = rx.iter().collect();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].kind, UpdateKind::Pull);
        assert_eq!((got[0].machine.as_str(), got[0].rows), ("laptop", 3));
        assert_eq!(got[1].kind, UpdateKind::Scan);
    }

    #[test]
    fn error_bodies_decode() {
        let e = error_body(
            StatusCode::NOT_FOUND,
            br#"{"kind":"not_found","message":"no such session"}"#,
        );
        assert_eq!(e, ApiError::not_found("no such session"));
        let e = error_body(StatusCode::BAD_GATEWAY, b"<html>bad gateway</html>");
        assert_eq!(e.kind, ApiErrorKind::Internal);
        assert!(e.message.contains("502"), "{}", e.message);
    }
}

#[cfg(unix)]
pub mod jobs_identity;
#[cfg(unix)]
mod token;
#[cfg(unix)]
pub use token::JobToken;
#[cfg(unix)]
mod jobs;
#[cfg(unix)]
pub use jobs::JobsClient;
