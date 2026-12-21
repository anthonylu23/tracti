use super::*;
use crate::{Gate, ServerState, router};
use serde_json::json;
use std::{
    io::{Read, Write},
    net::TcpStream,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
};
use tracti_collect::Roots;
use tracti_engine::{Engine, EngineOptions, SharedEngine};

const TOKEN: [u8; 64] = [b'a'; 64];
const OWNER: &str = "100.64.0.2";
const CALLS: &[(&str, &str)] = &[
    ("GET", ""),
    ("GET", "/stats"),
    (
        "GET",
        "?states=running&states=uncertain&finished_limit=3&newest_first=true",
    ),
    ("POST", ""),
    ("POST", "/preflight"),
    ("POST", "/plan"),
    ("GET", "/1"),
    ("DELETE", "/1"),
    ("POST", "/1/cancel"),
    ("GET", "/1/logs?attempt=1&offset=0&limit=12"),
    ("POST", "/1/attempts/1/resolve-lost"),
    ("POST", "/1/attempts/1/loss-evidence"),
    ("POST", "/1/attempts/1/force-resolve-lost"),
    ("GET", "/1/attempts/1/outputs"),
    ("GET", "/1/attempts/1/output?path=file&offset=0&limit=1"),
    ("PUT", "/artifact"),
    ("GET", "/nodes"),
    ("POST", "/probe-nodes"),
    ("PUT", "/nodes/box"),
    ("DELETE", "/nodes/box"),
    ("POST", "/nodes/box/drain"),
    ("POST", "/nodes/box/resume"),
];

#[derive(Default)]
struct Stub {
    empty: bool,
    expected_upload: Option<ArtifactChunk>,
    list_query: Mutex<Option<JobListQuery>>,
    pause: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
}
fn received<T>(name: &str) -> ApiResult<T> {
    Err(ApiError::not_found(format!("dispatched {name}")))
}
fn check(r: &SubmitJob) {
    assert_eq!(r.context.submitter, "owner");
    assert_eq!(r.context.machine, "client");
    assert_eq!(r.context.transport, Some(SubmissionTransport::Tailnet));
}
impl JobsApi for Stub {
    fn preflight(&self, r: &SubmitJob) -> ApiResult<Option<Job>> {
        check(r);
        received("preflight")
    }
    fn submit(&self, r: &SubmitJob) -> ApiResult<Job> {
        check(r);
        received("submit")
    }
    fn plan(&self, r: &SubmitJob) -> ApiResult<JobPlan> {
        check(r);
        received("plan")
    }
    fn put_screened(&self, chunk: &ArtifactChunk, _: &dyn Fn(&[u8]) -> bool) -> ApiResult<()> {
        self.put_artifact(chunk)
    }
    fn probe_nodes(&self) -> ApiResult<Vec<JobNode>> {
        received("probe_nodes")
    }
    fn put_artifact(&self, chunk: &ArtifactChunk) -> ApiResult<()> {
        if let Some(expected) = &self.expected_upload {
            assert_eq!(chunk, expected);
            return Ok(());
        }
        received("put_artifact")
    }
    fn output_manifest(&self, _: AttemptId) -> ApiResult<OutputManifest> {
        received("output_manifest")
    }
    fn read_output(&self, _: AttemptId, _: &OutputQuery) -> ApiResult<OutputChunk> {
        received("read_output")
    }
    fn remove(&self, _: JobId) -> ApiResult<()> {
        received("remove")
    }
    fn stats(&self, _: &JobStatsQuery) -> ApiResult<JobStats> {
        received("stats")
    }
    fn list_filtered(&self, query: &JobListQuery) -> ApiResult<Vec<Job>> {
        *self.list_query.lock().unwrap() = Some(query.clone());
        self.list()
    }
    fn list(&self) -> ApiResult<Vec<Job>> {
        if let Some((tx, rx)) = self.pause.lock().unwrap().take() {
            tx.send(()).unwrap();
            rx.recv().unwrap();
        }
        if self.empty {
            Ok(vec![])
        } else {
            received("list")
        }
    }
    fn get(&self, _: JobId) -> ApiResult<JobDetail> {
        received("get")
    }
    fn cancel(&self, _: JobId) -> ApiResult<Job> {
        received("cancel")
    }
    fn resolve_lost(&self, _: AttemptId) -> ApiResult<Job> {
        received("resolve_lost")
    }
    fn loss_evidence(&self, _: AttemptId) -> ApiResult<LossEvidence> {
        received("loss_evidence")
    }
    fn force_resolve_lost(&self, _: AttemptId) -> ApiResult<Job> {
        received("force_resolve_lost")
    }
    fn logs(&self, _: JobId, _: &LogQuery) -> ApiResult<LogChunk> {
        received("logs")
    }
    fn nodes(&self) -> ApiResult<Vec<JobNode>> {
        received("nodes")
    }
    fn add_node(&self, _: &JobNodeInput) -> ApiResult<JobNode> {
        received("add_node")
    }
    fn remove_node(&self, _: &str) -> ApiResult<()> {
        received("remove_node")
    }
    fn drain(&self, _: &str) -> ApiResult<JobNode> {
        received("drain")
    }
    fn resume(&self, _: &str) -> ApiResult<JobNode> {
        received("resume")
    }
}

