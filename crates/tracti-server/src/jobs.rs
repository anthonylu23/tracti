//! Owner-only jobs surface. Deliberately independent of the usage Gate:
//! neither allow_logins nor cached usage identities confer authority here.
use crate::{Failure, Identify, http::is_proxied};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{ConnectInfo, MatchedPath, Path, Request, State},
    http::{Method, header},
    response::{IntoResponse, Response},
    routing::any,
};
use serde::de::DeserializeOwned;
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;
use tower::ServiceExt;
use tracti_engine::tailnet::{self, Caller};
use tracti_model::{ApiError, api::ApiResult, jobs::*};

const REFRESH: Duration = Duration::from_millis(100);
const DNS_RETRY: Duration = Duration::from_secs(30);
const MAX_AGE: Duration = Duration::from_secs(1);
const WORKERS: usize = 16;
const DELAYS: usize = 32;
const CONNECTIONS: usize = 256;
const PER_PEER: usize = 32;
const BODY: Duration = Duration::from_secs(10);
const HEADERS: Duration = Duration::from_secs(10);
type Api = dyn JobsApi + Send + Sync;
struct Service {
    api: Arc<Api>,
    token: Mutex<(Instant, Option<[u8; 64]>)>,
}
#[derive(Clone)]
pub struct JobRoutes(Arc<Inner>);
struct Inner {
    service: OnceLock<Service>,
    dns_name: OnceLock<String>,
    #[cfg(unix)]
    dns_lookup: tracti_tailnet::Lookup,
    unspecified: bool,
    local: String,
    identify_owner: Identify,
    callers: Mutex<HashMap<IpAddr, Attempts>>,
    permits: Arc<Semaphore>,
    workers: Arc<Semaphore>,
    delayed: Semaphore,
    enabled: tokio::sync::watch::Sender<bool>,
}
struct Attempts {
    start: Instant,
    failed: u32,
    owner: Option<(Instant, Caller)>,
}

impl JobRoutes {
    pub(crate) fn production(listen: &[SocketAddr], local: String) -> Self {
        Self::new(listen, local, Arc::new(identify_owner))
    }
    fn new(listen: &[SocketAddr], local: String, identify_owner: Identify) -> Self {
        Self(Arc::new(Inner {
            service: OnceLock::new(),
            dns_name: OnceLock::new(),
            #[cfg(unix)]
            dns_lookup: Default::default(),
            unspecified: listen
                .iter()
                .any(|a| a.ip().to_canonical().is_unspecified()),
            local,
            identify_owner,
            callers: Mutex::default(),
            permits: Arc::new(Semaphore::new(32)),
            workers: Arc::new(Semaphore::new(WORKERS)),
            delayed: Semaphore::new(DELAYS),
            enabled: tokio::sync::watch::channel(false).0,
        }))
    }
    /// Called only by the enabled companion. Refresh the credential on
    /// one dedicated thread, independent of incoming traffic.
    pub fn enable(
        &self,
        api: Arc<Api>,
        token: impl Fn() -> Option<[u8; 64]> + Send + Sync + 'static,
        allow_unspecified: bool,
    ) -> bool {
        if (self.0.unspecified && !allow_unspecified) || self.0.service.get().is_some() {
            return false;
        }
        self.0.learn_dns_name(|| {});
        let mut retry = Instant::now() + DNS_RETRY;
        let first = (Instant::now(), token());
        let weak = Arc::downgrade(&self.0);
        if std::thread::Builder::new()
            .name("jobs-credential".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(REFRESH);
                    let Some(inner) = weak.upgrade() else { break };
                    let Some(service) = inner.service.get() else {
                        continue;
                    };
                    // Keep refreshing even if a daemon query stalls. Never
                    // hold the comparison lock during either kind of I/O.
                    let mut due = Instant::now();
                    let mut refresh = || {
                        if Instant::now() >= due {
                            let next = (Instant::now(), token());
                            *service.token.lock().unwrap() = next;
                            due = Instant::now() + REFRESH;
                        }
                    };
                    refresh();
                    if inner.dns_name.get().is_none() && Instant::now() >= retry {
                        inner.learn_dns_name(refresh);
                        retry = Instant::now() + DNS_RETRY;
                    }
                }
            })
            .is_err()
            || self
                .0
                .service
                .set(Service {
                    api,
                    token: Mutex::new(first),
                })
                .is_err()
        {
            return false;
        }
        self.0.enabled.send_replace(true);
        true
    }

    pub(crate) fn published(&self) -> bool {
        self.0.service.get().is_some()
    }

    #[cfg(unix)]
    pub(crate) fn stop_lookup(&self) {
        self.0.dns_lookup.stop();
    }

    pub(crate) fn activation(&self) -> tokio::sync::watch::Receiver<bool> {
        self.0.enabled.subscribe()
    }

    pub(crate) fn router(self, usage: Router, hosts: Arc<Vec<String>>) -> Router {
        use routes::*;
        let jobs = Router::new()
            .route(JOBS, any(handle))
            .route(STATS, any(handle))
            .route(PLAN, any(handle))
            .route(PREFLIGHT, any(handle))
            .route(ARTIFACT, any(handle))
            .route(JOB, any(handle))
            .route(CANCEL, any(handle))
            .route(RESOLVE_LOST, any(handle))
            .route(LOSS_EVIDENCE, any(handle))
            .route(FORCE_RESOLVE_LOST, any(handle))
            .route(LOGS, any(handle))
            .route(MANIFEST, any(handle))
            .route(OUTPUT, any(handle))
            .route(PROBE, any(handle))
            .route(NODES, any(handle))
            .route(NODE, any(handle))
            .route(DRAIN, any(handle))
            .route(RESUME, any(handle))
            .route_layer(axum::middleware::map_response(close_denials))
            .with_state((self.clone(), hosts))
            .fallback_service(usage.clone());
        // Do not even match the verbs while disabled. Unknown paths go
        // through the existing usage browser, method and identity checks.
        Router::new().fallback(move |req: Request| {
            let app = if self.0.service.get().is_some() {
                jobs.clone()
            } else {
                usage.clone()
            };
            app.oneshot(req)
        })
    }
}

