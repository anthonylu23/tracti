//! `pull` between in-process engines over synthetic agent logs, and the
//! `ssh` transport against a fake `ssh` program.

use super::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use tracti_collect::Roots;
use tracti_engine::EngineOptions;
use tracti_model::{Dim, TractiApi, UsageQuery};

/// Peers reached in-process: `export` runs against their engine directly.
#[derive(Default)]
struct Loopback {
    peers: BTreeMap<String, Mutex<Engine>>,
    /// Fail to connect.
    down: AtomicBool,
    /// Drop the connection after this many batches.
    cut_after: AtomicUsize,
    opened: AtomicUsize,
    /// The resource sample exports carry.
    system: Mutex<Option<tracti_model::SystemSample>>,
}

impl Transport for Loopback {
    fn open(&self, peer: &PeerConfig, request: &ExportRequest) -> Result<BatchStream> {
        if self.down.load(Ordering::Relaxed) {
            bail!("ssh to {} failed: connection timed out", peer.ssh);
        }
        self.opened.fetch_add(1, Ordering::Relaxed);
        let engine = self.peers[&peer.ssh].lock().unwrap();
        let line = serde_json::to_string(request)? + "\n";
        let mut out = Vec::new();
        export(
            &engine,
            line.as_bytes(),
            &mut out,
            self.system.lock().unwrap().clone(),
        )?;
        let cut = self.cut_after.load(Ordering::Relaxed);
        let batches: Vec<Result<SyncBatch>> = out
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .take(if cut == 0 { usize::MAX } else { cut })
            .map(|l| Ok(serde_json::from_slice(l)?))
            .collect();
        Ok(Box::new(batches.into_iter()))
    }
}

struct Agent {
    _dir: tempfile::TempDir,
    home: PathBuf,
    engine: Engine,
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

fn claude_line(session: &str, cwd: &str, msg: &str, ts: &str, input: u64) -> String {
    format!(
        r#"{{"type":"assistant","sessionId":"{session}","cwd":"{cwd}","gitBranch":"main","timestamp":"{ts}","requestId":"r-{msg}","message":{{"id":"{msg}","model":"claude-opus-5-5","usage":{{"input_tokens":{input},"output_tokens":1000,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}}}}"#
    )
}

impl Agent {
    fn repo(&self) -> String {
        self.home.join("code/repo").to_string_lossy().into_owned()
    }

    fn log(&self, session: &str) -> PathBuf {
        self.home
            .join(".claude/projects/-code-repo")
            .join(format!("{session}.jsonl"))
    }