fn identity(ip: IpAddr) -> Option<Caller> {
    let tail = ip.to_string();
    let who = match tail.as_str() {
        "100.64.0.2" => 1,
        "100.64.0.3" => 2,
        "100.64.0.4" | "100.64.0.5" => 1,
        _ => return None,
    };
    let login = if who == 1 { "owner" } else { "friend" };
    owner(
        ip,
        &json!({
            "Self":{"UserID":1},"User":{"1":{"LoginName":"owner"}},
            "Peer":{"k":{"UserID":who,"DNSName":"client.tail.ts.net.","TailscaleIPs":[tail]}}
        }),
        &json!({
            "Node":{"Name":"client.tail.ts.net.","User":who,"Sharer":if tail.ends_with(".4"){2}else{0},
                "Tags":if tail.ends_with(".5"){vec!["tag:test"]}else{vec![]}},
            "UserProfile":{"ID":who,"LoginName":login}
        }),
    )
}

struct Fixture {
    _rt: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
    addr: SocketAddr,
    jobs: JobRoutes,
    calls: Arc<AtomicUsize>,
    stub: Arc<Stub>,
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let engine = Engine::open(EngineOptions {
            db: Some(home.join("usage.db")),
            config: Some(home.join("usage.toml")),
            roots: Some(Roots::under(home)),
            machine: Some("fixture".into()),
        })
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let jobs = JobRoutes::new(
            &[],
            "server".into(),
            Arc::new(move |ip| {
                counter.fetch_add(1, Ordering::SeqCst);
                identity(ip)
            }),
        );
        let gate = Gate::new(
            Arc::new(|_| {
                Some(Caller {
                    machine: "other".into(),
                    login: Some("friend".into()),
                })
            }),
            vec!["friend".into()],
        );
        let state = ServerState::new(SharedEngine::new(engine), gate).with_jobs(jobs.clone());
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let addr = listener.local_addr().unwrap();
        // Only this test harness replaces the connection metadata.
        let app = router(state).layer(axum::middleware::from_fn(
            |mut req: Request, next: axum::middleware::Next| async move {
                let ip = req.headers()["x-test-ip"]
                    .to_str()
                    .unwrap()
                    .parse()
                    .unwrap();
                req.extensions_mut()
                    .insert(ConnectInfo(SocketAddr::new(ip, 123)));
                next.run(req).await
            },
        ));
        rt.spawn(async move {
            super::serve(listener, app, std::future::pending())
                .await
                .unwrap();
        });
        Self {
            _rt: rt,
            _dir: dir,
            addr,
            jobs,
            calls,
            stub: Default::default(),
        }
    }
    fn enable(&self) {
        assert!(self.jobs.enable(self.stub.clone(), || Some(TOKEN), false));
    }
    fn raw(&self, m: &str, path: &str, ip: &str, extra: &str, data: &str) -> (u16, String) {
        let mut s = TcpStream::connect(self.addr).unwrap();
        write!(s,"{m} /v1/{path} HTTP/1.1\r\nHost: localhost\r\nX-Test-Ip: {ip}\r\nConnection: close\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{data}",data.len()).unwrap();
        let mut text = String::new();
        s.read_to_string(&mut text).unwrap();
        assert!(!text.contains(&"a".repeat(64)));
        let (h, b) = text.split_once("\r\n\r\n").unwrap();
        (
            h.split_whitespace().nth(1).unwrap().parse().unwrap(),
            b.into(),
        )
    }
}
fn auth() -> String {
    format!("Authorization: Bearer {}\r\n", "a".repeat(64))
}

#[test]
fn every_route_is_absent_until_enabled_then_owner_and_token_only() {
    let f = Fixture::new();
    for (m, suffix) in CALLS {
        assert_eq!(
            f.raw(m, &format!("jobs{suffix}"), OWNER, "", ""),
            f.raw(m, "unknown", OWNER, "", "")
        );
    }
    f.enable();
    let cred = auth();
    let denied = f.raw("GET", "jobs", OWNER, "", "");
    assert_eq!(denied.0, 403);
    assert_eq!(f.raw("GET", "status", "100.64.0.3", "", "").0, 200);
    let names = [
        "list",
        "stats",
        "list",
        "submit",
        "preflight",
        "plan",
        "get",
        "remove",
        "cancel",
        "logs",
        "resolve_lost",
        "loss_evidence",
        "force_resolve_lost",
        "output_manifest",
        "read_output",
        "put_artifact",
        "nodes",
        "probe_nodes",
        "add_node",
        "remove_node",
        "drain",
        "resume",
    ];
    assert_eq!(CALLS.len(), names.len());
    for (&(m, suffix), name) in CALLS.iter().zip(names) {
        f.jobs.0.callers.lock().unwrap().clear();
        let path = format!("jobs{suffix}");
        let data=match (m,suffix){
            ("PUT","/nodes/box")=>json!({"name":"box","ssh":"user@box"}),
            ("PUT","/artifact")=>json!({"sha256":"0".repeat(64),"offset":0,"bytes":"YQ==","last":true}),
            ("POST",""|"/plan"|"/preflight")=>json!({"spec":{"name":"x","command":["true"],"image":"busybox","resources":{"cpus":1,"memory":1000}},
                "idempotency_key":"key","context":{"submitter":"spoof","machine":"spoof","project":"test"}}),
            _=>json!(null),
        }.to_string();
        for (ip, headers) in [
            (OWNER, String::new()),
            (OWNER, cred.replace(&"a".repeat(64), &"b".repeat(64))),
            ("100.64.0.3", cred.clone()),
            ("100.64.0.4", cred.clone()),
            ("100.64.0.5", cred.clone()),
            ("172.17.0.1", cred.clone()),
            ("127.0.0.1", format!("{cred}Forwarded: for=localhost\r\n")),
            (OWNER, format!("{cred}Origin: null\r\n")),
        ] {
            assert_eq!(
                f.raw(m, &path, ip, &headers, &data),
                denied,
                "{m} {path} {ip}"
            );
        }
        assert!(
            f.raw("GET", "jobs", OWNER, &cred, "")
                .1
                .contains("dispatched")
        );
        let before = f.calls.load(Ordering::SeqCst);
        let reply = f.raw(m, &path, OWNER, &cred, &data);
        assert_eq!(
            serde_json::from_str::<ApiError>(&reply.1).unwrap().message,
            format!("dispatched {name}"),
            "{m} {path}"
        );
        if suffix.starts_with("?states=") {
            assert_eq!(
                f.stub.list_query.lock().unwrap().take(),
                Some(JobListQuery {
                    states: vec![JobState::Running, JobState::Uncertain],
                    finished_limit: Some(3),
                    newest_first: true,
                })
            );
        }
        if m != "GET" {
            assert!(f.calls.load(Ordering::SeqCst) > before);
        }
    }
}

