//! One child per request. Only a failure to spawn proves non-delivery.
use crate::{TransportError, Worker};
use rustix::fs::{OFlags, fcntl_setfl};
use std::{
    io::{self, Read, Write},
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use tracti_model::jobs::*;

pub struct ProcessWorker {
    executable: PathBuf,
    #[cfg(test)]
    script: Option<PathBuf>,
}

impl ProcessWorker {
    pub fn local(executable: PathBuf) -> Self {
        Self {
            executable,
            #[cfg(test)]
            script: None,
        }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.executable);
        // Test fixtures are data for a stable interpreter. Neither writing
        // nor reaping a script races another thread's exec of that path.
        #[cfg(test)]
        if let Some(script) = &self.script {
            cmd.arg(script);
        }
        cmd.args(["jobs", "agent"])
            // Ctrl-C belongs to the foreground client, which issues Stop.
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        cmd
    }

    fn exchange(
        &self,
        child: &mut Child,
        mut input: &[u8],
        deadline: Instant,
    ) -> io::Result<Vec<u8>> {
        let mut writer = child.stdin.take().expect("piped stdin");
        let mut reader = child.stdout.take().expect("piped stdout");
        fcntl_setfl(&writer, OFlags::NONBLOCK)?;
        fcntl_setfl(&reader, OFlags::NONBLOCK)?;
        let mut output = Vec::new();
        let mut buf = [0; 8192];
        let mut eof = false;
        while !input.is_empty() {
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match writer.write(input) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => input = &input[n..],
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1))
                }
                Err(e) => return Err(e),
            }
        }
        // The agent loops until EOF.
        drop(writer);
        while Instant::now() < deadline {
            #[cfg(test)]
            if self
                .script
                .as_ref()
                .is_some_and(|p| p.with_extension("expired").exists())
            {
                break;
            }
            if !eof {
                match reader.read(&mut buf) {
                    Ok(0) => eof = true,
                    Ok(n) => {
                        if output.len() + n > MAX_FRAME_BYTES + 1 {
                            return Err(io::ErrorKind::InvalidData.into());
                        }
                        output.extend_from_slice(&buf[..n]);
                        continue;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
            }
            if eof && let Some(status) = child.try_wait()? {
                if status.success() && output.pop() == Some(b'\n') && !output.contains(&b'\n') {
                    return Ok(output);
                }
                return Err(io::ErrorKind::InvalidData.into());
            }
            thread::sleep(Duration::from_millis(1));
        }
        Err(io::ErrorKind::TimedOut.into())
    }
}

fn budget(command: &AgentCommand) -> Duration {
    use AgentCommand::*;
    match command {
        Launch(_) => Duration::from_secs(180),
        Stop { grace_period, .. } | Fence { grace_period, .. } => {
            Duration::from_secs(120 + u64::from((*grace_period).min(MAX_GRACE_SECONDS)))
        }
        Wait { timeout_ms, .. } => {
            Duration::from_secs(60) + Duration::from_millis((*timeout_ms).min(MAX_WAIT_MS).into())
        }
        Inspect | Collect { .. } | Logs { .. } | PutArtifact { last: true, .. } => {
            Duration::from_secs(120)
        }
        _ => Duration::from_secs(60),
    }
}

impl Worker for ProcessWorker {
    fn call(&self, request: AgentRequest) -> Result<AgentResponse, TransportError> {
        use TransportError::*;
        let mut input = serde_json::to_vec(&request).map_err(|_| InvalidFrame)?;
        if input.len() > MAX_FRAME_BYTES {
            return Err(InvalidFrame);
        }
        input.push(b'\n');
        let deadline = Instant::now() + budget(&request.command);
        let mut child = self.command().spawn().map_err(|_| Unreachable)?;
        let Ok(bytes) = self.exchange(&mut child, &input, deadline) else {
            let _ = child.kill();
            // Even SIGKILL can be delayed by kernel I/O.
            let _ = thread::Builder::new().spawn(move || child.wait());
            return Err(Lost);
        };
        let response: AgentResponse = serde_json::from_slice(&bytes).map_err(|_| Lost)?;
        if response.protocol != JOBS_AGENT_PROTOCOL || response.request_id != request.request_id {
            return Err(Lost);
        }
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn only_one_complete_bounded_response_and_a_clean_exit_count() {
        let dir = tempfile::tempdir().unwrap();
        let missing = ProcessWorker::local(dir.path().join("missing"));
        let mut req = AgentRequest {
            protocol: JOBS_AGENT_PROTOCOL,
            request_id: 5,
            worker_id: None,
            controller_id: "test".into(),
            command: AgentCommand::Enroll,
        };
        assert_eq!(missing.call(req.clone()), Err(TransportError::Unreachable));
        let agent = ProcessWorker {
            executable: "/usr/bin/python3".into(),
            script: Some(dir.path().join("agent")),
        };
        for body in [
            "sys.stdout.write(reply[:-2])",
            "print('garbage')",
            "print(' '*(1024*1024)+reply)",
            "print(reply); print(reply)",
            "print(reply); sys.exit(1)",
            "print(reply.replace('5','6'))",
            "print(reply, flush=True); open(sys.argv[0]+'.expired','w'); time.sleep(600)",
            "print(reply)",
        ] {
            let script = format!(
                r#"#!/usr/bin/python3
import sys,time
assert sys.argv[1:]==['jobs','agent']
sys.stdin.read()
reply='{{"protocol":1,"request_id":5,"reply":"enrolled"}}'
{body}"#
            );
            fs::write(agent.script.as_ref().unwrap(), script).unwrap();
            let result = agent.call(req.clone());
            if body == "print(reply)" {
                assert_eq!(result.unwrap().reply, AgentReply::Enrolled);
            } else {
                assert_eq!(result, Err(TransportError::Lost), "{body}");
            }
            let _ = fs::remove_file(dir.path().join("agent.expired"));
        }
        req.controller_id = "a".repeat(MAX_FRAME_BYTES);
        assert_eq!(agent.call(req), Err(TransportError::InvalidFrame));
    }
}

#[cfg(test)]
mod recovery {
    use super::*;
    use crate::{FakeWorker, Orchestrator, parse_yaml};
    use std::{fs, sync::Arc};