const WINDOW: Duration = Duration::from_secs(60);
impl Inner {
    // The usage engine supplies only the short label. Never discover
    // or replace the exact local name on a request thread.
    fn learn_dns_name(&self, tick: impl FnMut()) {
        let Some(bin) = tracti_tailnet::tailscale_bin() else {
            return;
        };
        let args = &["status", "--json"];
        let end = tracti_tailnet::deadline();
        #[cfg(unix)]
        let status = self.dns_lookup.read(&bin, args, end, tick);
        #[cfg(not(unix))]
        let status = {
            let _ = tick;
            tracti_tailnet::read(&bin, args, end)
        };
        if let Some(status) = status
            && let Some(name) = status["Self"]["DNSName"].as_str()
        {
            let name = name.trim_end_matches('.');
            if name.contains('.') && name.split('.').all(|label| !label.is_empty()) {
                let _ = self.dns_name.set(name.to_owned());
            }
        }
    }

    // Rate-limit the failed response path only. A shared address is
    // never evidence against a request with the correct credential.
    fn throttled(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        let mut callers = self.callers.lock().unwrap();
        if callers.len() >= 4096 && !callers.contains_key(&ip) {
            callers.retain(|_, v| now.duration_since(v.start) < WINDOW);
            if callers.len() >= 4096 {
                return true;
            }
        }
        let e = callers.entry(ip).or_insert(Attempts {
            start: now,
            failed: 0,
            owner: None,
        });
        if now.duration_since(e.start) >= WINDOW {
            e.failed = 0;
            e.start = now;
        }
        e.failed = e.failed.saturating_add(1);
        e.failed > 16
    }
    fn check(&self, ip: IpAddr, write: bool) -> Option<Caller> {
        if ip.is_loopback() {
            return Some(Caller {
                machine: self.local.clone(),
                login: Some("loopback".into()),
            });
        }
        let now = Instant::now();
        if !write
            && let Some((at, caller)) = self
                .callers
                .lock()
                .ok()?
                .get(&ip)
                .and_then(|e| e.owner.clone())
            && now.duration_since(at) < Duration::from_secs(10)
        {
            return Some(caller);
        }
        let caller = (self.identify_owner)(ip)
            .filter(|c| !c.machine.is_empty() && c.login.as_ref().is_some_and(|s| !s.is_empty()));
        let mut callers = self.callers.lock().ok()?;
        if callers.len() < 4096 || callers.contains_key(&ip) {
            let e = callers.entry(ip).or_insert(Attempts {
                start: now,
                failed: 0,
                owner: None,
            });
            e.owner = caller.clone().map(|c| (now, c));
        }
        caller
    }
}