#[test]
fn limits_rotation_and_slow_calls_leave_usage_available() {
    let f = Fixture::new();
    let cred = auth();
    for addr in ["0.0.0.0:0", "[::]:0"] {
        let jobs = JobRoutes::production(&[addr.parse().unwrap()], "test".into());
        assert!(!jobs.enable(f.stub.clone(), || Some(TOKEN), false));
        assert!(jobs.enable(f.stub.clone(), || Some(TOKEN), true));
    }
    f.enable();
    for _ in 0..17 {
        assert_eq!(f.raw("GET", "jobs", OWNER, "", "").0, 403);
    }
    assert!(
        f.raw("GET", "jobs", OWNER, &cred, "")
            .1
            .contains("dispatched list")
    );
    let local = "127.0.0.1";
    assert_eq!(
        f.raw(
            "POST",
            "jobs",
            local,
            &cred,
            &" ".repeat(MAX_FRAME_BYTES + 1)
        )
        .0,
        400
    );
    let leak = json!({"name":"box","ssh":format!("user@{}", "a".repeat(64))});
    assert_eq!(
        f.raw("PUT", "jobs/nodes/box", local, &cred, &leak.to_string())
            .0,
        400
    );
    let oversized =
        json!({"sha256":"0".repeat(64),"offset":0,"bytes":"YWFh".repeat(21846),"last":true});
    assert_eq!(
        f.raw("PUT", "jobs/artifact", local, &cred, &oversized.to_string())
            .0,
        400
    );
    let (tx, started) = mpsc::channel();
    let (resume, rx) = mpsc::channel();
    *f.stub.pause.lock().unwrap() = Some((tx, rx));
    std::thread::scope(|scope| {
        let slow = scope.spawn(|| f.raw("GET", "jobs", local, &cred, ""));
        started.recv().unwrap();
        assert_eq!(f.raw("GET", "status", local, "", "").0, 200);
        resume.send(()).unwrap();
        assert!(slow.join().unwrap().1.contains("dispatched"));
    });
}

#[test]
fn admission_precedes_method_fallback_and_slow_bodies_need_authentication() {
    let f = Fixture::new();
    f.enable();
    let local = "127.0.0.1";
    let denied = f.raw("GET", "jobs", local, "", "");
    for (m, p) in [
        ("OPTIONS", "jobs"),
        ("PATCH", "jobs/7"),
        ("POST", "jobs/7/logs"),
        ("HEAD", "jobs/nodes"),
        ("GET", "jobs/%31"),
        ("GET", "jobs/nodes/%6dain"),
    ] {
        assert_eq!(f.raw(m, p, local, "", "").0, denied.0);
    }
    for p in ["jobs/", "jobs//nodes", "%6aobs", "jobs/%2F/unknown"] {
        assert_eq!(f.raw("GET", p, local, "", "").0, 404);
    }
    assert_eq!(f.raw("OPTIONS", "jobs", local, &auth(), "").0, 403);
    assert_eq!(f.raw("HEAD", "jobs/nodes", local, &auth(), "").0, 404);
    let bad_path = format!(
        "jobs/1/attempts/1/output?path=%61{}&offset=0&limit=1",
        "a".repeat(63)
    );
    assert_eq!(f.raw("GET", &bad_path, local, &auth(), "").0, 400);
    let mut slow = TcpStream::connect(f.addr).unwrap();
    write!(slow,"POST /v1/jobs HTTP/1.1\r\nHost: localhost\r\nX-Test-Ip: {local}\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{{").unwrap();
    let mut result = String::new();
    slow.read_to_string(&mut result).unwrap();
    assert!(result.starts_with("HTTP/1.1 403"));
    assert_eq!(f.jobs.0.permits.available_permits(), 32);
    let _first = f.jobs.0.permits.try_acquire().unwrap();
    let mut occupied = Vec::new();
    for _ in 1..32 {
        let mut socket = TcpStream::connect(f.addr).unwrap();
        write!(socket,"POST /v1/jobs HTTP/1.1\r\nHost: localhost\r\nX-Test-Ip: {local}\r\n{}Content-Type: application/json\r\nContent-Length: 100\r\nExpect: 100-continue\r\n\r\n",auth()).unwrap();
        let mut ready = [0u8; 25];
        socket.read_exact(&mut ready).unwrap();
        assert_eq!(&ready, b"HTTP/1.1 100 Continue\r\n\r\n");
        occupied.push(socket);
    }
    assert_eq!(f.raw("GET", "jobs", local, "", "").0, 403);
    assert_eq!(f.raw("GET", "jobs", local, &auth(), "").0, 503);
    assert_eq!(f.raw("GET", "status", local, "", "").0, 200);
}

