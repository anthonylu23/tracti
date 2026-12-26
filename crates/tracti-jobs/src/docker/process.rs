//! Drain without waiting indefinitely on the CLI, its descendants or
//! a child stuck in kernel I/O. Never copy command diagnostics into errors.
use crate::process::Child;
use anyhow::{Result, ensure};
use rustix::fs::{OFlags, fcntl_setfl};
use std::{
    io::{self, Read},
    os::fd::AsFd,
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

const POLL: Duration = Duration::from_millis(1);

#[cfg(feature = "test-deadlines")]
fn expiry_marker() -> Option<std::path::PathBuf> {
    std::env::var_os("TRACTI_TEST_JOBS_EXPIRY").map(Into::into)
}

pub(super) fn deadline(timeout: Duration) -> Instant {
    // The in-process contract suite and fake agent subprocesses only need
    // a hang guard. The opt-in Docker suite uses the normal deadlines.
    let hermetic = cfg!(test);
    #[cfg(feature = "test-deadlines")]
    let hermetic = hermetic || expiry_marker().is_some();
    Instant::now()
        + if hermetic {
            Duration::from_secs(120)
        } else {
            timeout
        }
}

struct Pipe<R> {
    reader: R,
    deadline: Instant,
    #[cfg(feature = "test-deadlines")]
    marker: Option<std::path::PathBuf>,
}

impl<R: Read> Read for Pipe<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while Instant::now() < self.deadline {
            // Start the short test deadline only once the fake has made
            // its side effect and is deliberately holding stdout open.
            #[cfg(feature = "test-deadlines")]
            if self.marker.as_ref().is_some_and(|path| path.exists()) {
                self.marker = None;
                self.deadline = self
                    .deadline
                    .min(Instant::now() + Duration::from_millis(10));
            }
            match self.reader.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL),
                result => return result,
            }
        }
        Err(io::ErrorKind::TimedOut.into())
    }
}

fn drain<R: AsFd + Read, T>(
    mut child: Child,
    reader: R,
    deadline: Instant,
    read: impl FnOnce(Pipe<R>) -> Result<T>,
) -> Result<(ExitStatus, T)> {
    fcntl_setfl(&reader, OFlags::NONBLOCK)?;
    let value = read(Pipe {
        reader,
        deadline,
        #[cfg(feature = "test-deadlines")]
        marker: expiry_marker(),
    })?;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            return Ok((status, value));
        }
        thread::sleep(POLL);
    }
    Err(io::Error::from(io::ErrorKind::TimedOut).into())
}

pub(crate) fn output(
    cmd: &mut Command,
    deadline: Instant,
    limit: usize,
) -> Result<(ExitStatus, Vec<u8>)> {
    stdout(cmd, deadline, |pipe| {
        let mut bytes = Vec::new();
        pipe.take(limit as u64 + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= limit);
        Ok(bytes)
    })
}

pub(super) fn stdout<T>(
    cmd: &mut Command,
    deadline: Instant,
    read: impl FnOnce(&mut dyn Read) -> Result<T>,
) -> Result<(ExitStatus, T)> {
    ensure!(Instant::now() < deadline);
    let mut child = Child::helper(
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )?;
    let reader = child.stdout.take().expect("piped stdout");
    drain(child, reader, deadline, |mut pipe| read(&mut pipe))
}

pub(super) fn merged<T>(
    cmd: &mut Command,
    deadline: Instant,
    read: impl FnOnce(&mut dyn Read) -> Result<T>,
) -> Result<T> {
    let (status, result) = merged_status(cmd, deadline, read)?;
    ensure!(status.success());
    Ok(result)
}

pub(super) fn merged_status<T>(
    cmd: &mut Command,
    deadline: Instant,
    read: impl FnOnce(&mut dyn Read) -> Result<T>,
) -> Result<(ExitStatus, T)> {
    let (reader, writer) = io::pipe()?;
    let child = Child::helper(cmd.stdout(writer.try_clone()?).stderr(writer))?;
    // Drop the command's copies of the writers so EOF is observable.
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    drain(child, reader, deadline, |mut pipe| read(&mut pipe))
}

#[test]
fn reap_does_not_wait_on_the_reply_path() {
    use tracti_tailnet::child::SpawnManaged;
    // This child cannot exit until the caller has returned from reap.
    let mut child = Command::new("/usr/bin/cat")
        .stdin(Stdio::piped())
        .spawn_managed()
        .unwrap();
    let input = child.stdin.take().unwrap();
    let pid = child.id();
    drop(child);
    assert!(std::path::Path::new(&format!("/proc/{pid}")).exists());
    drop(input);
    while std::path::Path::new(&format!("/proc/{pid}")).exists() {
        thread::sleep(POLL);
    }
}

#[test]
fn worker_retires_descendants_on_timeout_and_normal_exit() {
    for timeout in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("descendant");
        let mut cmd = Command::new("/bin/sh");
        let script = if timeout {
            r#"/bin/sleep 10 & echo $! > "$1"; wait"#
        } else {
            r#"/bin/sleep 10 >/dev/null 2>&1 & echo $! > "$1""#
        };
        cmd.args(["-c", script, "fixture"]).arg(&pid_file);
        let deadline = Instant::now() + Duration::from_millis(500);
        if timeout {
            assert!(output(&mut cmd, deadline, 64).is_err());
        } else {
            merged(&mut cmd, deadline, |mut pipe| {
                io::copy(&mut pipe, &mut io::sink())?;
                Ok(())
            })
            .unwrap();
        }
        let pid: i32 = std::fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let end = Instant::now() + Duration::from_secs(1);
        while std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|s| !s.contains(") Z "))
        {
            if Instant::now() >= end {
                use rustix::process::{Pid, Signal, kill_process};
                let _ = kill_process(Pid::from_raw(pid).unwrap(), Signal::KILL);
                panic!("live descendant after worker command, timeout={timeout}");
            }
            thread::sleep(POLL);
        }
    }
}
