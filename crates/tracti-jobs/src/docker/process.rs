//! Drain without waiting indefinitely on the CLI, its descendants or
//! a child stuck in kernel I/O. Never copy command diagnostics into errors.
use anyhow::{Result, ensure};
use rustix::fs::{OFlags, fcntl_setfl};
use std::{
    io::{self, Read},
    os::fd::AsFd,
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

const POLL: Duration = Duration::from_millis(1);

struct Pipe<R> {
    reader: R,
    deadline: Instant,
}

impl<R: Read> Read for Pipe<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while Instant::now() < self.deadline {
            match self.reader.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL),
                result => return result,
            }
        }
        Err(io::ErrorKind::TimedOut.into())
    }
}

fn reap(mut child: Child) {
    // Even SIGKILL need not complete immediately. An exiting agent can
    // leave final reaping to the system.
    let _ = thread::Builder::new().spawn(move || {
        let _ = child.wait();
    });
}

fn drain<R: AsFd + Read, T>(
    mut child: Child,
    reader: R,
    deadline: Instant,
    read: impl FnOnce(Pipe<R>) -> Result<T>,
) -> Result<(ExitStatus, T)> {
    let result = (|| {
        fcntl_setfl(&reader, OFlags::NONBLOCK)?;
        let value = read(Pipe { reader, deadline })?;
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
        reap(child);
    }
    result
}

pub(super) fn output(
    cmd: &mut Command,
    deadline: Instant,
    limit: usize,
) -> Result<(ExitStatus, Vec<u8>)> {
    ensure!(Instant::now() < deadline);
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let reader = child.stdout.take().expect("piped stdout");
    drain(child, reader, deadline, |pipe| {
        let mut bytes = Vec::new();
        pipe.take(limit as u64 + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= limit);
        Ok(bytes)
    })
}

pub(super) fn merged<T>(
    cmd: &mut Command,
    deadline: Instant,
    read: impl FnOnce(&mut dyn Read) -> Result<T>,
) -> Result<T> {
    let (reader, writer) = io::pipe()?;
    let child = cmd.stdout(writer.try_clone()?).stderr(writer).spawn()?;
    // Drop the command's copies of the writers so EOF is observable.
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    let (status, result) = drain(child, reader, deadline, |mut pipe| read(&mut pipe))?;
    ensure!(status.success());
    Ok(result)
}

#[test]
fn reap_does_not_wait_on_the_reply_path() {
    // Model a child that has not yet exited after cancellation.
    let child = Command::new("/usr/bin/sleep").arg("0.4").spawn().unwrap();
    let start = Instant::now();
    reap(child);
    assert!(start.elapsed() < Duration::from_millis(200));
}