#[test]
fn failed_bearers_do_not_read_the_token_on_request_threads() {
    let f = Fixture::new();
    let reads = Arc::new(Mutex::new(std::collections::HashSet::new()));
    let seen = reads.clone();
    let caller = std::thread::current().id();
    assert!(f.jobs.enable(
        f.stub.clone(),
        move || {
            if std::thread::current().id() != caller {
                seen.lock()
                    .unwrap()
                    .insert(std::thread::current().name().unwrap_or_default().to_owned());
            }
            Some(TOKEN)
        },
        false
    ));
    for _ in 0..17 {
        assert_eq!(
            f.raw(
                "GET",
                "jobs",
                OWNER,
                &auth().replace(&"a".repeat(64), &"b".repeat(64)),
                ""
            )
            .0,
            403
        );
    }
    assert!(
        f.raw("GET", "jobs", OWNER, &auth(), "")
            .1
            .contains("dispatched list")
    );
    assert!(
        reads
            .lock()
            .unwrap()
            .iter()
            .all(|name| name == "jobs-credential")
    );
}

#[tokio::test(start_paused = true)]
async fn incomplete_headers_expire_and_excess_denials_close() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(super::serve(
        listener,
        Router::new(),
        std::future::pending(),
    ));
    let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
    socket
        .write_all(b"GET /v1/jobs HTTP/1.1\r\nHost: localhost\r\n")
        .await
        .unwrap();
    let mut buf = Vec::new();
    // Virtual time advances only once the connection is waiting for I/O.
    socket.read_to_end(&mut buf).await.unwrap();
    assert!(buf.is_empty() || buf.starts_with(b"HTTP/1.1 408"));
    let routes = JobRoutes::production(&[], "server".into());
    let ip = OWNER.parse().unwrap();
    for _ in 0..16 {
        assert!(!routes.0.throttled(ip));
    }
    let _full = routes.0.delayed.try_acquire_many(DELAYS as u32).unwrap();
    let now = tokio::time::Instant::now();
    assert_eq!(
        close_denials(denial(&routes.0, ip).await).await.headers()[header::CONNECTION],
        "close"
    );
    assert_eq!(now, tokio::time::Instant::now());
}

#[test]
fn saturated_worker_calls_leave_queue_and_usage_live() {
    let f = Fixture::new();
    f.enable();
    let mut sockets = vec![];
    for _ in 0..WORKERS {
        let mut socket = TcpStream::connect(f.addr).unwrap();
        write!(socket,"POST /v1/jobs/probe-nodes HTTP/1.1\r\nHost: localhost\r\nX-Test-Ip: {OWNER}\r\n{}Content-Type: application/json\r\nContent-Length: 4\r\nExpect: 100-continue\r\n\r\n",auth()).unwrap();
        let mut ready = [0; 25];
        socket.read_exact(&mut ready).unwrap();
        assert_eq!(&ready, b"HTTP/1.1 100 Continue\r\n\r\n");
        sockets.push(socket);
    }
    assert_eq!(
        f.raw("POST", "jobs/probe-nodes", OWNER, &auth(), "null").0,
        503
    );
    assert_eq!(f.jobs.0.permits.available_permits(), 32);
    for (m, path) in [
        ("GET", "jobs"),
        ("GET", "jobs/1"),
        ("GET", "jobs/nodes"),
        ("POST", "jobs/1/cancel"),
    ] {
        assert!(
            f.raw(m, path, OWNER, &auth(), "null")
                .1
                .contains("dispatched")
        );
    }
    assert_eq!(f.raw("GET", "status", OWNER, "", "").0, 200);
}

#[tokio::test]
async fn listener_rejects_over_capacity_before_parsing_headers() {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let slots = Arc::new(Semaphore::new(CONNECTIONS));
    let _occupied = slots.try_acquire_many(CONNECTIONS as u32).unwrap();
    tokio::spawn(serve_limited(
        listener,
        Router::new(),
        std::future::pending(),
        slots.clone(),
        peer_key,
    ));
    let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
    let n = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut [0]))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test(start_paused = true)]
async fn dispatch_timeout_reports_uncertainty_and_retains_the_permit() {
    let routes = JobRoutes::production(&[], "server".into());
    let stub = Arc::new(Stub::default());
    let (entered, ready) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    *stub.pause.lock().unwrap() = Some((entered, wait));
    assert!(routes.enable(stub, || Some(TOKEN), false));
    let app = routes
        .clone()
        .router(Router::new(), Arc::new(vec!["localhost".into()]));
    let request = Request::builder()
        .uri("/v1/jobs")
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {}", "a".repeat(64)))
        .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()))
        .body(axum::body::Body::empty())
        .unwrap();
    let reply = tokio::spawn(app.oneshot(request));
    tokio::task::yield_now().await;
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    tokio::time::advance(Duration::from_secs(19)).await;
    let response = reply.await.unwrap().unwrap();
    assert_eq!(response.status(), 503);
    let bytes = to_bytes(response.into_body(), 2048).await.unwrap();
    assert!(
        std::str::from_utf8(&bytes)
            .unwrap()
            .contains("pending or unknown")
    );
    assert_eq!(routes.0.permits.available_permits(), 31);
    release.send(()).unwrap();
}

