//! Drain without waiting indefinitely on the CLI, its descendants or
//! a child stuck in kernel I/O. Never copy command diagnostics into errors.
use anyhow::{Result, ensure};
use rustix::fs::{OFlags, fcntl_setfl};
use std::{
    io::{self, Read},
    os::fd::AsFd,
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};
use tracti_tailnet::child::{ManagedChild as Child, SpawnManaged};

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
    let result = (|| {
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
    })();
    if result.is_err() {
        let _ = child.kill();
        drop(child);
    }
    result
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
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn_managed()?;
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
    let child = cmd
        .stdout(writer.try_clone()?)
        .stderr(writer)
        .spawn_managed()?;
    // Drop the command's copies of the writers so EOF is observable.
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    drain(child, reader, deadline, |mut pipe| read(&mut pipe))
}

#[test]
fn reap_does_not_wait_on_the_reply_path() {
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
