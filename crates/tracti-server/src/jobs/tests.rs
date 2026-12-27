use super::*;
use crate::{Gate, ServerState};
use listener::serve_limited;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use tokio::sync::watch;
use tokio_rustls::TlsConnector;
use tower::ServiceExt;

type AsyncTls = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;

fn tls() -> &'static (JobIdentity, Arc<ClientConfig>, String) {
    use sha2::{Digest, Sha256};
    static PAIR: OnceLock<(JobIdentity, Arc<ClientConfig>, String)> = OnceLock::new();
    PAIR.get_or_init(|| {
        let rcgen::CertifiedKey { cert, key_pair } =
            rcgen::generate_simple_self_signed(vec![JOBS_TLS_NAME.to_owned()]).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(cert.der().clone()).unwrap();
        let line = format!("tj1.{}.{:x}", "a".repeat(64), Sha256::digest(cert.der()));
        let server = JobIdentity::new(
            cert.der().to_vec(),
            key_pair.serialize_der(),
            tempfile::tempfile().unwrap(),
        )
        .unwrap();
        let client = ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        (server, Arc::new(client), line)
    })
}

fn connect(addr: SocketAddr) -> StreamOwned<ClientConnection, TcpStream> {
    StreamOwned::new(
        ClientConnection::new(tls().1.clone(), JOBS_TLS_NAME.try_into().unwrap()).unwrap(),
        TcpStream::connect(addr).unwrap(),
    )
}

