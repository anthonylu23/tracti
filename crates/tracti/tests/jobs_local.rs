#![cfg(target_os = "linux")]
#[path = "remote/tls.rs"]
mod tls;
use serde_json::Value;
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
    process::{Child, Command, Output, Stdio},
    sync::Arc,
    time::Duration,
};
use tracti_jobs::{LocalJobs, Orchestrator, ProcessWorker, SchedulerHost, Worker};
use tracti_model::jobs::*;

const CLI: &str = env!("CARGO_BIN_EXE_tracti");
const FAKE: &str = include_str!("../../tracti-jobs/tests/common/docker.py");
const JOB: &str = "name: first\nimage: busybox\ncommand: [sh, -c, 'cat /work/data | tee /outputs/result']\nresources: {cpus: 1, memory: 64MiB}\nnetwork: none\ngrace_period: 1\n";
const IMAGE: &str = "name: second\nimage: busybox\nsource: {mode: none}\ncommand: [sleep, '5']\nresources: {cpus: 1, memory: 64MiB}\nnetwork: none\ngrace_period: 1\n";
const SECRET: &str = "private-test-value";

struct Fixture {
    dir: tempfile::TempDir,
    controller: String,
    real: bool,
}

impl Fixture {
    fn new(real: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let controller = format!(
            "tracti-test-2b-{}",
            dir.path().file_name().unwrap().to_str().unwrap()
        );
        let f = Self {
            dir,
            controller,
            real,
        };
        f.write("jobs.toml",&format!("[worker]\nenabled=true\npool={{cpus=1,memory=134217728}}\nallowed_images=['busybox']\n[orchestrator]\nenabled=true\ncontroller_id='{}'\ntick_ms=250\n",f.controller));
        f.write("docker", FAKE);
        fs::set_permissions(f.path("docker"), fs::Permissions::from_mode(0o700)).unwrap();
        symlink("/usr/bin/false", f.path("nvidia-smi")).unwrap();
        fs::create_dir(f.path("code")).unwrap();
        f.write("code/job.yaml", JOB);
        f.write("code/image.yaml", IMAGE);
        f.write("code/data", "payload\n");
        f.write("usage.db", "usage untouched");
        if real {
            assert!(f.ids().is_empty());
        }
        f
    }