#[tokio::test]
async fn shutdown_bounds_every_listener_state() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    for case in [
        "disabled",
        "unpublished",
        "usage-slow",
        "no-token",
        "published",
        "idle",
        "handoff",
        "in-flight",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let engine = Engine::open(EngineOptions {
            db: Some(home.join("usage.db")),
            config: Some(home.join("usage.toml")),
            roots: Some(Roots::under(home)),
            machine: Some("fixture".into()),
        })
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let jobs = JobRoutes::production(&[addr], "local".into());
        let mut state = ServerState::new(
            SharedEngine::new(engine),
            Gate::new(Arc::new(|_| None), vec![]),
        );
        if case != "disabled" {
            state = state.with_jobs(jobs.clone());
        }
        let enable = |token| assert!(jobs.enable(Arc::new(Stub::default()), move || token, false));
        match case {
            "disabled" | "unpublished" | "usage-slow" | "handoff" => {}
            "no-token" => enable(None),
            _ => enable(Some(TOKEN)),
        }
        let task = tokio::spawn(crate::serve_on(listener, state.clone()));
        let mut conn = TcpStream::connect(addr).await.unwrap();
        match case {
            "usage-slow" => {
                // The CLI installs a publication slot even with jobs disabled.
                let body = br#"{"node":"machine:fixture","window":"day","limit":{"usd":7.0}}"#;
                conn.write_all(format!("PUT /v1/allocations HTTP/1.1\r\nHost: localhost\r\nExpect: 100-continue\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).as_bytes()).await.unwrap();
                let mut ready = [0; 25];
                conn.read_exact(&mut ready).await.unwrap();
                assert_eq!(&ready, b"HTTP/1.1 100 Continue\r\n\r\n");
                tokio::time::pause();
                state.shutdown();
                tokio::task::yield_now().await;
                tokio::time::advance(Duration::from_secs(3)).await;
                tokio::task::yield_now().await;
                assert!(!task.is_finished(), "usage drain was cut short");
                tokio::time::resume();
                conn.write_all(body).await.unwrap();
                let mut response = String::new();
                conn.read_to_string(&mut response).await.unwrap();
                assert!(response.starts_with("HTTP/1.1 200"), "{response}");
                assert!(response.contains("machine:fixture"));
                task.await.unwrap().unwrap();
                continue;
            }
            "handoff" | "in-flight" | "no-token" => {
                // Withhold the body after the handler has started reading.
                // A usage request can also straddle publication.
                let headers = if case == "in-flight" {
                    format!("POST /v1/jobs/probe-nodes HTTP/1.1\r\n{}", auth())
                } else {
                    "PUT /v1/allocations HTTP/1.1\r\n".to_owned()
                };
                conn.write_all(format!("{headers}Host: localhost\r\nContent-Type: application/json\r\nContent-Length: 4\r\nExpect: 100-continue\r\n\r\n").as_bytes()).await.unwrap();
                let mut ready = [0; 25];
                conn.read_exact(&mut ready).await.unwrap();
                assert_eq!(&ready, b"HTTP/1.1 100 Continue\r\n\r\n");
                if case == "handoff" {
                    enable(Some(TOKEN));
                }
            }
            _ => {
                conn.write_all(
                    b"GET /v1/jobs HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
                let mut bytes = Vec::new();
                conn.read_to_end(&mut bytes).await.unwrap();
                let status = if matches!(case, "disabled" | "unpublished") {
                    b"404"
                } else {
                    b"403"
                };
                assert_eq!(&bytes[9..12], status, "{case}");
                if case == "idle" {
                    conn = TcpStream::connect(addr).await.unwrap();
                    // Prove the connection was accepted, then leave it idle.
                    conn.write_all(b"HEAD /v1/jobs HTTP/1.1\r\nHost: localhost\r\n\r\n")
                        .await
                        .unwrap();
                    let mut headers = Vec::new();
                    while !headers.ends_with(b"\r\n\r\n") {
                        headers.push(conn.read_u8().await.unwrap());
                    }
                    assert!(headers.starts_with(b"HTTP/1.1 403"));
                }
            }
        }
        // Virtual time covers the shutdown budget only, never startup or network I/O.
        tokio::time::pause();
        let before = tokio::time::Instant::now();
        state.shutdown();
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap_or_else(|_| panic!("listener hung on shutdown in {case}"))
            .unwrap()
            .unwrap();
        if matches!(case, "idle" | "published" | "unpublished" | "disabled") {
            assert!(
                before.elapsed() < Duration::from_millis(250),
                "idle drain consumed a timeout in {case}"
            );
        }
        tokio::time::resume();
        drop(conn);
    }
}

fn handoff() -> (tempfile::TempDir, ServerState, JobRoutes) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let engine = Engine::open(EngineOptions {
        db: Some(home.join("usage.db")),
        config: Some(home.join("usage.toml")),
        roots: Some(Roots::under(home)),
        machine: Some("fixture".into()),
    })
    .unwrap();
    let jobs = JobRoutes::production(&[], "server".into());
    let state = ServerState::new(
        SharedEngine::new(engine),
        Gate::new(Arc::new(|_| None), vec![]),
    )
    .with_hosts(vec!["queue".into(), "queue.ours.ts.net".into()])
    .with_jobs(jobs.clone());
    (dir, state, jobs)
}

async fn request(addr: SocketAddr, request: &str) -> (tokio::net::TcpStream, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut h = Vec::new();
    while !h.ends_with(b"\r\n\r\n") {
        h.push(socket.read_u8().await.unwrap());
    }
    (socket, String::from_utf8(h).unwrap())
}

async fn limited_jobs(stub: Stub) -> SocketAddr {
    let jobs = JobRoutes::production(&[], "server".into());
    assert!(jobs.enable(Arc::new(stub), || Some(TOKEN), false));
    let app = jobs.router(Router::new(), Arc::new(vec![]));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(listener, app, std::future::pending()));
    addr
}

