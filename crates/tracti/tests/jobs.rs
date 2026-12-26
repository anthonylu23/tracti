#![cfg(target_os = "linux")]

use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::PathBuf,
    process::{Command, Stdio},
};
use tempfile::TempDir;
use tracti_jobs::{parse_yaml, resolve};
use tracti_model::jobs::*;

const POLICY: &str =
    "[worker]\nenabled=true\npool={cpus=1, memory=134217728}\nallowed_images=['busybox']\n";
const FAKE: &str = include_str!("../../tracti-jobs/tests/common/docker.py");

struct Agent {
    dir: TempDir,
    controller: String,
    worker: String,
    real: bool,
}

impl Agent {
    fn new(real: bool) -> Self {
        let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let docker = dir.path().join("docker");
        fs::write(&docker, FAKE).unwrap();
        fs::set_permissions(docker, fs::Permissions::from_mode(0o700)).unwrap();
        symlink("/usr/bin/false", dir.path().join("nvidia-smi")).unwrap();
        let mut agent = Self {
            dir,
            controller: "owner".into(),
            worker: String::new(),
            real,
        };
        agent.write("jobs.toml", POLICY);
        let status = agent.status();
        assert!(status.capabilities.docker);
        agent.worker = status.capabilities.worker_id;
        if real {
            agent.controller = format!("tracti-test-2a-{}", agent.worker);
        }
        agent
    }

    fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }

    fn write(&self, p: &str, data: &str) {
        fs::write(self.path(p), data).unwrap();
    }

    fn cmd(&self) -> Command {
        let bin = env!("CARGO_BIN_EXE_tracti");
        let mut cmd = if self.path("limit-fds").exists() {
            let mut limited = Command::new("prlimit");
            limited.args(["--nofile=40:40", "--", bin]);
            limited
        } else {
            Command::new(bin)
        };
        cmd.env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.dir.path().display()),
            )
            .env("HOME", self.dir.path())
            .env("TRACTI_JOBS_STATE", self.path("state"))
            .env("TRACTI_JOBS_CONFIG", self.path("jobs.toml"))
            .env(
                "TRACTI_DOCKER",
                if self.real {
                    PathBuf::from("/usr/bin/docker")
                } else {
                    self.path("docker")
                },
            )
            .arg("jobs");
        if !self.real {
            cmd.env("TRACTI_TEST_JOBS_EXPIRY", self.path("expire"));
        }
        cmd
    }

    fn status(&self) -> WorkerStatus {
        let out = self.cmd().args(["worker", "--json"]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains(self.dir.path().to_str().unwrap()));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn request(&self, command: AgentCommand) -> AgentRequest {
        AgentRequest {
            protocol: JOBS_AGENT_PROTOCOL,
            request_id: 42,
            controller_id: self.controller.clone(),
            worker_id: Some(self.worker.clone()),
            command,
        }
    }

    fn run(&self, bytes: &[u8]) -> Vec<AgentResponse> {
        let mut process = self
            .cmd()
            .arg("agent")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        process.stdin.take().unwrap().write_all(bytes).unwrap();
        let out = process.wait_with_output().unwrap();
        assert!(out.status.success());
        for stream in [&out.stdout, &out.stderr] {
            assert!(!String::from_utf8_lossy(stream).contains("private-test-value"));
        }
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect()
    }

    fn call(&self, command: AgentCommand) -> AgentReply {
        let mut bytes = serde_json::to_vec(&self.request(command)).unwrap();
        bytes.push(b'\n');
        let mut replies = self.run(&bytes);
        assert_eq!(replies.len(), 1);
        let r = replies.pop().unwrap();
        assert_eq!((r.protocol, r.request_id), (JOBS_AGENT_PROTOCOL, 42));
        r.reply
    }

    fn upload(&self, bytes: &[u8]) -> String {
        let digest = hash(bytes);
        let mid = bytes.len() / 2;
        for (offset, data, last) in [(0, &bytes[..mid], false), (mid, &bytes[mid..], true)] {
            assert_eq!(
                self.call(AgentCommand::PutArtifact {
                    sha256: digest.clone(),
                    offset: offset as u64,
                    bytes: data.to_vec(),
                    last
                }),
                AgentReply::Artifact { present: last }
            );
        }
        digest
    }
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn archive() -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_ustar();
    header.set_size(5);
    header.set_mode(0o644);
    tar.append_data(&mut header, "data", &b"hello"[..]).unwrap();
    tar.into_inner().unwrap()
}

fn launch(job: u64, script: &str, artifact: Option<String>, extra: &str) -> Launch {
    let source = if artifact.is_some() {
        "worktree"
    } else {
        "none"
    };
    let mut spec = parse_yaml(&format!("name: test\nimage: busybox\nsource: {{mode: {source}}}\ncommand: [sh, -c]\nresources: {{cpus: 1, memory: 64MiB}}\n{extra}")).unwrap();
    spec.command.push(script.into());
    let resolved = resolve(&SubmitJob {
        spec,
        artifact: artifact.map(|sha256| SourceArtifact {
            sha256,
            git_commit: "abc".into(),
            dirty: false,
        }),
        context: SubmissionContext {
            transport: None,
            submitter: "worker-test".into(),
            machine: "here".into(),
            project: "test".into(),
            tags: vec![],
            session: None,
            rex_pane: None,
        },
        idempotency_key: job.to_string(),
    })
    .unwrap();
    Launch {
        attempt: AttemptId {
            job: JobId(job),
            number: 1,
        },
        resolved,
        reservation: Reservation {
            cpus: 1,
            memory: 64 << 20,
            devices: vec![],
        },
    }
}

fn docker(args: &[&str]) -> std::process::Output {
    Command::new("/usr/bin/docker")
        .arg("--host=unix:///var/run/docker.sock")
        .args(args)
        .output()
        .unwrap()
}

struct Cleanup(String, String);
impl Cleanup {
    fn list(&self) -> Vec<String> {
        let out = docker(&[
            "ps",
            "-aq",
            "--no-trunc",
            "--filter",
            &self.0,
            "--filter",
            &self.1,
        ]);
        assert!(out.status.success());
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(String::from)
            .collect()
    }
}
impl Drop for Cleanup {
    fn drop(&mut self) {
        for id in self.list() {
            let _ = docker(&["rm", "-f", "-v", &id]);
        }
    }
}

// Verify any positive attribution against the full Docker id before collection.
// An absent event or a false flag alone cannot disprove an OOM kill.
fn check_memory_kill(guard: &Cleanup, attempt: AttemptId, exit: &ExitStatus) {
    let ids = guard.list();
    assert_eq!(ids.len(), 1);
    let id = &ids[0];
    let inspect = docker(&[
        "container",
        "inspect",
        "--format",
        "{{.Id}} {{.Name}} {{.State.OOMKilled}}",
        id,
    ]);
    assert!(inspect.status.success(), "{inspect:?}");
    let state = String::from_utf8(inspect.stdout).unwrap();
    let identity = format!("{id} /{} ", attempt.container_name());
    let killed = state
        .trim()
        .strip_prefix(&identity)
        .expect("wrong container");
    match exit.oom_evidence {
        OomEvidence::Unknown => assert!(!exit.oom),
        OomEvidence::Inspect => {
            assert!(exit.oom);
            assert_eq!(killed, "true");
        }
        OomEvidence::Event => {
            assert!(exit.oom);
            let events = docker(&[
                "events",
                "--since",
                "1m",
                "--until",
                &chrono::Utc::now().to_rfc3339(),
                "--filter",
                "type=container",
                "--filter",
                &format!("container={id}"),
                "--filter",
                "event=oom",
                "--format",
                "{{.Action}} {{.Actor.ID}}",
            ]);
            let expected = format!("oom {id}");
            assert!(
                events.status.success()
                    && String::from_utf8_lossy(&events.stdout)
                        .lines()
                        .any(|line| line == expected),
                "no matching event for {id}"
            );
        }
    }
}

