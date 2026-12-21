//! Owner-only jobs surface. Deliberately independent of the usage Gate:
//! neither allow_logins nor cached usage identities confer authority here.
use crate::{
    Failure, Identify,
    http::{host_allowed, is_proxied},
};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{ConnectInfo, MatchedPath, Path, Request, State},
    http::{Method, header},
    response::{IntoResponse, Response},
    routing::{get, post, put},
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

type Api = dyn JobsApi + Send + Sync;
struct Service {
    api: Arc<Api>,
    token: Box<dyn Fn() -> Option<[u8; 64]> + Send + Sync>,
}
#[derive(Clone)]
pub struct JobRoutes(Arc<Inner>);
struct Inner {
    service: OnceLock<Service>,
    unspecified: bool,
    local: String,
    identify_owner: Identify,
    callers: Mutex<HashMap<IpAddr, Attempts>>,
    permits: Arc<Semaphore>,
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
            unspecified: listen
                .iter()
                .any(|a| a.ip().to_canonical().is_unspecified()),
            local,
            identify_owner,
            callers: Mutex::default(),
            permits: Arc::new(Semaphore::new(32)),
        }))
    }
    /// Called only by the enabled companion. Read the pinned private
    /// credential anew per request so rotation works without a restart.
    pub fn enable(
        &self,
        api: Arc<Api>,
        token: impl Fn() -> Option<[u8; 64]> + Send + Sync + 'static,
        allow_unspecified: bool,
    ) -> bool {
        (!self.0.unspecified || allow_unspecified)
            && self
                .0
                .service
                .set(Service {
                    api,
                    token: Box::new(token),
                })
                .is_ok()
    }

    pub(crate) fn router(self, usage: Router, hosts: Arc<Vec<String>>) -> Router {
        use routes::*;
        let jobs = Router::new()
            .route(JOBS, get(handle).post(handle))
            .route(PLAN, post(handle))
            .route(PREFLIGHT, post(handle))
            .route(ARTIFACT, put(handle))
            .route(JOB, get(handle).delete(handle))
            .route(CANCEL, post(handle))
            .route(RESOLVE_LOST, post(handle))
            .route(FORCE_RESOLVE_LOST, post(handle))
            .route(LOGS, get(handle))
            .route(MANIFEST, get(handle))
            .route(OUTPUT, get(handle))
            .route(NODES, get(handle))
            .route(NODE, put(handle).delete(handle))
            .route(DRAIN, post(handle))
            .route(RESUME, post(handle))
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
    fn check(&self, ip: IpAddr, write: bool, provided: Option<[u8; 64]>) -> Option<Caller> {
        let now = Instant::now();
        let (window, cached) = {
            let mut callers = self.callers.lock().ok()?;
            if callers.len() >= 4096 && !callers.contains_key(&ip) {
                callers.retain(|_, v| now.duration_since(v.start) < WINDOW);
                if callers.len() >= 4096 {
                    return None;
                }
            }
            let entry = callers.entry(ip).or_insert(Attempts {
                start: now,
                failed: 0,
                owner: None,
            });
            if now.duration_since(entry.start) >= WINDOW {
                entry.failed = 0;
                entry.start = now;
            }
            if entry.failed >= 16 {
                return None;
            }
            // Reserve before any I/O to bound concurrent failures as well.
            entry.failed += 1;
            (entry.start, entry.owner.clone())
        };
        let expected = (self.service.get()?.token)()?;
        if !bool::from(expected.ct_eq(&provided?)) {
            return None;
        }
        let fresh = write
            || cached
                .as_ref()
                .is_none_or(|(at, _)| now.duration_since(*at) >= Duration::from_secs(10));
        let caller = if ip.is_loopback() {
            Some(Caller {
                machine: self.local.clone(),
                login: Some("loopback".into()),
            })
        } else if fresh {
            (self.identify_owner)(ip)
        } else {
            cached.map(|(_, c)| c)
        };
        let mut map = self.callers.lock().ok()?;
        let entry = map.get_mut(&ip)?;
        if fresh {
            entry.owner = caller.clone().map(|c| (now, c));
        }
        let caller = caller?;
        if caller.login.as_deref()?.is_empty() || caller.machine.is_empty() {
            return None;
        }
        if entry.start == window {
            entry.failed = entry.failed.saturating_sub(1);
        }
        Some(caller)
    }
}

