//! The HTTP surface: routes, the query-string extractor, error mapping,
//! caller admission and server-sent events.

use crate::auth::{Access, Gate};
use axum::Json;
use axum::Router;
use axum::extract::rejection::JsonRejection;
use axum::extract::rejection::PathRejection;
use axum::extract::{ConnectInfo, FromRequestParts, Path, Request, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{Stream, StreamExt};
use serde::de::DeserializeOwned;
use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, watch};
use tokio_stream::wrappers::BroadcastStream;
use tracti_engine::SharedEngine;
use tracti_model::api::{ApiResult, RangeQuery, routes};
use tracti_model::{
    AllocationInput, AllocationKey, ApiError, ApiErrorKind, CheckQuery, EfficiencyQuery,
    ForecastQuery, MeterHistoryQuery, MiscQuery, Provider, SessionQuery, TractiApi, TreeQuery,
    UpdateEvent, UsageQuery,
};

/// Interval of SSE keep-alive comments (clients may use a read timeout of
/// a few multiples of this to detect a dead server).
pub const SSE_KEEP_ALIVE: Duration = Duration::from_secs(15);
const EVENT_BACKLOG: usize = 256;

/// Everything a request handler needs. Cheap to clone.
#[derive(Clone)]
pub struct ServerState {
    engine: SharedEngine,
    jobs: Option<crate::JobRoutes>,
    gate: Arc<Gate>,
    /// Host names (besides IP literals and `localhost`) requests may be
    /// addressed to; lowercase, without port. Guards against DNS rebinding.
    hosts: Arc<Vec<String>>,
    events: broadcast::Sender<UpdateEvent>,
    shutdown: Arc<watch::Sender<bool>>,
}

impl ServerState {
    pub fn new(engine: SharedEngine, gate: Gate) -> ServerState {
        ServerState {
            engine,
            jobs: None,
            gate: Arc::new(gate),
            hosts: Arc::new(Vec::new()),
            events: broadcast::channel(EVENT_BACKLOG).0,
            shutdown: Arc::new(watch::channel(false).0),
        }
    }

    /// Also accept requests addressed to these host names (e.g. the server's
    /// MagicDNS label and hostname). A name also admits `<name>.<domain>`.
    pub fn with_hosts(mut self, hosts: Vec<String>) -> ServerState {
        self.hosts = Arc::new(hosts.into_iter().map(|h| h.to_lowercase()).collect());
        self
    }

    pub fn with_jobs(mut self, jobs: crate::JobRoutes) -> Self {
        self.jobs = Some(jobs);
        self
    }

    pub(crate) fn jobs_published(&self) -> bool {
        self.jobs.as_ref().is_some_and(crate::JobRoutes::published)
    }

    pub fn engine(&self) -> &SharedEngine {
        &self.engine
    }

    /// Publish a change to `GET /v1/events` subscribers.
    pub fn publish(&self, event: UpdateEvent) {
        // No subscribers is fine.
        let _ = self.events.send(event);
    }

    /// Subscribe to published changes (what `GET /v1/events` streams).
    pub fn subscribe(&self) -> broadcast::Receiver<UpdateEvent> {
        self.events.subscribe()
    }

    /// Ask every server, event stream and the scanner to stop.
    pub fn shutdown(&self) {
        #[cfg(unix)]
        if let Some(jobs) = &self.jobs {
            jobs.stop_lookup();
        }
        self.shutdown.send_replace(true);
    }

    /// Resolves once [`ServerState::shutdown`] has been called.
    pub fn stopped(&self) -> impl Future<Output = ()> + Send + use<> {
        let mut rx = self.shutdown.subscribe();
        async move {
            let _ = rx.wait_for(|stop| *stop).await;
        }
    }

    /// Run a blocking engine call off the async executor.
    async fn call<T, F>(&self, f: F) -> Result<Json<T>, Failure>
    where
        T: Send + 'static,
        F: FnOnce(&SharedEngine) -> ApiResult<T> + Send + 'static,
    {
        let engine = self.engine.clone();
        match tokio::task::spawn_blocking(move || f(&engine)).await {
            Ok(r) => r.map(Json).map_err(Failure::from),
            Err(e) => Err(ApiError::internal(format!("handler failed: {e}")).into()),
        }
    }
}