fn allowed(route: &str, method: &Method) -> bool {
    use routes::*;
    match *method {
        Method::GET | Method::HEAD => {
            matches!(route, JOBS | STATS | JOB | LOGS | NODES | MANIFEST | OUTPUT)
        }
        Method::POST => matches!(
            route,
            JOBS | PLAN
                | PREFLIGHT
                | CANCEL
                | RESOLVE_LOST
                | LOSS_EVIDENCE
                | FORCE_RESOLVE_LOST
                | PROBE
                | DRAIN
                | RESUME
        ),
        Method::PUT => matches!(route, ARTIFACT | NODE),
        Method::DELETE => matches!(route, JOB | NODE),
        _ => false,
    }
}

fn forbidden() -> Failure {
    ApiError::forbidden("job access denied").into()
}
type Params = HashMap<String, String>;

async fn close_denials(mut reply: Response) -> Response {
    if reply.status().is_client_error() {
        reply.headers_mut().insert(
            header::CONNECTION,
            header::HeaderValue::from_static("close"),
        );
    }
    reply
}

async fn denial(inner: &Inner, ip: IpAddr) -> Response {
    if inner.throttled(ip)
        && let Ok(_slot) = inner.delayed.try_acquire()
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    forbidden().into_response()
}

fn job_host(host: &str, hosts: &[String], dns: Option<&str>) -> bool {
    let port = |s: &str| {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u16>().is_ok()
    };
    if let Some(v6) = host.strip_prefix('[') {
        return v6.split_once(']').is_some_and(|(ip, suffix)| {
            ip.parse::<std::net::Ipv6Addr>().is_ok()
                && (suffix.is_empty() || suffix.strip_prefix(':').is_some_and(port))
        });
    }
    let name = match host.split_once(':') {
        Some((name, p)) if port(p) => name,
        Some(_) => return false,
        None => host,
    };
    !name.is_empty()
        && (name.parse::<std::net::Ipv4Addr>().is_ok()
            || name.eq_ignore_ascii_case("localhost")
            || hosts.iter().any(|h| name.eq_ignore_ascii_case(h))
            || dns.is_some_and(|h| name.eq_ignore_ascii_case(h)))
}

fn worker_call(path: &str, method: &Method) -> bool {
    use routes::*;
    matches!(
        path,
        PLAN | LOGS | MANIFEST | OUTPUT | PROBE | LOSS_EVIDENCE | FORCE_RESOLVE_LOST
    ) || (path == NODE && *method == Method::PUT)
}

async fn handle(
    State((jobs, hosts)): State<(JobRoutes, Arc<Vec<String>>)>,
    route: MatchedPath,
    params: Result<Path<Params>, axum::extract::rejection::PathRejection>,
    req: Request,
) -> Result<Response, Failure> {
    // Allow the client two seconds of the operation budget for the
    // socket and response. A blocking call can outlive a disconnected or
    // timed-out request. Its permit stays with the call until it returns.
    let seconds = match route.as_str() {
        routes::LOSS_EVIDENCE | routes::FORCE_RESOLVE_LOST => 38,
        routes::PROBE => 83,
        path if worker_call(path, req.method()) => 143,
        _ => 18,
    };
    tokio::time::timeout(
        Duration::from_secs(seconds),
        authorize_and_dispatch(jobs, hosts, route, params, req),
    )
    .await
    .map_err(|_| ApiError::unavailable(
        "job service deadline exceeded (outcome pending or unknown. Check jobs show, list or nodes before retrying)"
    ))?
}

