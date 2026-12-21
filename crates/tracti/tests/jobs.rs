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
        let dir = tempfile::tempdir().unwrap();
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
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tracti"));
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
printf abc
printf def >&2"#,
        meta.uid(),
        meta.gid()
    );
    for (i, script) in [
        ok.as_str(),
        "exit 17",
        r#"exec awk 'BEGIN { s="0123456789"; for (i=0;i<24;i++) s=s s; print length(s) }'"#,
        "trap 'exit 23' TERM; touch /outputs/ready; sleep 3 & wait",
    ]
    .into_iter()
    .enumerate()
    {
        let l = launch(
            first + i as u64,
            script,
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
        if i == 3 {
            let ready = agent.path(&format!("state/outputs/{}/ready", attempt.job.0));
            for _ in 0..50 {
                if ready.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert!(ready.exists());
            let stopped = agent.call(Stop {
                attempt,
                digest: digest.clone(),
                grace_period: 2,
            });
            assert!(
                matches!(
                    stopped,
                    AgentReply::Stopped {
                        exit: Some(ExitStatus { code: 23, .. }),
                        ..
                    }
                ),
                "{stopped:?}"
            );
        }
        let AgentReply::Observed(c) = agent.call(Wait {
            attempt,
            timeout_ms: 5000,
        }) else {
            panic!()
        };
        let exit = c.exit.unwrap();
        assert_eq!(exit.oom, i == 2, "case {i}: {exit:?}");
        assert_eq!(exit.code, [0, 17, 137, 23][i]);
        if i == 0 {
            assert_eq!(
                agent.call(Logs {
                    attempt,
                    offset: 2,
                    limit: 3
                }),
                AgentReply::Logs(LogChunk {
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
                    files: vec![OutputFile {
                        path: path.clone(),
                        size: 5,
                        sha256: hash(b"hello")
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
    }
}