#[tokio::test]
async fn limited_job_errors_close_without_client_request() {
    use tokio::io::AsyncReadExt;
    let addr = limited_jobs(Stub::default()).await;
    for (path, status) in [("%FF", 400), ("1", 404)] {
        let (mut socket, h) = request(
            addr,
            &format!(
                "GET /v1/jobs/{path} HTTP/1.1\r\nHost: localhost\r\n{}\r\n",
                auth()
            ),
        )
        .await;
        assert!(h.starts_with(&format!("HTTP/1.1 {status} ")), "{h}");
        assert!(
            h.lines()
                .any(|l| l.eq_ignore_ascii_case("connection: close")),
            "{h}"
        );
        let mut body = String::new();
        tokio::time::timeout(Duration::from_secs(2), socket.read_to_string(&mut body))
            .await
            .expect("connection stayed open")
            .unwrap();
        assert!(
            body.contains(if status == 400 {
                "invalid path"
            } else {
                "dispatched get"
            }),
            "{body}"
        );
    }
}

#[tokio::test]
async fn limited_job_upload_accepts_a_full_frame() {
    use tokio::io::AsyncReadExt;
    let chunk = ArtifactChunk {
        sha256: "de2f256064a0af797747c2b97505dc0b9f3df0de4f489eac731c23ae9ca9cc31".into(),
        offset: 0,
        bytes: vec![0; MAX_CHUNK_BYTES as usize],
        last: true,
    };
    // The decoded chunk is capped separately. Fill the rest of the
    // frame with legal JSON whitespace before the required final byte.
    let mut data = serde_json::to_string(&chunk).unwrap();
    data.pop();
    data.push_str(&" ".repeat(MAX_FRAME_BYTES - data.len() - 1));
    data.push('}');
    let addr = limited_jobs(Stub {
        expected_upload: Some(chunk),
        ..Default::default()
    })
    .await;
    let (mut socket, h) = request(addr, &format!(
        "PUT /v1/jobs/artifact HTTP/1.1\r\nHost: localhost\r\n{}Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{data}\r\n0\r\n\r\n",
        auth(), data.len()
    )).await;
    assert!(h.starts_with("HTTP/1.1 200"), "{h}");
    let mut body = [0; 4];
    socket.read_exact(&mut body).await.unwrap();
    assert_eq!(&body, b"null");
}

#[tokio::test]
async fn limited_job_stalled_chunked_body_expires_at_ten_seconds() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addr = limited_jobs(Stub::default()).await;
    let (mut socket, h) = request(addr, &format!(
        "PUT /v1/jobs/artifact HTTP/1.1\r\nHost: localhost\r\n{}Content-Type: application/json\r\nTransfer-Encoding: chunked\r\nExpect: 100-continue\r\n\r\n", auth()
    )).await;
    assert!(h.starts_with("HTTP/1.1 100"), "{h}");
    socket.write_all(b"1\r\n{\r\n").await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(9)).await;
    tokio::time::resume();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), socket.read_u8())
            .await
            .is_err()
    );
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::time::resume();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(1), socket.read_to_string(&mut response))
        .await
        .expect("stalled job upload stayed open")
        .unwrap();
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    assert!(response.contains("invalid or oversized job frame"));
}

#[tokio::test]
async fn limited_job_handler_outlives_the_body_deadline() {
    let (entered, ready) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let addr = limited_jobs(Stub {
        empty: true,
        pause: Mutex::new(Some((entered, wait))),
        ..Default::default()
    })
    .await;
    // A nonempty body ensures the listener installs its deadline.
    let read = tokio::spawn(async move {
        request(
            addr,
            &format!(
                "GET /v1/jobs HTTP/1.1\r\nHost: localhost\r\n{}Content-Length: 4\r\n\r\nnull",
                auth()
            ),
        )
        .await
    });
    tokio::task::spawn_blocking(move || ready.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(11)).await;
    tokio::time::resume();
    tokio::task::yield_now().await;
    release.send(()).unwrap();
    let (_, h) = read.await.unwrap();
    assert!(h.starts_with("HTTP/1.1 200"), "{h}");
}

#[test]
fn job_host_rejects_malformed_authorities() {
    for host in [
        "localhost.",
        "user@localhost",
        "",
        ":80",
        "locálhost",
        "::1",
        "2001:db8::1",
        "[127.0.0.1]",
        "localhost:65536",
        "[::1]:65536",
    ] {
        assert!(!job_host(host, &[], None), "{host:?}");
    }
    assert!(job_host("localhost:65535", &[], None));
    assert!(job_host("[2001:db8::1]:80", &[], None));
}

