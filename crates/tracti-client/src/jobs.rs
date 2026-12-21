//! A jobs client never falls back to another queue or follows a redirect.
use super::{
    CONNECT_TIMEOUT, DEFAULT_TIMEOUT, JobToken, MAX_RESPONSE, encode_segment, normalize_base,
};
use serde::{Serialize, de::DeserializeOwned};
use std::path::Path;
use tracti_model::{ApiError, ApiErrorKind, api::ApiResult, jobs::*};
use ureq::{
    Agent,
    http::{HeaderValue, Method, Request, Uri, header},
};

pub struct JobsClient {
    base: String,
    agent: Agent,
    token: JobToken,
}

fn job(path: &str, id: JobId) -> String {
    path.replace("{id}", &id.0.to_string())
}
fn attempt(path: &str, a: AttemptId) -> String {
    job(path, a.job).replace("{number}", &a.number.to_string())
}
fn node(path: &str, name: &str) -> ApiResult<String> {
    if !valid_node_name(name) {
        return Err(ApiError::invalid("invalid worker name"));
    }
    Ok(path.replace("{name}", &encode_segment(name)))
}
fn query(path: String, q: &impl Serialize) -> ApiResult<String> {
    let qs = serde_html_form::to_string(q).map_err(|_| ApiError::invalid("invalid job query"))?;
    Ok(format!("{path}?{qs}"))
}
fn json(value: &impl Serialize) -> ApiResult<Vec<u8>> {
    serde_json::to_vec(value).map_err(|_| ApiError::invalid("invalid job body"))
}

impl JobsClient {
    pub fn new(url: &str, token_file: &Path) -> ApiResult<Self> {
        let invalid = || ApiError::invalid("invalid orchestrator URL, expected http://host:port");
        let base = normalize_base(url).map_err(|_| invalid())?;
        let uri = base.parse::<Uri>().map_err(|_| invalid())?;
        if uri.path() != "/" || uri.query().is_some() || base.contains(['@', '#', '\\']) {
            return Err(invalid());
        }
        let token = JobToken::read(token_file)?;
        let agent = Agent::config_builder()
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(DEFAULT_TIMEOUT))
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .user_agent(concat!("tracti/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        Ok(Self { base, agent, token })
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// Also scan the whole snapshot before chunking so a misplaced
    /// credential cannot cross the worker boundary split over two chunks.
    pub fn check_payload(&self, data: &[u8]) -> ApiResult<()> {
        if data.windows(64).any(|w| w == self.token.as_bytes()) {
            return Err(ApiError::invalid(
                "job payload contains a private credential",
            ));
        }
        Ok(())
    }

    fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: &[u8],
    ) -> ApiResult<T> {
        if body.len() > MAX_FRAME_BYTES {
            return Err(ApiError::invalid("job body exceeds frame limit"));
        }
        self.check_payload(body)?;
        self.check_payload(path.as_bytes())?;
        let mut value = HeaderValue::from_str(&format!("Bearer {}", self.token.expose()))
            .map_err(|_| ApiError::invalid("invalid jobs credential"))?;
        value.set_sensitive(true);
        let req = Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.base))
            .header(header::AUTHORIZATION, value)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .map_err(|_| ApiError::invalid("invalid job request"))?;
        let unavailable = || ApiError::unavailable("job server unreachable or reply interrupted");
        let mut response = self.agent.run(req).map_err(|_| unavailable())?;
        let status = response.status();
        let bytes = response
            .body_mut()
            .with_config()
            .limit(if status.is_success() {
                MAX_RESPONSE
            } else {
                MAX_FRAME_BYTES as u64
            })
            .read_to_vec()
            .map_err(|e| match e {
                ureq::Error::BodyExceedsLimit(_) => ApiError::internal("job response too large"),
                _ => unavailable(),
            })?;
        self.check_payload(&bytes)?;
        if !status.is_success() {
            let error: ApiError = serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| ApiError::internal(format!("job server answered {status}")));
            self.check_payload(error.message.as_bytes())?;
            return Err(error);
        }
        serde_json::from_slice(&bytes).map_err(|e| {
            if e.is_eof() {
                unavailable()
            } else {
                ApiError::internal("invalid job server reply")
            }
        })
    }

    fn replayable<T: DeserializeOwned>(&self, m: Method, path: &str, body: &[u8]) -> ApiResult<T> {
        match self.request(m.clone(), path, body) {
            Err(e) if e.kind == ApiErrorKind::Unavailable => self.request(m, path, body),
            other => other,
        }
    }
}

