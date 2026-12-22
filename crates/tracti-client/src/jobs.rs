//! A jobs client never falls back to another queue or follows a redirect.
mod pin;
mod wire;
use super::{CONNECT_TIMEOUT, JobToken, encode_segment, normalize_base};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    path::{Path, PathBuf},
    time::Instant,
};
use tracti_model::{ApiError, ApiErrorKind, api::ApiResult, jobs::*};
use ureq::http::{Method, Uri};

pub struct JobsClient {
    base: String,
    peer: wire::Peer,
    token: JobToken,
}

fn endpoint(url: &str) -> ApiResult<(String, String, u16)> {
    let invalid = || ApiError::invalid("invalid orchestrator URL, expected https://host:port");
    let base = normalize_base(url).map_err(|_| invalid())?;
    let uri = base.parse::<Uri>().map_err(|_| invalid())?;
    let authority = uri.authority().ok_or_else(invalid)?;
    if uri.path() != "/"
        || uri.query().is_some()
        || base.contains(['@', '#', '\\'])
        || !authority
            .as_str()
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".:_-[]".contains(&b))
    {
        return Err(invalid());
    }
    let host = authority
        .host()
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();
    if host.ends_with('.') || host.is_empty() {
        return Err(invalid());
    }
    let host = if host.contains(':') {
        host.parse::<std::net::Ipv6Addr>()
            .map_err(|_| invalid())?
            .to_string()
    } else {
        host
    };
    let tls = uri.scheme_str() == Some("https");
    let port = match authority.port_u16() {
        Some(n) if n > 0 => n,
        None if authority.host() == authority.as_str() => {
            if tls {
                443
            } else {
                80
            }
        }
        _ => return Err(invalid()),
    };
    let name = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.clone()
    };
    if !tls {
        return Err(ApiError::invalid(format!(
            "jobs endpoint {base} requires HTTPS. Confirm the jobs port and register with `tracti jobs remote add https://{name}:7879`"
        )));
    }
    Ok((format!("https://{name}:{port}"), host, port))
}

pub(crate) fn registration_error(url: &str, mut error: ApiError) -> ApiError {
    // Only quote a validated authority, never the unparsed input or the credential.
    if let Ok((base, _, _)) = endpoint(url) {
        error.message = format!(
            "{} ({base}). Register with `tracti jobs remote add {base}`",
            error.message
        );
    }
    error
}

pub(crate) fn registration(url: &str, path: &Path) -> ApiResult<crate::token::Registration> {
    crate::token::Registration::read(path).map_err(|e| registration_error(url, e))
}

fn checked_ip(host: &str, allow: bool, program: Option<&Path>) -> ApiResult<IpAddr> {
    let refused = || ApiError::forbidden("unverified orchestrator endpoint");
    if host == "localhost" {
        return Ok(IpAddr::from([127, 0, 0, 1]));
    }
    if let Ok(ip) = host.parse::<IpAddr>()
        && (ip.to_canonical().is_loopback() || allow)
    {
        return Ok(ip);
    }
    if !allow {
        return program
            .and_then(|p| tracti_tailnet::destination(p, host))
            .ok_or_else(refused);
    }
    // Only an explicit, exact endpoint exception can invoke DNS.
    let host = host.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .spawn(move || {
            let _ = tx.send(
                (host.as_str(), 0)
                    .to_socket_addrs()
                    .ok()
                    .and_then(|mut a| a.next()),
            );
        })
        .map_err(|_| refused())?;
    rx.recv_timeout(CONNECT_TIMEOUT)
        .ok()
        .flatten()
        .map(|s| s.ip())
        .ok_or_else(refused)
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
    pub fn token_path(url: &str, config: &Path) -> ApiResult<PathBuf> {
        let (base, _, _) = endpoint(url)?;
        let key = Sha256::digest(base.as_bytes());
        Ok(config.with_file_name(format!("jobs-{key:x}.token")))
    }
    pub fn new(url: &str, config: &Path) -> ApiResult<Self> {
        Self::configured(url, config, &[], tracti_tailnet::tailscale_bin().as_deref())
    }
    pub fn configured(
        url: &str,
        config: &Path,
        allow: &[String],
        program: Option<&Path>,
    ) -> ApiResult<Self> {
        let (base, host, port) = endpoint(url)?;
        let crate::token::Registration { token, pin } =
            registration(&base, &Self::token_path(url, config)?)?;
        let allowed = allow
            .iter()
            .any(|u| endpoint(u).is_ok_and(|(b, _, _)| b == base));
        let addr = SocketAddr::new(checked_ip(&host, allowed, program)?, port);
        let (_, authority) = base.split_once("://").unwrap();
        let peer = wire::Peer {
            authority: authority.to_owned(),
            addr,
            pin,
        };
        Ok(Self { base, peer, token })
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
        let end = Instant::now() + wire::budget(&method, path);
        self.request_until(method, path, body, end)
    }
    fn request_until<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: &[u8],
        end: Instant,
    ) -> ApiResult<T> {
        if body.len() > MAX_FRAME_BYTES {
            return Err(ApiError::invalid("job body exceeds frame limit"));
        }
        self.check_payload(body)?;
        self.check_payload(path.as_bytes())?;
        let (status, bytes) = self.exchange(&method, path, body, end)?;
        let invalid = || unknown(ApiError::internal("invalid job server reply"));
        self.check_payload(&bytes).map_err(unknown)?;
        if status != 200 {
            let mut error: ApiError = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            self.check_payload(error.message.as_bytes())
                .map_err(unknown)?;
            error.message = crate::jobs_config::clean(&error.message);
            return Err(error);
        }
        serde_json::from_slice(&bytes).map_err(|e| {
            if e.is_eof() {
                unknown(ApiError::unavailable("incomplete reply"))
            } else {
                invalid()
            }
        })
    }

    fn replayable<T: DeserializeOwned>(&self, m: Method, path: &str, body: &[u8]) -> ApiResult<T> {
        let end = Instant::now() + wire::budget(&m, path);
        match self.request_until(m.clone(), path, body, end) {
            Err(e) if e.kind == ApiErrorKind::Unavailable && Instant::now() < end => {
                // A second failure does not disprove delivery of the first.
                self.request_until(m, path, body, end).map_err(unknown)
            }
            other => other,
        }
    }
}