#[test]
fn peer_keys_canonicalize_mapped_addresses_and_all_loopbacks() {
    for addr in [
        "127.0.0.1",
        "127.0.0.2",
        "127.255.255.254",
        "::1",
        "::ffff:127.0.0.2",
    ] {
        assert_eq!(
            peer_key(addr.parse().unwrap()),
            IpAddr::from([127, 0, 0, 1]),
            "{addr}"
        );
    }
    for addr in ["192.0.2.1", "::ffff:192.0.2.1"] {
        assert_eq!(
            peer_key(addr.parse().unwrap()),
            IpAddr::from([192, 0, 2, 1]),
            "{addr}"
        );
    }
    let v6 = "2001:db8::1".parse().unwrap();
    assert_eq!(peer_key(v6), v6);
}

#[tokio::test]
async fn handoff_idle_keepalive_expires_and_client_reconnects() {
    use tokio::io::AsyncReadExt;
    let (dir, state, jobs) = handoff();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(crate::serve_on(listener, state.clone()));
    let (_, h) = request(addr, "HEAD /v1/jobs HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert!(h.starts_with("HTTP/1.1 404"));
    assert!(jobs.enable(
        Arc::new(Stub {
            empty: true,
            ..Default::default()
        }),
        || Some(TOKEN),
        false
    ));
    let url = format!("http://{addr}");
    let cfg = dir.path().join("jobs.toml");
    tracti_client::jobs_config::save_remote(&cfg, &url, &TOKEN[..]).unwrap();
    let client = tracti_client::JobsClient::new(&url, &cfg).unwrap();
    let client = tokio::task::spawn_blocking(move || {
        assert!(client.list().unwrap().is_empty());
        client
    })
    .await
    .unwrap();
    let (mut socket, h) = request(
        addr,
        &format!(
            "HEAD /v1/jobs HTTP/1.1\r\nHost: localhost\r\n{}\r\n",
            auth()
        ),
    )
    .await;
    assert!(h.starts_with("HTTP/1.1 200"), "{h}");
    assert!(!h.to_lowercase().contains("connection: close"));
    let start = Instant::now();
    let mut tail = Vec::new();
    tokio::time::timeout(
        HEADERS + Duration::from_secs(2),
        socket.read_to_end(&mut tail),
    )
    .await
    .unwrap()
    .unwrap();
    eprintln!("idle keep-alive closed after {:?}", start.elapsed());
    assert!(tail.is_empty());
    tokio::task::spawn_blocking(move || assert!(client.list().unwrap().is_empty()))
        .await
        .unwrap();
    state.shutdown();
}

#[tokio::test]
async fn handoff_caps_idle_sockets_and_expires_stalled_usage_upload() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (_dir, state, jobs) = handoff();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(crate::serve_on(listener, state.clone()));
    let (_, h) = request(addr, "HEAD /v1/jobs HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    assert!(h.starts_with("HTTP/1.1 404"));
    assert!(jobs.enable(Arc::new(Stub::default()), || Some(TOKEN), false));
    let (_, h) = request(
        addr,
        "GET /v1/events HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1\r\n\r\n",
    )
    .await;
    assert!(h.starts_with("HTTP/1.1 400") && h.to_lowercase().contains("connection: close"));
    let (mut body,h)=request(addr,"PUT /v1/allocations HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 100\r\nExpect: 100-continue\r\n\r\n").await;
    assert!(h.starts_with("HTTP/1.1 100"));
    let mut idle = Vec::new();
    for _ in 1..32 {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(b"GET /v1/jobs HTTP/1.1\r\n").await.unwrap();
        idle.push(s);
    }
    let mut excess = tokio::net::TcpStream::connect(addr).await.unwrap();
    let dropped = tokio::time::timeout(Duration::from_secs(1), excess.read(&mut [0])).await;
    tokio::time::pause();
    tokio::time::advance(HEADERS + Duration::from_secs(1)).await;
    tokio::time::resume();
    for socket in [&mut body, &mut idle[0]] {
        tokio::time::timeout(Duration::from_secs(2), socket.read_to_end(&mut Vec::new()))
            .await
            .expect("stalled request stayed open")
            .unwrap();
    }
    assert_eq!(dropped.unwrap().unwrap(), 0);
    state.shutdown();
}

#[tokio::test]
async fn job_host_is_unique_and_exact_and_denials_close() {
    let (_dir, state, jobs) = handoff();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    assert!(jobs.enable(
        Arc::new(Stub {
            empty: true,
            ..Default::default()
        }),
        || Some(TOKEN),
        false
    ));
    tokio::spawn(crate::serve_on(listener, state.clone()));
    assert!(job_host(
        "queue.ours.ts.net:7878",
        &[],
        Some("Queue.Ours.TS.NET")
    ));
    assert!(!job_host(
        "queue.other.ts.net",
        &[],
        Some("queue.ours.ts.net")
    ));
    let mut failures = vec![];
    for (host, ok) in [
        ("localhost", true),
        ("[::1]:12", true),
        ("Queue", true),
        ("Queue.Ours.TS.NET:123", true),
        ("localhost\r\nHost: localhost", false),
        ("[::1].evil", false),
        ("queue.other.ts.net", false),
        ("[::1]:bad", false),
        ("queue:123:123", false),
    ] {
        let (_, h) = request(
            addr,
            &format!("HEAD /v1/jobs HTTP/1.1\r\nHost: {host}\r\n{}\r\n", auth()),
        )
        .await;
        if !h.starts_with(if ok { "HTTP/1.1 200" } else { "HTTP/1.1 403" })
            || (!ok && !h.to_lowercase().contains("connection: close"))
        {
            failures.push((host, h));
        }
    }
    state.shutdown();
    assert!(failures.is_empty(), "{failures:?}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn one_peer_cannot_fill_the_listener() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpSocket,
    };
    // Run production loopback pooling first. Keep the separate peer case
    // too, mapping only the load generator to a synthetic non-loopback IP.
    fn distinct(ip: IpAddr) -> IpAddr {
        if ip == IpAddr::from([127, 0, 0, 2]) {
            peer_key(IpAddr::from([192, 0, 2, 1]))
        } else {
            peer_key(ip)
        }
    }
    for (path, count, separate) in [
        ("events", 64, false),
        ("jobs", 256, false),
        ("events", 64, true),
        ("jobs", 256, true),
    ] {
        let (_dir, state, jobs) = handoff();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(jobs.enable(
            Arc::new(Stub {
                empty: true,
                ..Default::default()
            }),
            || Some(TOKEN),
            false
        ));
        let slots = Arc::new(Semaphore::new(CONNECTIONS));
        tokio::spawn(serve_limited(
            listener,
            router(state),
            std::future::pending(),
            slots.clone(),
            if separate { distinct } else { peer_key },
        ));
        let mut held = vec![];
        for _ in 0..count {
            let s = TcpSocket::new_v4().unwrap();
            s.bind("127.0.0.2:0".parse().unwrap()).unwrap();
            let mut s = s.connect(addr).await.unwrap();
            let _ = s
                .write_all(format!("GET /v1/{path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
                .await;
            held.push(s);
        }
        let check_access = || async {
            let (_, h) = request(
                addr,
                &format!(
                    "HEAD /v1/jobs HTTP/1.1\r\nHost: localhost\r\n{}\r\n",
                    auth()
                ),
            )
            .await;
            assert!(h.starts_with("HTTP/1.1 200"));
        };
        if separate {
            check_access().await;
        } else if path == "events" {
            // 127.0.0.1 shares the production peer limit with 127.0.0.2.
            let mut excess = tokio::net::TcpStream::connect(addr).await.unwrap();
            let n = tokio::time::timeout(Duration::from_secs(1), excess.read(&mut [0]))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(n, 0);
            assert_eq!(slots.available_permits(), CONNECTIONS - PER_PEER);
        }
        let mut accepted = 0;
        for mut s in held {
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                match s.read_u8().await {
                    Ok(b) => headers.push(b),
                    Err(_) => break,
                }
            }
            if headers.is_empty() {
                continue;
            }
            accepted += 1;
            if path == "events" {
                assert!(headers.starts_with(b"HTTP/1.1 200"));
            } else {
                assert!(headers.starts_with(b"HTTP/1.1 403"));
                assert!(
                    String::from_utf8(headers)
                        .unwrap()
                        .to_lowercase()
                        .contains("connection: close")
                );
            }
        }
        if path == "events" {
            assert_eq!(accepted, 32);
        } else {
            assert!(accepted > 0);
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while slots.available_permits() != CONNECTIONS {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("listener slots were not released");
        if !separate {
            check_access().await;
        }
    }
}

#[test]
fn stalled_refresher_expires_and_rotation_during_upload_denies() {
    let f = Fixture::new();
    let (notify, entered) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let first = AtomicUsize::new(0);
    assert!(f.jobs.enable(
        f.stub.clone(),
        move || {
            if first.fetch_add(1, Ordering::SeqCst) == 1 {
                notify.send(()).unwrap();
                let _ = wait.lock().unwrap().recv();
            }
            Some(TOKEN)
        },
        false
    ));
    assert_eq!(f.raw("GET", "jobs", OWNER, &auth(), "").0, 404);
    entered.recv_timeout(Duration::from_secs(3)).unwrap();
    std::thread::sleep(MAX_AGE);
    assert_eq!(f.raw("GET", "jobs", OWNER, &auth(), "").0, 403);
    resume.send(()).unwrap();

    let f = Fixture::new();
    let next = Arc::new(Mutex::new(TOKEN));
    let read = next.clone();
    assert!(
        f.jobs
            .enable(f.stub.clone(), move || Some(*read.lock().unwrap()), false)
    );
    let mut s = TcpStream::connect(f.addr).unwrap();
    write!(s,"POST /v1/jobs/probe-nodes HTTP/1.1\r\nHost: localhost\r\nX-Test-Ip: {OWNER}\r\n{}Content-Type: application/json\r\nContent-Length: 4\r\nExpect: 100-continue\r\n\r\n",auth()).unwrap();
    let mut ready = [0; 25];
    s.read_exact(&mut ready).unwrap();
    assert_eq!(&ready, b"HTTP/1.1 100 Continue\r\n\r\n");
    *next.lock().unwrap() = [b'b'; 64];
    let new_auth = auth().replace(&"a".repeat(64), &"b".repeat(64));
    let start = Instant::now();
    while f.raw("GET", "jobs", OWNER, &new_auth, "").0 != 404 {
        assert!(start.elapsed() < Duration::from_secs(3));
        std::thread::sleep(Duration::from_millis(20));
    }
    s.write_all(b"null").unwrap();
    let mut reply = String::new();
    s.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 403"), "{reply}");
}