    // Lose the response *after* a durable side effect. A fresh inventory
    // must adopt the container without issuing a second launch.
    struct Fault(Arc<FakeWorker>, ProcessWorker);
    impl Worker for Fault {
        fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
            if matches!(req.command, AgentCommand::Launch(_)) {
                self.0.call(req.clone())?;
                return self.1.call(req);
            }
            self.0.call(req)
        }
    }

    #[test]
    fn process_faults_leave_one_uncertain_then_adopted_attempt_and_no_queue_fds() {
        for fault in [
            "print('oops')",
            "sys.stdout.write('{')",
            "print('x'*1048577)",
            "open(sys.argv[0]+'.expired','w'); time.sleep(600)",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("agent");
            fs::write(
                &script,
                format!(
                    r#"#!/usr/bin/python3
import os,sys,time
sys.stdin.read()
with open(sys.argv[0]+'.fds','w') as out:
    for fd in os.listdir('/proc/self/fd'):
        try: print(os.readlink('/proc/self/fd/'+fd),file=out)
        except FileNotFoundError: pass
{fault}"#
                ),
            )
            .unwrap();
            let process = ProcessWorker {
                script: Some(script.clone()),
                executable: "/usr/bin/python3".into(),
            };
            let worker = Arc::new(FakeWorker::new(
                WorkerPolicy {
                    enabled: true,
                    pool: ResourcePool {
                        cpus: 1,
                        memory: 1 << 30,
                    },
                    allowed_images: ["img".into()].into(),
                    ..Default::default()
                },
                AdmissionEvidence {
                    free_memory: 1 << 30,
                    pressured: false,
                    devices: vec![],
                },
                Arc::new(chrono::Utc::now),
            ));
            let proxy = Arc::new(Fault(worker.clone(), process)) as Arc<dyn Worker>;
            let q = Orchestrator::open(
                dir.path(),
                OrchestratorSettings {
                    controller_id: "test".into(),
                    max_queued_per_submitter: 2,
                    max_running_per_submitter: 1,
                    bypass_limit: 1,
                    max_launch_refusals: 1,
                },
                [("node".into(), proxy)].into(),
                Arc::new(chrono::Utc::now),
            )
            .unwrap();
            q.add_node(&JobNodeInput {
                name: "node".into(),
                ssh: "local".into(),
                command: None,
            })
            .unwrap();
            let request=SubmitJob{
                spec:parse_yaml("name: test\nimage: img\ncommand: [test]\nresources: {cpus: 1, memory: 8MiB}\nsource: {mode: none}").unwrap(),
                artifact:None,idempotency_key:"test".into(),
                context:SubmissionContext{submitter:"test".into(),machine:"here".into(),project:"test".into(),
                    tags:vec![],session:None,rex_pane:None},
            };
            let id = q.submit(&request).unwrap().id;
            q.tick().unwrap();
            assert_eq!(q.get(id).unwrap().job.state, JobState::Uncertain);
            assert!(
                !fs::read_to_string(script.with_extension("fds"))
                    .unwrap()
                    .contains("jobs.db")
            );
            q.submit(&request).unwrap();
            q.tick().unwrap();
            assert_eq!(q.get(id).unwrap().job.state, JobState::Running);
            assert_eq!(worker.starts(), 1);
        }
    }
}