/// The API routes, with caller admission on every one of them.
pub fn router(state: ServerState) -> Router {
    let usage = Router::new()
        .route(routes::USAGE, get(usage))
        .route(routes::SESSIONS, get(sessions))
        .route(routes::SESSION, get(session))
        .route(routes::TREE, get(tree))
        .route(routes::ACCOUNTS, get(accounts))
        .route(routes::MACHINES, get(machines))
        .route(routes::PROJECTS, get(projects))
        .route(routes::UNRESOLVED, get(unresolved))
        .route(routes::METERS, get(meters))
        .route(routes::PRICING, get(pricing))
        .route(routes::STATUS, get(status))
        .route(routes::METER_HISTORY, get(meter_history))
        .route(routes::FORECAST, get(forecast))
        .route(routes::RESETS, get(resets))
        .route(routes::MISC, get(misc))
        .route(routes::EFFICIENCY, get(efficiency))
        .route(routes::SYSTEM, get(system))
        .route(
            routes::ALLOCATIONS,
            get(allocations)
                .put(put_allocation)
                .delete(delete_allocation),
        )
        .route(routes::CHECK, get(check))
        .route(routes::EVENTS, get(events))
        .fallback(not_found)
        .layer(middleware::from_fn_with_state(state.clone(), admit))
        .with_state(state.clone());
    match state.jobs {
        Some(jobs) => jobs.router(usage, state.hosts),
        None => usage,
    }
}

/// Serve the server's routes on an already-bound listener until
/// [`ServerState::shutdown`].
pub async fn serve_on(
    listener: tokio::net::TcpListener,
    state: ServerState,
) -> std::io::Result<()> {
    let stopped = state.stopped();
    let Some(jobs) = state.jobs.as_ref() else {
        let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
        return axum::serve(listener, app)
            .with_graceful_shutdown(stopped)
            .await;
    };
    let listeners = serve_listeners(listener, state.clone(), jobs.activation());
    tokio::pin!(listeners);
    tokio::select! {
        result = &mut listeners => return result,
        _ = stopped => {}
    }
    // A slot exists even for disabled jobs. Limit both accept loops
    // together only once the companion has actually published routes.
    if state.jobs_published() {
        tokio::time::timeout(crate::DRAIN, listeners)
            .await
            .unwrap_or(Ok(()))
    } else {
        listeners.await
    }
}

async fn serve_listeners(
    listener: tokio::net::TcpListener,
    state: ServerState,
    activation: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let stopped = state.stopped();
    let mut usage = state.clone();
    usage.jobs = None;
    let app = router(usage).into_make_service_with_connect_info::<SocketAddr>();
    // Hand over the listener, never an accepted connection. Existing usage
    // connections drain normally and cannot enter jobs without ingress limits.
    let (send, receive) = tokio::sync::oneshot::channel();
    let startup = StartupListener {
        listener: Some(listener),
        enabled: activation,
        send: Some(send),
    };
    // TapIo supplies Axum's standard SocketAddr ConnectInfo implementation.
    use axum::serve::ListenerExt;
    let original = axum::serve(startup.tap_io(|_| {}), app)
        .with_graceful_shutdown(stopped)
        .into_future();
    let enabled = async move {
        tokio::select! {
            biased;
            _ = state.stopped() => {}
            listener = receive => {
                if let Ok(listener) = listener {
                    crate::jobs::serve(listener, router(state.clone()), state.stopped()).await?;
                }
            }
        }
        Ok(())
    };
    let (old, new) = tokio::join!(original, enabled);
    old.and(new)
}

struct StartupListener {
    listener: Option<tokio::net::TcpListener>,
    enabled: watch::Receiver<bool>,
    send: Option<tokio::sync::oneshot::Sender<tokio::net::TcpListener>>,
}
impl axum::serve::Listener for StartupListener {
    type Io = tokio::net::TcpStream;
    type Addr = SocketAddr;
    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener
            .as_ref()
            .ok_or(std::io::ErrorKind::NotConnected)?
            .local_addr()
    }
    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        tokio::select! {
            biased;
            _=self.enabled.wait_for(|v|*v)=>{
                let _=self.send.take().unwrap().send(self.listener.take().unwrap());
            }
            pair=axum::serve::Listener::accept(self.listener.as_mut().unwrap())=>return pair,
        }
        std::future::pending().await
    }
}

/// An [`ApiError`] with its HTTP status.
#[derive(Debug)]
pub struct Failure {
    status: StatusCode,
    error: ApiError,
}

impl Failure {
    fn new(status: StatusCode, error: ApiError) -> Failure {
        Failure { status, error }
    }
}