    fn add_request(&mut self, session: &str, msg: &str, ts: &str) {
        let line = claude_line(session, &self.repo(), msg, ts, 1000);
        append(&self.log(session), &[line]);
        let r = self.engine.scan(false).unwrap();
        assert!(r.errors.is_empty(), "{:?}", r.errors);
    }
}

/// An agent with synthetic Claude and Codex logs, already scanned.
fn agent() -> Agent {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_path_buf();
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
    append(
        &home.join(".codex/sessions/2026/12/01/rollout-x.jsonl"),
        &[
            r#"{"timestamp":"2026-12-01T11:00:00Z","ordinal":0,"type":"session_meta","payload":{"id":"T1","creator_account_id":"OA-1","cwd":"/gone/worktree","git":{"repository_url":"https://github.com/me/other.git"}}}"#.into(),
            r#"{"timestamp":"2026-12-01T11:00:01Z","ordinal":1,"type":"turn_context","payload":{"turn_id":"U1","model":"gpt-6.2-sol"}}"#.into(),
            r#"{"timestamp":"2026-12-01T11:00:02Z","ordinal":2,"type":"token_usage_record","payload":{"thread_id":"T1","turn_id":"U1","response_id":"resp_1","usage":{"input_tokens":100000,"cached_input_tokens":0,"output_tokens":0}}}"#.into(),
            r#"{"timestamp":"2026-12-01T11:00:03Z","ordinal":3,"type":"event_msg","payload":{"type":"token_count","rate_limits":{"plan_type":"plus","primary":{"used_percent":40.0,"window_minutes":300,"resets_at":1796496387}}}}"#.into(),
        ],
    );
    let engine = Engine::open(EngineOptions {
        db: Some(home.join("tracti.db")),
        config: Some(home.join("config.toml")),
        roots: Some(Roots::under(&home)),
        machine: Some("testbox".into()),
    })
    .unwrap();
    let mut a = Agent {
        _dir: dir,
        home,
        engine,
    };
    a.add_request("S1", "m1", "2026-12-01T10:00:00Z");
    a.add_request("S1", "m2", "2026-12-01T10:05:00Z");
    a.add_request("S2", "m3", "2026-12-01T10:10:00Z");
    a
}

fn usage(api: &dyn TractiApi) -> Vec<(String, u64, u64, f64)> {
    let t = api
        .usage(&UsageQuery {
            group_by: vec![Dim::Provider, Dim::Project, Dim::Model, Dim::Machine],
            ..Default::default()
        })
        .unwrap();
    t.rows
        .iter()
        .map(|r| {
            (
                format!("{:?}", r.key),
                r.requests,
                r.tokens.total(),
                (r.cost.total() * 1e6).round(),
            )
        })
        .collect()
}

fn desk() -> (tempfile::TempDir, Engine) {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(EngineOptions {
        db: Some(dir.path().join("desk.db")),
        config: Some(dir.path().join("config.toml")),
        roots: Some(Roots::under(dir.path())), // no logs of its own
        machine: Some("desk".into()),
    })
    .unwrap();
    (dir, engine)
}

const PEER: &str = "me@testbox";

fn peers() -> Vec<PeerConfig> {
    vec![PeerConfig {
        ssh: PEER.into(),
        command: None,
    }]
}

fn loopback(agent: Agent) -> (Loopback, tempfile::TempDir, PathBuf) {
    let Agent { _dir, home, engine } = agent;
    let mut t = Loopback::default();
    t.peers.insert(PEER.into(), Mutex::new(engine));
    (t, _dir, home)
}

fn pull_once(desk: &mut Engine, t: &Loopback, opts: &PullOptions) -> PullReport {
    let mut r = pull(desk, &peers(), t, opts).unwrap();
    assert_eq!(r.len(), 1);
    r.remove(0)
}

fn peer_usage(t: &Loopback) -> Vec<(String, u64, u64, f64)> {
    usage(&*t.peers[PEER].lock().unwrap())
}

fn small_pages() -> PullOptions {
    PullOptions {
        page: Some(1),
        ..Default::default()
    }
}

#[test]
fn pull_matches_the_peer_and_is_incremental() {
    let (t, _dir, home) = loopback(agent());
    let (_d, mut desk) = desk();
    let r = pull_once(&mut desk, &t, &small_pages());
    assert_eq!(r.error, None);
    assert_eq!(r.machine.as_deref(), Some("testbox"));
    assert!(r.batches > 3 && r.rows > 0, "{r:?}");
    assert!(!r.reset);
    assert_eq!(usage(&desk), peer_usage(&t));

    // Nothing new: one empty batch.
    let r = pull_once(&mut desk, &t, &PullOptions::default());
    assert_eq!((r.batches, r.rows, r.error), (1, 0, None));

    // One new request on the peer: exactly one new event.
    {
        let mut peer = t.peers[PEER].lock().unwrap();
        let repo = home.join("code/repo").to_string_lossy().into_owned();
        append(
            &home.join(".claude/projects/-code-repo/S1.jsonl"),
            &[claude_line("S1", &repo, "m9", "2026-12-01T12:00:00Z", 10)],
        );
        peer.scan(false).unwrap();
    }
    let before = usage_total(&desk);
    let r = pull_once(&mut desk, &t, &PullOptions::default());
    assert_eq!(r.error, None);
    assert_eq!(usage_total(&desk), before + 1);
    assert_eq!(usage(&desk), peer_usage(&t));

    let st = desk.status().unwrap();
    assert_eq!(st.peers.len(), 1);
    assert_eq!(st.peers[0].machine.as_deref(), Some("testbox"));
    assert!(st.peers[0].last_pull.is_some() && st.peers[0].last_error.is_none());
    let m = st.machines.iter().find(|m| m.name == "testbox").unwrap();
    assert!(m.last_sync.is_some());
}

fn usage_total(e: &Engine) -> u64 {
    e.usage(&UsageQuery::default()).unwrap().total.requests
}

#[test]
fn failed_pulls_are_recorded_and_not_retried_at_once() {
    let (t, _dir, _home) = loopback(agent());
    let (_d, mut desk) = desk();
    t.down.store(true, Ordering::Relaxed);
    let r = pull_once(&mut desk, &t, &PullOptions::default());
    assert!(r.error.as_deref().unwrap().contains("timed out"), "{r:?}");
    let st = desk.status().unwrap();
    assert!(st.peers[0].last_error.is_some() && st.peers[0].last_pull.is_none());

    // Automatic pulls skip it for a while; an explicit pull retries.
    t.down.store(false, Ordering::Relaxed);
    let r = pull_once(&mut desk, &t, &PullOptions::default());
    assert!(r.skipped && r.error.is_some(), "{r:?}");
    assert_eq!(t.opened.load(Ordering::Relaxed), 0);
    let r = pull_once(
        &mut desk,
        &t,
        &PullOptions {
            retry_failed: true,
            ..Default::default()
        },
    );
    assert_eq!((r.skipped, r.error), (false, None));
    assert_eq!(usage(&desk), peer_usage(&t));
    assert!(desk.status().unwrap().peers[0].last_error.is_none());
}

#[test]
fn an_interrupted_pull_resumes_without_double_counting() {
    let (t, _dir, _home) = loopback(agent());
    let (_d, mut desk) = desk();
    t.cut_after.store(2, Ordering::Relaxed);
    let r = pull_once(&mut desk, &t, &small_pages());
    assert_eq!(r.batches, 2);
    assert!(
        r.error.as_deref().unwrap().contains("ended before"),
        "{r:?}"
    );
    assert!(usage_total(&desk) < 3);

    t.cut_after.store(0, Ordering::Relaxed);
    let opts = PullOptions {
        retry_failed: true,
        ..small_pages()
    };
    let r = pull_once(&mut desk, &t, &opts);
    assert_eq!(r.error, None);
    assert_eq!(usage(&desk), peer_usage(&t));
}

#[test]
fn a_peer_with_a_new_database_is_pulled_again_in_full() {
    let (mut t, _dir, home) = loopback(agent());
    let (_d, mut desk) = desk();
    pull_once(&mut desk, &t, &PullOptions::default());
    let before = usage(&desk);

    // The peer lost its database and rebuilt it from the same logs.
    let fresh = Engine::open(EngineOptions {
        db: Some(home.join("new.db")),
        config: Some(home.join("config.toml")),
        roots: Some(Roots::under(&home)),
        machine: Some("testbox".into()),
    })
    .unwrap();
    let mut fresh = fresh;
    fresh.scan(false).unwrap();
    t.peers.insert(PEER.into(), Mutex::new(fresh));
    let r = pull_once(&mut desk, &t, &small_pages());
    assert!(r.reset, "{r:?}");
    assert!(r.rows > 0);
    assert_eq!(usage(&desk), before, "nothing is counted twice");
}

#[test]
fn export_refuses_other_protocols() {
    let a = agent();
    let req = r#"{"protocol":999}"#.to_string() + "\n";
    let err = export(&a.engine, req.as_bytes(), Vec::new(), None).unwrap_err();
    assert!(err.to_string().contains("same tracti version"), "{err}");
}

/// A fake `ssh`: a shell script standing in for the real client.
fn fake_ssh(dir: &Path, script: &str) -> Ssh {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("ssh");
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    Ssh {
        program: path.into(),
    }
}

#[test]
fn ssh_transport_streams_batches_and_explains_failures() {
    let a = agent();
    let dir = tempfile::tempdir().unwrap();
    // Canned output of a real export.
    let mut out = Vec::new();
    let req = serde_json::to_string(&ExportRequest {
        protocol: SYNC_PROTOCOL,
        ..Default::default()
    })
    .unwrap();
    export(&a.engine, (req + "\n").as_bytes(), &mut out, None).unwrap();
    let canned = dir.path().join("out.jsonl");
    std::fs::write(&canned, &out).unwrap();
    let request_seen = dir.path().join("request");

    let ssh = fake_ssh(
        dir.path(),
        &format!(
            "cat > '{}'; cat '{}'",
            request_seen.display(),
            canned.display()
        ),
    );
    let (_d, mut desk) = desk();
    let r = pull(&mut desk, &peers(), &ssh, &PullOptions::default()).unwrap();
    assert_eq!(r[0].error, None);
    assert_eq!(usage(&desk), usage(&a.engine));
    let sent: ExportRequest =
        serde_json::from_str(&std::fs::read_to_string(&request_seen).unwrap()).unwrap();
    assert_eq!(sent.protocol, SYNC_PROTOCOL);

    let cases = [
        (
            "echo 'sh: tracti: command not found' >&2; exit 127",
            "not installed",
        ),
        (
            "echo 'ssh: connect to host x port 22: Connection timed out' >&2; exit 255",
            "Connection timed out",
        ),
        (
            "echo 'Error: database is locked' >&2; exit 1",
            "database is locked",
        ),
        ("echo 'not json'", "something other than a sync batch"),
        ("exit 0", "ended before its last batch"),
    ];
    for (script, expect) in cases {
        let ssh = fake_ssh(dir.path(), &format!("cat >/dev/null; {script}"));
        let opts = PullOptions {
            retry_failed: true,
            ..Default::default()
        };
        let r = pull(&mut desk, &peers(), &ssh, &opts).unwrap();
        let err = r[0].error.clone().unwrap_or_default();
        assert!(err.contains(expect), "{script}: {err}");
    }
}

fn sample(cpu: f32) -> tracti_model::SystemSample {
    tracti_model::SystemSample {
        at: chrono::Utc::now(),
        cpu: tracti_model::CpuStats {
            model: Some("Test CPU".into()),
            cores: 8,
            usage_pct: Some(cpu),
            ..Default::default()
        },
        memory: tracti_model::MemStats {
            used: 1,
            total: 4,
            ..Default::default()
        },
        disk: None,
        gpus: Vec::new(),
        uptime_secs: Some(60),
    }
}

#[test]
fn resource_samples_travel_in_the_first_batch_only() {
    let a = agent();
    let line = serde_json::to_string(&ExportRequest {
        protocol: SYNC_PROTOCOL,
        limit: Some(1),
        ..Default::default()
    })
    .unwrap()
        + "\n";
    let mut out = Vec::new();
    let n = export(&a.engine, line.as_bytes(), &mut out, Some(sample(42.0))).unwrap();
    assert!(n > 1);
    let batches: Vec<SyncBatch> = out
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_slice(l).unwrap())
        .collect();
    assert_eq!(
        batches[0].system.as_ref().unwrap().cpu.usage_pct,
        Some(42.0)
    );
    assert!(batches[1..].iter().all(|b| b.system.is_none()));
    // Without a sample the field is left out entirely (older pullers).
    let mut out = Vec::new();
    export(&a.engine, line.as_bytes(), &mut out, None).unwrap();
    assert!(!String::from_utf8(out).unwrap().contains("\"system\""));
}