async fn authorize_and_dispatch(
    jobs: JobRoutes,
    hosts: Arc<Vec<String>>,
    route: MatchedPath,
    params: Result<Path<Params>, axum::extract::rejection::PathRejection>,
    mut req: Request,
) -> Result<Response, Failure> {
    let ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .ok_or_else(forbidden)?
        .0
        .ip()
        .to_canonical();
    let service = jobs.0.service.get().ok_or_else(forbidden)?;
    let headers = req.headers();
    if headers.contains_key(header::ORIGIN)
        || is_proxied(&req)
        || headers.keys().any(|k| {
            k.as_str().starts_with("x-forwarded-") || k.as_str().starts_with("tailscale-user-")
        })
        || headers.get_all(header::HOST).iter().count() != 1
        || !headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| job_host(s, &hosts, jobs.0.dns_name.get().map(String::as_str)))
    {
        return Err(forbidden());
    }
    let duplicate = headers.get_all(header::AUTHORIZATION).iter().count() != 1;
    let provided: Option<[u8; 64]> = req
        .headers_mut()
        .remove(header::AUTHORIZATION)
        .filter(|_| !duplicate)
        .and_then(|v| v.as_bytes().strip_prefix(b"Bearer ")?.try_into().ok());
    let method = req.method().clone();
    let write = !matches!(method, Method::GET | Method::HEAD);
    let inner = jobs.0.clone();
    let Some(credential) = provided else {
        return Ok(denial(&inner, ip).await);
    };
    let (at, current) = *service.token.lock().unwrap();
    if at.elapsed() >= MAX_AGE
        || !current.is_some_and(|v| bool::from(v.ct_eq(&credential)))
        || !allowed(route.as_str(), &method)
    {
        return Ok(denial(&inner, ip).await);
    }
    let pool = if worker_call(route.as_str(), &method) {
        &inner.workers
    } else {
        &inner.permits
    };
    let permit = pool
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::unavailable("job service busy"))?;
    let (caller, permit) = if ip.is_loopback() {
        (inner.check(ip, write).ok_or_else(forbidden)?, permit)
    } else {
        // Even a valid bearer with an ineligible owner never uses the
        // blocking pool shared with usage. Keep the permit through disconnect.
        let (tx, rx) = tokio::sync::oneshot::channel();
        let check = inner.clone();
        std::thread::Builder::new()
            .name("jobs-identity".into())
            .spawn(move || {
                let _ = tx.send((check.check(ip, write), permit));
            })
            .map_err(|_| forbidden())?;
        let (caller, permit) = rx.await.map_err(|_| forbidden())?;
        (caller.ok_or_else(forbidden)?, permit)
    };
    if matches!(method, Method::PUT | Method::POST)
        && !req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case("application/json")
            })
    {
        return Err(ApiError::invalid("expected JSON").into());
    }
    let Path(params) = params.map_err(|_| ApiError::invalid("invalid path"))?;
    let query = req.uri().query().unwrap_or_default().to_owned();
    let invalid = || ApiError::invalid("invalid or oversized job frame");
    let bytes = tokio::time::timeout(BODY, to_bytes(req.into_body(), MAX_FRAME_BYTES))
        .await
        .map_err(|_| invalid())?
        .map_err(|_| invalid())?;
    // Recheck rotation after identity and a potentially slow upload.
    let (at, current) = *service.token.lock().unwrap();
    if at.elapsed() >= MAX_AGE || !current.is_some_and(|v| bool::from(v.ct_eq(&credential))) {
        return Ok(denial(&inner, ip).await);
    }
    let api = service.api.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        dispatch(
            api.as_ref(),
            caller,
            route.as_str(),
            method,
            params,
            &query,
            Body {
                bytes: &bytes,
                credential: &credential,
            },
        )
    })
    .await
    .map_err(|_| ApiError::internal("job handler failed"))?
    .map_err(Into::into)
}