fn unknown(mut error: ApiError) -> ApiError {
    const NOTE: &str =
        " (outcome pending or unknown. Check jobs show, list or nodes before retrying)";
    if !error.message.ends_with(NOTE) {
        error.message.push_str(NOTE);
    }
    error
}

fn same<T>(item: T, ok: bool) -> ApiResult<T> {
    if ok {
        Ok(item)
    } else {
        Err(unknown(ApiError::internal(
            "job response identity mismatch",
        )))
    }
}
fn job_reply(item: Job, id: JobId) -> ApiResult<Job> {
    let ok = item.id == id;
    same(item, ok)
}
fn node_reply(n: JobNode, name: &str) -> ApiResult<JobNode> {
    let ok = n.name == name;
    same(n, ok)
}

impl JobsApi for JobsClient {
    fn probe_nodes(&self) -> ApiResult<Vec<JobNode>> {
        self.request(Method::POST, routes::PROBE, b"null")
    }
    fn preflight(&self, r: &SubmitJob) -> ApiResult<Option<Job>> {
        self.replayable(Method::POST, routes::PREFLIGHT, &json(r)?)
    }
    fn put_artifact(&self, c: &ArtifactChunk) -> ApiResult<()> {
        self.check_payload(&c.bytes)?;
        self.replayable(Method::PUT, routes::ARTIFACT, &json(c)?)
    }
    fn output_manifest(&self, a: AttemptId) -> ApiResult<OutputManifest> {
        let m: OutputManifest = self.replayable(Method::GET, &attempt(routes::MANIFEST, a), &[])?;
        let ok = m.attempt == a;
        same(m, ok)
    }
    fn read_output(&self, a: AttemptId, q: &OutputQuery) -> ApiResult<OutputChunk> {
        if !(1..=MAX_CHUNK_BYTES).contains(&q.limit) {
            return Err(ApiError::invalid("output limit out of range"));
        }
        let chunk: OutputChunk =
            self.replayable(Method::GET, &query(attempt(routes::OUTPUT, a), q)?, &[])?;
        if !chunk.valid_for(q) {
            return Err(ApiError::unavailable("invalid output chunk"));
        }
        Ok(chunk)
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
    fn stats(&self, filter: &JobStatsQuery) -> ApiResult<JobStats> {
        self.request(Method::GET, &query(routes::STATS.into(), filter)?, &[])
    }

    fn list(&self) -> ApiResult<Vec<Job>> {
        self.list_filtered(&JobListQuery::default())
    }
    fn list_filtered(&self, filter: &JobListQuery) -> ApiResult<Vec<Job>> {
        let path = if *filter == JobListQuery::default() {
            routes::JOBS.into()
        } else {
            query(routes::JOBS.into(), filter)?
        };
        let rows: Vec<Job> = self.request(Method::GET, &path, &[])?;
        let mut seen = std::collections::BTreeSet::new();
        let valid = rows.iter().all(|j| {
            seen.insert(j.id)
                && j.summary.as_ref().is_none_or(|s| {
                    s.last_attempt.as_ref().is_none_or(|a| {
                        a.id.job == j.id && a.id.number > 0 && a.digest == j.resolved.digest
                    }) && s
                        .resolution_requested
                        .is_none_or(|id| s.last_attempt.as_ref().is_some_and(|a| a.id == id))
                })
        });
        same(filter.filter(rows), valid)
    }
    fn get(&self, id: JobId) -> ApiResult<JobDetail> {
        let d: JobDetail = self.replayable(Method::GET, &job(routes::JOB, id), &[])?;
        let ok = d.job.id == id
            && d.attempts.iter().enumerate().all(|(i, a)| {
                a.id.job == id && a.id.number as usize == i + 1 && a.digest == d.job.resolved.digest
            })
            && d.events.iter().all(|e| {
                e.attempt.is_none_or(|a| {
                    a.job == id && a.number > 0 && a.number as usize <= d.attempts.len()
                })
            });
        same(d, ok)
    }
    fn cancel(&self, id: JobId) -> ApiResult<Job> {
        job_reply(
            self.request(Method::POST, &job(routes::CANCEL, id), b"null")?,
            id,
        )
    }
    fn resolve_lost(&self, a: AttemptId) -> ApiResult<Job> {
        job_reply(
            self.request(Method::POST, &attempt(routes::RESOLVE_LOST, a), b"null")?,
            a.job,
        )
    }
    fn loss_evidence(&self, a: AttemptId) -> ApiResult<LossEvidence> {
        self.request(Method::POST, &attempt(routes::LOSS_EVIDENCE, a), b"null")
    }
    fn confirm_loss(&self, a: AttemptId, evidence: LossEvidence) -> ApiResult<Job> {
        job_reply(
            self.request(
                Method::POST,
                &attempt(routes::FORCE_RESOLVE_LOST, a),
                &json(&evidence)?,
            )?,
            a.job,
        )
    }
    fn force_resolve_lost(&self, a: AttemptId) -> ApiResult<Job> {
        job_reply(
            self.request(
                Method::POST,
                &attempt(routes::FORCE_RESOLVE_LOST, a),
                b"null",
            )?,
            a.job,
        )
    }
    fn logs(&self, id: JobId, q: &LogQuery) -> ApiResult<LogChunk> {
        let chunk: LogChunk =
            self.replayable(Method::GET, &query(job(routes::LOGS, id), q)?, &[])?;
        if !chunk.valid_for(q) {
            return Err(ApiError::internal("invalid job log chunk"));
        }
        Ok(chunk)
    }
    fn nodes(&self) -> ApiResult<Vec<JobNode>> {
        self.request(Method::GET, routes::NODES, &[])
    }
    fn add_node(&self, input: &JobNodeInput) -> ApiResult<JobNode> {
        node_reply(
            self.request(
                Method::PUT,
                &node(routes::NODE, &input.name)?,
                &json(input)?,
            )?,
            &input.name,
        )
    }
    fn remove_node(&self, name: &str) -> ApiResult<()> {
        self.request(Method::DELETE, &node(routes::NODE, name)?, &[])
    }
    fn drain(&self, name: &str) -> ApiResult<JobNode> {
        node_reply(
            self.request(Method::POST, &node(routes::DRAIN, name)?, b"null")?,
            name,
        )
    }
    fn resume(&self, name: &str) -> ApiResult<JobNode> {
        node_reply(
            self.request(Method::POST, &node(routes::RESUME, name)?, b"null")?,
            name,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_exception_and_endpoint_credentials() {
        let cfg = Path::new("jobs.toml");
        let token = |u| JobsClient::token_path(u, cfg).unwrap();
        assert_eq!(token("https://PEER"), token("https://peer:443"));
        assert_eq!(
            token("https://[::1]"),
            token("https://[0:0:0:0:0:0:0:1]:443")
        );
        assert!(endpoint("https://peer.:443").is_err());
        for url in ["https://peer:80", "https://peer:81", "https://another"] {
            assert_ne!(token("https://peer"), token(url));
        }
        assert!(checked_ip("192.0.2.1", false, None).is_err());
        assert_eq!(
            checked_ip("192.0.2.1", true, None).unwrap(),
            IpAddr::from([192, 0, 2, 1])
        );
        assert!(checked_ip("unverified.example", false, None).is_err());
        assert!(checked_ip("::1", false, None).unwrap().is_loopback());
    }
}

#[cfg(test)]
#[test]
fn client_settings_distinguish_missing_credentials_and_refuse_unsafe_files() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("jobs.toml");
    let url = "https://127.0.0.1:7878";
    std::fs::write(&config,format!("[client]\norchestrator='{url}'\nallow_unverified=['https://other:1234']\n[worker]\nenabled=false\n")).unwrap();
    let settings = crate::jobs_config::load(&config).unwrap();
    assert_eq!(settings.orchestrator.as_deref(), Some(url));
    assert_eq!(settings.endpoint(None), Some(url));
    assert_eq!(
        settings.endpoint(Some("https://explicit")),
        Some("https://explicit")
    );
    assert_eq!(settings.allow_unverified, ["https://other:1234"]);
    assert!(
        matches!(crate::jobs_config::open_remote(&config,url,&settings),Err(e) if e.kind==ApiErrorKind::NotFound)
    );
    let token = crate::token::synthetic("a");
    crate::jobs_config::save_remote(&config, url, token.as_bytes()).unwrap();
    assert!(crate::jobs_config::save_remote(&config, url, b"short".as_slice()).is_err());
    assert!(crate::jobs_config::open_remote(&config, url, &settings).is_ok());
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        JobsClient::token_path(url, &config).unwrap(),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    assert!(
        matches!(crate::jobs_config::open_remote(&config,url,&settings),Err(e) if e.kind==ApiErrorKind::Forbidden)
    );
    std::fs::write(&config, "[client]\nunknown=true").unwrap();
    assert!(crate::jobs_config::load(&config).is_err());
}

#[test]
fn log_total_rejects_overrun_but_allows_rotation_between_reads() {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (client, config) = transport_tests::fixture(&listener);
    let server = std::thread::spawn(move || {
        for (bytes, total, next) in [
            ("", 2, u64::MAX),
            ("YWI=", 2, 2),
            ("", 1, 2),
            ("Yw==", 2, 3),
        ] {
            let mut stream = transport_tests::accept(&listener, &config);
            for line in BufReader::new(&mut stream).lines() {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            let body =
                serde_json::json!({"bytes":bytes,"next_offset":next,"total":total,"eof":true})
                    .to_string();
            write!(stream,"HTTP/1.1 200 OK\r\nx-tracti-job: 1\r\nx-tracti-attempt: 1\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    let read = |offset| {
        client.logs(
            JobId(1),
            &LogQuery {
                attempt: 1,
                offset,
                limit: 2,
            },
        )
    };
    let length = client.logs(JobId(1), &LogQuery::length(1)).unwrap();
    assert!(length.bytes.is_empty() && length.total == Some(2));
    let first = read(0).unwrap();
    assert_eq!(first.bytes, b"ab");
    let end = read(first.next_offset).unwrap();
    assert!(end.eof && end.bytes.is_empty() && end.total == Some(1));
    assert!(read(2).is_err());
    server.join().unwrap();
}

#[test]
fn client_rejects_bad_output_chunks() {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (client, config) = transport_tests::fixture(&listener);
    let server = std::thread::spawn(move || {
        for (bytes, next, eof) in [
            ("YQ==", 3, true),
            ("YWI=", 4, true),
            ("YQ==", 7, true),
            ("", 2, false),
            ("YQ==", 0, true),
            ("", 2, true),
        ] {
            let mut s = transport_tests::accept(&listener, &config);
            for line in BufReader::new(&mut s).lines() {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            let body = serde_json::json!({"bytes":bytes,"next_offset":next,"eof":eof}).to_string();
            write!(s,"HTTP/1.1 200 OK\r\nx-tracti-job: 1\r\nx-tracti-attempt: 1\r\nContent-Length: {}\r\n\r\n{body}",body.len()).unwrap();
        }
    });
    let results = [2, 2, 2, 2, u64::MAX, 2].map(|offset| {
        client
            .read_output(
                AttemptId {
                    job: JobId(1),
                    number: 1,
                },
                &OutputQuery {
                    path: "file".to_owned().try_into().unwrap(),
                    offset,
                    limit: 1,
                },
            )
            .is_ok()
    });
    server.join().unwrap();
    assert_eq!(results, [true, false, false, false, false, true]);
}

#[test]
fn rejects_downgrade_and_legacy_credentials_before_dial() {
    use crate::jobs_config::{credential_saved, save_remote};
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("jobs.toml");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("https://{addr}");
    let http = format!("http://{addr}");
    let old = "b".repeat(64);
    let file = JobsClient::token_path(&url, &cfg).unwrap();
    std::fs::write(&file, &old).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    for bad in [&url, &http] {
        let e = JobsClient::configured(bad, &cfg, std::slice::from_ref(bad), None)
            .err()
            .expect("refuse insecure jobs endpoint");
        assert!(e.message.contains(bad) && e.message.contains("tracti jobs remote add https://"));
        assert!(!e.message.contains(&old));
        assert!(credential_saved(&cfg, bad).is_err());
        assert!(save_remote(&cfg, bad, old.as_bytes()).is_err());
    }
    assert!(save_remote(&cfg, &http, format!("tj1.{old}.{old}").as_bytes()).is_err());
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[cfg(test)]
mod transport_tests;