#[test]
fn pulled_samples_are_stored_under_the_peer_and_not_counted_as_rows() {
    let (t, _dir, _home) = loopback(agent());
    *t.system.lock().unwrap() = Some(sample(42.0));
    let (_d, mut desk) = desk();
    let first = pull_once(&mut desk, &t, &PullOptions::default());
    assert!(first.rows > 0);
    // Nothing new but the sample: no rows reported (no UI-wide reload).
    *t.system.lock().unwrap() = Some(sample(50.0));
    let again = pull_once(&mut desk, &t, &PullOptions::default());
    assert_eq!(again.rows, 0);
    let got = desk
        .system(&tracti_model::SystemQuery {
            history_from: Some(chrono::Utc::now() - chrono::Duration::hours(1)),
            ..Default::default()
        })
        .unwrap();
    let peer = got.iter().find(|m| m.machine == "testbox").unwrap();
    assert_eq!(peer.latest.as_ref().unwrap().cpu.usage_pct, Some(50.0));
    assert_eq!(peer.history.len(), 2);
    // The puller itself never sampled: listed, without a sample.
    let me = got.iter().find(|m| m.machine == "desk");
    assert!(me.is_none_or(|m| m.latest.is_none()));
}

#[test]
fn batches_with_and_without_a_sample_parse_both_ways() {
    // An older exporter's batch (no `system`) parses.
    let old = serde_json::json!({
        "protocol": SYNC_PROTOCOL,
        "machine": {"name": "m", "hostname": "h", "os": "linux", "version": "0.1.0"},
        "db_id": "x",
        "upto": {}
    });
    let b: SyncBatch = serde_json::from_value(old.clone()).unwrap();
    assert!(b.system.is_none());
    // Fields an older puller does not know are ignored, which is what lets
    // it read a newer exporter's batch with a sample.
    let mut newer = old;
    newer["some_future_field"] = serde_json::json!({"x": 1});
    newer["system"] = serde_json::to_value(sample(1.0)).unwrap();
    let b: SyncBatch = serde_json::from_value(newer).unwrap();
    assert!(b.system.is_some());
}