struct Body<'a> {
    bytes: &'a [u8],
    credential: &'a [u8; 64],
}
impl Body<'_> {
    fn screen(&self, data: &[u8]) -> ApiResult<()> {
        if data.windows(64).any(|part| part == self.credential) {
            return Err(ApiError::invalid("job body contains a private credential"));
        }
        Ok(())
    }

    fn decode<T: DeserializeOwned + serde::Serialize>(&self) -> ApiResult<T> {
        let invalid = || ApiError::invalid("invalid job request body");
        let value: T = serde_json::from_slice(self.bytes).map_err(|_| invalid())?;
        // Check after decoding so JSON escapes cannot hide a literal
        // credential in public metadata, including labels and environment.
        self.screen(&serde_json::to_vec(&value).map_err(|_| invalid())?)?;
        Ok(value)
    }
}
fn query<T: DeserializeOwned>(text: &str) -> ApiResult<T> {
    serde_html_form::from_str(text).map_err(|_| ApiError::invalid("invalid job query"))
}
fn dispatch(
    api: &Api,
    caller: Caller,
    path: &str,
    method: Method,
    params: Params,
    qs: &str,
    body: Body<'_>,
) -> ApiResult<Response> {
    use routes::*;
    let invalid = || ApiError::invalid("invalid job path");
    let param = |k: &str| params.get(k).ok_or_else(invalid);
    let id = || Ok::<_, ApiError>(JobId(param("id")?.parse().map_err(|_| invalid())?));
    let attempt = || {
        Ok::<_, ApiError>(AttemptId {
            job: id()?,
            number: param("number")?.parse().map_err(|_| invalid())?,
        })
    };
    let submission = || {
        let mut req: SubmitJob = body.decode()?;
        req.context.machine = caller.machine;
        req.context.transport = Some(if caller.login.as_deref() == Some("loopback") {
            SubmissionTransport::Loopback
        } else {
            SubmissionTransport::Tailnet
        });
        req.context.submitter = OWNER.into();
        Ok::<_, ApiError>(req)
    };
    for value in params.values() {
        body.screen(value.as_bytes())?;
    }
    let mut response = match path {
        JOBS if method == Method::POST => {
            Json(api.submit_screened(&submission()?, &|bytes| body.screen(bytes).is_ok())?)
                .into_response()
        }
        STATS => Json(api.stats(&query(qs)?)?).into_response(),
        JOBS => Json(api.list_filtered(&query(qs)?)?).into_response(),
        PLAN => Json(api.plan(&submission()?)?).into_response(),
        PREFLIGHT => Json(api.preflight(&submission()?)?).into_response(),
        ARTIFACT => {
            let chunk: ArtifactChunk = body.decode()?;
            body.screen(&chunk.bytes)?;
            api.put_screened(&chunk, &|bytes| body.screen(bytes).is_ok())?;
            Json(()).into_response()
        }
        JOB if method == Method::DELETE => {
            api.remove(id()?)?;
            Json(()).into_response()
        }
        JOB => Json(api.get(id()?)?).into_response(),
        CANCEL => Json(api.cancel(id()?)?).into_response(),
        RESOLVE_LOST => Json(api.resolve_lost(attempt()?)?).into_response(),
        LOSS_EVIDENCE => Json(api.loss_evidence(attempt()?)?).into_response(),
        FORCE_RESOLVE_LOST => {
            let id = attempt()?;
            let expected: Option<LossEvidence> = body.decode()?;
            Json(match expected {
                Some(e) => api.confirm_loss(id, e)?,
                None => api.force_resolve_lost(id)?,
            })
            .into_response()
        }
        LOGS => Json(api.logs(id()?, &query(qs)?)?).into_response(),
        MANIFEST => Json(api.output_manifest(attempt()?)?).into_response(),
        OUTPUT => {
            let q: OutputQuery = query(qs)?;
            body.screen(q.path.as_str().as_bytes())?;
            Json(api.read_output(attempt()?, &q)?).into_response()
        }
        PROBE => Json(api.probe_nodes()?).into_response(),
        NODES => Json(api.nodes()?).into_response(),
        NODE if method == Method::PUT => {
            let input: JobNodeInput = body.decode()?;
            if input.name != *param("name")? {
                return Err(invalid());
            }
            Json(api.add_node(&input)?).into_response()
        }
        NODE => {
            api.remove_node(param("name")?)?;
            Json(()).into_response()
        }
        DRAIN => Json(api.drain(param("name")?)?).into_response(),
        RESUME => Json(api.resume(param("name")?)?).into_response(),
        _ => return Err(invalid()),
    };
    // Preserve model JSON for payloads that carry no identity of their own.
    if params.contains_key("id") {
        response
            .headers_mut()
            .insert("x-tracti-job", id()?.0.into());
    }
    if params.contains_key("number") || path == LOGS {
        let number = if path == LOGS {
            query::<LogQuery>(qs)?.attempt
        } else {
            attempt()?.number
        };
        response
            .headers_mut()
            .insert("x-tracti-attempt", number.into());
    }
    Ok(response)
}