/// The status code of an API error.
pub fn status_of(kind: ApiErrorKind) -> StatusCode {
    match kind {
        ApiErrorKind::InvalidArgument => StatusCode::BAD_REQUEST,
        ApiErrorKind::NotFound => StatusCode::NOT_FOUND,
        ApiErrorKind::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        ApiErrorKind::Forbidden => StatusCode::FORBIDDEN,
        ApiErrorKind::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

impl From<ApiError> for Failure {
    fn from(error: ApiError) -> Failure {
        Failure {
            status: status_of(error.kind),
            error,
        }
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.status, Json(self.error)).into_response()
    }
}

/// A `GET` query string decoded with `serde_html_form` (lists are repeated
/// keys). Malformed queries are a 400 with an [`ApiError`] body.
pub struct Qs<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequestParts<S> for Qs<T> {
    type Rejection = Failure;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let query = parts.uri.query().unwrap_or("");
        serde_html_form::from_str(query)
            .map(Qs)
            .map_err(|e| ApiError::invalid(format!("invalid query string: {e}")).into())
    }
}

/// Admit the caller (see [`crate::auth`]) and record its [`Access`] for
/// the handler.
async fn admit(State(state): State<ServerState>, mut req: Request, next: Next) -> Response {
    let Some(ConnectInfo(peer)) = req.extensions().get::<ConnectInfo<SocketAddr>>().copied() else {
        let e = ApiError::forbidden("unknown peer address");
        return Failure::new(StatusCode::FORBIDDEN, e).into_response();
    };
    if let Err(e) = browser_guard(&req, &state.hosts) {
        tracing::warn!(peer = %peer, path = req.uri().path(), "refused: {}", e.message);
        return Failure::new(StatusCode::FORBIDDEN, e).into_response();
    }
    let ip = peer.ip();
    if crate::auth::is_loopback(ip) && is_proxied(&req) {
        let e = ApiError::forbidden(
            "proxied requests are not accepted: connect to the server's tailnet address directly",
        );
        return Failure::new(StatusCode::FORBIDDEN, e).into_response();
    }
    let access = if crate::auth::is_loopback(ip) {
        Ok(Access::Loopback)
    } else {
        let gate = state.gate.clone();
        tokio::task::spawn_blocking(move || gate.check(ip))
            .await
            .unwrap_or_else(|e| Err(ApiError::internal(format!("identifying caller: {e}"))))
    };
    match access {
        Ok(access) => {
            req.extensions_mut().insert(access);
            next.run(req).await
        }
        Err(e) if e.kind == ApiErrorKind::Internal => Failure::from(e).into_response(),
        Err(e) => {
            tracing::warn!(peer = %peer, path = req.uri().path(), "refused: {}", e.message);
            Failure::new(StatusCode::FORBIDDEN, e).into_response()
        }
    }
}

/// Refuse what only browsers send, so web pages (open on this machine or
/// on any allowed node) cannot read or write the API: any `Origin` header,
/// and a `Host` that is not an IP literal, `localhost` or one of this
/// machine's own names (DNS rebinding). Reads are `GET`/`HEAD`; the only
/// writes are `PUT` (JSON body) and `DELETE` on allocations.
pub fn browser_guard(req: &Request, hosts: &[String]) -> Result<(), ApiError> {
    let h = req.headers();
    if h.contains_key(axum::http::header::ORIGIN) {
        return Err(ApiError::forbidden("browser requests are not accepted"));
    }
    if let Some(host) = h.get(axum::http::header::HOST) {
        let host = host.to_str().unwrap_or("").to_lowercase();
        if !host_allowed(&host, hosts) {
            return Err(ApiError::forbidden(format!("unexpected Host `{host}`")));
        }
    }
    use axum::http::Method;
    let write_path = req.uri().path() == routes::ALLOCATIONS;
    match *req.method() {
        Method::GET | Method::HEAD => {}
        Method::PUT if write_path => {
            let json = h
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| {
                    v.split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .eq_ignore_ascii_case("application/json")
                });
            if !json {
                return Err(ApiError::forbidden(
                    "writes must be JSON (Content-Type: application/json)",
                ));
            }
        }
        Method::DELETE if write_path => {}
        _ => {
            return Err(ApiError::forbidden(
                "the API is read-only except for allocations (PUT/DELETE /v1/allocations)",
            ));
        }
    }
    Ok(())
}

pub(crate) fn host_allowed(host: &str, hosts: &[String]) -> bool {
    // Strip the port: `[v6]:port`, `name:port`, `v4:port`.
    let name = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        match host.rsplit_once(':') {
            Some((n, port)) if port.chars().all(|c| c.is_ascii_digit()) => n,
            _ => host,
        }
    };
    name.parse::<std::net::IpAddr>().is_ok()
        || name == "localhost"
        || hosts.iter().any(|h| name == h || is_magicdns_name(name, h))
}