#[test]
fn a_probe_gets_who_answers_and_no_rows() {
    let a = agent();
    // Even a puller of another protocol learns the version.
    let line = serde_json::to_string(&ExportRequest {
        protocol: SYNC_PROTOCOL + 1,
        probe: true,
        ..Default::default()
    })
    .unwrap()
        + "\n";
    let mut out = Vec::new();
    assert_eq!(
        export(&a.engine, line.as_bytes(), &mut out, None).unwrap(),
        1
    );
    let batch: SyncBatch = serde_json::from_slice(&out).unwrap();
    assert_eq!(batch.protocol, SYNC_PROTOCOL);
    assert_eq!(batch.machine.name, a.engine.machine());
    assert_eq!(batch.machine.version, tracti_engine::VERSION);
    assert_eq!(batch.rows(), 0);
    assert!(batch.accounts.is_empty() && !batch.more);
    // Pulls never send the field, so older exporters see what they knew.
    let plain = serde_json::to_string(&ExportRequest::default()).unwrap();
    assert!(!plain.contains("probe"));
}

#[test]
fn probes_over_ssh_say_what_is_wrong() {
    use tracti_engine::peers::probe::probe;
    use tracti_model::ProbeState;
    let a = agent();
    let peer = PeerConfig {
        ssh: "box".into(),
        command: None,
    };
    let secs = std::time::Duration::from_secs;
    let run = |script: &str, timeout| {
        let dir = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(dir.path(), script);
        probe(&ssh.program, &peer, false, timeout)
    };

    // A peer that knows probes: one hello line.
    let hello = serde_json::to_string(&a.engine.hello_batch()).unwrap();
    let p = run(&format!("cat > /dev/null; echo '{hello}'"), secs(5));
    assert_eq!(p.state, ProbeState::Ready, "{p:?}");
    assert_eq!(p.machine.as_deref(), Some(a.engine.machine()));
    assert_eq!(p.version.as_deref(), Some(tracti_engine::VERSION));
    assert_eq!(p.protocol, Some(SYNC_PROTOCOL));

    // A peer from before probes exports everything: the first batch is
    // enough, and the rest is cut off.
    let mut out = Vec::new();
    let line = serde_json::to_string(&ExportRequest {
        protocol: SYNC_PROTOCOL,
        limit: Some(1),
        ..Default::default()
    })
    .unwrap()
        + "\n";
    export(&a.engine, line.as_bytes(), &mut out, None).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let canned = dir.path().join("out.jsonl");
    std::fs::write(&canned, &out).unwrap();
    let started = std::time::Instant::now();
    let p = run(
        &format!(
            "head -n 1 > /dev/null; cat '{}'; sleep 30",
            canned.display()
        ),
        secs(20),
    );
    assert_eq!(p.state, ProbeState::Ready, "{p:?}");
    assert!(started.elapsed() < secs(10));

    let p = run(
        "echo 'me@box: Permission denied (publickey).' >&2; exit 255",
        secs(5),
    );
    assert_eq!(p.state, ProbeState::NeedsKey);
    assert_eq!(
        p.detail.as_deref(),
        Some("me@box: Permission denied (publickey).")
    );
    let p = run("echo 'sh: 1: tracti: not found' >&2; exit 127", secs(5));
    assert_eq!(p.state, ProbeState::NotInstalled);
    let p = run("sleep 30", std::time::Duration::from_millis(300));
    assert_eq!(p.state, ProbeState::Offline);
}