async fn secure(socket: tokio::net::TcpStream) -> AsyncTls {
    TlsConnector::from(tls().1.clone())
        .connect(JOBS_TLS_NAME.try_into().unwrap(), socket)
        .await
        .unwrap()
}
async fn serve(listener: tokio::net::TcpListener, app: Router) {
    let (_stop, rx) = watch::channel(false);
    serve_limited(
        listener,
        app,
        tls().0.clone(),
        rx,
        Arc::new(Semaphore::new(CONNECTIONS)),
        peer_key,
    )
    .await;
}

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
    usage: SocketAddr,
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
            "server".into(),
            Some(Arc::new(move |ip| {
                counter.fetch_add(1, Ordering::SeqCst);
                identity(ip)
            })),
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
        let state = ServerState::new(SharedEngine::new(engine), gate);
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
        let other = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let usage = other.local_addr().unwrap();
        rt.spawn(crate::serve_on(other, state));
        let app = jobs
            .clone()
            .router(Arc::new(Vec::new()))
            .layer(axum::middleware::from_fn(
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
        rt.spawn(serve(listener, app));
        Self {
            _rt: rt,
            _dir: dir,
            addr,
            usage,
            jobs,
            calls,
            stub: Default::default(),
        }
    }
    fn enable(&self) {
        assert!(self.jobs.enable(self.stub.clone(), || Some(TOKEN)));
    }
    fn raw(&self, m: &str, path: &str, ip: &str, extra: &str, data: &str) -> (u16, String) {
        Self::exchange(connect(self.addr), m, path, ip, extra, data)
    }
    fn usage(&self, m: &str, path: &str) -> (u16, String) {
        Self::exchange(
            TcpStream::connect(self.usage).unwrap(),
            m,
            path,
            "127.0.0.1",
            "",
            "",
        )
    }
    fn exchange(
        mut s: impl Read + Write,
        m: &str,
        path: &str,
        ip: &str,
        extra: &str,
        data: &str,
    ) -> (u16, String) {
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
fn every_route_is_absent_on_usage_and_owner_and_token_only_on_tls() {
    let f = Fixture::new();
    f.enable();
    for (m, suffix) in CALLS {
        assert_eq!(f.usage(m, &format!("jobs{suffix}")), f.usage(m, "unknown"));
    }
    let cred = auth();
    let denied = f.raw("GET", "jobs", OWNER, "", "");
    assert_eq!(denied.0, 403);
    assert_eq!(f.usage("GET", "status").0, 200);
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
            (OWNER, format!("{cred}X-Forwarded-Other: localhost\r\n")),
            (OWNER, format!("{cred}Tailscale-User-Other: admin\r\n")),
            (OWNER, format!("{cred}{cred}")),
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
    let (publisher, _runtime) = channel("local".into(), vec![]);
    for addr in ["0.0.0.0:0", "[::]:0", "[::ffff:0.0.0.0]:7879"] {
        assert!(publisher.addresses(&[addr.into()], false).is_empty());
        assert_eq!(
            publisher.addresses(&[addr.into()], true),
            [addr
                .replace("[::ffff:0.0.0.0]", "0.0.0.0")
                .parse::<SocketAddr>()
                .unwrap()]
        );
    }
    assert_eq!(
        publisher.addresses(&["127.0.0.1".into(), "::1".into(), "invalid".into()], false),
        [
            "127.0.0.1:7879".parse::<SocketAddr>().unwrap(),
            "[::1]:7879".parse().unwrap()
        ]
    );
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
        assert_eq!(f.usage("GET", "status").0, 200);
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
    let mut slow = connect(f.addr);
    write!(slow,"POST /v1/jobs HTTP/1.1\r\nHost: localhost\r\nX-Test-Ip: {local}\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{{").unwrap();
    let mut result = String::new();
    slow.read_to_string(&mut result).unwrap();
    assert!(result.starts_with("HTTP/1.1 403"));
    assert_eq!(f.jobs.0.permits.available_permits(), 32);
    let _first = f.jobs.0.permits.try_acquire().unwrap();
    let mut occupied = Vec::new();
    for _ in 1..32 {
        let mut socket = connect(f.addr);
        write!(socket,"POST /v1/jobs HTTP/1.1\r\nHost: localhost\r\nX-Test-Ip: {local}\r\n{}Content-Type: application/json\r\nContent-Length: 100\r\nExpect: 100-continue\r\n\r\n",auth()).unwrap();
        let mut ready = [0u8; 25];
        socket.read_exact(&mut ready).unwrap();
        assert_eq!(&ready, b"HTTP/1.1 100 Continue\r\n\r\n");
        occupied.push(socket);
    }
    assert_eq!(f.raw("GET", "jobs", local, "", "").0, 403);
    assert_eq!(f.raw("GET", "jobs", local, &auth(), "").0, 503);
    assert_eq!(f.usage("GET", "status").0, 200);
}

#[test]
fn failed_bearers_do_not_read_the_token_on_request_threads() {
    let f = Fixture::new();
    let reads = Arc::new(Mutex::new(std::collections::HashSet::new()));
    let seen = reads.clone();
    let caller = std::thread::current().id();
    assert!(f.jobs.enable(f.stub.clone(), move || {
        if std::thread::current().id() != caller {
            seen.lock()
                .unwrap()
                .insert(std::thread::current().name().unwrap_or_default().to_owned());
        }
        Some(TOKEN)
    }));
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
    assert_eq!(
        f.calls.load(Ordering::SeqCst),
        0,
        "wrong bearer reached WhoIs"
    );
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

#[tokio::test]
async fn pending_identity_checks_leave_the_queue_available_to_the_owner() {
    let (entered, mut pending) = tokio::sync::mpsc::unbounded_channel();
    let routes = JobRoutes::new(
        "server".into(),
        Some(Arc::new(move |ip| {
            if ip == OWNER.parse::<IpAddr>().unwrap() {
                return identity(ip);
            }
            let (release, wait) = mpsc::channel::<()>();
            entered.send(release).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(5));
            None
        })),
    );
    assert!(routes.enable(
        Arc::new(Stub {
            empty: true,
            ..Default::default()
        }),
        || Some(TOKEN)
    ));
    let app = routes.clone().router(Arc::new(vec![]));
    let request = |ip: &str| {
        Request::builder()
            .uri(routes::JOBS)
            .header(header::HOST, "localhost")
            .header(header::AUTHORIZATION, format!("Bearer {}", "a".repeat(64)))
            .extension(ConnectInfo(SocketAddr::new(ip.parse().unwrap(), 1234)))
            .body(axum::body::Body::empty())
            .unwrap()
    };
    let mut requests = tokio::task::JoinSet::new();
    for _ in 0..PER_PEER {
        requests.spawn(app.clone().oneshot(request("192.0.2.20")));
    }
    let mut checks = Vec::new();
    for _ in 0..PER_PEER {
        checks.push(
            tokio::time::timeout(Duration::from_secs(2), pending.recv())
                .await
                .unwrap()
                .unwrap(),
        );
    }
    assert_eq!(routes.0.permits.available_permits(), QUEUE);
    assert_eq!(
        routes.0.identities.available_permits(),
        QUEUE + WORKERS - PER_PEER
    );
    for owner in ["127.0.0.1", OWNER] {
        let reply = app.clone().oneshot(request(owner)).await.unwrap();
        assert_eq!(reply.status(), 200);
    }
    drop(checks);
    while let Some(reply) = requests.join_next().await {
        assert_eq!(reply.unwrap().unwrap().status(), 403);
    }
}

#[tokio::test]
async fn incomplete_headers_expire_and_excess_denials_close() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(listener, Router::new()));
    let mut socket = secure(tokio::net::TcpStream::connect(addr).await.unwrap()).await;
    tokio::time::pause();
    socket
        .write_all(b"GET /v1/jobs HTTP/1.1\r\nHost: localhost\r\n")
        .await
        .unwrap();
    let mut buf = Vec::new();
    // Virtual time advances only once the connection is waiting for I/O.
    if let Err(e) = socket.read_to_end(&mut buf).await {
        assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof);
    }
    assert!(buf.is_empty() || buf.starts_with(b"HTTP/1.1 408"));
    let routes = JobRoutes::new("server".into(), None);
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
        let mut socket = connect(f.addr);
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
    assert_eq!(f.usage("GET", "status").0, 200);
}

