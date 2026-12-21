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
    expiry: Option<PathBuf>,
}

impl ProcessWorker {
    pub fn local(executable: PathBuf) -> Self {
        Self {
            executable,
            #[cfg(test)]
            expiry: None,
        }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.executable);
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
            if self.expiry.as_ref().is_some_and(|p| p.exists()) {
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
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn only_one_complete_bounded_response_and_a_clean_exit_count() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = ProcessWorker::local(dir.path().join("agent"));
        let mut req = AgentRequest {
            protocol: JOBS_AGENT_PROTOCOL,
            request_id: 5,
            worker_id: None,
            controller_id: "test".into(),
            command: AgentCommand::Enroll,
        };
        assert_eq!(agent.call(req.clone()), Err(TransportError::Unreachable));
        for body in [
            "sys.stdout.write(reply[:-2])",
            "print('garbage')",
            "print(' '*(1024*1024)+reply)",
            "print(reply); print(reply)",
            "print(reply); sys.exit(1)",
            "print(reply.replace('5','6'))",
            "print(reply, flush=True); open(sys.argv[0]+'-expired','w'); time.sleep(600)",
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
            fs::write(&agent.executable, script).unwrap();
            fs::set_permissions(&agent.executable, fs::Permissions::from_mode(0o700)).unwrap();
            agent.expiry = Some(dir.path().join("agent-expired"));
            let result = agent.call(req.clone());
            if body == "print(reply)" {
                assert_eq!(result.unwrap().reply, AgentReply::Enrolled);
            } else {
                assert_eq!(result, Err(TransportError::Lost));
            }
            let _ = fs::remove_file(agent.expiry.as_ref().unwrap());
        }
        req.controller_id = "a".repeat(MAX_FRAME_BYTES);
        assert_eq!(agent.call(req), Err(TransportError::InvalidFrame));
    }
}