#[cfg(unix)]
fn identify_owner(ip: IpAddr) -> Option<Caller> {
    use tracti_tailnet::{deadline, read};
    let program = tailnet::tailscale_bin()?;
    let end = deadline();
    owner(
        ip,
        &read(&program, &["status", "--json"], end)?,
        &read(&program, &["whois", "--json", &ip.to_string()], end)?,
    )
}
#[cfg(unix)]
fn owner(ip: IpAddr, status: &serde_json::Value, who: &serde_json::Value) -> Option<Caller> {
    let (login, machine) = tracti_tailnet::owner(ip, status, who)?;
    Some(Caller {
        login: Some(login),
        machine,
    })
}
#[cfg(not(unix))]
fn identify_owner(_: IpAddr) -> Option<Caller> {
    None
}
#[cfg(test)]
mod tests;

// Axum's default HTTP/1 builder installs no header timer. Only switch
// accept loops once the companion has actually published its API.
pub(crate) async fn serve(
    listener: tokio::net::TcpListener,
    app: Router,
    stopped: impl Future<Output = ()>,
) -> std::io::Result<()> {
    serve_limited(
        listener,
        app,
        stopped,
        Arc::new(Semaphore::new(CONNECTIONS)),
        peer_key,
    )
    .await
}

fn peer_key(ip: IpAddr) -> IpAddr {
    let ip = ip.to_canonical();
    if ip.is_loopback() {
        IpAddr::from([127, 0, 0, 1])
    } else {
        ip
    }
}

// Keep the existing extractors and size limits. Do not buffer a body
// before authentication or impose an execution deadline on the handler.
async fn limit_body(req: Request, next: axum::middleware::Next) -> Response {
    use axum::body::HttpBody;
    use futures_util::{StreamExt, stream};
    if req.body().is_end_stream() {
        return next.run(req).await;
    }
    // An event stream never polls a request body or finishes its response.
    // Do not start one with an outstanding upload.
    if req.uri().path() == tracti_model::api::routes::EVENTS {
        return close_denials(axum::http::StatusCode::BAD_REQUEST.into_response()).await;
    }
    let deadline = tokio::time::Instant::now() + BODY;
    let req = req.map(|body| {
        axum::body::Body::from_stream(stream::try_unfold(
            body.into_data_stream(),
            move |mut stream| async move {
                let part = tokio::time::timeout_at(deadline, stream.next())
                    .await
                    .map_err(axum::Error::new)?;
                Ok::<_, axum::Error>(part.transpose()?.map(|bytes| (bytes, stream)))
            },
        ))
    });
    close_denials(next.run(req).await).await
}

async fn serve_limited(
    listener: tokio::net::TcpListener,
    app: Router,
    stopped: impl Future<Output = ()>,
    slots: Arc<Semaphore>,
    key: fn(IpAddr) -> IpAddr,
) -> std::io::Result<()> {
    use hyper_util::{
        rt::{TokioIo, TokioTimer},
        server::graceful::GracefulShutdown,
        service::TowerToHyperService,
    };
    let app = app.layer(axum::middleware::from_fn(limit_body));
    let mut peers = HashMap::<IpAddr, Arc<Semaphore>>::new();
    let drain = GracefulShutdown::new();
    tokio::pin!(stopped);
    loop {
        let accepted = tokio::select! {
            _=&mut stopped => break,
            result=listener.accept()=>result,
        };
        let Ok((socket, addr)) = accepted else {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        // Only this accept loop inserts entries. Retire inactive peers
        // before the table could grow past the global connection limit.
        if peers.len() >= CONNECTIONS {
            peers.retain(|_, s| s.available_permits() < PER_PEER);
        }
        let Ok(peer_slot) = peers
            .entry(key(addr.ip()))
            .or_insert_with(|| Arc::new(Semaphore::new(PER_PEER)))
            .clone()
            .try_acquire_owned()
        else {
            continue;
        };
        let service =
            TowerToHyperService::new(app.clone().layer(axum::Extension(ConnectInfo(addr))));
        let conn = hyper::server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(HEADERS)
            .serve_connection(TokioIo::new(socket), service);
        let connection = drain.watch(conn);
        tokio::spawn(async move {
            let _slots = (slot, peer_slot);
            let _ = connection.await;
        });
    }
    drain.shutdown().await;
    Ok(())
}