    fn git(&self) {
        for args in [
            &["init", "-q"][..],
            &["add", "data"],
            &["commit", "-qm", "test"],
        ] {
            let out = self
                .env(Command::new("git"))
                .args([
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
    fn write(&self, name: &str, data: &str) {
        fs::write(self.path(name), data).unwrap();
    }
    fn env(&self, mut command: Command) -> Command {
        command
            .env_clear()
            .current_dir(self.path("code"))
            .env("HOME", self.dir.path())
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_DATA_HOME", self.path("data"))
            // The Tailscale lookup checks absolute paths before PATH.
            .env("TRACTI_TAILSCALE", "/usr/bin/false")
            .env("TRACTI_SSH", "/usr/bin/false")
            .env("TRACTI_TEST_SSH_TCP", "127.0.0.1:0")
            .env("GIT_CEILING_DIRECTORIES", self.dir.path())
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.dir.path().display()),
            )
            .env("TRACTI_DB", self.path("usage.db"))
            .env("TRACTI_CONFIG", self.path("unused.toml"))
            .env("TRACTI_JOBS_CONFIG", self.path("jobs.toml"))
            .env("TRACTI_JOBS_STATE", self.path("state"))
            .env(
                "TRACTI_DOCKER",
                if self.real {
                    PathBuf::from("/usr/bin/docker")
                } else {
                    self.path("docker")
                },
            );
        if !self.real {
            command.env("TRACTI_TEST_JOBS_EXPIRY", self.path("expire"));
        }
        command
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = self.env(Command::new(CLI));
        cmd.arg("jobs").args(args);
        cmd
    }

    fn call(&self, args: &[&str], status: i32) -> Output {
        let out = self.cmd(args).output().unwrap();
        for bytes in [&out.stdout, &out.stderr] {
            assert!(!String::from_utf8_lossy(bytes).contains(SECRET));
        }
        assert_eq!(out.status.code(), Some(status), "{args:?} {out:?}");
        out
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.call(&[args, &["--json"]].concat(), 0);
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn enroll(&self) {
        assert_eq!(
            self.json(&["nodes", "add", "local", "--local"])["name"],
            "local"
        );
    }

    fn host(&self) -> Host {
        let mut child = self
            .env(Command::new(std::env::current_exe().unwrap()))
            .args([
                "--exact",
                "scheduler_child",
                "--nocapture",
                "--test-threads=4",
            ])
            .env("TEST_CONTROLLER", &self.controller)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        loop {
            assert!(
                reader.read_line(&mut line).unwrap() > 0,
                "scheduler startup failed"
            );
            if line.contains("READY") {
                break;
            }
        }
        Host(child, reader)
    }

    fn api(&self) -> Orchestrator {
        LocalJobs::load(self.path("state"), &self.path("jobs.toml"))
            .unwrap()
            .open()
            .unwrap()
    }

    fn until(&self, id: u64, expected: JobState) {
        let api = self.api();
        loop {
            if let Ok(detail) = api.get(JobId(id)) {
                if detail.job.state == expected {
                    return;
                }
                assert!(
                    matches!(
                        detail.job.state,
                        JobState::Queued
                            | JobState::Dispatching
                            | JobState::Running
                            | JobState::CancelRequested
                    ),
                    "job {id} unexpectedly {:?}",
                    detail.job.state
                );
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    fn ids(&self) -> Vec<String> {
        assert!(self.real);
        let list = docker(&[
            "ps",
            "-aq",
            "--no-trunc",
            "--filter",
            &format!("label=tracti.controller={}", self.controller),
        ]);
        assert!(list.status.success());
        String::from_utf8(list.stdout)
            .unwrap()
            .lines()
            .map(String::from)
            .collect()
    }
}

fn docker(args: &[&str]) -> Output {
    Command::new("/usr/bin/docker")
        .arg("--host=unix:///var/run/docker.sock")
        .args(args)
        .output()
        .unwrap()
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.real {
            for id in self.ids() {
                let _ = docker(&["rm", "-f", "-v", &id]);
            }
        }
    }
}

struct Host(Child, BufReader<std::process::ChildStdout>);
impl Drop for Host {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let mut rest = String::new();
        self.1.read_to_string(&mut rest).unwrap();
        let status = self.0.wait().unwrap();
        if !std::thread::panicking() {
            assert!(status.success(), "{rest}");
        }
    }
}

// A separate test process gives the agent isolated paths and environment.
// EOF requests a joined shutdown. No usage engine or HTTP server is started.
#[test]
fn scheduler_child() {
    let Ok(controller_id) = std::env::var("TEST_CONTROLLER") else {
        return;
    };
    let root = PathBuf::from(std::env::var_os("TRACTI_JOBS_STATE").unwrap());
    let worker = Arc::new(ProcessWorker::local(CLI.into())) as Arc<dyn Worker>;
    let q = Orchestrator::open(
        &root.join("orchestrator"),
        OrchestratorSettings {
            controller_id,
            max_queued_per_submitter: 32,
            max_running_per_submitter: 4,
            bypass_limit: 3,
            max_launch_refusals: 3,
        },
        [("local".into(), worker)].into(),
        Arc::new(chrono::Utc::now),
    )
    .unwrap()
    .with_retention(86400);
    let _host = SchedulerHost::start(q, Duration::from_millis(250)).unwrap();
    println!("READY");
    io::stdout().flush().unwrap();
    io::copy(&mut io::stdin(), &mut io::sink()).unwrap();
}

#[test]
fn cli_snapshots_plan_submit_status_fetch_and_remove() {
    let f = Fixture::new(false);
    f.git();
    f.enroll();
    assert_eq!(f.json(&["nodes"]).as_array().unwrap().len(), 1);
    assert!(
        String::from_utf8_lossy(
            &f.call(&["nodes", "add", "box", "--ssh", "owner@box"], 1)
                .stderr
        )
        .contains("tracti jobs key")
    );
    assert!(
        String::from_utf8_lossy(&f.call(&["list", "--remote", "https://localhost"], 1).stderr)
            .contains("no credential saved for this endpoint")
    );
    f.write("code/data", "dirty\n");
    let flags = &[
        "-f",
        "job.yaml",
        "--idempotency-key",
        "repeat",
        "--priority",
        "high",
        "--node",
        "local",
        "--memory",
        "96MiB",
        "--cpus",
        "1",
        "--name",
        "new",
        "--project",
        "p",
    ];
    let plan = f.json(&[&["plan"], &flags[..]].concat());
    assert_eq!(plan["candidates"][0], "local");
    assert_eq!(plan["resolved"]["artifact"]["dirty"], true);
    assert_eq!(plan["resolved"]["spec"]["resources"]["shm"], 24 << 20);
    assert_eq!(plan["resolved"]["spec"]["priority"], "high");
    assert_eq!(plan["resolved"]["spec"]["project"], "p");
    assert_eq!(plan["resolved"]["spec"]["name"], "new");
    assert!(!f.path("state/orchestrator/snapshots").exists());
    assert_eq!(
        f.json(&["plan", "-f", "job.yaml", "--head"])["resolved"]["artifact"]["dirty"],
        false
    );
    let submit = [&["submit"], &flags[..]].concat();
    let job = f.json(&submit);
    assert_eq!(job["resolved"], plan["resolved"]);
    assert_eq!(job, f.json(&submit));
    let api = f.api();
    let mut list = f.json(&["list"]);
    assert_eq!(list, serde_json::to_value(api.list().unwrap()).unwrap());
    assert_eq!(
        list[0].as_object_mut().unwrap().remove("summary"),
        Some(serde_json::json!({
            "last_attempt": null, "finished_at": null, "cancel_requested": false,
            "removal_requested": false, "resolution_requested": null
        }))
    );
    assert_eq!(job, list[0]);
    assert_eq!(
        f.json(&["show", "1"]),
        serde_json::to_value(api.get(JobId(1)).unwrap()).unwrap()
    );
    f.write("code/data", "changed again");
    f.call(&submit, 1);
    assert_eq!(f.json(&["drain", "local"])["draining"], true);
    assert_eq!(
        f.json(&["plan", "-f", "job.yaml"])["excluded"]["local"],
        "draining"
    );
    assert_eq!(f.json(&["resume", "local"])["draining"], false);
    f.write("fault", "exit:23");
    let cid = format!("{:056x}{:08x}", 1, 1);
    f.write(&format!("{cid}.log"), "hello\n");
    let host = f.host();
    let wait = f.call(&["wait", "1", "--json"], 23);
    let d = api.get(JobId(1)).unwrap();
    assert_eq!(
        serde_json::from_slice::<JobDetail>(&wait.stdout).unwrap(),
        d
    );
    assert_eq!(d.job.state, JobState::Failed);
    let hash = d.job.resolved.artifact.unwrap().sha256;
    assert_eq!(
        fs::read(f.path(&format!("state/artifacts/{hash}/data"))).unwrap(),
        b"dirty\n"
    );
    assert_eq!(f.call(&["logs", "1", "--follow"], 0).stdout, b"hello\n");
    let logs: LogChunk = serde_json::from_value(f.json(&["logs", "1"])).unwrap();
    assert_eq!(
        logs,
        LogChunk {
            total: Some(6),
            bytes: b"hello\n".to_vec(),
            next_offset: 6,
            eof: true
        }
    );
    drop(host);
    fs::create_dir_all(f.path("state/outputs/1/sub")).unwrap();
    let bytes = vec![12; MAX_CHUNK_BYTES as usize + 3];
    fs::write(f.path("state/outputs/1/sub/out"), &bytes).unwrap();
    let got = f.json(&["fetch", "1", "--to", "out"]);
    assert!(got["files"][0]["sha256"].is_string());
    assert_eq!(fs::read(f.path("code/out/sub/out")).unwrap(), bytes);
    f.write("code/out/sub/out", "old");
    f.call(&["fetch", "1", "--to", "out"], 1);
    f.write("fault", "mutate-after-manifest");
    let result = f.call(&["fetch", "1", "--force", "--to", "out"], 1);
    assert!(String::from_utf8_lossy(&result.stderr).contains("SHA-256"));
    assert_eq!(fs::read(f.path("code/out/sub/out")).unwrap(), b"old");
    f.write("fault", "");
    f.call(&["fetch", "1", "--force", "--to", "out"], 0);
    assert_eq!(fs::read(f.path("code/out/sub/out")).unwrap()[0], 42);
    fs::create_dir(f.path("code/escape")).unwrap();
    symlink(f.dir.path(), f.path("code/escape/sub")).unwrap();
    f.call(&["fetch", "1", "--to", "escape", "--force"], 1);
    assert!(!f.path("out").exists());
    assert!(f.json(&["rm", "1"]).is_null());
    assert!(!f.path("state/outputs/1").exists());
    assert_eq!(f.json(&["list"]), serde_json::json!([]));
    f.call(&["nodes", "remove", "local"], 0);
    assert_eq!(fs::read(f.path("usage.db")).unwrap(), b"usage untouched");
}

#[test]
fn follow_restarts_at_zero_and_warns_on_stderr_when_the_log_shrinks() {
    let f = Fixture::new(false);
    f.enroll();
    let _host = f.host();
    let log = format!("{:056x}{:08x}.log", 1, 1);
    f.write(&log, "first line\n");
    f.json(&["submit", "-f", "image.yaml"]);
    f.until(1, JobState::Running);
    let mut reader = f
        .cmd(&["logs", "1", "--follow"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = [0; 11];
    reader
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut first)
        .unwrap();
    assert_eq!(&first, b"first line\n");
    f.write("new.log", "last\n");
    fs::rename(f.path("new.log"), f.path(&log)).unwrap();
    f.call(&["cancel", "1"], 0);
    let result = reader.wait_with_output().unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(result.stdout, b"last\n");
    assert_eq!(
        String::from_utf8_lossy(&result.stderr)
            .matches("skipped")
            .count(),
        1
    );
}

#[test]
fn show_marks_unknown_execution_only_after_cancellation_or_loss() {
    let f = Fixture::new(false);
    f.enroll();
    let _host = f.host();
    let submit = ["submit", "-f", "image.yaml"];
    let unknown = |id| {
        let out = f.call(&["show", id], 0);
        String::from_utf8(out.stdout)
            .unwrap()
            .contains("Execution unknown")
    };
    for (number, id) in [(1, "1"), (2, "2")] {
        f.write("fault", "start-error");
        f.json(&submit);
        f.until(number, JobState::Uncertain);
        assert!(!unknown(id));
        f.write("fault", "no-events");
        if number == 2 {
            f.call(&["resolve-lost", "2.1", "--yes"], 0);
        } else {
            f.call(&["cancel", id], 0);
        }
        assert_eq!(f.json(&["show", id])["attempts"][0]["execution"], "unknown");
        assert!(unknown(id), "missing execution status for job {id}");
    }
    f.write("fault", "");
    f.json(&submit);
    f.until(3, JobState::Running);
    f.call(&["cancel", "3"], 0);
    assert_eq!(
        f.json(&["show", "3"])["attempts"][0]["execution"],
        "started"
    );
    assert!(!unknown("3"));
}

#[test]
fn cli_cancel_follow_restart_resolution_and_foreground() {
    let f = Fixture::new(false);
    f.enroll();
    let submit = ["submit", "-f", "image.yaml"];
    f.json(&submit);
    assert_eq!(f.json(&["cancel", "1"])["state"], "cancelled");
    f.call(&["wait", "1"], 130);
    let host = f.host();
    f.json(&submit);
    f.until(2, JobState::Running);
    drop(host);
    let host = f.host();
    let id = format!("{:056x}{:08x}", 2, 1);
    f.write(&format!("{id}.log"), "while running");
    let mut reader = f
        .cmd(&["logs", "2", "--follow"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut buf = [0; 13];
    reader
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut buf)
        .unwrap();
    assert_eq!(&buf, b"while running");
    assert_eq!(f.json(&["cancel", "2"])["state"], "cancelled");
    assert!(reader.wait().unwrap().success());
    assert_eq!(
        fs::read_to_string(f.path("starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    f.call(&["wait", "2"], 130);
    f.write("fault", "start-error");
    f.json(&submit);
    f.until(3, JobState::Uncertain);
    f.call(&["resolve-lost", "3.1", "--force", "--yes"], 1);
    let prompt = f.call(&["resolve-lost", "3.1", "--force"], 1);
    assert!(String::from_utf8_lossy(&prompt.stderr).contains("may still execute"));
    assert_eq!(
        f.json(&["resolve-lost", "3.1", "--yes"])["state"],
        "manually_lost"
    );
    f.call(&["wait", "3"], 126);
    f.call(&["rm", "3"], 0);
    assert!(!f.path("state/outputs/3").exists());
    f.write("fault", "");
    f.write("code/refused.yaml", &format!("{IMAGE}secrets: [MISSING]\n"));
    f.json(&["submit", "-f", "refused.yaml"]);
    f.call(&["wait", "4"], 125);
    f.write("fault", "exit:11");
    f.call(&["run", "--local", "-f", "image.yaml"], 11);
    drop(host);
    f.write("fault", "");
    let mut run = f
        .cmd(&["run", "--local", "-f", "image.yaml"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    f.until(6, JobState::Running);
    use rustix::process::{Pid, Signal, kill_process};
    kill_process(Pid::from_raw(run.id() as i32).unwrap(), Signal::INT).unwrap();
    assert_eq!(run.wait().unwrap().code(), Some(130));
    assert_eq!(f.json(&["show", "6"])["job"]["state"], "cancelled");
}

#[test]
fn gpu_launch_error_states_current_support() {
    let f = Fixture::new(false);
    f.write(
        "code/gpu.yaml",
        &IMAGE.replace("cpus: 1", "cpus: 1, gpus: 1"),
    );
    let out = f.call(&["plan", "-f", "gpu.yaml"], 1);
    assert!(String::from_utf8_lossy(&out.stderr).contains("GPU launches are not supported"));
}

#[test]
fn cli_snapshot_without_git_warnings_and_secret_boundaries() {
    let f = Fixture::new(false);
    f.enroll();
    f.call(&["submit", "-f", "job.yaml"], 1);
    f.write("code/.env", SECRET);
    f.write(
        "code/include.yaml",
        &format!("{JOB}source: {{include: [data, .env]}}\n"),
    );
    let out = f.call(&["plan", "-f", "include.yaml", "--json"], 0);
    let p: JobPlan = serde_json::from_slice(&out.stdout).unwrap();
    assert!(p.resolved.artifact.unwrap().dirty);
    assert!(String::from_utf8_lossy(&out.stderr).contains(".env"));
    f.call(&["plan", "-f", "include.yaml", "--head"], 1);
    f.write(
        "code/bad.yaml",
        &format!("{IMAGE}env: {{HF_TOKEN: '{SECRET}'}}\n"),
    );
    f.call(&["plan", "-f", "bad.yaml"], 1);
    f.write(
        "code/large.yaml",
        &IMAGE.replace("sleep", &"x".repeat(131072)),
    );
    f.call(&["submit", "-f", "large.yaml"], 1);
    f.write("state/secrets.toml", &format!("HF_TOKEN='{SECRET}'"));
    fs::set_permissions(
        f.path("state/secrets.toml"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    f.write("code/secret.yaml", &format!("{IMAGE}secrets: [HF_TOKEN]\n"));
    f.write("fault", "exit-after-two-logs");
    f.write(&format!("{:056x}{:08x}.log", 1, 1), SECRET);
    let run = f.call(&["run", "--local", "-f", "secret.yaml", "--json"], 0);
    let calls = fs::read_to_string(f.path("calls")).unwrap();
    assert!(
        calls.matches("\"logs\"").count() >= 2,
        "expected repeated log polls"
    );
    assert_eq!(
        String::from_utf8_lossy(&run.stderr)
            .matches("literal secret")
            .count(),
        1
    );
    assert!(f.path("received").exists());
    let screened = |command| {
        let out = f.call(&[command, "1"], 1);
        let msg = String::from_utf8(out.stderr).unwrap();
        assert!(msg.contains("withheld") && msg.contains("literal secret"));
        assert!(!msg.contains("HF_TOKEN") && !msg.contains(SECRET));
    };
    screened("logs");
    f.write("state/outputs/1/result", SECRET);
    screened("fetch");
    f.write(&format!("state/outputs/1/{SECRET}"), "safe");
    screened("fetch");
    assert!(!f.path("code/job-1/result").exists());
    f.json(&["show", "1"]);
    f.json(&["list"]);
    for name in [
        "state/orchestrator/jobs.db",
        "state/orchestrator/jobs.db-wal",
        "state/journal.json",
        "calls",
    ] {
        if let Ok(bytes) = fs::read(f.path(name)) {
            assert!(!bytes.windows(SECRET.len()).any(|b| b == SECRET.as_bytes()));
        }
    }
    assert_eq!(fs::read(f.path("usage.db")).unwrap(), b"usage untouched");
}

#[test]
fn real_docker_local_cli() {
    if std::env::var("TRACTI_TEST_DOCKER").as_deref() != Ok("1") {
        return;
    }
    let f = Fixture::new(true);
    eprintln!("test controller {}", f.controller);
    f.git();
    f.enroll();
    let host = f.host();
    let job = f.json(&["submit", "-f", "job.yaml"]);
    assert_eq!(job["id"], 1);
    f.call(&["wait", "1"], 0);
    assert_eq!(f.call(&["logs", "1"], 0).stdout, b"payload\n");
    let manifest = f.json(&["fetch", "1"]);
    assert!(manifest["files"][0]["sha256"].is_string());
    assert_eq!(fs::read(f.path("code/job-1/result")).unwrap(), b"payload\n");
    f.call(&["rm", "1"], 0);
    f.json(&["submit", "-f", "image.yaml"]);
    f.until(2, JobState::Running);
    assert_eq!(f.json(&["cancel", "2"])["state"], "cancelled");
    f.call(&["wait", "2"], 130);
    f.call(&["rm", "2"], 0);
    drop(host);
    f.write(
        "code/exit.yaml",
        &IMAGE.replace("[sleep, '5']", "[sh, -c, 'exit 17']"),
    );
    f.call(&["run", "--local", "-f", "exit.yaml"], 17);
    f.call(&["rm", "3"], 0);
    assert!(f.ids().is_empty());
}

#[test]
fn serve_keeps_usage_available_when_jobs_malformed() {
    serve_case("malformed");
}
#[test]
fn serve_keeps_usage_available_when_jobs_unreadable() {
    serve_case("unreadable");
    serve_case("dangling");
}
#[test]
fn serve_keeps_usage_available_when_jobs_invalid() {
    serve_case("invalid");
}
#[test]
fn serve_keeps_usage_available_and_jobs_silent_when_config_is_missing() {
    serve_case("missing");
}
#[test]
fn serve_keeps_usage_available_when_jobs_disabled() {
    serve_case("disabled");
}
#[test]
fn serve_keeps_usage_available_when_jobs_busy() {
    serve_case("busy");
}
#[test]
fn serve_stops_a_stalled_jobs_exchange_on_shutdown() {
    serve_case("stalled");
}

#[test]
fn serve_exits_on_sigterm_with_an_enrolled_node_before_token_creation() {
    serve_case("no-token");
    serve_case("no-token-body");
}

// No readiness request. A status read can wait on the engine until the
// initial scan has finished, missing shutdown during startup entirely.
fn plain_serve(f: &Fixture, delay_ms: u64, hold_scan: Option<fs::File>) {
    use rustix::process::{Pid, Signal, kill_process};
    use std::time::Instant;

    let home = tempfile::tempdir().unwrap();
    let mut child = f
        .env(Command::new(CLI))
        .env("HOME", home.path())
        .env("CLAUDE_CONFIG_DIR", f.path(".claude"))
        .args([
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--no-scan",
            "--no-pull",
            "--no-poll",
        ])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(delay_ms));
    kill_process(Pid::from_raw(child.id() as i32).unwrap(), Signal::TERM).unwrap();
    if let Some(gate) = hold_scan {
        // The old jobs deadline abandoned the scan at two seconds and
        // runtime shutdown then gave up on its blocking thread at four.
        std::thread::sleep(Duration::from_millis(4500));
        assert!(
            child.try_wait().unwrap().is_none(),
            "abandoned startup scan"
        );
        drop(gate);
    }
    // Allow the release's two-second runtime wait and scheduling slack.
    // Spending a second two-second budget on an idle listener must fail.
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_millis(3200) {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("idle shutdown exceeded 3.2 s after SIGTERM at {delay_ms} ms");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = child.wait_with_output().unwrap();
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && log.contains("shutting down"),
        "{log}"
    );
}

fn plain_starts(case: &str) {
    for delay_ms in [300, 3000] {
        let f = Fixture::new(false);
        fs::remove_file(f.path("usage.db")).unwrap();
        fs::create_dir_all(f.path(".claude/projects/fixture")).unwrap();
        f.write(".claude/projects/fixture/test.jsonl", "{}\n");
        match case {
            "missing" => fs::remove_file(f.path("jobs.toml")).unwrap(),
            "disabled" => f.write("jobs.toml", "[orchestrator]\nenabled = false\n"),
            "invalid" => f.write("jobs.toml", "not toml ["),
            "enabled" => {}
            "local" => f.enroll(),
            _ => unreachable!(),
        }
        assert!(!f.path("usage.db").exists());
        plain_serve(&f, delay_ms, None);
        assert!(f.path("usage.db").exists());
        assert_eq!(
            f.path("state/orchestrator/jobs.db").exists(),
            matches!(case, "enabled" | "local")
        );
        plain_serve(&f, delay_ms, None);
    }
}

#[test]
fn plain_shutdown_without_jobs_file() {
    plain_starts("missing");
}
#[test]
fn plain_shutdown_disabled() {
    plain_starts("disabled");
}
#[test]
fn plain_shutdown_invalid() {
    plain_starts("invalid");
}
#[test]
fn plain_shutdown_enabled() {
    plain_starts("enabled");
}
#[test]
fn plain_shutdown_local() {
    plain_starts("local");
}

#[test]
fn plain_shutdown_joins_an_active_startup_scan_with_jobs() {
    shutdown_during_scan(true);
}

#[test]
fn plain_shutdown_joins_an_active_startup_scan_without_jobs() {
    shutdown_during_scan(false);
}

fn shutdown_during_scan(enabled: bool) {
    use rustix::fs::{CWD, Mode, mkfifoat};
    let f = Fixture::new(false);
    if !enabled {
        fs::remove_file(f.path("jobs.toml")).unwrap();
    }
    fs::remove_file(f.path("usage.db")).unwrap();
    // Block account discovery under the engine lock without populating
    // the server's temporary HOME. Only the synthetic config has a pipe.
    fs::create_dir(f.path(".claude")).unwrap();
    let path = f.path(".claude/.credentials.json");
    mkfifoat(CWD, &path, Mode::RUSR | Mode::WUSR).unwrap();
    let gate = fs::File::options()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    plain_serve(&f, 300, Some(gate));
    assert_eq!(f.path("state/orchestrator/jobs.db").exists(), enabled);
}

fn await_stall(f: &Fixture) -> u32 {
    loop {
        if let Ok(pid) = fs::read_to_string(f.path("stall"))
            .unwrap_or_default()
            .parse()
        {
            return pid;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_shutdown(f: &Fixture, child: &mut Child, stalled: u32) {
    // Hang guard after the fake has acknowledged the exchange. Check
    // actual child termination, independent of server startup latency.
    let guard = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let alive = fs::read_to_string(format!("/proc/{stalled}/status"))
            .is_ok_and(|status| !status.contains("State:\tZ") && !status.contains("State:\tX"));
        if !alive && child.try_wait().unwrap().is_some() {
            return;
        }
        if std::time::Instant::now() >= guard {
            f.write("resume", "");
            child.wait().unwrap();
            panic!("hung on a stalled jobs exchange");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn foreground_resumes_the_final_log_after_a_temporary_failure() {
    let f = Fixture::new(false);
    f.enroll();
    f.write("fault", "exit:0");
    let prefix = "x".repeat(MAX_CHUNK_BYTES as usize);
    let log = format!("{prefix}last line\n");
    f.write(&format!("{:056x}{:08x}.log", 1, 1), &log);
    // Lose the second chunk after the CLI has already printed the first.
    f.write(
        "docker",
        &FAKE.replace(
            "if mode == 'logs-error':",
            r#"if (root / 'calls').read_text().count('"logs"') == 2:"#,
        ),
    );
    let out = f.call(&["run", "--local", "-f", "image.yaml", "--json"], 0);
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        f.json(&["show", "1"])
    );
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.ends_with(&log), "missing the last line");
    assert_eq!(stderr.matches(&prefix).count(), 1);
    assert!(!stderr.contains("still waiting"));
    let calls = fs::read_to_string(f.path("calls")).unwrap();
    assert_eq!(calls.matches("\"logs\"").count(), 3);
}

#[test]
fn ctrl_c_stops_a_stalled_final_log_read_and_keeps_the_result() {
    interrupt_final_log(true);
}

#[test]
fn ctrl_c_during_a_failed_final_log_read_warns_before_returning() {
    interrupt_final_log(false);
}

fn interrupt_final_log(stall: bool) {
    use rustix::process::{Pid, Signal, kill_process};
    use std::time::Instant;

    let f = Fixture::new(false);
    f.enroll();
    f.write("fault", "exit:23");
    let prefix = "x".repeat(MAX_CHUNK_BYTES as usize);
    f.write(
        &format!("{:056x}{:08x}.log", 1, 1),
        &format!("{prefix}last line\n"),
    );
    f.write(
        "docker",
        &FAKE.replace(
            "if mode == 'logs-error':",
            r#"if (root / 'calls').read_text().count('"logs"') == 2:
            (root / 'reading').touch()
            while not (root / 'resume').exists():
                time.sleep(.01)"#,
        ),
    );
    let mut run = f
        .cmd(&["run", "--local", "-f", "image.yaml", "--json"])
        .stdout(Stdio::piped())
        .stderr(fs::File::create(f.path("stderr")).unwrap())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !f.path("reading").exists() {
        assert!(run.try_wait().unwrap().is_none() && start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(10));
    }
    kill_process(Pid::from_raw(run.id() as i32).unwrap(), Signal::INT).unwrap();
    if !stall {
        f.write("resume", "");
    }
    let sent = Instant::now();
    while run.try_wait().unwrap().is_none() {
        if sent.elapsed() > Duration::from_secs(2) {
            f.write("resume", "");
            run.wait().unwrap();
            panic!("still waiting for the last log request after Ctrl-C");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = run.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(23));
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        f.json(&["show", "1"])
    );
    let stderr = fs::read_to_string(f.path("stderr")).unwrap();
    assert_eq!(stderr.matches(&prefix).count(), 1);
    assert!(!stderr.contains("last line"));
    assert!(stderr.contains("log incomplete"));
    assert_eq!(
        fs::read_to_string(f.path("calls"))
            .unwrap()
            .matches("\"logs\"")
            .count(),
        2
    );
}

#[test]
fn foreground_reports_an_incomplete_log_and_keeps_the_job_result() {
    let f = Fixture::new(false);
    f.enroll();
    let local = fs::read_to_string(f.path("jobs.toml")).unwrap();
    f.write("local.toml", &local);
    f.write(
        "jobs.toml",
        &format!("{local}\n[client]\norchestrator='https://127.0.0.1:7879'\n"),
    );
    f.write("fault", "exit:23");
    f.write(&format!("{:056x}{:08x}.log", 1, 1), "retained\n");
    f.write("docker", &FAKE.replace("logs-error", "exit:23"));
    let out = f.call(&["run", "--local", "-f", "image.yaml", "--json"], 23);
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        serde_json::to_value(f.api().get(JobId(1)).unwrap()).unwrap()
    );
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("log incomplete"), "{stderr}");
    assert!(stderr.contains("tracti jobs logs 1"), "{stderr}");
    assert!(!stderr.contains("still waiting"));
    let calls = fs::read_to_string(f.path("calls")).unwrap();
    assert_eq!(calls.matches("\"logs\"").count(), 7);
    f.write("docker", FAKE);
    let remote = f.call(&["logs", "1"], 1);
    assert!(String::from_utf8_lossy(&remote.stderr).contains("credential"));
    let recovered = f
        .cmd(&["logs", "1"])
        .env("TRACTI_JOBS_CONFIG", f.path("local.toml"))
        .output()
        .unwrap();
    assert!(recovered.status.success(), "{recovered:?}");
    assert_eq!(recovered.stdout, b"retained\n");
    assert!(stderr.contains("[client] orchestrator"), "{stderr}");
    assert!(stderr.contains("TRACTI_JOBS_CONFIG"), "{stderr}");
}

#[test]
fn foreground_stops_unrelated_inventory_on_terminal_state() {
    let f = Fixture::new(false);
    f.enroll();
    let mut run = f
        .cmd(&["run", "--local", "-f", "image.yaml"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    f.until(1, JobState::Running);
    f.write("fault", "stall-inventory");
    let pid = await_stall(&f);
    f.write("fault", "");
    assert_eq!(f.json(&["cancel", "1"])["state"], "cancelled");
    wait_for_shutdown(&f, &mut run, pid);
    assert_eq!(run.wait().unwrap().code(), Some(130));
}

#[test]
fn ctrl_c_retries_a_failed_cancellation_while_owning_the_queue() {
    use rustix::process::{Pid, Signal, kill_process};
    let f = Fixture::new(false);
    f.enroll();
    let mut run = f
        .cmd(&["run", "--local", "-f", "image.yaml"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    f.until(1, JobState::Running);
    let sql =
        |stmt: &str| {
            assert!(f.env(Command::new("/usr/bin/python3")).args(["-c",
            "import sys,sqlite3; sqlite3.connect(sys.argv[1]).executescript(sys.argv[2])"])
            .arg(f.path("state/orchestrator/jobs.db")).arg(stmt).status().unwrap().success());
        };
    sql(
        "CREATE TRIGGER reject_cancel BEFORE UPDATE ON jobs WHEN NEW.state LIKE '%cancel_requested%' BEGIN SELECT RAISE(ABORT,'synthetic failure'); END;",
    );
    kill_process(Pid::from_raw(run.id() as i32).unwrap(), Signal::INT).unwrap();
    let mut reader = BufReader::new(run.stderr.take().unwrap());
    let mut log = String::new();
    while !log.contains("retrying cancellation") {
        assert_ne!(reader.read_line(&mut log).unwrap(), 0, "{log}");
    }
    assert!(f.api().tick().is_err());
    sql("DROP TRIGGER reject_cancel");
    assert_eq!(run.wait().unwrap().code(), Some(130));
    assert_eq!(f.json(&["show", "1"])["job"]["state"], "cancelled");
}

#[test]
fn snapshot_uses_configured_git_executable() {
    let f = Fixture::new(false);
    f.git();
    let plan = ["plan", "-f", "job.yaml", "--head"];
    f.call(&plan, 0);
    assert!(
        !f.cmd(&plan)
            .env("TRACTI_GIT", "/usr/bin/false")
            .output()
            .unwrap()
            .status
            .success()
    );
}

fn serve_case(case: &str) {
    use rustix::process::{Pid, Signal, kill_process};
    let f = Fixture::new(false);
    fs::remove_file(f.path("usage.db")).unwrap();
    let config = f.path("jobs.toml");
    let owner = match case {
        "busy" => {
            let q = f.api();
            q.tick().unwrap();
            f.enroll();
            Some(q)
        }
        _ => None,
    };
    match case {
        "no-token" | "no-token-body" => {
            f.enroll();
            writeln!(
                fs::OpenOptions::new().append(true).open(&config).unwrap(),
                "listen=['127.0.0.1:0']"
            )
            .unwrap();
        }
        "stalled" => {
            f.enroll();
            f.write("fault", "stall-inventory");
        }
        "missing" => fs::remove_file(config).unwrap(),
        "malformed" => f.write("jobs.toml", &format!("[{SECRET}")),
        "invalid" => f.write("jobs.toml", "[orchestrator]\nenabled=false\ntick_ms=0"),
        "unreadable" => {
            fs::remove_file(&config).unwrap();
            fs::create_dir(config).unwrap();
        }
        "dangling" => {
            fs::remove_file(&config).unwrap();
            symlink(f.path("gone"), &config).unwrap();
        }
        "disabled" => f.write("jobs.toml", "[orchestrator]\nenabled=false"),
        _ => (),
    }
    let home = tempfile::tempdir().unwrap();
    let mut child = f
        .env(Command::new(CLI))
        .env("HOME", home.path())
        .env("CLAUDE_CONFIG_DIR", f.path(".claude"))
        .args([
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--no-scan",
            "--no-poll",
            "--no-pull",
            "--machine",
            "fixture",
        ])
        .env("TOKIO_WORKER_THREADS", "2")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stderr.take().unwrap());
    let mut log = String::new();
    while !log.contains(" serving ") {
        assert_ne!(reader.read_line(&mut log).unwrap(), 0, "{case} {log}");
    }
    let addr = log
        .split(" on 127.0.0.1:")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    let addr = format!("127.0.0.1:{addr}");
    let mut s = std::net::TcpStream::connect(&addr).unwrap();
    s.write_all(b"GET /v1/status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut reply = String::new();
    s.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    if case == "busy" {
        while !log.contains("another scheduler") {
            assert_ne!(reader.read_line(&mut log).unwrap(), 0, "{log}");
        }
        f.write("fault", "exit:19");
        f.json(&["submit", "-f", "image.yaml"]);
        assert_eq!(f.json(&["show", "1"])["job"]["state"], "queued");
        drop(owner);
        f.call(&["wait", "1"], 19);
        f.call(&["rm", "1"], 0);
    }
    let allocation = br#"{"node":"machine:fixture","window":"day","limit":{"usd":7.0}}"#;
    if case == "disabled" {
        s = std::net::TcpStream::connect(&addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(s,"PUT /v1/allocations HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n",allocation.len()).unwrap();
        let mut ready = [0; 25];
        s.read_exact(&mut ready).unwrap();
        assert_eq!(&ready, b"HTTP/1.1 100 Continue\r\n\r\n");
    }
    let no_token = case.starts_with("no-token");
    if no_token {
        while !log.contains("tracti jobs token") {
            assert_ne!(reader.read_line(&mut log).unwrap(), 0, "{log}");
        }
        let mut probe = std::net::TcpStream::connect(&addr).unwrap();
        probe
            .write_all(b"GET /v1/jobs HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut reply = String::new();
        probe.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 404"));
        assert!(!f.path("state/orchestrator/tls").exists());
        assert!(!f.path("state/orchestrator/jobs.token").exists());
        if case == "no-token-body" {
            s = std::net::TcpStream::connect(&addr).unwrap();
            s.write_all(b"PUT /v1/allocations HTTP/1.1\r\nHost: localhost\r\nExpect: 100-continue\r\nContent-Type: application/json\r\nContent-Length: 4\r\n\r\n").unwrap();
            let mut ready = [0; 25];
            s.read_exact(&mut ready).unwrap();
            assert_eq!(&ready, b"HTTP/1.1 100 Continue\r\n\r\n");
        }
    }
    let status = format!("/proc/{}/status", child.id());
    while !fs::read_to_string(&status).unwrap().lines().any(|l| {
        l.strip_prefix("SigCgt:")
            .is_some_and(|s| u64::from_str_radix(s.trim(), 16).unwrap() & (1 << 14) != 0)
    }) {
        std::thread::yield_now();
    }
    let stalled = (case == "stalled").then(|| await_stall(&f));
    let started = std::time::Instant::now();
    kill_process(Pid::from_raw(child.id() as i32).unwrap(), Signal::TERM).unwrap();
    if case == "no-token-body" {
        s.shutdown(std::net::Shutdown::Write).unwrap();
    }
    if case == "disabled" {
        while !log.contains("shutting down") {
            assert_ne!(reader.read_line(&mut log).unwrap(), 0, "{log}");
        }
        std::thread::sleep(Duration::from_millis(2300));
        s.write_all(allocation).unwrap();
        let mut response = String::new();
        s.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("machine:fixture"));
    }
    if let Some(pid) = stalled {
        wait_for_shutdown(&f, &mut child, pid);
    }
    if no_token {
        // Guard a hung child independently of startup and CI load. The
        // listener unit test checks the precise budget in virtual time.
        let guard = std::time::Instant::now() + Duration::from_secs(15);
        while child.try_wait().unwrap().is_none() {
            if std::time::Instant::now() >= guard {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("server hung in {case}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(s);
    }
    reader.read_to_string(&mut log).unwrap();
    assert!(child.wait().unwrap().success(), "{case} {log}");
    if case == "no-token" {
        // Allow the existing runtime wait for the usage watcher. Neither
        // the companion nor the HTTP drain should consume another deadline.
        assert!(
            started.elapsed() < Duration::from_millis(2700),
            "idle shutdown took {:?}",
            started.elapsed()
        );
    }
    if case != "stalled" {
        assert_eq!(
            log.matches("tracti jobs:").count(),
            usize::from(!matches!(case, "disabled" | "missing")),
            "{case} {log}"
        );
    }
    assert!(!log.contains(SECRET));
    assert!(
        !fs::read(f.path("usage.db"))
            .unwrap()
            .windows(IMAGE.len())
            .any(|b| b == IMAGE.as_bytes())
    );
}

#[test]
fn local_control_finishes_without_a_scheduler() {
    let f = Fixture::new(false);
    f.enroll();
    let host = f.host();
    f.json(&["submit", "-f", "image.yaml"]);
    f.until(1, JobState::Running);
    drop(host);
    assert_eq!(f.json(&["cancel", "1"])["state"], "cancelled");
    f.call(&["wait", "1"], 130);
    f.call(&["rm", "1"], 0);
    assert!(f.api().get(JobId(1)).is_err());
}

#[test]
fn exit_during_downtime_is_persisted_once() {
    let f = Fixture::new(false);
    f.enroll();
    let host = f.host();
    f.json(&["submit", "-f", "image.yaml"]);
    f.until(1, JobState::Running);
    drop(host);
    let path = f.path(&format!("{:056x}00000001.container", 1));
    let mut v: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    v[3]["Status"] = "exited".into();
    v[3]["FinishedAt"] = "2026-12-20T00:00:01Z".into();
    v[3]["ExitCode"] = 137.into();
    f.write("oom", "event");
    fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
    let host = f.host();
    f.call(&["wait", "1"], 137);
    drop(host);
    let d = f.api().get(JobId(1)).unwrap();
    assert_eq!(d.attempts.len(), 1);
    assert_eq!(
        d.attempts[0].exit.as_ref().unwrap().oom_evidence,
        OomEvidence::Event
    );
    assert_eq!(
        d.events
            .iter()
            .filter(|e| e.state == JobState::Failed)
            .count(),
        1
    );
    assert_eq!(
        fs::read_to_string(f.path("starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn rejected_submissions_never_publish_new_archives() {
    let f = Fixture::new(false);
    f.git();
    let mut conf = fs::read_to_string(f.path("jobs.toml")).unwrap();
    conf.push_str("max_queued_per_submitter=1\n");
    f.write("jobs.toml", &conf);
    let submit = ["submit", "-f", "job.yaml", "--key", "one"];
    let count = || {
        fs::read_dir(f.path("state/orchestrator/snapshots"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().len() == 64)
            .count()
    };
    let first = f.json(&submit);
    assert_eq!(first, f.json(&submit));
    assert_eq!(count(), 1);
    f.write("code/data", "new");
    f.call(&submit, 1);
    assert_eq!(count(), 1);
    f.call(&["submit", "-f", "job.yaml", "--key", "two"], 1);
    assert_eq!(count(), 1);
}

#[test]
fn human_summaries_have_units_consistent_times_and_attempt_details() {
    let f = Fixture::new(false);
    f.git();
    let gpu = f.path("nvidia-smi");
    fs::remove_file(&gpu).unwrap();
    f.write(
        "nvidia-smi",
        r#"#!/bin/sh
case "$1" in
--query-gpu=*) echo 'GPU-A, 4096, 3072' ;;
--query-compute-apps=*) exit 0 ;;
esac
"#,
    );
    fs::set_permissions(gpu, fs::Permissions::from_mode(0o700)).unwrap();
    let human = |args: &[&str]| String::from_utf8(f.call(args, 0).stdout).unwrap();
    let worker = human(&["worker"]);
    assert!(
        worker.contains("128 MiB")
            && worker.contains("3 GiB")
            && worker.contains("outside CUDA no")
            && !worker.contains("Some("),
        "{worker}"
    );
    let added = human(&["nodes", "add"]);
    assert_eq!(added, human(&["nodes", "probe"]));
    let plan = human(&["plan", "-f", "job.yaml"]);
    assert!(
        plan.contains("eligible")
            && plan.contains("64 MiB")
            && plan.contains("Commit")
            && !plan.contains('{'),
        "{plan}"
    );
    f.write("fault", "exit:23");
    f.call(&["run", "--local", "-f", "job.yaml"], 23);
    let list = human(&["list"]);
    assert!(list.contains("local") && list.contains("23"), "{list}");
    let stats = human(&["stats", "--since", "all"]);
    assert!(
        stats.contains("CORE-HOURS") && stats.contains("1 failed") && !stats.contains('{'),
        "{stats}"
    );
    let detail = human(&["show", "1"]);
    for text in [
        "Attempt 1.1",
        "Recent events",
        "Commit",
        "Collection",
        "exit 23",
        "OOM unknown",
        "UTC",
    ] {
        assert!(detail.contains(text), "{detail}");
    }
    assert!(!detail.contains("Some(") && !detail.contains('{'));
}

#[test]
fn fetch_applies_the_total_limit_before_creating_the_destination() {
    let f = Fixture::new(false);
    f.enroll();
    f.write("fault", "exit:0");
    f.call(&["run", "--local", "-f", "image.yaml"], 0);
    f.write("state/outputs/1/a", "abc");
    f.write("state/outputs/1/b", "def");
    let err = f.call(&["fetch", "1", "--max-size", "5"], 1);
    assert!(String::from_utf8_lossy(&err.stderr).contains("--max-size"));
    assert!(!f.path("code/job-1").exists());
    f.call(&["fetch", "1", "--max-size", "6"], 0);
    assert_eq!(fs::read(f.path("code/job-1/b")).unwrap(), b"def");
    let sparse = fs::File::create(f.path("state/outputs/1/large")).unwrap();
    sparse.set_len((10u64 << 30) + 1).unwrap();
    f.call(&["fetch", "1", "--to", "limit"], 1);
    assert!(!f.path("code/limit").exists());
}

#[test]
fn remote_selection_ignores_invalid_local_host_and_blank_config_stays_local() {
    let f = Fixture::new(false);
    let url = "https://127.0.0.1:1234";
    f.write(
        "jobs.toml",
        &format!("[client]\norchestrator='  {url}  '\n[orchestrator]\ntick_ms=0"),
    );
    for args in [&["list"][..], &["list", "--remote", url]] {
        let out = f.call(args, 1);
        let message = String::from_utf8_lossy(&out.stderr);
        assert!(
            message.contains("no credential saved")
                && message.contains(&format!("tracti jobs remote add {url}")),
            "{out:?}"
        );
    }
    let local = f.call(&["run", "--local", "-f", "image.yaml"], 1);
    assert!(String::from_utf8_lossy(&local.stderr).contains("tick_ms"));
    assert!(!f.path("state").exists());
    f.write(
        "jobs.toml",
        "[client]\norchestrator='   '\n[orchestrator]\ncontroller_id='owner'",
    );
    assert_eq!(f.json(&["list"]), serde_json::json!([]));
}

#[test]
fn credential_save_corrects_restrictive_umask() {
    let f = Fixture::new(false);
    let url = "https://127.0.0.1:1234";
    let out = f
        .env(Command::new("/bin/sh"))
        .env("TRACTI_JOBS_CONFIG", f.path("new/config/jobs.toml"))
        .args([
            "-c",
            r#"umask 0777; printf "tj1.%064d.%064d" 0 0 | "$1" jobs remote add "$2""#,
            "test",
            CLI,
            url,
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    for dir in ["new", "new/config"] {
        assert_eq!(
            f.path(dir).metadata().unwrap().permissions().mode() & 0o7777,
            0o700
        );
    }
    let path = tracti_client::JobsClient::token_path(url, &f.path("new/config/jobs.toml")).unwrap();
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o7777,
        0o600
    );
}

#[test]
fn token_creation_and_rotation_explain_refresh_on_stderr() {
    let f = Fixture::new(false);
    for args in [&["token"][..], &["token", "--rotate"]] {
        let result = f.call(args, 0);
        assert_eq!(result.stdout.len(), 134);
        assert!(String::from_utf8_lossy(&result.stderr).contains("moment"));
        assert!(!result.stderr.windows(64).any(|s| s == &result.stdout[..64]));
    }
}

#[test]
fn serve_never_publishes_jobs_if_the_second_queue_handle_fails() {
    shutdown_fixture("second-open");
}

#[test]
fn serve_retries_a_busy_queue_without_delaying_usage_or_shutdown() {
    shutdown_fixture("busy-start");
}

#[test]
fn serve_learns_magicdns_after_publication() {
    shutdown_fixture("learn");
}

#[test]
fn serve_stops_a_stalled_magicdns_retry() {
    shutdown_fixture("stall");
}

fn shutdown_fixture(case: &str) {
    let f = Fixture::new(false);
    fs::remove_file(f.path("usage.db")).unwrap();
    let status = f
        .env(Command::new("/usr/bin/python3"))
        .env("FIXTURE_TLS", std::env::current_exe().unwrap())
        .args([
            "-B",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/jobs_shutdown.py"),
            CLI,
            case,
        ])
        .env("TOKIO_WORKER_THREADS", "2")
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn serve_shutdown_owns_blocked_launch_and_replays_interrupted_upload() {
    shutdown_during_launch(false);
}

#[test]
fn serve_shutdown_owns_blocked_ssh_and_replays_interrupted_upload() {
    shutdown_during_launch(true);
}

fn shutdown_during_launch(ssh: bool) {
    let f = Fixture::new(false);
    let transport = if ssh {
        // Exercise the SSH spawn and lease path with a local stand-in.
        drop(f.api());
        f.write("state/orchestrator/jobs_ed25519", "fixture");
        fs::set_permissions(
            f.path("state/orchestrator/jobs_ed25519"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        f.write("fake-ssh", "#!/usr/bin/python3\nimport os,sys\nassert sys.argv[-2]=='fake@box'\ncli=os.environ['FIXTURE_CLI']\nos.execv(cli,[cli,'jobs','agent'])\n");
        let fake = f.path("fake-ssh");
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            f.cmd(&["nodes", "add", "remote", "--ssh", "fake@box"])
                .env("TRACTI_SSH", &fake)
                .env("FIXTURE_CLI", CLI)
                .stdout(Stdio::null())
                .status()
                .unwrap()
                .success()
        );
        fake
    } else {
        f.enroll();
        PathBuf::from("/usr/bin/false")
    };
    f.json(&["submit", "-f", "image.yaml"]);
    fs::remove_file(f.path("usage.db")).unwrap();
    let status = f
        .env(Command::new("/usr/bin/python3"))
        .env("FIXTURE_TLS", std::env::current_exe().unwrap())
        .args([
            "-B",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/jobs_shutdown.py"),
            CLI,
        ])
        .env("TRACTI_SSH", transport)
        .env("FIXTURE_CLI", CLI)
        .env("TOKIO_WORKER_THREADS", "2")
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn fetch_collision_and_target_use_single_line_cleaning() {
    let f = Fixture::new(false);
    f.enroll();
    f.write("fault", "exit:0");
    f.call(&["run", "--local", "-f", "image.yaml"], 0);
    f.write("state/outputs/1/café\u{202e}", "abc");
    let args = ["fetch", "1", "--to", "répertoire\u{202e}"];
    let ok = f.call(&args, 0);
    let err = f.call(&args, 1);
    assert!(String::from_utf8_lossy(&err.stderr).contains("café\\u{202e}"));
    assert!(String::from_utf8_lossy(&ok.stdout).contains("répertoire\\u{202e}"));
}

#[test]
fn private_tls_pair_survives_concurrent_registration_and_rotates_together() {
    use sha2::{Digest, Sha256};
    let f = Fixture::new(false);
    let base = f.path("state/orchestrator");
    let read = || String::from_utf8(f.call(&["token"], 0).stdout).unwrap();
    let lines = std::thread::scope(|scope| {
        let readers = (0..4).map(|_| scope.spawn(read)).collect::<Vec<_>>();
        readers
            .into_iter()
            .map(|r| r.join().unwrap())
            .collect::<Vec<_>>()
    });
    let line = &lines[0];
    assert!(line.starts_with("tj1.") && lines.iter().all(|l| l == line));
    let dir = base.join("tls");
    let key = dir.join("key.der");
    let cert = dir.join("cert.der");
    for (file, mode) in [(&dir, 0o700), (&key, 0o600), (&cert, 0o600)] {
        assert_eq!(
            fs::metadata(file).unwrap().permissions().mode() & 0o7777,
            mode
        );
    }
    let original = fs::read(&key).unwrap();
    let pin = format!("{:x}", Sha256::digest(fs::read(&cert).unwrap()));
    assert!(line.trim().ends_with(&pin));
    let bearer = fs::read_to_string(base.join("jobs.token")).unwrap();
    assert!(line == &format!("tj1.{}.{pin}\n", bearer.trim()));
    let rotated = f.call(&["token", "--rotate-tls"], 0);
    assert!(fs::read(&key).unwrap() != original);
    assert!(!read().contains(&pin) && read().contains(bearer.trim()));
    assert!(read().as_bytes() == rotated.stdout);
    for file in [&key, &cert] {
        fs::set_permissions(file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(f.call(&["token"], 1).stdout.is_empty());
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
    }
    fs::write(&key, &original).unwrap();
    let error = f.call(&["token"], 1);
    assert!(
        error.stdout.is_empty() && !error.stderr.windows(original.len()).any(|s| s == original)
    );
    assert!(fs::read(&key).unwrap() == original);
    fs::remove_file(key).unwrap();
    assert!(f.call(&["token"], 1).stdout.is_empty());
    f.call(&["token", "--rotate-tls"], 0);
    assert!(read().starts_with("tj1."));
}

#[test]
fn stalled_scheduler_pauses_only_fresh_remote_submissions() {
    shutdown_fixture("tick-failure");
}

#[test]
fn scheduler_exit_closes_admission_until_a_standby_takes_over() {
    let f = Fixture::new(false);
    let local = LocalJobs::load(f.path("state"), &f.path("jobs.toml")).unwrap();
    let api = local.open().unwrap().serving();
    let owner = local.foreground().unwrap();
    let mut standby = local.foreground().unwrap();
    assert!(!standby.owns_queue());
    let mut request = SubmitJob {
        spec: tracti_jobs::decode_yaml(IMAGE).unwrap(),
        artifact: None,
        idempotency_key: "accepted".into(),
        context: SubmissionContext {
            transport: Some(SubmissionTransport::Loopback),
            submitter: OWNER.into(),
            machine: "fixture".into(),
            project: "fixture".into(),
            tags: vec![],
            session: None,
            rex_pane: None,
        },
    };
    let first = api.submit(&request).unwrap();
    owner.request_stop();
    let until = std::time::Instant::now() + Duration::from_secs(3);
    while owner.owns_queue() {
        assert!(
            std::time::Instant::now() < until,
            "dead thread still reported as owner"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(api.submit(&request).unwrap().id, first.id);
    request.idempotency_key = "fresh".into();
    let error = api.submit(&request).unwrap_err();
    assert_eq!(error.kind, tracti_model::ApiErrorKind::Unavailable);
    assert!(error.message.contains("scheduler"));
    assert_eq!(api.list().unwrap().len(), 1);
    standby.poll().unwrap();
    assert!(standby.owns_queue());
    assert_ne!(api.submit(&request).unwrap().id, first.id);
}

#[test]
fn remote_wait_and_log_follow_resume_after_serve_restarts() {
    shutdown_fixture("monitor");
}

#[test]
fn persistent_monitoring_outage_reports_no_job_result() {
    shutdown_fixture("monitor-timeout");
}