#[test]
fn real_docker_cpu_worker() {
    if std::env::var("TRACTI_TEST_DOCKER").as_deref() != Ok("1") {
        return;
    }
    use AgentCommand::*;
    let agent = Agent::new(true);
    let guard = Cleanup(
        format!("label=tracti.controller={}", agent.controller),
        format!("label=tracti.worker={}", agent.worker),
    );
    eprintln!("test filter {}", guard.0);
    assert!(guard.list().is_empty());
    if !docker(&["image", "inspect", "busybox"]).status.success() {
        let pull = docker(&["pull", "busybox"]);
        assert!(pull.status.success(), "{pull:?}");
    }
    assert_eq!(agent.call(Enroll), AgentReply::Enrolled);
    let archive = agent.upload(&archive());
    let meta = agent.dir.path().metadata().unwrap();
    let first = u64::from_str_radix(&agent.worker[..14], 16).unwrap();
    let ok = format!(
        r#"set -eu
test "$(id -u):$(id -g)" = "{}:{}"
grep -q '^CapEff:[[:space:]]*0000000000000000' /proc/self/status
grep -q '^NoNewPrivs:[[:space:]]*1' /proc/self/status
test "$(ls /sys/class/net)" = lo
test "$(cat /work/data)" = hello
if touch /work/new 2>/dev/null; then exit 8; fi
cp /work/data /outputs/result
printf abcdef >&2"#,
        meta.uid(),
        meta.gid()
    );
    let scripts = [
        ok.as_str(),
        "set -e; mkdir /outputs/d; touch /outputs/d/f; chmod 0500 /outputs/d; exit 17",
        r#"exec awk 'BEGIN { s="0123456789"; for (i=0;i<24;i++) s=s s; print length(s) }'"#,
        "trap 'exit 23' TERM; touch /outputs/ready; sleep 3 & wait",
        "trap '' TERM; touch /outputs/ready; exec sleep 5",
    ];
    let mut jobs = first..;
    let mut run = |i: usize| {
        let l = launch(
            jobs.next().unwrap(),
            scripts[i],
            (i == 0).then(|| archive.clone()),
            "network: none",
        );
        let attempt = l.attempt;
        let digest = l.resolved.digest.clone();
        let response = agent.call(Launch(Box::new(l)));
        assert!(
            matches!(response, AgentReply::Launched { .. }),
            "case {i} {response:?}"
        );
        // Each call starts a fresh agent process.
        let AgentReply::Inventory(inv) = agent.call(Inspect) else {
            panic!()
        };
        assert_eq!(inv.containers.len(), 1);
        assert_eq!(inv.containers[0].attempt, attempt);
        if i >= 3 {
            assert!(inv.evidence.free_memory > 0);
            assert!(
                inv.containers[0].resident.is_some(),
                "expected cgroup memory evidence"
            );
            let ready = agent.path(&format!("state/outputs/{}/ready", attempt.job.0));
            for _ in 0..50 {
                if ready.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert!(ready.exists());
            let stop = || {
                agent.call(Stop {
                    attempt,
                    digest: digest.clone(),
                    grace_period: 2,
                })
            };
            let stopped = if i == 3 {
                stop()
            } else {
                std::thread::scope(|scope| {
                    let pending = scope.spawn(stop);
                    let journal = agent.path("state/journal.json");
                    let stopping = || {
                        fs::read_to_string(&journal)
                            .unwrap()
                            .contains(r#""stopping":true"#)
                    };
                    for _ in 0..100 {
                        if stopping() {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    assert!(stopping());
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    let observed = agent.call(Inspect);
                    assert!(!pending.is_finished());
                    assert!(matches!(observed, AgentReply::Inventory(i)
                        if i.containers.len() == 1 && i.containers[0].attempt == attempt
                            && i.containers[0].exit.is_none()));
                    pending.join().unwrap()
                })
            };
            assert!(
                matches!(stopped, AgentReply::Stopped { exit: Some(_), .. }),
                "{stopped:?}"
            );
        }
        let AgentReply::Observed(c) = agent.call(Wait {
            attempt,
            timeout_ms: 5000,
        }) else {
            panic!()
        };
        assert_eq!(c.attempt, attempt);
        assert_eq!(c.name, attempt.container_name());
        assert_eq!(c.digest, digest);
        let exit = c.exit.unwrap();
        eprintln!("case {i} job {} exit evidence {exit:?}", attempt.job.0);
        if i == 2 {
            check_memory_kill(&guard, attempt, &exit);
        } else {
            assert!(!exit.oom, "case {i}: {exit:?}");
            assert_eq!(exit.oom_evidence, OomEvidence::Unknown);
        }
        assert_eq!(exit.code, [0, 17, 137, 23, 137][i]);
        if i == 1 {
            let d = agent.path(&format!("state/outputs/{}/d", attempt.job.0));
            assert_eq!(d.metadata().unwrap().mode() & 0o777, 0o500);
            assert!(d.join("f").is_file());
        }
        if i == 0 {
            assert_eq!(
                agent.call(Logs {
                    attempt,
                    offset: 2,
                    limit: 3
                }),
                AgentReply::Logs(LogChunk {
                    total: Some(6),
                    bytes: b"cde".to_vec(),
                    next_offset: 5,
                    eof: false
                })
            );
            let path = OutputPath::try_from("result".to_string()).unwrap();
            assert_eq!(
                agent.call(OutputManifest { attempt }),
                AgentReply::OutputManifest(tracti_model::jobs::OutputManifest {
                    attempt,
                    truncated: false,
                    files: vec![OutputFile {
                        path: path.clone(),
                        size: 5,
                        sha256: Some(hash(b"hello"))
                    }]
                })
            );
            assert_eq!(
                agent.call(ReadOutput {
                    attempt,
                    path,
                    offset: 1,
                    limit: 4
                }),
                AgentReply::OutputChunk(OutputChunk {
                    bytes: b"ello".to_vec(),
                    next_offset: 5,
                    eof: true
                })
            );
        }
        assert_eq!(
            agent.call(Collect { attempt, digest }),
            AgentReply::Collected
        );
        assert!(
            !agent
                .path(&format!("state/outputs/{}", attempt.job.0))
                .exists()
        );
        assert!(guard.list().is_empty());
        exit.oom
    };
    for i in 0..scripts.len() {
        if i == 2 {
            // Docker can miss both signals. Each retry has a new job id,
            // after the preceding container and its outputs were collected.
            assert!(
                (0..3).any(|_| run(i)),
                "no OOM evidence in three fresh containers"
            );
        } else {
            run(i);
        }
    }
}

impl Agent {
    fn enrolled() -> Self {
        let agent = Self::new(false);
        assert_eq!(agent.call(AgentCommand::Enroll), AgentReply::Enrolled);
        agent
    }

    fn calls(&self) -> Vec<Vec<String>> {
        fs::read_to_string(self.path("calls"))
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect()
    }

    fn send(&self, req: &AgentRequest) -> AgentReply {
        self.run(&serde_json::to_vec(req).unwrap())
            .pop()
            .unwrap()
            .reply
    }

    fn launch(&self, job: u64, extra: &str) -> AgentReply {
        self.call(AgentCommand::Launch(Box::new(launch(
            job, "true", None, extra,
        ))))
    }
}

#[test]
fn settings_and_framing_are_independent_of_usage() {
    use AgentCommand::*;
    let agent = Agent::new(false);
    fs::remove_file(agent.path("jobs.toml")).unwrap();
    assert!(!agent.status().capabilities.enabled);
    assert_eq!(
        agent.call(Enroll),
        AgentReply::Refused(PendingReason::Disabled)
    );
    for invalid in [
        "unknown=1",
        "[worker]\nstart=true",
        "[worker.pool]\nextra=1",
        "[worker.volumes.a]\npath='/secret'\nrw=true",
    ] {
        agent.write("jobs.toml", invalid);
        let out = agent.cmd().args(["worker", "--json"]).output().unwrap();
        assert!(!out.status.success() && out.stdout.is_empty());
    }
    agent.write("jobs.toml", POLICY);
    // With no jobs override, use the same directory as TRACTI_CONFIG.
    agent.write("config.toml", "this is intentionally not TOML");
    let out = agent
        .cmd()
        .env_remove("TRACTI_JOBS_CONFIG")
        .env("TRACTI_CONFIG", agent.path("config.toml"))
        .args(["worker", "--json"])
        .output()
        .unwrap();
    let status: WorkerStatus = serde_json::from_slice(&out.stdout).unwrap();
    assert!(status.capabilities.enabled);
    assert_eq!(status.capabilities.worker_id, agent.worker);
    assert_eq!(status.cpu_count, Some(8));
    assert_eq!(status.nvidia_runtime, Some(false));
    let mut wrong = agent.request(Enroll);
    wrong.worker_id = None;
    assert_eq!(
        agent.send(&wrong),
        AgentReply::Refused(PendingReason::ProtocolMismatch)
    );
    wrong.worker_id = Some("replacement".into());
    assert_eq!(
        agent.send(&wrong),
        AgentReply::Refused(PendingReason::ProtocolMismatch)
    );
    let mut frames = vec![b' '; MAX_FRAME_BYTES + 10];
    frames.extend_from_slice(b"{}\n{bad}\n");
    for command in [Hello, Enroll, Inspect] {
        let request = agent.request(command);
        frames.extend(serde_json::to_vec(&request).unwrap());
        frames.push(b'\n');
    }
    let replies = agent.run(&frames);
    assert_eq!(replies.len(), 5);
    assert_eq!(replies[0].reply, AgentReply::Invalid);
    assert_eq!(replies[1].reply, AgentReply::Invalid);
    assert!(matches!(replies[2].reply, AgentReply::Hello(_)));
    assert_eq!(replies[3].reply, AgentReply::Enrolled);
    assert!(matches!(replies[4].reply, AgentReply::Inventory(_)));
    let mut wrong = agent.request(Inspect);
    wrong.controller_id = "different".into();
    assert_eq!(
        agent.send(&wrong),
        AgentReply::Refused(PendingReason::ControllerMismatch)
    );
    assert_eq!(agent.status().controller_id.as_deref(), Some("owner"));
}

#[test]
fn exact_create_argv_private_store_and_contained_outputs() {
    use AgentCommand::*;
    let a = Agent::enrolled();
    let data = a.path("dataset");
    fs::create_dir(&data).unwrap();
    let alias = a.path("alias");
    symlink(&data, &alias).unwrap();
    a.write(
        "jobs.toml",
        &format!(
            "{POLICY}[worker.volumes.samples]\npath='{}'\nread_only=false",
            alias.display()
        ),
    );
    assert_eq!(a.status().capabilities.volumes.get("samples"), Some(&false));
    let extra = "volumes: [{name: samples, target: /data}, {name: samples, target: /cache, read_only: false}]\noutputs: /results\nsecrets: [HF_TOKEN]\nenv: {A: b}";
    let store = a.path("state/secrets.toml");
    a.write("state/secrets.toml", "HF_TOKEN = 'private-test-value'");
    for (n, mode) in [(1, 0o640), (2, 0o400)] {
        fs::set_permissions(&store, fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(
            a.launch(n, extra),
            AgentReply::Refused(PendingReason::Policy)
        );
    }
    fs::set_permissions(&store, fs::Permissions::from_mode(0o600)).unwrap();
    let hash = a.upload(&archive());
    let l = launch(3, "--privileged", Some(hash.clone()), extra);
    let digest = l.resolved.digest.clone();
    let attempt = l.attempt;
    assert!(matches!(
        a.call(Launch(Box::new(l))),
        AgentReply::Launched { .. }
    ));
    assert!(a.path("received").exists());
    let meta = a.dir.path().metadata().unwrap();
    let root = a.path("state");
    let root = root.to_str().unwrap();
    let calls = a.calls();
    let created: Vec<_> = calls.iter().filter(|v| v[2] == "create").collect();
    assert_eq!(created.len(), 1);
    assert_eq!(
        *created[0],
        [
            "--host=unix:///var/run/docker.sock",
            &format!("--config={root}/docker"),
            "create",
            "--pull=never",
            "--runtime=runc",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--init",
            "--pids-limit=256",
            "--ipc=private",
            "--cgroupns=private",
            "--restart=no",
            "--rm=false",
            "--log-driver=json-file",
            "--log-opt=max-size=50m",
            "--log-opt=max-file=3",
            "--name=tracti-3-a1",
            &format!("--user={}:{}", meta.uid(), meta.gid()),
            "--memory=67108864",
            "--memory-swap=67108864",
            "--shm-size=16777216",
            "--cpus=1",
            "--network=bridge",
            &format!("--label=tracti.worker={}", a.worker),
            "--label=tracti.controller=owner",
            "--label=tracti.job=3",
            "--label=tracti.attempt=1",
            &format!("--label=tracti.digest={digest}"),
            "--workdir=/work",
            &format!(
                "--mount=type=bind,src={},dst=/cache,bind-recursive=disabled",
                data.display()
            ),
            &format!(
                "--mount=type=bind,src={},dst=/data,bind-recursive=disabled,readonly",
                data.display()
            ),
            &format!("--mount=type=bind,src={root}/outputs/3,dst=/results,bind-recursive=disabled"),
            &format!(
                "--mount=type=bind,src={root}/artifacts/{hash},dst=/work,bind-recursive=disabled,readonly"
            ),
            "-e",
            "A=b",
            "-e",
            "HF_TOKEN",
            "--",
            "busybox",
            "sh",
            "-c",
            "--privileged"
        ]
    );
    for path in ["calls", "state/journal.json"] {
        assert!(
            !fs::read_to_string(a.path(path))
                .unwrap()
                .contains("private-test-value")
        );
    }
    let cid = format!("{:056x}00000001", 3);
    a.write(&format!("{cid}.log"), "abc-private-test-value");
    assert!(matches!(
        a.call(Logs {
            attempt,
            offset: 5,
            limit: 3
        }),
        AgentReply::SecretWithheld
    ));
    symlink(&store, a.path("state/outputs/3/leak")).unwrap();
    symlink(a.path("state"), a.path("state/outputs/3/up")).unwrap();
    for path in ["leak", "up/secrets.toml"] {
        assert_eq!(
            a.call(ReadOutput {
                attempt,
                path: OutputPath::try_from(path.to_string()).unwrap(),
                offset: 0,
                limit: 32
            }),
            AgentReply::NotFound
        );
    }
    assert!(matches!(
        a.call(OutputManifest { attempt }),
        AgentReply::Refused(_)
    ));
    // An old log must not become readable with a replacement store.
    fs::remove_file(store).unwrap();
    a.write("state/secrets.toml", "HF_TOKEN = 'rotated'");
    fs::set_permissions(
        a.path("state/secrets.toml"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    assert_eq!(
        a.call(Logs {
            attempt,
            offset: 0,
            limit: 64
        }),
        AgentReply::Refused(PendingReason::Policy)
    );
}

#[test]
fn denied_mount_sources_and_csv_fields_never_reach_docker() {
    let a = Agent::enrolled();
    for dir in [".ssh", ".ssh/sub", ".config", "safe"] {
        fs::create_dir(a.path(dir)).unwrap();
    }
    for (i, dir) in [".ssh", ".ssh/sub", ".config", "state", ""]
        .into_iter()
        .enumerate()
    {
        let link = a.path(&format!("link{i}"));
        symlink(a.path(dir), &link).unwrap();
        a.write(
            "jobs.toml",
            &format!("{POLICY}[worker.volumes.v]\npath='{}'", link.display()),
        );
        assert_eq!(
            a.launch(i as u64, "volumes: [{name: v, target: /data}]"),
            AgentReply::Refused(PendingReason::Policy)
        );
    }
    a.write(
        "jobs.toml",
        &format!(
            "{POLICY}[worker.volumes.v]\npath='{}'",
            a.path("safe").display()
        ),
    );
    for (i, extra) in [
        "volumes: [{name: v, target: /data, read_only: false}]",
        "volumes: [{name: u, target: /data}]",
        "outputs: '/out,src=/other'",
        "volumes: [{name: v, target: '/data,rw'}]",
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            a.launch(i as u64 + 10, extra),
            AgentReply::Refused(PendingReason::Policy)
        );
    }
    assert!(!a.calls().iter().any(|v| v[2] == "create"));
}

#[test]
fn separate_processes_share_reservations_and_fences() {
    use AgentCommand::*;
    let agent = Agent::enrolled();
    let barrier = std::sync::Barrier::new(4);
    let results = std::thread::scope(|scope| {
        let tasks: Vec<_> = (1..=4)
            .map(|job| {
                let agent = &agent;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    (job, agent.launch(job, ""))
                })
            })
            .collect();
        tasks
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect::<Vec<_>>()
    });
    let mut winner = None;
    for (job, reply) in &results {
        match reply {
            AgentReply::Launched { container, .. } => assert!(winner.replace(container).is_none()),
            AgentReply::Refused(PendingReason::CpuPool) => {}
            _ => panic!("unexpected {job} {reply:?}"),
        }
    }
    let c = winner.unwrap();
    assert!(matches!(
        agent.call(Stop {
            attempt: c.attempt,
            digest: c.digest.clone(),
            grace_period: 3
        }),
        AgentReply::Stopped { .. }
    ));
    for (job, _) in results.iter().filter(|(job, _)| *job != c.attempt.job.0) {
        assert_eq!(
            agent.launch(*job, ""),
            AgentReply::Refused(PendingReason::InventoryConflict)
        );
    }
    let late = launch(9, "true", None, "");
    assert!(matches!(
        agent.call(Fence {
            attempt: late.attempt,
            digest: late.resolved.digest.clone(),
            grace_period: 0
        }),
        AgentReply::Fenced { exit: None, .. }
    ));
    assert_eq!(
        agent.call(Launch(Box::new(late))),
        AgentReply::Refused(PendingReason::InventoryConflict)
    );
    assert_eq!(agent.calls().iter().filter(|v| v[2] == "start").count(), 1);
}

#[test]
fn foreign_containers_never_become_operands() {
    use AgentCommand::*;
    let agent = Agent::enrolled();
    let id = "f".repeat(64);
    for (i, labels) in [
        serde_json::json!({}),
        serde_json::json!({"tracti.worker":"other","tracti.controller":"owner"}),
        serde_json::json!({"tracti.worker":agent.worker,"tracti.controller":"elsewhere"}),
    ]
    .into_iter()
    .enumerate()
    {
        agent.write(
            &format!("{i}.container"),
            &serde_json::json!([id, "/tracti-1-a1", labels, {}, []]).to_string(),
        );
    }
    let l = launch(1, "true", None, "");
    let attempt = l.attempt;
    let digest = l.resolved.digest;
    assert!(matches!(agent.call(Inspect),AgentReply::Inventory(inv) if inv.containers.is_empty()));
    assert_eq!(
        agent.call(Collect {
            attempt,
            digest: digest.clone()
        }),
        AgentReply::NotFound
    );
    assert!(matches!(
        agent.call(Stop {
            attempt,
            digest,
            grace_period: 1
        }),
        AgentReply::Stopped { exit: None, .. }
    ));
    agent.write("fault", "bad-filter");
    assert!(matches!(agent.call(Inspect), AgentReply::Refused(_)));
    for args in agent.calls() {
        assert!(matches!(args[2].as_str(), "ps" | "info"));
        assert!(!args.contains(&id));
    }
}

#[test]
fn cli_errors_keep_ambiguous_attempts_fenced_and_recover_collection() {
    use AgentCommand::*;
    for fault in ["create-error", "start-error", "lost-create", "lost-start"] {
        let a = Agent::enrolled();
        a.write("fault", fault);
        assert_eq!(
            a.launch(1, ""),
            AgentReply::Refused(PendingReason::Unreachable)
        );
        let AgentReply::Inventory(inv) = a.call(Inspect) else {
            panic!()
        };
        if fault == "create-error" {
            assert!(inv.containers.is_empty());
            assert_eq!(
                a.launch(1, ""),
                AgentReply::Refused(PendingReason::InventoryConflict)
            );
            assert_eq!(a.launch(2, ""), AgentReply::Refused(PendingReason::CpuPool));
        } else {
            let c = &inv.containers[0];
            assert_eq!(c.started_at.is_some(), fault == "lost-start");
            assert!(matches!(a.launch(1, ""), AgentReply::Launched { .. }));
            a.write("fault", "bad-inspect");
            let stop = Stop {
                attempt: c.attempt,
                digest: c.digest.clone(),
                grace_period: 1,
            };
            assert!(matches!(a.call(stop.clone()), AgentReply::Refused(_)));
            assert!(!a.calls().iter().any(|v| v[2] == "stop" || v[2] == "rm"));
            a.write("fault", "");
            assert!(matches!(a.call(stop), AgentReply::Stopped { .. }));
            if fault == "lost-start" {
                let collect = Collect {
                    attempt: c.attempt,
                    digest: c.digest.clone(),
                };
                a.write("fault", "lost-remove");
                assert!(matches!(a.call(collect.clone()), AgentReply::Refused(_)));
                assert_eq!(a.call(collect.clone()), AgentReply::Collected);
                assert_eq!(a.call(collect), AgentReply::Collected);
            }
        }
        assert_eq!(a.calls().iter().filter(|v| v[2] == "create").count(), 1);
        assert_eq!(
            a.calls().iter().filter(|v| v[2] == "start").count(),
            usize::from(matches!(fault, "lost-start" | "start-error"))
        );
        assert_eq!(
            fs::read_to_string(a.path("starts"))
                .unwrap_or_default()
                .lines()
                .count(),
            usize::from(fault == "lost-start")
        );
    }
}

#[test]
fn rejected_archives_never_enter_the_cache() {
    use AgentCommand::*;
    let agent = Agent::enrolled();
    let put = |bytes: Vec<u8>, offset| {
        let sha256 = hash(&bytes);
        let reply = agent.call(PutArtifact {
            sha256: sha256.clone(),
            offset,
            bytes,
            last: true,
        });
        assert_eq!(reply, AgentReply::Invalid);
        assert_eq!(
            agent.call(HasArtifact { sha256 }),
            AgentReply::Artifact { present: false }
        );
    };
    put(archive(), 10);
    put(vec![0; 512], 0);
    let mut trailing = archive();
    trailing.extend(archive());
    put(trailing, 0);
    for (path, kind, size) in [
        ("/absolute", b'0', 0),
        ("../escape", b'0', 0),
        ("sub/../escape", b'0', 0),
        ("file", b'2', 0),
        ("hard", b'1', 0),
        ("device", b'3', 0),
        ("fifo", b'6', 0),
        ("sparse", b'S', 0),
        ("pax", b'x', 0),
        ("long", b'L', 0),
        ("long-link", b'K', 0),
        ("global", b'g', 0),
        ("short", b'0', 4096),
        ("huge", b'0', MAX_ARTIFACT_BYTES + 1),
    ] {
        let mut h = tar::Header::new_ustar();
        h.set_entry_type(tar::EntryType::new(kind));
        h.set_mode(0o644);
        h.set_size(size);
        h.as_mut_bytes()[..path.len()].copy_from_slice(path.as_bytes());
        if matches!(kind, b'1' | b'2') {
            h.set_link_name("../escape").unwrap();
        }
        h.set_cksum();
        let mut bytes = h.as_bytes().to_vec();
        bytes.resize(1536, 0);
        put(bytes, 0);
    }
    for name in ["data", "data/nested", &["d"; 65].join("/")] {
        let mut h = tar::Header::new_ustar();
        h.set_size(0);
        h.set_mode(0o600);
        h.set_path(name).unwrap();
        h.set_cksum();
        let mut bytes = archive()[..1024].to_vec();
        bytes.extend_from_slice(h.as_bytes());
        bytes.resize(2560, 0);
        put(bytes, 0);
    }
    assert!(!agent.path("state/artifacts/escape").exists());
    let digest = agent.upload(&archive());
    assert_eq!(
        fs::read(agent.path(&format!("state/artifacts/{digest}/data"))).unwrap(),
        b"hello"
    );
}

#[test]
fn burst_has_weight_without_quota_and_no_unrequested_mounts() {
    let a = Agent::enrolled();
    let mut l = launch(1, "true", None, "network: none");
    l.resolved.spec.resources.burst = true;
    l.resolved.spec.resources.shm = Some(8 << 20);
    l.resolved.digest =
        hash(&serde_json::to_vec(&(&l.resolved.spec, &l.resolved.artifact)).unwrap());
    assert!(matches!(
        a.call(AgentCommand::Launch(Box::new(l))),
        AgentReply::Launched { .. }
    ));
    let args = a.calls().into_iter().find(|v| v[2] == "create").unwrap();
    for arg in ["--cpu-shares=1024", "--network=none", "--shm-size=8388608"] {
        assert!(args.iter().any(|s| s == arg));
    }
    assert!(!args.iter().any(|s| s.starts_with("--cpus=")));
    assert_eq!(args.iter().filter(|s| s.starts_with("--mount=")).count(), 1);
}

#[test]
fn synthetic_nvidia_findings_are_separate_from_placement() {
    let agent = Agent::new(false);
    let path = agent.path("nvidia-smi");
    fs::remove_file(&path).unwrap();
    agent.write(
        "nvidia-smi",
        r#"#!/bin/sh
case "$1" in
    --query-gpu=uuid,memory.total,memory.free,name) printf 'GPU-A, 4096, 3072, Synthetic A\nGPU-B, 2048, [N/A]\n' ;;
    --query-compute-apps=gpu_uuid) printf ' \nGPU-A\n\n' ;;
    *) exit 1 ;;
esac
"#,
    );
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    let status = agent.status();
    let d = &status.evidence.devices;
    assert_eq!(d.len(), 2);
    assert_eq!(d[0].uuid, "GPU-A");
    assert_eq!(d[0].name.as_deref(), Some("Synthetic A"));
    assert_eq!(d[0].nvidia_runtime, Some(false));
    assert_eq!(d[0].total_vram, Some(4096 << 20));
    assert_eq!(d[0].free_vram, Some(3072 << 20));
    assert_eq!(d[0].outside_cuda, Some(true));
    assert_eq!(d[1].outside_cuda, Some(false));
    assert_eq!(d[1].free_vram, None);
    assert!(status.capabilities.gpu_devices.is_empty());
}

fn job(attempt: u32, extra: &str) -> Launch {
    let mut l = launch(1, "true", None, extra);
    l.attempt.number = attempt;
    l
}

fn run_job(a: &Agent, l: &Launch) {
    let reply = a.call(AgentCommand::Launch(Box::new(l.clone())));
    assert!(matches!(reply, AgentReply::Launched { .. }), "{reply:?}");
}

#[test]
fn manifest_caps_hashes_and_reports_truncation_without_fd_fanout() {
    let a = Agent::enrolled();
    let l = job(1, "");
    run_job(&a, &l);
    let root = a.path("state/outputs/1");
    let list = || {
        let result = a.call(AgentCommand::OutputManifest { attempt: l.attempt });
        serde_json::to_value(result).unwrap()["output_manifest"].clone()
    };
    // Exercise the per-file limit while the entire call budget is available.
    fs::File::create(root.join("file5"))
        .unwrap()
        .set_len(9 << 20)
        .unwrap();
    assert!(list()["files"][0].get("sha256").is_none());
    for i in 0..5 {
        fs::File::create(root.join(format!("file{i}")))
            .unwrap()
            .set_len(8 << 20)
            .unwrap();
    }
    let m = list();
    let entries = m["files"].as_array().unwrap();
    assert_eq!(entries.len(), 6);
    assert!(entries[5]["sha256"].is_null());
    assert_eq!(
        entries.iter().filter(|f| f["sha256"].is_string()).count(),
        4
    );
    assert_eq!(m["truncated"], false);
    a.write("limit-fds", "");
    for i in 0..4200 {
        fs::create_dir(root.join(i.to_string())).unwrap();
    }
    assert_eq!(list()["truncated"], true);
}

fn collect(l: &Launch) -> AgentCommand {
    AgentCommand::Collect {
        attempt: l.attempt,
        digest: l.resolved.digest.clone(),
    }
}

#[test]
fn collection_repairs_closed_directories_without_following_links() {
    let a = Agent::enrolled();
    a.write("fault", "exit:0");
    let l = job(1, "");
    run_job(&a, &l);
    let root = a.path("state/outputs/1");
    fs::create_dir(root.join("locked")).unwrap();
    a.write("state/outputs/1/locked/file", "data");
    a.write("outside", "safe");
    symlink(a.path("outside"), root.join("locked/link")).unwrap();
    fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o500)).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o000)).unwrap();
    let result = a.call(collect(&l));
    if root.exists() {
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        if root.join("locked").exists() {
            fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    assert_eq!(result, AgentReply::Collected);
    assert!(!root.exists());
    assert_eq!(fs::read(a.path("outside")).unwrap(), b"safe");
}

#[test]
fn failed_cleanup_is_distinct_and_can_be_retried() {
    let a = Agent::enrolled();
    a.write("fault", "exit:0");
    let l = job(1, "");
    run_job(&a, &l);
    fs::remove_dir(a.path("state/outputs/1")).unwrap();
    a.write("state/outputs/1", "unexpected regular file");
    assert!(
        serde_json::to_value(a.call(collect(&l)))
            .unwrap()
            .get("output_cleanup_failed")
            .is_some()
    );
    assert!(
        fs::read_to_string(a.path("state/journal.json"))
            .unwrap()
            .contains("CleanupFailed")
    );
    fs::remove_file(a.path("state/outputs/1")).unwrap();
    assert_eq!(a.call(collect(&l)), AgentReply::Collected);
}

fn store(a: &Agent, data: &str) {
    a.write("state/secrets.toml", data);
    fs::set_permissions(
        a.path("state/secrets.toml"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
}

fn read(l: &Launch, path: &str, offset: u64, limit: u32) -> AgentCommand {
    AgentCommand::ReadOutput {
        attempt: l.attempt,
        path: OutputPath::try_from(path.to_string()).unwrap(),
        offset,
        limit,
    }
}

#[test]
fn shared_tree_requires_all_writer_store_versions_even_after_collection() {
    let a = Agent::enrolled();
    a.write("fault", "exit:0");
    store(&a, "HF_TOKEN='private-test-value'");
    let one = job(1, "secrets: [HF_TOKEN]");
    run_job(&a, &one);
    a.write("state/outputs/1/result", "private-test-value");
    fs::rename(a.path("state/secrets.toml"), a.path("old")).unwrap();
    store(&a, "HF_TOKEN='private-test-value'");
    let two = job(2, "secrets: [HF_TOKEN]");
    run_job(&a, &two);
    assert_eq!(a.call(collect(&one)), AgentReply::Collected);
    for cmd in [
        read(&two, "result", 0, 1),
        AgentCommand::OutputManifest {
            attempt: two.attempt,
        },
        AgentCommand::Logs {
            attempt: two.attempt,
            offset: 0,
            limit: 1,
        },
    ] {
        assert_eq!(a.call(cmd), AgentReply::Refused(PendingReason::Policy));
    }
}

#[test]
fn older_writer_names_still_screen_a_shared_tree() {
    let a = Agent::enrolled();
    a.write("fault", "exit:0");
    store(&a, "FIRST='value-one'\nSECOND='value-two'");
    let one = job(1, "secrets: [FIRST]");
    let two = job(2, "secrets: [FIRST]");
    run_job(&a, &one);
    run_job(&a, &two);
    // Simulate retained state from a worker that admitted disjoint name sets.
    let path = a.path("state/journal.json");
    let mut journal: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    journal["attempts"][two.attempt.container_name()]["Accepted"]["secrets"] =
        serde_json::json!(["SECOND"]);
    fs::write(path, serde_json::to_vec(&journal).unwrap()).unwrap();
    assert_eq!(a.call(collect(&one)), AgentReply::Collected);
    for value in ["value-one", "value-two"] {
        a.write("state/outputs/1/result", value);
        a.write(&format!("{:056x}00000002.log", 1), value);
        for cmd in [
            read(&two, "result", 3, 1),
            AgentCommand::Logs {
                attempt: two.attempt,
                offset: 3,
                limit: 1,
            },
        ] {
            assert!(matches!(a.call(cmd), AgentReply::SecretWithheld));
        }
    }
    a.write("state/outputs/1/result", "safe");
    assert!(
        matches!(a.call(read(&two,"result",0,4)), AgentReply::OutputChunk(c) if c.bytes == b"safe")
    );
}

#[test]
fn output_io_failure_is_not_a_terminal_policy_decision() {
    let a = Agent::enrolled();
    a.write("state/outputs", "no directory");
    assert_eq!(
        a.launch(1, ""),
        AgentReply::Refused(PendingReason::Unreachable)
    );
    assert!(!a.calls().iter().any(|v| v[2] == "create"));
}

#[test]
fn observed_natural_exit_releases_capacity_even_if_removed_externally() {
    for fast in [false, true] {
        let a = Agent::enrolled();
        if fast {
            a.write("fault", "exit:0");
        }
        let l = job(1, "");
        run_job(&a, &l);
        let path = a.path(&format!("{:056x}00000001.container", 1));
        if !fast {
            let mut value: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            value[3]["Status"] = "exited".into();
            value[3]["FinishedAt"] = "2026-12-20T00:00:01Z".into();
            fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
            assert!(matches!(a.call(AgentCommand::Inspect),
                AgentReply::Inventory(i) if i.containers[0].exit.is_some()));
        }
        fs::remove_file(path).unwrap();
        a.write("state/outputs/1/result", "retained");
        assert_eq!(a.call(collect(&l)), AgentReply::Collected);
        assert!(!a.path("state/outputs/1").exists());
        assert!(!a.path("state/job-1.lock").exists());
        assert_eq!(a.call(collect(&l)), AgentReply::Collected);
        assert!(!a.path("state/job-1.lock").exists());
        assert!(matches!(a.launch(2, ""), AgentReply::Launched { .. }));
    }
}

#[test]
fn unconfirmed_docker_state_does_not_disable_other_jobs() {
    use AgentCommand::*;
    for status in ["dead", "removing"] {
        let a = Agent::enrolled();
        a.write("jobs.toml", &POLICY.replace("cpus=1", "cpus=2"));
        let l = job(1, "");
        run_job(&a, &l);
        let path = a.path(&format!("{:056x}00000001.container", 1));
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value[3]["Status"] = status.into();
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        let inv = serde_json::to_value(a.call(Inspect)).unwrap();
        assert_eq!(
            inv["inventory"]["containers"][0]["unconfirmed_status"],
            status
        );
        assert!(matches!(a.launch(2, ""), AgentReply::Launched { .. }));
        if status == "dead" {
            assert_eq!(a.call(collect(&l)), AgentReply::Collected);
        } else {
            assert!(matches!(
                a.call(Fence {
                    attempt: l.attempt,
                    digest: l.resolved.digest,
                    grace_period: 0
                }),
                AgentReply::Fenced { .. }
            ));
        }
        assert!(!path.exists());
    }
}

#[test]
fn slow_stop_fences_replay_but_does_not_block_other_agents() {
    use AgentCommand::*;
    let a = Agent::enrolled();
    let l = job(1, "");
    run_job(&a, &l);
    a.write("jobs.toml", &POLICY.replace("cpus=1", "cpus=2"));
    a.write("fault", "pause-stop");
    std::thread::scope(|s| {
        let stop = s.spawn(|| {
            a.call(Stop {
                attempt: l.attempt,
                digest: l.resolved.digest.clone(),
                grace_period: 3,
            })
        });
        for _ in 0..200 {
            if a.path("waiting").exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(a.path("waiting").exists());
        let replay = a.launch(1, "");
        let inventory = a.call(Inspect);
        let second = a.launch(2, "");
        let blocked = stop.is_finished();
        a.write("resume", "");
        assert!(matches!(stop.join().unwrap(), AgentReply::Stopped { .. }));
        assert!(!blocked);
        assert!(matches!(second, AgentReply::Launched { .. }));
        assert!(matches!(a.call(Inspect), AgentReply::Inventory(i) if i.containers.len() == 2));
        assert_eq!(
            replay,
            AgentReply::Refused(PendingReason::InventoryConflict)
        );
        assert!(matches!(inventory,AgentReply::Inventory(i) if i.containers[0].exit.is_none()));
    });
}

#[test]
fn reads_and_probes_neither_hold_nor_inherit_launch_lock() {
    let a = Agent::enrolled();
    let l = job(1, "");
    run_job(&a, &l);
    a.write("observe-lock", "");
    a.status();
    a.call(AgentCommand::Inspect);
    a.call(AgentCommand::Logs {
        attempt: l.attempt,
        offset: 0,
        limit: 10,
    });
    for line in fs::read_to_string(a.path("locks")).unwrap().lines() {
        assert!(line.ends_with("False /dev/null"), "{line}");
    }
}

#[test]
fn gpu_probe_deadline_gives_no_evidence() {
    let a = Agent::new(false);
    let path = a.path("nvidia-smi");
    fs::remove_file(&path).unwrap();
    a.write(
        "nvidia-smi",
        "#!/usr/bin/python3
from pathlib import Path
import time
Path(__file__).with_name('expire').touch()
time.sleep(30)
print('GPU-late, 128, 64')
",
    );
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(a.status().evidence.devices.is_empty());
    assert!(a.path("expire").exists());
}

#[test]
fn interrupted_fence_keeps_its_intent_until_retried() {
    let a = Agent::enrolled();
    let l = job(1, "");
    run_job(&a, &l);
    a.write("fault", "stop-error");
    let fence = AgentCommand::Fence {
        attempt: l.attempt,
        digest: l.resolved.digest.clone(),
        grace_period: 1,
    };
    assert_eq!(
        a.call(fence.clone()),
        AgentReply::Refused(PendingReason::Unreachable)
    );
    assert_eq!(
        a.launch(1, ""),
        AgentReply::Refused(PendingReason::InventoryConflict)
    );
    assert_eq!(
        a.call(AgentCommand::Launch(Box::new(job(2, "")))),
        AgentReply::Refused(PendingReason::InventoryConflict)
    );
    assert!(matches!(
        a.call(fence),
        AgentReply::Fenced { exit: Some(_), .. }
    ));
    run_job(&a, &job(3, ""));
}

#[test]
fn blocked_artifact_digest_leaves_other_uploads_and_inspection_free() {
    let a = Agent::enrolled();
    let bytes = archive();
    let digest = hash(&bytes);
    fs::create_dir(a.path("state/artifacts")).unwrap();
    let lock = fs::File::create(a.path(&format!("state/artifacts/{digest}.lock"))).unwrap();
    lock.lock().unwrap();
    std::thread::scope(|scope| {
        let first = scope.spawn(|| a.upload(&bytes));
        std::thread::sleep(std::time::Duration::from_millis(100));
        let (tx, rx) = std::sync::mpsc::channel();
        let agent = &a;
        scope.spawn(move || {
            let other = agent.upload(&[0; 1024]);
            tx.send((other, agent.call(AgentCommand::Inspect))).unwrap();
        });
        let independent = rx.recv_timeout(std::time::Duration::from_secs(3));
        let finished_early = first.is_finished();
        lock.unlock().unwrap();
        assert!(!finished_early);
        let (other, reply) = independent.unwrap();
        assert_ne!(other, digest);
        assert!(matches!(reply, AgentReply::Inventory(_)));
        assert_eq!(first.join().unwrap(), digest);
    });
}

#[test]
fn secret_windows_touch_only_requested_bytes_and_cover_names() {
    let a = Agent::enrolled();
    store(&a, "SHORT='abc'\nLONG='01234567890123456789'");
    let l = job(1, "secrets: [SHORT,LONG]");
    run_job(&a, &l);
    a.write("state/outputs/1/result", "xxabcyy");
    a.write(&format!("{:056x}00000001.log", 1), "xxabcyy");
    for (offset, n) in [(0, 2), (5, 2), (7, 1)] {
        assert!(matches!(
            a.call(read(&l, "result", offset, n)),
            AgentReply::OutputChunk(_)
        ));
        assert!(matches!(
            a.call(AgentCommand::Logs {
                attempt: l.attempt,
                offset,
                limit: n
            }),
            AgentReply::Logs(LogChunk { total: None, .. })
        ));
    }
    for offset in 2..5 {
        assert!(matches!(
            a.call(read(&l, "result", offset, 1)),
            AgentReply::SecretWithheld
        ));
    }
    a.write("state/outputs/1/abc", "x");
    assert!(matches!(
        a.call(AgentCommand::OutputManifest { attempt: l.attempt }),
        AgentReply::SecretWithheld
    ));
}

#[test]
fn dangerous_secret_names_never_enter_create() {
    let a = Agent::enrolled();
    for (i, key) in [
        "PATH",
        "HOME",
        "DOCKER_HOST",
        "LD_PRELOAD",
        "GCONV_PATH",
        "GLIBC_TUNABLES",
        "LOCPATH",
        "NLSPATH",
        "HOSTALIASES",
        "MALLOC_TRACE",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
    ]
    .into_iter()
    .enumerate()
    {
        store(&a, &format!("{key}='private-test-value'"));
        assert_eq!(
            a.launch(1 + i as u64, &format!("secrets: [{key}]")),
            AgentReply::Refused(PendingReason::Policy),
            "{key}"
        );
    }
    assert!(a.calls().iter().all(|v| v[2] != "create"));
}

#[test]
fn fifo_and_hard_link_are_not_output_files() {
    let a = Agent::enrolled();
    let l = job(1, "");
    run_job(&a, &l);
    let dest = a.path("state/outputs/1/x");
    a.write("outside", "private");
    fs::hard_link(a.path("outside"), &dest).unwrap();
    for i in 0..2 {
        if i == 1 {
            assert!(
                Command::new("mkfifo")
                    .arg(&dest)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        assert_eq!(a.call(read(&l, "x", 0, 8)), AgentReply::NotFound);
        assert!(matches!(
            a.call(AgentCommand::OutputManifest { attempt: l.attempt }),
            AgentReply::Refused(_)
        ));
        fs::remove_file(&dest).unwrap();
    }
}

#[test]
fn canonical_home_is_protected_before_ssh_exists() {
    let a = Agent::enrolled();
    let home = a.path("real");
    fs::create_dir(&home).unwrap();
    symlink(&home, a.path("alias")).unwrap();
    a.write(
        "jobs.toml",
        &format!("{POLICY}[worker.volumes.v]\npath='{}'", home.display()),
    );
    let req = a.request(AgentCommand::Launch(Box::new(job(
        1,
        "volumes: [{name: v, target: /v}]",
    ))));
    let mut child = a
        .cmd()
        .env("HOME", a.path("alias"))
        .arg("agent")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    serde_json::to_writer(child.stdin.take().unwrap(), &req).unwrap();
    let reply: AgentResponse =
        serde_json::from_slice(&child.wait_with_output().unwrap().stdout).unwrap();
    assert_eq!(reply.reply, AgentReply::Refused(PendingReason::Policy));
}

#[test]
fn worker_requires_exact_directory_mode() {
    let a = Agent::new(false);
    for mode in [0o1700, 0o2700, 0o500] {
        fs::set_permissions(a.path("state"), fs::Permissions::from_mode(mode)).unwrap();
        let out = a.cmd().args(["worker", "--json"]).output().unwrap();
        assert!(!out.status.success(), "accepted mode {mode:o}");
    }
}

#[test]
fn worker_provisions_under_restrictive_umask() {
    let a = Agent::new(false);
    let cmd = a.cmd();
    let worker = Command::new("/bin/sh")
        .args([
            "-c",
            r#"umask 0777; exec "$0" jobs worker --json"#,
            env!("CARGO_BIN_EXE_tracti"),
        ])
        .env_clear()
        .envs(cmd.get_envs().map(|(k, v)| (k, v.unwrap())))
        .env("TRACTI_JOBS_STATE", a.path("new/worker"))
        .output()
        .unwrap();
    assert!(worker.status.success());
    assert!(
        fs::File::options()
            .read(true)
            .write(true)
            .open(a.path("new/worker/launch.lock"))
            .is_ok()
    );
    for dir in ["new", "new/worker"] {
        assert_eq!(a.path(dir).metadata().unwrap().mode() & 0o7777, 0o700);
    }
    assert_eq!(
        a.path("new/worker/journal.json").metadata().unwrap().mode() & 0o7777,
        0o600
    );
}

#[test]
fn worker_journal_is_private() {
    let a = Agent::new(false);
    let journal = a.path("state/journal.json");
    assert_eq!(journal.metadata().unwrap().mode() & 0o7777, 0o600);
}

#[test]
fn worker_refuses_unversioned_and_unknown_journals() {
    let a = Agent::enrolled();
    let path = a.path("state/journal.json");
    let original: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for version in [None, Some(999)] {
        let mut changed = original.clone();
        changed.as_object_mut().unwrap().remove("version");
        if let Some(v) = version {
            changed["version"] = v.into();
        }
        let bytes = serde_json::to_vec(&changed).unwrap();
        fs::write(&path, &bytes).unwrap();
        assert_eq!(
            a.call(AgentCommand::Inspect),
            AgentReply::Refused(PendingReason::Unreachable)
        );
        assert!(
            !a.cmd()
                .args(["worker", "--json"])
                .output()
                .unwrap()
                .status
                .success()
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
    assert_eq!(original["version"], 1);
}

#[test]
fn confirmed_exit_frees_the_pool_during_container_removal() {
    launch_during_collection("rm");
}

#[test]
fn confirmed_exit_frees_the_pool_during_output_cleanup() {
    launch_during_collection("cleanup");
}

fn finish_for_collection(a: &Agent, confirmed: bool) -> (Launch, PathBuf) {
    let l = job(1, "");
    run_job(a, &l);
    let path = a.path(&format!("{:056x}00000001.container", 1));
    let mut row: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    // The same timestamp on a dead container is only partial history.
    row[3]["Status"] = if confirmed { "exited" } else { "dead" }.into();
    row[3]["FinishedAt"] = "2026-12-20T00:00:01Z".into();
    fs::write(&path, serde_json::to_vec(&row).unwrap()).unwrap();
    (l, path)
}

fn assert_pool_available(reply: AgentReply, available: bool) {
    if available {
        assert!(matches!(reply, AgentReply::Launched { .. }), "{reply:?}");
    } else {
        assert_eq!(reply, AgentReply::Refused(PendingReason::CpuPool));
    }
}

fn launch_during_collection(stage: &str) {
    use std::time::{Duration, Instant};
    for confirmed in [false, true] {
        let a = Agent::enrolled();
        a.write("jobs.toml", &POLICY.replace("134217728", "67108864"));
        let (l, path) = finish_for_collection(&a, confirmed);
        assert!(matches!(a.call(AgentCommand::Inspect),
            AgentReply::Inventory(i) if i.containers[0].exit.is_some()
                && i.containers[0].unconfirmed_status.is_none() == confirmed));

        let gate = fs::File::create(a.path(stage)).unwrap();
        gate.lock().unwrap();
        let mut child = a
            .cmd()
            .env("TRACTI_TEST_JOBS_PAUSES", a.dir.path())
            .arg("agent")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        serde_json::to_writer(child.stdin.take().unwrap(), &a.request(collect(&l))).unwrap();
        let start = Instant::now();
        while !a.path(&format!("{stage}.ready")).exists() {
            assert!(child.try_wait().unwrap().is_none());
            assert!(start.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(path.exists(), stage == "rm");
        assert!(a.path("state/outputs/1").is_dir());
        // Let this probe exit immediately so the next launch tests the
        // original reservation again.
        a.write("fault", "exit:0");
        let first = a.launch(2, "");
        a.write("fault", "");
        assert!(child.try_wait().unwrap().is_none());
        let second;
        if stage == "rm" {
            // Removal can replace an observed exit with a transient state.
            // Without a confirmed exit, neither a timestamp nor an unreadable
            // row can release the reservation.
            let mut row: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            if confirmed {
                row[3]["Status"] = "removing".into();
                row[3]["FinishedAt"] = "0001-01-01T00:00:00Z".into();
            } else {
                row[3]["FinishedAt"] = serde_json::Value::Null;
            }
            fs::write(&path, serde_json::to_vec(&row).unwrap()).unwrap();
            second = a.launch(3, "");
            drop(gate);
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success());
            let response: AgentResponse = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(response.reply, AgentReply::Collected);
        } else {
            child.kill().unwrap();
            child.wait().unwrap();
            // A fresh worker sees the same reservation after a crash.
            second = a.launch(3, "");
            assert_eq!(a.call(collect(&l)), AgentReply::Collected);
        }
        assert_pool_available(first, confirmed);
        assert_pool_available(second, confirmed);
        // Only job 3 can still be running.
        assert_pool_available(a.launch(4, ""), !confirmed);
    }
}

#[test]
fn collecting_holds_capacity_until_removal_is_recorded() {
    let a = Agent::enrolled();
    let l = job(1, "");
    run_job(&a, &l);
    let path = a.path(&format!("{:056x}00000001.container", 1));
    let mut c: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    c[3]["Status"] = "removing".into();
    fs::write(&path, serde_json::to_vec(&c).unwrap()).unwrap();
    a.write("fault", "pause-rm");
    std::thread::scope(|scope| {
        let task = scope.spawn(|| a.call(collect(&l)));
        for _ in 0..200 {
            if a.path("waiting").exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(a.path("waiting").exists());
        let reply = a.launch(2, "");
        let blocked = task.is_finished();
        a.write("resume", "");
        assert_eq!(task.join().unwrap(), AgentReply::Collected);
        assert!(!blocked);
        assert_eq!(reply, AgentReply::Refused(PendingReason::CpuPool));
    });
    assert!(matches!(a.launch(3, ""), AgentReply::Launched { .. }));
}

#[test]
fn failed_docker_probe_is_unavailable() {
    let a = Agent::enrolled();
    a.write("fault", "info-error");
    assert_eq!(
        a.launch(1, ""),
        AgentReply::Refused(PendingReason::Unreachable)
    );
    assert_eq!(
        a.call(AgentCommand::Inspect),
        AgentReply::Refused(PendingReason::Unreachable)
    );
    assert!(!a.calls().iter().any(|args| args[2] == "create"));
}

#[test]
fn dangling_protected_alias_blocks_named_volume() {
    let a = Agent::enrolled();
    let volume = a.path("data");
    fs::create_dir(&volume).unwrap();
    symlink(volume.join("missing"), a.path(".config")).unwrap();
    a.write(
        "jobs.toml",
        &format!("{POLICY}[worker.volumes.v]\npath='{}'", volume.display()),
    );
    assert_eq!(
        a.launch(1, "volumes: [{name: v, target: /data}]"),
        AgentReply::Refused(PendingReason::Policy)
    );
    assert!(!a.calls().iter().any(|v| v[2] == "create"));
}

#[test]
fn deep_collection_with_a_low_descriptor_limit() {
    let a = Agent::enrolled();
    let l = job(1, "");
    a.write("fault", "exit:0");
    run_job(&a, &l);
    let root = a.path("state/outputs/1");
    let mut dir = root.clone();
    for _ in 0..100 {
        dir.push("dir");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("file"), b"x").unwrap();
    }
    a.write("limit-fds", "");
    assert_eq!(a.call(collect(&l)), AgentReply::Collected);
    assert!(!root.exists());
}

#[test]
fn same_job_changes_have_a_retry_budget_even_for_wait() {
    let a = Agent::enrolled();
    let l = job(1, "");
    run_job(&a, &l);
    a.write("fault", "journal-churn");
    let result = a.call(AgentCommand::Wait {
        attempt: l.attempt,
        timeout_ms: 0,
    });
    assert_eq!(result, AgentReply::Refused(PendingReason::Unreachable));
    assert_eq!(fs::read_to_string(a.path("changes")).unwrap(), "4");
}

#[test]
fn policy_changes_invalidate_inspect_but_leave_wait_alone() {
    let a = Agent::enrolled();
    let l = job(1, "");
    run_job(&a, &l);
    a.write("fault", "churn");
    let result = a.call(AgentCommand::Wait {
        attempt: l.attempt,
        timeout_ms: 0,
    });
    assert!(matches!(result, AgentReply::Observed(c) if c.attempt == l.attempt));
    assert_eq!(fs::read_to_string(a.path("changes")).unwrap(), "1");
    let AgentReply::Inventory(i) = a.call(AgentCommand::Inspect) else {
        panic!("inspection failed after policy settled")
    };
    assert_eq!(i.capabilities.reserve, 12);
}

#[test]
fn disappearing_id_is_rechecked_without_ignoring_ownership_conflicts() {
    let a = Agent::enrolled();
    a.write("jobs.toml", &POLICY.replace("cpus=1", "cpus=2"));
    let first = job(1, "");
    run_job(&a, &first);
    assert!(matches!(a.launch(2, ""), AgentReply::Launched { .. }));
    a.write("fault", "vanish-inspect");
    assert!(
        matches!(a.call(AgentCommand::Inspect),AgentReply::Inventory(i)
        if i.containers.len()==1 && i.containers[0].attempt.job==JobId(2))
    );
    a.write("fault", "bad-inspect");
    assert_eq!(
        a.call(AgentCommand::Inspect),
        AgentReply::Refused(PendingReason::Unreachable)
    );
}

#[test]
fn create_verification_and_start_timeouts_preserve_acceptance() {
    for phase in ["create", "verify", "start"] {
        let a = Agent::enrolled();
        a.write("fault", &format!("hang-{phase}"));
        a.write("observe-lock", "");
        let result = a.launch(1, "");
        assert_eq!(
            result,
            AgentReply::Refused(PendingReason::Unreachable),
            "{phase}"
        );
        fs::remove_file(a.path("expire")).unwrap();
        a.write("fault", "");
        let AgentReply::Inventory(i) = a.call(AgentCommand::Inspect) else {
            panic!("{phase}")
        };
        assert_eq!(i.containers[0].started_at.is_some(), phase == "start");
        assert!(matches!(a.launch(1, ""), AgentReply::Launched { .. }));
        let calls = a.calls();
        assert_eq!(calls.iter().filter(|v| v[2] == "create").count(), 1);
        assert_eq!(
            calls.iter().filter(|v| v[2] == "start").count(),
            usize::from(phase == "start")
        );
        assert!(
            fs::read_to_string(a.path("locks"))
                .unwrap()
                .lines()
                .all(|line| line.ends_with(" /dev/null"))
        );
    }
}

#[test]
fn lost_removal_reply_keeps_only_unconfirmed_attempts_charged() {
    for confirmed in [false, true] {
        let a = Agent::enrolled();
        let (l, _) = finish_for_collection(&a, confirmed);
        a.write("fault", "lost-remove");
        assert_eq!(
            a.call(collect(&l)),
            AgentReply::Refused(PendingReason::Unreachable)
        );
        assert!(
            matches!(a.call(AgentCommand::Inspect),AgentReply::Inventory(i) if i.containers.is_empty())
        );
        assert_pool_available(a.launch(2, ""), confirmed);
        assert_eq!(a.call(collect(&l)), AgentReply::Collected);
        assert_pool_available(a.launch(3, ""), !confirmed);
    }
}

#[test]
fn oversized_secret_store_fails_before_create() {
    let a = Agent::enrolled();
    let mut text = String::from("HF_TOKEN='private-test-value'\n#");
    text.push_str(&"x".repeat(MAX_FRAME_BYTES + 1 - text.len()));
    store(&a, &text);
    assert_eq!(
        a.launch(1, "secrets: [HF_TOKEN]"),
        AgentReply::Refused(PendingReason::Policy)
    );
    assert!(!a.calls().iter().any(|args| args[2] == "create"));
    text.pop();
    store(&a, &text);
    assert!(matches!(
        a.launch(2, "secrets: [HF_TOKEN]"),
        AgentReply::Launched { .. }
    ));
}

#[test]
fn missing_live_attempt_needs_a_durable_fence_before_cleanup() {
    let a = Agent::enrolled();
    let l = job(1, "");
    run_job(&a, &l);
    fs::remove_file(a.path(&format!("{:056x}00000001.container", 1))).unwrap();
    a.write("state/outputs/1/file", "retained");
    assert_eq!(a.call(collect(&l)), AgentReply::NotFound);
    assert!(a.path("state/outputs/1/file").exists());
    assert!(matches!(
        a.call(AgentCommand::Fence {
            attempt: l.attempt,
            digest: l.resolved.digest.clone(),
            grace_period: 1
        }),
        AgentReply::Fenced { .. }
    ));
    assert_eq!(a.call(collect(&l)), AgentReply::Collected);
    assert!(!a.path("state/outputs/1").exists());
}

#[test]
fn worker_snapshot_retention_protects_live_mounts_and_expires_orphans() {
    let a = Agent::enrolled();
    a.write(
        "jobs.toml",
        &format!("{POLICY}\n[orchestrator]\nretention_secs=3600\n"),
    );
    let hash = a.upload(&archive());
    let path = a.path(&format!("state/artifacts/{hash}"));
    let partial = "b".repeat(64);
    assert_eq!(
        a.call(AgentCommand::PutArtifact {
            sha256: partial.clone(),
            offset: 0,
            bytes: vec![1],
            last: false
        }),
        AgentReply::Artifact { present: false }
    );
    let part = a.path(&format!("state/artifacts/{partial}.part"));
    let inspect = || {
        assert!(matches!(
            a.call(AgentCommand::Inspect),
            AgentReply::Inventory(_)
        ))
    };
    inspect();
    assert!(path.exists() && part.exists());
    let l = launch(1, "true", Some(hash), "");
    a.write("fault", "exit:0");
    run_job(&a, &l);
    for p in [&path, &part] {
        std::fs::File::open(p)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
    }
    inspect();
    assert!(path.exists());
    assert!(!part.exists());
    assert_eq!(a.call(collect(&l)), AgentReply::Collected);
    inspect();
    assert!(!path.exists());
}

#[test]
fn oom_requires_positive_evidence_for_the_same_container() {
    for (mode, expected) in [
        ("unrelated", "unknown"),
        ("event", "event"),
        ("late", "inspect"),
        ("none", "unknown"),
    ] {
        let a = Agent::enrolled();
        a.write("fault", "exit:137");
        a.write("oom", mode);
        let AgentReply::Launched { container, .. } =
            a.call(AgentCommand::Launch(Box::new(job(1, ""))))
        else {
            panic!()
        };
        let exit = container.exit.unwrap();
        assert_eq!(exit.code, 137);
        assert_eq!(exit.oom, expected != "unknown");
        assert_eq!(
            serde_json::to_value(exit).unwrap()["oom_evidence"],
            expected
        );
    }
}

fn fence(l: &Launch) -> AgentCommand {
    AgentCommand::Fence {
        attempt: l.attempt,
        digest: l.resolved.digest.clone(),
        grace_period: 1,
    }
}

#[test]
fn omitted_running_container_requires_a_verified_stop_before_cleanup() {
    let a = Agent::enrolled();
    let l = job(1, "");
    run_job(&a, &l);
    let id = format!("{:056x}00000001", 1);
    a.write("state/outputs/1/file", "live");
    a.write("calls", "");
    a.write("fault", "omit-target");
    assert_ne!(a.call(collect(&l)), AgentReply::Collected);
    assert!(a.path("state/outputs/1/file").exists());
    assert!(matches!(
        a.call(fence(&l)),
        AgentReply::Fenced { exit: Some(_), .. }
    ));
    let calls = a.calls();
    for target in [&id, &l.attempt.container_name()] {
        assert!(
            calls
                .iter()
                .any(|v| v[2] == "container" && v.last() == Some(target))
        );
    }
    assert!(
        calls
            .iter()
            .any(|v| v[2] == "stop" && v.last() == Some(&id))
    );
    assert_eq!(a.call(collect(&l)), AgentReply::Collected);
    assert!(!a.path("state/outputs/1").exists());
    assert!(!a.path(&format!("{id}.container")).exists());
}

#[test]
fn ambiguous_or_foreign_direct_lookup_preserves_acceptance_and_outputs() {
    let a = Agent::enrolled();
    let l = job(1, "");
    run_job(&a, &l);
    for mode in ["omit-error", "omit-label", "omit-id"] {
        a.write("fault", mode);
        assert!(matches!(a.call(fence(&l)), AgentReply::Refused(_)));
        assert_ne!(a.call(collect(&l)), AgentReply::Collected);
        assert!(a.path("state/outputs/1").exists());
        assert!(
            !a.calls()
                .iter()
                .any(|v| matches!(v[2].as_str(), "stop" | "rm"))
        );
    }
    a.write("fault", "");
    assert!(matches!(
        a.call(fence(&l)),
        AgentReply::Fenced { exit: Some(_), .. }
    ));
}

#[test]
fn missing_create_reply_recovers_by_name_when_the_listing_is_empty() {
    let a = Agent::enrolled();
    let l = job(1, "");
    a.write("fault", "lost-create");
    assert!(matches!(
        a.call(AgentCommand::Launch(Box::new(l.clone()))),
        AgentReply::Refused(_)
    ));
    a.write("fault", "omit-target");
    assert!(matches!(
        a.call(fence(&l)),
        AgentReply::Fenced { exit: None, .. }
    ));
    assert!(!a.path(&format!("{:056x}00000001.container", 1)).exists());
    assert_eq!(a.call(collect(&l)), AgentReply::Collected);
}

#[test]
fn late_stop_after_collection_retires_the_lock_again() {
    let a = Agent::enrolled();
    let l = job(1, "");
    a.write("fault", "exit:0");
    run_job(&a, &l);
    assert_eq!(a.call(collect(&l)), AgentReply::Collected);
    let lock = a.path("state/job-1.lock");
    assert!(!lock.exists());
    assert!(matches!(
        a.call(AgentCommand::Stop {
            attempt: l.attempt,
            digest: l.resolved.digest.clone(),
            grace_period: 1
        }),
        AgentReply::Stopped {
            started_at: Some(_),
            exit: Some(ExitStatus { code: 0, .. }),
            ..
        }
    ));
    assert!(!lock.exists());
    assert!(matches!(a.call(fence(&l)), AgentReply::Fenced { .. }));
    assert!(!lock.exists());
}
#[test]
fn worker_replays_every_chunk_after_an_interleaved_publication() {
    let a = Agent::enrolled();
    let bytes = archive();
    let hash = hash(&bytes);
    let put = |start: usize, end: usize| {
        let last = end == bytes.len();
        assert_eq!(
            a.call(AgentCommand::PutArtifact {
                sha256: hash.clone(),
                offset: start as u64,
                bytes: bytes[start..end].to_vec(),
                last
            }),
            AgentReply::Artifact { present: last }
        );
    };
    put(0, 512);
    put(0, 512);
    put(512, 1024);
    put(1024, bytes.len());
    put(512, 1024);
    put(1024, bytes.len());
    put(0, 512);
    assert!(!a.path(&format!("state/artifacts/{hash}.part")).exists());
}

#[test]
fn worker_refreshes_duplicate_chunks_and_sweeps_partials_with_pinned_trees() {
    let a = Agent::enrolled();
    let hash = "c".repeat(64);
    let part = a.path(&format!("state/artifacts/{hash}.part"));
    let put = || {
        assert_eq!(
            a.call(AgentCommand::PutArtifact {
                sha256: hash.clone(),
                offset: 0,
                bytes: vec![1],
                last: false
            }),
            AgentReply::Artifact { present: false }
        );
    };
    let age = || {
        fs::File::open(&part)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap()
    };
    put();
    age();
    put();
    assert!(part.metadata().unwrap().modified().unwrap() > std::time::UNIX_EPOCH);
    let l = job(1, "");
    run_job(&a, &l);
    let path = a.path("state/journal.json");
    let mut journal: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let rec = &mut journal["attempts"][l.attempt.container_name()]["Accepted"];
    rec.as_object_mut().unwrap().remove("snapshot").unwrap();
    fs::write(&path, serde_json::to_vec(&journal).unwrap()).unwrap();
    age();
    assert!(matches!(
        a.call(AgentCommand::Inspect),
        AgentReply::Inventory(_)
    ));
    assert!(!part.exists());
}

#[test]
fn zero_retention_inspection_keeps_a_just_published_worker_tree() {
    let a = Agent::enrolled();
    a.write(
        "jobs.toml",
        &format!("{POLICY}\n[orchestrator]\nretention_secs=0\n"),
    );
    let hash = a.upload(&archive());
    assert!(matches!(
        a.call(AgentCommand::Inspect),
        AgentReply::Inventory(_)
    ));
    run_job(&a, &launch(1, "true", Some(hash), ""));
}

#[test]
fn docker_stop_reports_the_confirmed_start_and_worker_clock() {
    let a = Agent::enrolled();
    let l = job(1, "");
    let AgentReply::Launched { container, .. } = a.call(AgentCommand::Launch(Box::new(l.clone())))
    else {
        panic!()
    };
    let mut bytes = serde_json::to_vec(&a.request(AgentCommand::Stop {
        attempt: l.attempt,
        digest: l.resolved.digest,
        grace_period: 1,
    }))
    .unwrap();
    bytes.push(b'\n');
    let response = serde_json::to_value(&a.run(&bytes)[0]).unwrap();
    assert!(container.started_at.is_some());
    assert_eq!(
        response["reply"]["stopped"]["started_at"],
        serde_json::json!(container.started_at)
    );
    assert!(response["worker_now"].is_string());
}

#[test]
fn hello_answers_while_create_holds_launch_lock_past_probe_deadline() {
    use std::time::{Duration, Instant};
    let a = Agent::enrolled();
    a.write("fault", "pause-create");
    a.write("observe-lock", "");
    std::thread::scope(|scope| {
        let launch = scope.spawn(|| a.launch(1, ""));
        let start = Instant::now();
        while !a.path("waiting").exists() {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
        let before = Instant::now();
        let agent = &a;
        let hello = scope.spawn(move || (agent.call(AgentCommand::Hello), before.elapsed()));
        std::thread::sleep(Duration::from_secs(16));
        let replied = hello.is_finished();
        let held = !launch.is_finished();
        a.write("resume", "");
        assert!(matches!(
            launch.join().unwrap(),
            AgentReply::Launched { .. }
        ));
        let (answer, latency) = hello.join().unwrap();
        assert!(matches!(answer,AgentReply::Hello(c) if c.enrolled==Some(true)));
        assert!(latency < Duration::from_secs(15), "Hello took {latency:?}");
        let locks = fs::read_to_string(a.path("locks")).unwrap();
        assert!(
            locks.contains("create True") && locks.contains("start True"),
            "{locks}"
        );
        assert!(
            held && replied,
            "Hello waited behind create, elapsed {:?}",
            before.elapsed()
        );
    });
}

#[test]
fn worker_terminal_escapes_identifier() {
    let a = Agent::enrolled();
    let p = a.path("state/journal.json");
    let mut journal: serde_json::Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
    journal["worker_id"] = "id\x1b[2J\r\x07\n\t\u{202e}é".into();
    fs::write(p, serde_json::to_vec(&journal).unwrap()).unwrap();
    let out = a.cmd().arg("worker").output().unwrap();
    assert!(out.status.success());
    assert!(
        String::from_utf8(out.stdout)
            .unwrap()
            .contains(r"id\u{1b}[2J\r\u{7}\n\t\u{202e}é")
    );
}

#[test]
fn hello_rechecks_enrollment_after_status() {
    let a = Agent::new(false);
    a.write("fault", "pause-info");
    std::thread::scope(|scope| {
        let mut foreign = a.request(AgentCommand::Hello);
        foreign.controller_id = "other".into();
        let agent = &a;
        let probe = scope.spawn(move || agent.send(&foreign));
        for _ in 0..200 {
            if a.path("waiting").exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(a.path("waiting").exists());
        assert_eq!(a.call(AgentCommand::Enroll), AgentReply::Enrolled);
        a.write("resume", "");
        assert_eq!(
            probe.join().unwrap(),
            AgentReply::Refused(PendingReason::ControllerMismatch)
        );
    });
}

#[test]
fn test_agent_samples_fixed_healthy_host_memory() {
    let agent = Agent::enrolled();
    let AgentReply::Inventory(inv) = agent.call(AgentCommand::Inspect) else {
        panic!("missing inventory");
    };
    for sample in [agent.status().evidence, inv.evidence] {
        assert_eq!(sample.free_memory, 16 << 30);
        assert!(!sample.pressured);
    }
}