/// `<label>.<tailnet>.ts.net` for the server's own label.
fn is_magicdns_name(name: &str, label: &str) -> bool {
    name.strip_prefix(label)
        .and_then(|r| r.strip_prefix('.'))
        .is_some_and(|r| r.ends_with(".ts.net") || r == "ts.net")
}

/// A loopback connection relaying someone else's request (`tailscale serve`,
/// a reverse proxy) must not inherit loopback trust.
pub(crate) fn is_proxied(req: &Request) -> bool {
    let h = req.headers();
    [
        "x-forwarded-for",
        "forwarded",
        "tailscale-user-login",
        "x-real-ip",
    ]
    .iter()
    .any(|k| h.contains_key(*k))
}

async fn not_found() -> Failure {
    ApiError::not_found("no such endpoint").into()
}

async fn usage(
    State(s): State<ServerState>,
    Qs(q): Qs<UsageQuery>,
) -> Result<impl IntoResponse, Failure> {
    s.call(move |e| e.usage(&q)).await
}

async fn sessions(
    State(s): State<ServerState>,
    Qs(q): Qs<SessionQuery>,
) -> Result<impl IntoResponse, Failure> {
    s.call(move |e| e.sessions(&q)).await
}

async fn session(
    State(s): State<ServerState>,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Result<impl IntoResponse, Failure> {
    let Path((provider, id)) = path.map_err(|r| ApiError::invalid(r.body_text()))?;
    let provider: Provider = provider
        .parse()
        .map_err(|e: tracti_model::ids::ParseIdError| ApiError::invalid(e.to_string()))?;
    s.call(move |e| e.session(provider, &id)).await
}

async fn tree(
    State(s): State<ServerState>,
    Qs(q): Qs<TreeQuery>,
) -> Result<impl IntoResponse, Failure> {
    s.call(move |e| e.tree(&q)).await
}

async fn accounts(State(s): State<ServerState>) -> Result<impl IntoResponse, Failure> {
    s.call(|e| e.accounts()).await
}

async fn machines(State(s): State<ServerState>) -> Result<impl IntoResponse, Failure> {
    s.call(|e| e.machines()).await
}

async fn projects(
    State(s): State<ServerState>,
    Qs(q): Qs<RangeQuery>,
) -> Result<impl IntoResponse, Failure> {
    s.call(move |e| e.projects(&q)).await
}

async fn unresolved(
    State(s): State<ServerState>,
    Qs(q): Qs<RangeQuery>,
) -> Result<impl IntoResponse, Failure> {
    s.call(move |e| e.unresolved(&q)).await
}

async fn meters(State(s): State<ServerState>) -> Result<impl IntoResponse, Failure> {
    s.call(|e| e.meters()).await
}

async fn pricing(State(s): State<ServerState>) -> Result<impl IntoResponse, Failure> {
    s.call(|e| e.pricing()).await
}

async fn status(State(s): State<ServerState>) -> Result<impl IntoResponse, Failure> {
    s.call(|e| e.status()).await
}

async fn meter_history(
    State(s): State<ServerState>,
    Qs(q): Qs<MeterHistoryQuery>,
) -> Result<impl IntoResponse, Failure> {
    s.call(move |e| e.meter_history(&q)).await
}

async fn forecast(
    State(s): State<ServerState>,
    Qs(q): Qs<ForecastQuery>,
) -> Result<impl IntoResponse, Failure> {
    s.call(move |e| e.forecast(&q)).await
}

async fn resets(
    State(s): State<ServerState>,
    Qs(q): Qs<tracti_model::ResetsQuery>,
) -> Result<impl IntoResponse, Failure> {
    s.call(move |e| e.resets(&q)).await
}

async fn misc(
    State(s): State<ServerState>,
    Qs(q): Qs<MiscQuery>,
) -> Result<impl IntoResponse, Failure> {
    s.call(move |e| e.misc(&q)).await
}

async fn efficiency(
    State(s): State<ServerState>,
    Qs(q): Qs<EfficiencyQuery>,
) -> Result<impl IntoResponse, Failure> {
    s.call(move |e| e.efficiency(&q)).await
}

async fn system(
    State(s): State<ServerState>,
    Qs(q): Qs<tracti_model::SystemQuery>,
) -> Result<impl IntoResponse, Failure> {
    s.call(move |e| e.system(&q)).await
}

async fn allocations(State(s): State<ServerState>) -> Result<impl IntoResponse, Failure> {
    s.call(|e| e.allocations()).await
}

async fn put_allocation(
    State(s): State<ServerState>,
    body: Result<Json<AllocationInput>, JsonRejection>,
) -> Result<impl IntoResponse, Failure> {
    let Json(a) = body.map_err(|r| ApiError::invalid(r.body_text()))?;
    s.call(move |e| e.put_allocation(&a)).await
}

async fn delete_allocation(
    State(s): State<ServerState>,
    Qs(k): Qs<AllocationKey>,
) -> Result<impl IntoResponse, Failure> {
    let _ = s.call(move |e| e.delete_allocation(&k)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn check(
    State(s): State<ServerState>,
    Qs(q): Qs<CheckQuery>,
) -> Result<impl IntoResponse, Failure> {
    s.call(move |e| e.check(&q)).await
}

/// `GET /v1/events`: every [`UpdateEvent`] as JSON `data:`, with keep-alives.
async fn events(
    State(s): State<ServerState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let stream = BroadcastStream::new(s.subscribe())
        .filter_map(|r| async move {
            // A lagged receiver skips what it missed.
            let ev = r.ok()?;
            Event::default().json_data(&ev).ok().map(Ok)
        })
        .take_until(s.stopped());
    Sse::new(stream).keep_alive(KeepAlive::new().interval(SSE_KEEP_ALIVE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;

    fn req(method: &str, headers: &[(&str, &str)]) -> Request {
        let mut b = axum::http::Request::builder()
            .method(method)
            .uri("/v1/usage");
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        b.body(Body::empty()).unwrap()
    }

    #[test]
    fn browser_requests_are_refused() {
        let hosts = vec!["box2".to_string()];
        let ok = |m, h: &[(&str, &str)]| browser_guard(&req(m, h), &hosts).is_ok();
        assert!(ok("GET", &[("host", "127.0.0.1:7878")]));
        assert!(ok("GET", &[("host", "box2:7878")]));
        assert!(ok("GET", &[("host", "box2.tail0.ts.net:7878")]));
        assert!(ok("GET", &[("host", "[fd7a::1]:7878")]));
        assert!(ok("GET", &[("host", "localhost:7878")]));
        // Writes other than allocations, and anything a web page sends.
        assert!(!ok(
            "PUT",
            &[
                ("host", "127.0.0.1:7878"),
                ("content-type", "application/json")
            ]
        ));
        assert!(!ok(
            "POST",
            &[
                ("host", "127.0.0.1:7878"),
                ("content-type", "application/json")
            ]
        ));
        assert!(!ok(
            "GET",
            &[
                ("host", "127.0.0.1:7878"),
                ("origin", "https://evil.example")
            ]
        ));
        // DNS rebinding: the page's own name pointing at this machine.
        assert!(!ok("GET", &[("host", "evil.example:7878")]));
        assert!(!ok("GET", &[("host", "box2.evil.example")]));
        assert!(!ok("GET", &[("host", "notbox2:7878")]));
    }

    #[test]
    fn allocation_writes_need_json_and_no_origin() {
        let hosts: Vec<String> = Vec::new();
        let r = |m: &str, h: &[(&str, &str)]| {
            let mut b = axum::http::Request::builder()
                .method(m)
                .uri(routes::ALLOCATIONS);
            for (k, v) in h {
                b = b.header(*k, *v);
            }
            browser_guard(&b.body(Body::empty()).unwrap(), &hosts).is_ok()
        };
        let host = ("host", "127.0.0.1:7878");
        assert!(r(
            "PUT",
            &[host, ("content-type", "application/json; charset=utf-8")]
        ));
        assert!(r("DELETE", &[host]));
        // A form post (what a page can send without a preflight).
        assert!(!r("PUT", &[host, ("content-type", "text/plain")]));
        assert!(!r("PUT", &[host]));
        assert!(!r("POST", &[host, ("content-type", "application/json")]));
        assert!(!r("DELETE", &[host, ("origin", "https://evil.example")]));
    }

    #[test]
    fn proxied_loopback_requests_are_detected() {
        assert!(is_proxied(&req(
            "GET",
            &[("x-forwarded-for", "100.64.0.9")]
        )));
        assert!(is_proxied(&req(
            "GET",
            &[("tailscale-user-login", "x@github")]
        )));
        assert!(!is_proxied(&req("GET", &[("host", "127.0.0.1")])));
    }
}