#[test]
fn a_config_file_source_follows_edits() {
    use crate::background::PeerSource;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let source = PeerSource::File(path.clone());
    let mut last = Vec::new();
    assert!(source.current(&mut last).is_empty());
    std::fs::write(&path, "[[peers]]\nssh = \"box\"\n").unwrap();
    let peers = source.current(&mut last);
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].ssh, "box");
    // A broken edit keeps the peers last read.
    std::fs::write(&path, "[[peers]\n").unwrap();
    assert_eq!(source.current(&mut last), peers);
    std::fs::write(&path, "").unwrap();
    assert!(source.current(&mut last).is_empty());
}

#[test]
fn removing_a_peer_keeps_its_usage_and_adding_it_again_does_not_double_count() {
    use tracti_model::{ApiErrorKind, DiscoverQuery, PeerInput, PeerKey};
    let (t, _peer_dir, _home) = loopback(agent());
    let (_dir, mut desk) = desk();
    let input = PeerInput {
        ssh: PEER.into(),
        command: None,
    };
    let configured = |desk: &Engine| {
        tracti_engine::Config::load(desk.config_path().unwrap())
            .unwrap()
            .peers
    };

    assert!(desk.add_peer(&input).unwrap().configured);
    assert_eq!(configured(&desk), peers());
    // Discovery reads the file as it is now, not as it was when opened.
    let found = desk.discover_peers(&DiscoverQuery::default()).unwrap();
    assert!(found.iter().any(|c| c.target == PEER && c.configured));

    let now = configured(&desk);
    let r = pull(&mut desk, &now, &t, &PullOptions::default()).unwrap();
    assert!(r[0].rows > 0);
    let pulled = usage(&desk);
    assert_eq!(pulled, peer_usage(&t));

    desk.remove_peer(&PeerKey { ssh: PEER.into() }).unwrap();
    assert!(configured(&desk).is_empty());
    assert!(desk.status().unwrap().peers.is_empty());
    assert_eq!(usage(&desk), pulled, "what was pulled stays");
    assert_eq!(
        desk.remove_peer(&PeerKey { ssh: PEER.into() })
            .unwrap_err()
            .kind,
        ApiErrorKind::NotFound
    );

    // Added again, it is pulled from the start: nothing counts twice.
    desk.add_peer(&input).unwrap();
    let now = configured(&desk);
    let r = pull(&mut desk, &now, &t, &PullOptions::default()).unwrap();
    assert!(r[0].rows > 0 && r[0].error.is_none(), "{r:?}");
    assert_eq!(usage(&desk), pulled);
}
