//! Contract tests: `tracti serve` over HTTP and read through `HttpClient`
//! must answer exactly what the engine answers in-process.
//!
//! Fixtures are synthetic agent logs in a temp home (never real
//! transcripts).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracti_client::HttpClient;
use tracti_collect::Roots;
use tracti_engine::{Engine, EngineOptions, SharedEngine};
use tracti_model::api::RangeQuery;
use tracti_model::{
    ApiErrorKind, Bucket, DataSource, Dim, NodeId, Provider, SessionQuery, TractiApi, TreeQuery,
    UpdateKind, UsageQuery,
};
use tracti_server::{Gate, ServerState};

// ---- synthetic fixture (same shape as tracti-engine's tests) ----

struct Fixture {
    dir: tempfile::TempDir,
    repo: PathBuf,
}

impl Fixture {
    fn home(&self) -> &Path {
        self.dir.path()
    }
}

fn append(path: &Path, lines: &[String]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    for l in lines {
        writeln!(f, "{l}").unwrap();
    }
}

fn claude_line(
    session: &str,
    cwd: &str,
    msg: &str,
    ts: &str,
    input: u64,
    agent: Option<&str>,
) -> String {
    let side = match agent {
        Some(a) => format!(r#""isSidechain":true,"agentId":"{a}","#),
        None => String::new(),
    };
    format!(
        r#"{{"type":"assistant",{side}"sessionId":"{session}","cwd":"{cwd}","gitBranch":"main","timestamp":"{ts}","requestId":"r-{msg}","message":{{"id":"{msg}","model":"claude-opus-5-5","usage":{{"input_tokens":{input},"output_tokens":1000000,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}}}}"#
    )
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let repo = home.join("code/repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(
        repo.join(".git/config"),
        "[remote \"origin\"]\n\turl = git@github.com:me/repo.git\n",
    )
    .unwrap();
    std::fs::write(
        home.join(".claude.json"),
        r#"{"oauthAccount":{"accountUuid":"CL-1","planDisplayName":"Max 5x"}}"#,
    )
    .unwrap();
    let cwd = repo.to_str().unwrap();
    let proj = home.join(".claude/projects/-code-repo");
    append(
        &proj.join("S1.jsonl"),
        &[
            claude_line("S1", cwd, "m1", "2026-12-01T10:00:00Z", 1_000_000, None),
            claude_line("S1", cwd, "m1", "2026-12-01T10:00:00Z", 1_000_000, None),
            claude_line("S1", cwd, "m4", "2026-12-02T09:00:00Z", 2_000, None),
        ],
    );
    append(
        &proj.join("S1/subagents/agent-a1.jsonl"),
        &[claude_line(
            "S1",
            cwd,
            "m2",
            "2026-12-01T10:05:00Z",
            1_000_000,
            Some("a1"),
        )],
    );
    append(
        &proj.join("S2.jsonl"),
        &[claude_line(
            "S2",
            "/nowhere/scratch",
            "m5",
            "2026-12-02T15:00:00Z",
            500,
            None,
        )],
    );
    append(
        &home.join(".codex/sessions/2026/12/01/rollout-x.jsonl"),
        &[
            r#"{"timestamp":"2026-12-01T11:00:00Z","ordinal":0,"type":"session_meta","payload":{"id":"T1","creator_account_id":"OA-1","cwd":"/gone/worktree","git":{"repository_url":"https://github.com/me/other.git"}}}"#.into(),
            r#"{"timestamp":"2026-12-01T11:00:01Z","ordinal":1,"type":"turn_context","payload":{"turn_id":"U1","model":"gpt-6.2-sol"}}"#.into(),
            r#"{"timestamp":"2026-12-01T11:00:02Z","ordinal":2,"type":"token_usage_record","payload":{"thread_id":"T1","turn_id":"U1","response_id":"resp_1","usage":{"input_tokens":100000,"cached_input_tokens":0,"output_tokens":0}}}"#.into(),
            r#"{"timestamp":"2026-12-01T11:00:03Z","ordinal":3,"type":"event_msg","payload":{"type":"token_count","rate_limits":{"plan_type":"plus","primary":{"used_percent":40.0,"window_minutes":300,"resets_at":1796496387}}}}"#.into(),
        ],
    );
    Fixture { dir, repo }
}

fn open_engine(home: &Path, machine: &str) -> Engine {
    Engine::open(EngineOptions {
        db: Some(home.join("tracti.db")),
        config: Some(home.join("config.toml")),
        roots: Some(Roots::under(home)),
        machine: Some(machine.into()),
    })
    .unwrap()
}

// ---- a server on 127.0.0.1:0 in a background runtime ----

struct Server {
    rt: tokio::runtime::Runtime,
    state: ServerState,
    shared: SharedEngine,
    addr: SocketAddr,
}

impl Server {
    fn start(mut engine: Engine) -> Server {
        engine.set_source(DataSource::Server);
        let shared = SharedEngine::new(engine);
        // Loopback callers never reach WhoIs; anyone else would be unknown.
        let gate = Gate::new(Arc::new(|_| None), Vec::new());
        let state = ServerState::new(shared.clone(), gate);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let addr = listener.local_addr().unwrap();
        rt.spawn(tracti_server::serve_on(listener, state.clone()));
        Server {
            rt,
            state,
            shared,
            addr,
        }
    }

    fn client(&self) -> HttpClient {
        HttpClient::new(&format!("http://{}", self.addr)).unwrap()
    }

    /// A raw HTTP/1.1 exchange (for requests `HttpClient` cannot produce).
    fn raw(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> (u16, String) {
        let mut s = TcpStream::connect(self.addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\n",
            self.addr,
            body.len()
        );
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        s.write_all(req.as_bytes()).unwrap();
        s.write_all(body).unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        let status = resp[9..12].parse().unwrap();
        let body = resp.split_once("\r\n\r\n").map(|(_, b)| b.to_string());
        (status, body.unwrap_or_default())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.state.shutdown();
    }
}

fn error_kind(body: &str) -> ApiErrorKind {
    serde_json::from_str::<tracti_model::ApiError>(body)
        .unwrap_or_else(|e| panic!("not an ApiError body ({e}): {body}"))
        .kind
}

#[track_caller]
fn same<T: PartialEq + std::fmt::Debug>(
    what: &str,
    direct: tracti_model::api::ApiResult<T>,
    http: tracti_model::api::ApiResult<T>,
) -> T {
    let direct = direct.unwrap_or_else(|e| panic!("{what} (direct): {e}"));
    let http = http.unwrap_or_else(|e| panic!("{what} (http): {e}"));
    assert_eq!(direct, http, "{what}");
    http
}

fn ts(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    Some(s.parse().unwrap())
}

#[test]
fn every_method_over_http_matches_the_engine() {
    let f = fixture();
    let mut engine = open_engine(f.home(), "testbox");
    let report = engine.scan(false).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let sample = tracti_model::SystemSample {
        at: chrono::Utc::now(),
        cpu: tracti_model::CpuStats {
            model: Some("Test CPU".into()),
            cores: 8,
            usage_pct: Some(12.5),
            load: Some(tracti_model::LoadAvg {
                one: 1.0,
                five: 0.5,
                fifteen: 0.25,
            }),
            temp_c: Some(55.0),
        },
        memory: tracti_model::MemStats {
            used: 1 << 30,
            total: 4 << 30,
            swap_used: 0,
            swap_total: 1 << 30,
        },
        disk: Some(tracti_model::DiskStats {
            mount: "/".into(),
            used: 10,
            total: 100,
        }),
        gpus: vec![tracti_model::GpuStats {
            name: "Test GPU".into(),
            vendor: tracti_model::GpuVendor::Nvidia,
            usage_pct: Some(90.0),
            mem_used: Some(1 << 30),
            mem_total: Some(8 << 30),
            temp_c: Some(70.0),
            power_w: None,
        }],
        uptime_secs: Some(3600),
    };
    engine.record_system(&sample).unwrap();
    let hub = Server::start(engine);
    let (api, direct) = (hub.client(), &hub.shared);

    // usage: several shapes, including every option at once.
    let queries = [
        UsageQuery::default(),
        UsageQuery {
            group_by: vec![Dim::Provider],
            ..Default::default()
        },
        UsageQuery {
            from: ts("2026-12-01T00:00:00Z"),
            to: ts("2026-12-03T00:00:00Z"),
            group_by: vec![Dim::Project, Dim::Model, Dim::Machine, Dim::Account],
            filter: vec![
                NodeId::Provider(Provider::Claude),
                NodeId::Machine("testbox".into()),
            ],
            bucket: Some(Bucket::Day),
            tz_offset_secs: -6 * 3600,
            limit: Some(10),
        },
        UsageQuery {
            group_by: vec![Dim::Session, Dim::Branch],
            filter: vec![NodeId::Project("github.com/me/repo".into())],
            bucket: Some(Bucket::Hour),
            ..Default::default()
        },
    ];
    for q in &queries {
        let t = same(&format!("usage {q:?}"), direct.usage(q), api.usage(q));
        assert!(t.total.requests > 0, "{q:?}");
    }

    // sessions
    let all = same(
        "sessions",
        direct.sessions(&Default::default()),
        api.sessions(&Default::default()),
    );
    assert!(!all.is_empty());
    let q = SessionQuery {
        from: ts("2026-12-01T00:00:00Z"),
        to: ts("2026-12-03T00:00:00Z"),
        filter: vec![NodeId::Provider(Provider::Claude)],
        include_children: true,
        limit: Some(20),
        ..Default::default()
    };
    let with_children = same("sessions filtered", direct.sessions(&q), api.sessions(&q));
    assert!(with_children.len() > 1, "{with_children:?}");
    same(
        "session",
        direct.session(Provider::Claude, "S1"),
        api.session(Provider::Claude, "S1"),
    );
    same(
        "session codex",
        direct.session(Provider::Codex, "T1"),
        api.session(Provider::Codex, "T1"),
    );

    // tree
    same(
        "tree",
        direct.tree(&Default::default()),
        api.tree(&Default::default()),
    );
    let q = TreeQuery {
        root: Some(NodeId::Account {
            provider: Provider::Claude,
            account_id: "CL-1".into(),
        }),
        from: ts("2026-12-01T00:00:00Z"),
        to: None,
        depth: Some(1),
    };
    let sub = same("tree rooted", direct.tree(&q), api.tree(&q));
    assert!(!sub.children.is_empty());

    // the rest
    same("accounts", direct.accounts(), api.accounts());
    same("machines", direct.machines(), api.machines());
    let range = RangeQuery {
        from: ts("2026-12-01T00:00:00Z"),
        to: ts("2026-12-02T12:00:00Z"),
    };
    for r in [RangeQuery::default(), range] {
        same("projects", direct.projects(&r), api.projects(&r));
        same("unresolved", direct.unresolved(&r), api.unresolved(&r));
    }
    same("meters", direct.meters(), api.meters());
    same("pricing", direct.pricing(), api.pricing());
    for q in [
        tracti_model::SystemQuery::default(),
        tracti_model::SystemQuery {
            machine: Some("testbox".into()),
            history_from: Some(chrono::Utc::now() - chrono::Duration::hours(1)),
        },
    ] {
        let sys = same(&format!("system {q:?}"), direct.system(&q), api.system(&q));
        assert_eq!(sys[0].latest.as_ref(), Some(&sample), "{q:?}");
        assert_eq!(sys[0].history.len(), usize::from(q.history_from.is_some()));
    }

    let mut d = direct.status().unwrap();
    let h = api.status().unwrap();
    assert_eq!(h.source, DataSource::Server);
    d.now = h.now;
    assert_eq!(d, h, "status");

    // The peer methods act on the machine itself and are not served: the
    // client refuses them without asking the server.
    let refused = [
        api.discover_peers(&Default::default()).map(|_| ()),
        api.probe_peer(&Default::default()).map(|_| ()),
        api.add_peer(&Default::default()).map(|_| ()),
        api.remove_peer(&Default::default()),
    ];
    for r in refused {
        assert_eq!(r.unwrap_err().kind, ApiErrorKind::Forbidden);
    }
}

#[test]
fn errors_map_to_api_error_kinds() {
    let f = fixture();
    let mut engine = open_engine(f.home(), "testbox");
    engine.scan(false).unwrap();
    let hub = Server::start(engine);
    let api = hub.client();

    let e = api
        .session(Provider::Claude, "no-such-session")
        .unwrap_err();
    assert_eq!(e.kind, ApiErrorKind::NotFound, "{e}");

    let (status, body) = hub.raw("GET", "/v1/usage?filter=bogus", &[], b"");
    assert_eq!(status, 400);
    assert_eq!(error_kind(&body), ApiErrorKind::InvalidArgument);
    let (status, body) = hub.raw("GET", "/v1/usage?group_by=colour", &[], b"");
    assert_eq!(
        (status, error_kind(&body)),
        (400, ApiErrorKind::InvalidArgument)
    );
    let (status, body) = hub.raw("GET", "/v1/sessions/notatool/S1", &[], b"");
    assert_eq!(
        (status, error_kind(&body)),
        (400, ApiErrorKind::InvalidArgument)
    );
    let (status, body) = hub.raw("GET", "/v1/nothing-here", &[], b"");
    assert_eq!((status, error_kind(&body)), (404, ApiErrorKind::NotFound));

    // The API is read-only, and refuses what web pages send.
    let (status, body) = hub.raw(
        "POST",
        "/v1/usage",
        &[("Content-Type", "application/json")],
        b"{}",
    );
    assert_eq!((status, error_kind(&body)), (403, ApiErrorKind::Forbidden));
    let (status, body) = hub.raw(
        "GET",
        "/v1/usage",
        &[("Origin", "https://evil.example")],
        b"",
    );
    assert_eq!((status, error_kind(&body)), (403, ApiErrorKind::Forbidden));

    // Nothing listening: unavailable, so callers fall back to local data.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let closed = HttpClient::new(&format!("http://127.0.0.1:{port}")).unwrap();
    let e = closed.status().unwrap_err();
    assert_eq!(e.kind, ApiErrorKind::Unavailable, "{e}");
    assert_eq!(
        closed.subscribe().unwrap_err().kind,
        ApiErrorKind::Unavailable
    );
}

#[test]
fn events_stream_scans() {
    let f = fixture();
    let mut engine = open_engine(f.home(), "hubbox");
    engine.scan(false).unwrap();
    let hub = Server::start(engine);
    let api = hub.client();
    let events = api.subscribe().unwrap();

    // The machine's own logs grow and its scan picks that up.
    append(
        &f.home().join(".claude/projects/-code-repo/S1.jsonl"),
        &[claude_line(
            "S1",
            f.repo.to_str().unwrap(),
            "m9",
            "2026-12-03T08:00:00Z",
            10,
            None,
        )],
    );
    hub.rt.block_on(tracti_server::scan_once(&hub.state));
    let ev = events.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(ev.kind, UpdateKind::Scan);
    assert_eq!(ev.machine, "hubbox");
    assert!(ev.rows >= 1);

    // Nothing new: no event.
    hub.rt.block_on(tracti_server::scan_once(&hub.state));
    assert!(events.recv_timeout(Duration::from_millis(300)).is_err());

    // The stream ends when the server shuts down.
    hub.state.shutdown();
    assert_eq!(
        events.recv_timeout(Duration::from_secs(5)),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    );
}