impl JobsApi for JobsClient {
    fn preflight(&self, r: &SubmitJob) -> ApiResult<Option<Job>> {
        self.replayable(Method::POST, routes::PREFLIGHT, &json(r)?)
    }
    fn put_artifact(&self, c: &ArtifactChunk) -> ApiResult<()> {
        self.check_payload(&c.bytes)?;
        self.replayable(Method::PUT, routes::ARTIFACT, &json(c)?)
    }
    fn output_manifest(&self, a: AttemptId) -> ApiResult<OutputManifest> {
        self.replayable(Method::GET, &attempt(routes::MANIFEST, a), &[])
    }
    fn read_output(&self, a: AttemptId, q: &OutputQuery) -> ApiResult<OutputChunk> {
        self.replayable(Method::GET, &query(attempt(routes::OUTPUT, a), q)?, &[])
    }
    fn remove(&self, id: JobId) -> ApiResult<()> {
        self.request(Method::DELETE, &job(routes::JOB, id), &[])
    }
    fn submit(&self, r: &SubmitJob) -> ApiResult<Job> {
        self.replayable(Method::POST, routes::JOBS, &json(r)?)
    }
    fn plan(&self, r: &SubmitJob) -> ApiResult<JobPlan> {
        self.request(Method::POST, routes::PLAN, &json(r)?)
    }
    fn list(&self) -> ApiResult<Vec<Job>> {
        self.request(Method::GET, routes::JOBS, &[])
    }
    fn get(&self, id: JobId) -> ApiResult<JobDetail> {
        self.replayable(Method::GET, &job(routes::JOB, id), &[])
    }
    fn cancel(&self, id: JobId) -> ApiResult<Job> {
        self.request(Method::POST, &job(routes::CANCEL, id), b"null")
    }
    fn resolve_lost(&self, a: AttemptId) -> ApiResult<Job> {
        self.request(Method::POST, &attempt(routes::RESOLVE_LOST, a), b"null")
    }
    fn force_resolve_lost(&self, a: AttemptId) -> ApiResult<Job> {
        self.request(
            Method::POST,
            &attempt(routes::FORCE_RESOLVE_LOST, a),
            b"null",
        )
    }
    fn logs(&self, id: JobId, q: &LogQuery) -> ApiResult<LogChunk> {
        self.replayable(Method::GET, &query(job(routes::LOGS, id), q)?, &[])
    }
    fn nodes(&self) -> ApiResult<Vec<JobNode>> {
        self.request(Method::GET, routes::NODES, &[])
    }
    fn add_node(&self, input: &JobNodeInput) -> ApiResult<JobNode> {
        self.request(
            Method::PUT,
            &node(routes::NODE, &input.name)?,
            &json(input)?,
        )
    }
    fn remove_node(&self, name: &str) -> ApiResult<()> {
        self.request(Method::DELETE, &node(routes::NODE, name)?, &[])
    }
    fn drain(&self, name: &str) -> ApiResult<JobNode> {
        self.request(Method::POST, &node(routes::DRAIN, name)?, b"null")
    }
    fn resume(&self, name: &str) -> ApiResult<JobNode> {
        self.request(Method::POST, &node(routes::RESUME, name)?, b"null")
    }
}
