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
    ("POST", ""),
    ("POST", "/preflight"),
    ("POST", "/plan"),
    ("GET", "/1"),
    ("DELETE", "/1"),
    ("POST", "/1/cancel"),
    ("GET", "/1/logs?attempt=1&offset=0&limit=12"),
    ("POST", "/1/attempts/1/resolve-lost"),
    ("POST", "/1/attempts/1/force-resolve-lost"),
    ("GET", "/1/attempts/1/outputs"),
    ("GET", "/1/attempts/1/output?path=file&offset=0&limit=1"),
    ("PUT", "/artifact"),
    ("GET", "/nodes"),
    ("PUT", "/nodes/box"),
    ("DELETE", "/nodes/box"),
    ("POST", "/nodes/box/drain"),
    ("POST", "/nodes/box/resume"),
];

#[derive(Default)]
struct Stub {
    pause: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
}
fn received<T>() -> ApiResult<T> {
    Err(ApiError::not_found("dispatched"))
}
fn check(r: &SubmitJob) {
    assert_eq!(r.context.submitter, "owner");
    assert_eq!(r.context.machine, "client");
}
impl JobsApi for Stub {
    fn preflight(&self, r: &SubmitJob) -> ApiResult<Option<Job>> {
        check(r);
        received()
    }
    fn submit(&self, r: &SubmitJob) -> ApiResult<Job> {
        check(r);
        received()
    }
    fn plan(&self, r: &SubmitJob) -> ApiResult<JobPlan> {
        check(r);
        received()
    }
    fn put_artifact(&self, _: &ArtifactChunk) -> ApiResult<()> {
        received()
    }
    fn output_manifest(&self, _: AttemptId) -> ApiResult<OutputManifest> {
        received()
    }
    fn read_output(&self, _: AttemptId, _: &OutputQuery) -> ApiResult<OutputChunk> {
        received()
    }
    fn remove(&self, _: JobId) -> ApiResult<()> {
        received()
    }
    fn list(&self) -> ApiResult<Vec<Job>> {
        if let Some((tx, rx)) = self.pause.lock().unwrap().take() {
            tx.send(()).unwrap();
            rx.recv().unwrap();
        }
        received()
    }
    fn get(&self, _: JobId) -> ApiResult<JobDetail> {
        received()
    }
    fn cancel(&self, _: JobId) -> ApiResult<Job> {
        received()
    }
    fn resolve_lost(&self, _: AttemptId) -> ApiResult<Job> {
        received()
    }
    fn force_resolve_lost(&self, _: AttemptId) -> ApiResult<Job> {
        received()
    }
    fn logs(&self, _: JobId, _: &LogQuery) -> ApiResult<LogChunk> {
        received()
    }
    fn nodes(&self) -> ApiResult<Vec<JobNode>> {
        received()
    }
    fn add_node(&self, _: &JobNodeInput) -> ApiResult<JobNode> {
        received()
    }
    fn remove_node(&self, _: &str) -> ApiResult<()> {
        received()
    }
    fn drain(&self, _: &str) -> ApiResult<JobNode> {
        received()
    }
    fn resume(&self, _: &str) -> ApiResult<JobNode> {
        received()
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
            axum::serve(listener, app).await.unwrap();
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
    for &(m, suffix) in CALLS {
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
        assert!(reply.1.contains("dispatched"), "{m} {path} {reply:?}");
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
    for _ in 0..16 {
        assert_eq!(f.raw("GET", "jobs", OWNER, "", "").0, 403);
    }
    assert_eq!(f.raw("GET", "jobs", OWNER, &cred, "").0, 403);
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