#[tokio::test]
async fn listener_rejects_over_capacity_before_parsing_headers() {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let slots = Arc::new(Semaphore::new(CONNECTIONS));
    let _occupied = slots.try_acquire_many(CONNECTIONS as u32).unwrap();
    let (_stop, rx) = watch::channel(false);
    tokio::spawn(serve_limited(
        listener,
        Router::new(),
        tls().0.clone(),
        rx,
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
    let routes = JobRoutes::new("server".into(), None);
    let stub = Arc::new(Stub::default());
    let (entered, ready) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    *stub.pause.lock().unwrap() = Some((entered, wait));
    assert!(routes.enable(stub, || Some(TOKEN)));
    let app = routes.clone().router(Arc::new(vec!["localhost".into()]));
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
async fn usage_drain_has_no_jobs_deadline() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (_dir, state, jobs) = servers();
    assert!(jobs.enable(Arc::new(Stub::default()), || Some(TOKEN)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(crate::serve_on(listener, state.clone()));
    let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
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
}

fn servers() -> (tempfile::TempDir, ServerState, JobRoutes) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let engine = Engine::open(EngineOptions {
        db: Some(home.join("usage.db")),
        config: Some(home.join("usage.toml")),
        roots: Some(Roots::under(home)),
        machine: Some("fixture".into()),
    })
    .unwrap();
    let jobs = JobRoutes::new("server".into(), None);
    let state = ServerState::new(
        SharedEngine::new(engine),
        Gate::new(Arc::new(|_| None), vec![]),
    )
    .with_hosts(vec!["queue".into(), "queue.ours.ts.net".into()]);
    (dir, state, jobs)
}

async fn request(addr: SocketAddr, request: &str) -> (AsyncTls, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut socket = secure(tokio::net::TcpStream::connect(addr).await.unwrap()).await;
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut h = Vec::new();
    while !h.ends_with(b"\r\n\r\n") {
        h.push(socket.read_u8().await.unwrap());
    }
    (socket, String::from_utf8(h).unwrap())
}

async fn limited_jobs(stub: Stub) -> SocketAddr {
    let jobs = JobRoutes::new("server".into(), None);
    assert!(jobs.enable(Arc::new(stub), || Some(TOKEN)));
    let app = jobs.router(Arc::new(vec![]));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(listener, app));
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
async fn tls_idle_keepalive_expires_and_client_reconnects() {
    use tokio::io::AsyncReadExt;
    let (dir, state, jobs) = servers();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    assert!(jobs.enable(
        Arc::new(Stub {
            empty: true,
            ..Default::default()
        }),
        || Some(TOKEN)
    ));
    tokio::spawn(serve(listener, jobs.router(Arc::new(vec![]))));
    let url = format!("https://{addr}");
    let cfg = dir.path().join("jobs.toml");
    tracti_client::jobs_config::save_remote(&cfg, &url, tls().2.as_bytes()).unwrap();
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
    let closed = tokio::time::timeout(
        HEADERS + Duration::from_secs(2),
        socket.read_to_end(&mut tail),
    )
    .await
    .expect("idle TLS keep-alive remained open");
    // Hyper drops the socket on a header timeout. rustls reports a
    // missing close_notify when there is no final response to flush.
    if let Err(e) = closed {
        assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof);
    }
    assert!(start.elapsed() >= Duration::from_secs(9));
    assert!(tail.is_empty());
    tokio::task::spawn_blocking(move || assert!(client.list().unwrap().is_empty()))
        .await
        .unwrap();
    state.shutdown();
}

#[tokio::test]
async fn job_host_is_unique_and_exact_and_denials_close() {
    let (_dir, state, jobs) = servers();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    assert!(jobs.enable(
        Arc::new(Stub {
            empty: true,
            ..Default::default()
        }),
        || Some(TOKEN)
    ));
    tokio::spawn(serve(
        listener,
        jobs.router(Arc::new(vec!["queue".into(), "queue.ours.ts.net".into()])),
    ));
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
    for separate in [false, true] {
        let (_dir, _state, jobs) = servers();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(jobs.enable(
            Arc::new(Stub {
                empty: true,
                ..Default::default()
            }),
            || Some(TOKEN)
        ));
        let slots = Arc::new(Semaphore::new(CONNECTIONS));
        let (_stop, rx) = watch::channel(false);
        tokio::spawn(serve_limited(
            listener,
            jobs.router(Arc::new(vec![])),
            tls().0.clone(),
            rx,
            slots.clone(),
            if separate { distinct } else { peer_key },
        ));
        let mut held = vec![];
        for _ in 0..PER_PEER {
            let s = TcpSocket::new_v4().unwrap();
            s.bind("127.0.0.2:0".parse().unwrap()).unwrap();
            let mut s = secure(s.connect(addr).await.unwrap()).await;
            s.write_all(b"GET /v1/jobs HTTP/1.1\r\n").await.unwrap();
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
        } else {
            // 127.0.0.1 shares the production peer limit with 127.0.0.2.
            let mut excess = tokio::net::TcpStream::connect(addr).await.unwrap();
            let n = tokio::time::timeout(Duration::from_secs(1), excess.read(&mut [0]))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(n, 0);
            assert_eq!(slots.available_permits(), CONNECTIONS - PER_PEER);
        }
        for mut s in held {
            s.write_all(b"Host: localhost\r\n\r\n").await.unwrap();
            let mut bytes = String::new();
            s.read_to_string(&mut bytes).await.unwrap();
            assert!(
                bytes.starts_with("HTTP/1.1 403")
                    && bytes.to_lowercase().contains("connection: close")
            );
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
    assert!(f.jobs.enable(f.stub.clone(), move || {
        if first.fetch_add(1, Ordering::SeqCst) == 1 {
            notify.send(()).unwrap();
            let _ = wait.lock().unwrap().recv();
        }
        Some(TOKEN)
    }));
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
            .enable(f.stub.clone(), move || Some(*read.lock().unwrap()))
    );
    let mut s = connect(f.addr);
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

#[cfg(target_os = "linux")]
#[tokio::test]
async fn stalled_handshakes_hold_both_caps_only_until_the_deadline() {
    use tokio::{
        io::AsyncReadExt,
        net::{TcpListener, TcpSocket, TcpStream},
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let slots = Arc::new(Semaphore::new(CONNECTIONS));
    let (stop, rx) = watch::channel(false);
    // Count the loopback aliases as different peers in this test only.
    let task = tokio::spawn(serve_limited(
        listener,
        Router::new(),
        tls().0.clone(),
        rx,
        slots.clone(),
        |ip| ip,
    ));
    let mut held = vec![];
    let start = Instant::now();
    for peer in 1..=8 {
        for _ in 0..32 {
            let socket = TcpSocket::new_v4().unwrap();
            socket
                .bind(format!("127.0.0.{peer}:0").parse().unwrap())
                .unwrap();
            held.push(socket.connect(addr).await.unwrap());
        }
        let mut excess = TcpStream::connect(addr).await.unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), excess.read(&mut [0]))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        assert_eq!(slots.available_permits(), 256 - peer * 32);
    }
    let next = TcpSocket::new_v4().unwrap();
    next.bind("127.0.0.9:0".parse().unwrap()).unwrap();
    let mut ninth = next.connect(addr).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), ninth.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert_eq!(slots.available_permits(), 0);
    tokio::time::timeout(Duration::from_secs(7), async {
        for mut socket in held {
            assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
            assert!(start.elapsed() >= Duration::from_millis(4900));
        }
    })
    .await
    .expect("stalled handshakes did not expire");
    assert_eq!(slots.available_permits(), 256);
    stop.send_replace(true);
    task.await.unwrap();
}

#[test]
fn identity_requires_a_p256_key() {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).unwrap();
    let cert = rcgen::CertificateParams::new(vec![JOBS_TLS_NAME.to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    assert!(
        JobIdentity::new(
            cert.der().to_vec(),
            key.serialize_der(),
            tempfile::tempfile().unwrap()
        )
        .is_err()
    );
}

#[test]
fn late_dns_label_is_accepted_without_startup_hosts() {
    assert!(!job_host("queue:7879", &[], None));
    for host in ["QUEUE:7879", "queue.ours.ts.net"] {
        assert!(job_host(host, &[], Some("queue.ours.ts.net")));
    }
    for host in [
        "",
        ".ours.ts.net",
        "queue..ts.net",
        "queue.other.ts.net",
        "queue2",
        "aqueue",
        "que",
        "eue",
        "queue.",
        "queue.ours.ts.net.",
    ] {
        assert!(!job_host(host, &[], Some("queue.ours.ts.net")), "{host}");
    }
}

#[test]
fn failure_budget_pools_all_loopbacks() {
    let jobs = JobRoutes::new("test".into(), None);
    for _ in 0..16 {
        assert!(!jobs.0.throttled("127.0.0.2".parse().unwrap()));
    }
    for alias in ["::1", "::ffff:127.0.0.3", "127.0.0.1"] {
        assert!(jobs.0.throttled(alias.parse().unwrap()));
    }
    assert!(!jobs.0.throttled("192.0.2.1".parse().unwrap()));
}

#[test]
fn duplicate_listeners_canonicalize_only_mapped_addresses() {
    let (publisher, _) = channel("test".into(), vec![]);
    let addrs = [
        "[::ffff:127.0.0.1]:7879",
        "127.0.0.1",
        "127.0.0.1",
        "[::1]:7879",
        "127.0.0.2",
        "::ffff:0.0.0.0",
    ]
    .map(str::to_string);
    assert_eq!(
        publisher.addresses(&addrs, false),
        ["127.0.0.1:7879", "[::1]:7879", "127.0.0.2:7879"]
            .map(|s| s.parse::<SocketAddr>().unwrap())
    );
}

#[tokio::test]
async fn partial_hello_and_tiny_records_cannot_extend_handshake_deadline() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut client =
        ClientConnection::new(tls().1.clone(), JOBS_TLS_NAME.try_into().unwrap()).unwrap();
    let mut hello = vec![];
    client.write_tls(&mut hello).unwrap();
    tokio::spawn(serve(listener, Router::new()));
    let start = Instant::now();
    let mut partial = TcpStream::connect(addr).await.unwrap();
    partial.write_all(&hello[..12]).await.unwrap();
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let (mut rx, mut tx) = stream.split();
    let mut buf = [0u8];
    let tiny = async {
        for byte in &hello[5..] {
            if tx.write_all(&[22, 3, 3, 0, 1, *byte]).await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        std::future::pending::<()>().await;
    };
    tokio::time::timeout(Duration::from_secs(7), async {
        tokio::select! {
            _=tiny=> unreachable!(),
            result=rx.read(&mut buf)=>assert!(matches!(result,Ok(0)|Err(_))),
        }
        assert!(start.elapsed() >= Duration::from_millis(4900));
        assert_eq!(partial.read(&mut [0]).await.unwrap(), 0);
    })
    .await
    .unwrap();
    assert!(start.elapsed() >= Duration::from_millis(4900));
}

#[tokio::test]
async fn jobs_runtime_stops_if_the_companion_exits_during_takeover() {
    let (publisher, runtime) = channel("server".into(), vec![]);
    let serving = tokio::spawn(runtime.run(std::future::pending()));
    {
        let _published =
            publisher.publish(vec![], tls().0.clone(), Arc::new(Stub::default()), || {
                Some(TOKEN)
            });
        tokio::task::yield_now().await;
        assert!(!serving.is_finished());
    }
    tokio::time::timeout(Duration::from_secs(1), serving)
        .await
        .expect("jobs runtime outlived its scheduler companion")
        .unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sigterm_cancels_an_active_owner_lookup() {
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};
    const CHILD: &str = "TRACTI_TEST_OWNER_CHILD";
    let Some(pid_file) = std::env::var_os(CHILD) else {
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("tailscale");
        fs::write(
            &cli,
            r#"#!/bin/sh
if [ "$1" = status ]; then echo '{}'; exit; fi
[ "$1" = whois ] || exit 1
echo $$ > "$TRACTI_TEST_OWNER_CHILD"
exec sleep 8
"#,
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--test-threads=4",
            ])
            .env(CHILD, dir.path().join("pid"))
            .env("TRACTI_TAILSCALE", cli)
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };
    let (publisher, runtime) = channel("server".into(), vec![]);
    let routes = publisher.jobs.clone();
    let _published = publisher.publish(vec![], tls().0.clone(), Arc::new(Stub::default()), || {
        Some(TOKEN)
    });
    let run = tokio::spawn(runtime.run(crate::shutdown_signal()));
    let request = Request::builder()
        .uri("/v1/jobs")
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {}", "a".repeat(64)))
        .extension(ConnectInfo(
            "100.64.0.2:1234".parse::<SocketAddr>().unwrap(),
        ))
        .body(axum::body::Body::empty())
        .unwrap();
    let reply = tokio::spawn(routes.router(Arc::new(vec![])).oneshot(request));
    let start = Instant::now();
    let pid = loop {
        if let Some(pid) = fs::read_to_string(&pid_file)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
        {
            break pid;
        }
        assert!(start.elapsed() < Duration::from_secs(2));
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert!(
        Command::new("/bin/kill")
            .arg("-TERM")
            .arg(std::process::id().to_string())
            .status()
            .unwrap()
            .success()
    );
    tokio::time::timeout(Duration::from_secs(1), async {
        run.await.unwrap();
        assert_eq!(reply.await.unwrap().unwrap().status(), 403);
        while std::path::Path::new(&format!("/proc/{pid}")).exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