fn forbidden() -> Failure {
    ApiError::forbidden("job access denied").into()
}
type Params = HashMap<String, String>;

async fn handle(
    State((jobs, hosts)): State<(JobRoutes, Arc<Vec<String>>)>,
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
    let headers = req.headers();
    if headers.contains_key(header::ORIGIN)
        || is_proxied(&req)
        || headers.keys().any(|k| {
            k.as_str().starts_with("x-forwarded-") || k.as_str().starts_with("tailscale-user-")
        })
        || !headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| host_allowed(&s.to_lowercase(), &hosts))
    {
        return Err(forbidden());
    }
    let duplicate = headers.get_all(header::AUTHORIZATION).iter().count() != 1;
    let provided = req
        .headers_mut()
        .remove(header::AUTHORIZATION)
        .filter(|_| !duplicate)
        .and_then(|v| v.as_bytes().strip_prefix(b"Bearer ")?.try_into().ok());
    let method = req.method().clone();
    let write = !matches!(method, Method::GET | Method::HEAD);
    let inner = jobs.0.clone();
    let permit = inner
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| forbidden())?;
    let (caller, permit) =
        tokio::task::spawn_blocking(move || inner.check(ip, write, provided).map(|c| (c, permit)))
            .await
            .ok()
            .flatten()
            .ok_or_else(forbidden)?;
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
    let bytes = tokio::time::timeout(
        Duration::from_secs(10),
        to_bytes(req.into_body(), MAX_FRAME_BYTES),
    )
    .await
    .map_err(|_| invalid())?
    .map_err(|_| invalid())?;
    let api = jobs.0.service.get().ok_or_else(forbidden)?.api.clone();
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
                credential: &provided.expect("authenticated"),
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
        req.context.submitter = caller
            .login
            .ok_or_else(|| ApiError::forbidden("job access denied"))?;
        Ok::<_, ApiError>(req)
    };
    Ok(match path {
        JOBS if method == Method::POST => Json(api.submit(&submission()?)?).into_response(),
        JOBS => Json(api.list()?).into_response(),
        PLAN => Json(api.plan(&submission()?)?).into_response(),
        PREFLIGHT => Json(api.preflight(&submission()?)?).into_response(),
        ARTIFACT => {
            let chunk: ArtifactChunk = body.decode()?;
            body.screen(&chunk.bytes)?;
            api.put_artifact(&chunk)?;
            Json(()).into_response()
        }
        JOB if method == Method::DELETE => {
            api.remove(id()?)?;
            Json(()).into_response()
        }
        JOB => Json(api.get(id()?)?).into_response(),
        CANCEL => Json(api.cancel(id()?)?).into_response(),
        RESOLVE_LOST => Json(api.resolve_lost(attempt()?)?).into_response(),
        FORCE_RESOLVE_LOST => Json(api.force_resolve_lost(attempt()?)?).into_response(),
        LOGS => Json(api.logs(id()?, &query(qs)?)?).into_response(),
        MANIFEST => Json(api.output_manifest(attempt()?)?).into_response(),
        OUTPUT => Json(api.read_output(attempt()?, &query(qs)?)?).into_response(),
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
    })
}

fn identify_owner(ip: IpAddr) -> Option<Caller> {
    let program = tailnet::tailscale_bin()?;
    let read = |args: &[&str]| {
        let result = std::process::Command::new(&program)
            .args(args)
            .output()
            .ok()?;
        if !result.status.success() {
            return None;
        }
        serde_json::from_slice(&result.stdout).ok()
    };
    owner(
        ip,
        &read(&["status", "--json"])?,
        &read(&["whois", "--json", &ip.to_string()])?,
    )
}

// WhoIs's display login alone cannot distinguish a tagged or shared
// device. Require the daemon's view of both nodes to agree on the owner,
// address and full DNS name. A missing owner mapping fails closed.
fn owner(ip: IpAddr, status: &serde_json::Value, who: &serde_json::Value) -> Option<Caller> {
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
    Some(Caller {
        machine: tailnet::dns_label(name)?,
        login: Some(login.into()),
    })
}

#[cfg(test)]
mod tests;
