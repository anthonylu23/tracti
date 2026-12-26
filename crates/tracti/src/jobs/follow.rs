//! Poll queue state through JobsApi, draining from the last byte offset.
//! Once terminal, do one final drain against the retained container.
use super::{jobs, print};
use anyhow::{Result, ensure};
use std::{
    io::{self, IsTerminal, Write},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};
use tracti_model::{ApiError, ApiErrorKind, jobs::*};

const POLL: Duration = Duration::from_millis(300);

fn status(detail: &JobDetail) -> Option<i32> {
    use JobState::*;
    Some(match detail.job.state {
        Succeeded => 0,
        Failed => detail
            .attempts
            .last()
            .and_then(|a| a.exit.as_ref())
            .map_or(125, |e| if e.oom && e.code == 0 { 137 } else { e.code }),
        Cancelled => 130,
        ManuallyLost | ForcedLost => 126,
        _ => return None,
    })
}

fn finish(detail: &JobDetail, json: bool) -> Result<()> {
    print(json, detail, |d| jobs(std::slice::from_ref(&d.job)))
}

fn unavailable(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ApiError>()
        .is_some_and(|e| e.kind == ApiErrorKind::Unavailable)
}

fn retry_unavailable<T>(
    mut read: impl FnMut() -> Result<T>,
    wait: impl Fn(Duration) -> bool,
) -> Result<T> {
    let mut result = read();
    for ms in [250, 500, 1000, 2000, 2000, 2000] {
        if !result.as_ref().is_err_and(unavailable) || !wait(Duration::from_millis(ms)) {
            break;
        }
        result = read();
    }
    result
}

// A complete poll includes the log drain. A working detail request must
// not replenish the retry budget while every log request is failing.
fn monitor(id: JobId, follow: bool, mut poll: impl FnMut() -> Result<Option<i32>>) -> Result<i32> {
    const TEMPORARY_FAILURE: i32 = 75;
    loop {
        match retry_unavailable(&mut poll, |delay| {
            if follow {
                thread::sleep(delay);
            }
            follow
        }) {
            Ok(Some(code)) => return Ok(code),
            Ok(None) => thread::sleep(POLL),
            Err(error) if follow && unavailable(&error) => {
                eprintln!(
                    "tracti jobs: monitoring ended for job {} after repeated unavailability. The job may still be running. Check tracti jobs show {}.",
                    id.0, id.0
                );
                return Ok(TEMPORARY_FAILURE);
            }
            Err(error) => return Err(error),
        }
    }
}

pub(super) fn wait(api: &dyn JobsApi, id: JobId, json: bool) -> Result<i32> {
    monitor(id, true, || {
        let detail = api.get(id)?;
        let code = status(&detail);
        if code.is_some() {
            finish(&detail, json)?;
        }
        Ok(code)
    })
}

#[derive(Default)]
struct Cursor {
    attempt: u32,
    offset: u64,
    emitted: bool,
    once: bool,
    raw: bool,
    carry: Vec<u8>,
}

impl Cursor {
    fn drain(
        &mut self,
        api: &dyn JobsApi,
        detail: &JobDetail,
        json: bool,
        mut writer: impl Write,
        interrupt: Option<&AtomicBool>,
    ) -> Result<()> {
        let Some(a) = detail.attempts.last() else {
            return Ok(());
        };
        if a.started_at.is_none() && a.exit.is_none() {
            return Ok(());
        }
        if self.attempt != a.id.number {
            *self = Self {
                attempt: a.id.number,
                raw: self.raw,
                once: self.once,
                ..Self::default()
            };
        }
        loop {
            if interrupt.is_some_and(|i| i.load(Ordering::Acquire)) {
                ensure!(status(detail).is_none(), "final log read interrupted");
                return Ok(());
            }
            let query = LogQuery {
                attempt: self.attempt,
                offset: self.offset,
                limit: MAX_CHUNK_BYTES,
            };
            let chunk = api.logs(a.id.job, &query)?;
            ensure!(chunk.valid_for(&query), "invalid log chunk");
            // Past EOF the worker preserves the requested offset. Only
            // a reported length can distinguish rotation from a quiet log.
            if chunk.total.is_some_and(|total| total < self.offset) {
                eprintln!(
                    "tracti jobs: log rotated, output may have been skipped. Replaying the retained log"
                );
                self.offset = 0;
                self.carry.clear();
                continue;
            }
            // A live EOF can fall in the middle of a character. Even an
            // empty final read must flush the remaining partial sequence.
            let last = chunk.eof && (self.once || status(detail).is_some());
            if !chunk.bytes.is_empty() || !self.emitted || (last && !self.carry.is_empty()) {
                if json {
                    writeln!(writer, "{}", serde_json::to_string(&chunk)?)?;
                } else if self.raw {
                    writer.write_all(&chunk.bytes)?;
                } else {
                    self.carry.extend_from_slice(&chunk.bytes);
                    render_terminal(&mut writer, &mut self.carry, last)?;
                }
                writer.flush()?;
                self.emitted = true;
            }
            self.offset = chunk.next_offset;
            if chunk.eof {
                return Ok(());
            }
        }
    }
}

pub(super) fn logs(
    api: &dyn JobsApi,
    id: JobId,
    json: bool,
    follow: bool,
    raw: bool,
) -> Result<i32> {
    let mut cursor = Cursor {
        once: !follow,
        raw: raw || !io::stdout().is_terminal(),
        ..Default::default()
    };
    monitor(id, follow, || {
        let detail = api.get(id)?;
        cursor.drain(api, &detail, json, io::stdout().lock(), None)?;
        if !follow || status(&detail).is_some() {
            ensure!(cursor.emitted, "no retained container logs");
            return Ok(Some(0));
        }
        Ok(None)
    })
}

// Only the final drain can retire the client transport. While the job
// is live the foreground loop still needs that connection for cancellation.
fn final_logs(
    interrupt: &AtomicBool,
    shutdown: &tracti_jobs::JobShutdown,
    read: impl FnMut() -> Result<()>,
) -> Result<()> {
    use std::sync::mpsc::{self, RecvTimeoutError::Timeout};
    thread::scope(|scope| {
        let (done, finished) = mpsc::channel::<()>();
        let (wake, interrupted) = mpsc::channel();
        thread::Builder::new().spawn_scoped(scope, move || {
            while !interrupt.load(Ordering::Acquire) {
                if !matches!(
                    finished.recv_timeout(Duration::from_millis(20)),
                    Err(Timeout)
                ) {
                    return;
                }
            }
            shutdown.stop();
            let _ = wake.send(());
        })?;
        let result = retry_unavailable(read, |delay| {
            matches!(interrupted.recv_timeout(delay), Err(Timeout))
        });
        drop(done);
        result
    })
}

pub(super) fn run(
    api: &dyn JobsApi,
    id: JobId,
    json: bool,
    interrupt: &AtomicBool,
    mut host: tracti_jobs::ForegroundHost,
    shutdown: &tracti_jobs::JobShutdown,
) -> Result<i32> {
    let mut cursor = Cursor {
        raw: if json {
            !io::stderr().is_terminal()
        } else {
            !io::stdout().is_terminal()
        },
        ..Default::default()
    };
    let mut warned = false;
    let mut withheld = false;
    let mut cancelling = false;
    let mut retrying = false;
    loop {
        cancelling |= interrupt.swap(false, Ordering::AcqRel);
        if cancelling {
            match api.cancel(id) {
                Ok(_) => {
                    cancelling = false;
                    retrying = false;
                }
                Err(e) if matches!(e.kind, ApiErrorKind::Internal | ApiErrorKind::Unavailable) => {
                    if !retrying {
                        eprintln!("tracti jobs: retrying cancellation");
                        retrying = true;
                    }
                    thread::sleep(POLL);
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }
        let detail = match api.get(id) {
            Err(e) if matches!(e.kind, ApiErrorKind::Internal | ApiErrorKind::Unavailable) => {
                thread::sleep(POLL);
                continue;
            }
            r => r?,
        };
        let terminal = status(&detail);
        if terminal.is_some() {
            host.request_stop();
        } else {
            host.poll()?;
        }
        let writer: &mut dyn Write = if json {
            &mut io::stderr()
        } else {
            &mut io::stdout()
        };
        let mut read = || cursor.drain(api, &detail, false, &mut *writer, Some(interrupt));
        let result = if terminal.is_some() {
            final_logs(interrupt, shutdown, read)
        } else {
            read()
        };
        if let Err(error) = result {
            if let Some(e) = error.downcast_ref::<ApiError>()
                && e.kind == ApiErrorKind::Forbidden
            {
                if !withheld {
                    eprintln!("tracti jobs: {}", super::clean(&e.message));
                    withheld = true;
                }
            } else if terminal.is_some() {
                eprintln!(
                    "tracti jobs: log incomplete. If [client] orchestrator is set, point TRACTI_JOBS_CONFIG at a copy of jobs.toml without that setting before running `tracti jobs logs {}` locally.",
                    id.0
                );
            } else if !warned {
                eprintln!("tracti jobs: logs unavailable, still waiting for completion");
                warned = true;
            }
        }
        if let Some(code) = terminal {
            if json {
                finish(&detail, true)?;
            } else {
                eprintln!("tracti jobs: {:?} (status {code})", detail.job.state);
            }
            return Ok(code);
        }
        thread::sleep(POLL);
    }
}

// A UTF-8 character can straddle two log chunks. Never write invalid bytes
// (including lone 8-bit C1 controls) directly to a terminal.
fn render_terminal(out: &mut impl Write, data: &mut Vec<u8>, eof: bool) -> io::Result<()> {
    let mut text = String::with_capacity(data.len());
    tracti_client::jobs_config::escape_into(&mut text, data, eof);
    out.write_all(text.as_bytes())
}

#[test]
fn live_eof_preserves_utf8_until_the_next_read_or_final_eof() {
    let api = tracti_view::jobs::sample::SampleJobs::new(chrono::Utc::now());
    let id = api.running_job();
    let mut detail = api.get(id).unwrap();
    let mut cursor = Cursor::default();
    let mut out = Vec::new();
    api.set_log(id, b"start \xe2".to_vec());
    cursor.drain(&api, &detail, false, &mut out, None).unwrap();
    assert_eq!(out, b"start ");
    api.append_log(id, b"\x9c\x93\n\xe2");
    cursor.drain(&api, &detail, false, &mut out, None).unwrap();
    assert_eq!(out, "start ✓\n".as_bytes());
    detail.job.state = JobState::Succeeded;
    cursor.drain(&api, &detail, false, &mut out, None).unwrap();
    assert_eq!(out, "start ✓\n\\xe2".as_bytes());
}

#[test]
fn monitoring_retries_only_unavailable_and_only_when_following() {
    for (follow, err) in [
        (false, ApiError::unavailable("busy")),
        (true, ApiError::internal("invalid response")),
        (true, ApiError::forbidden("withheld")),
        (true, ApiError::not_found("gone")),
        (true, ApiError::invalid("bad request")),
    ] {
        let mut calls = 0;
        let error = monitor(JobId(1), follow, || {
            calls += 1;
            Err(err.clone().into())
        })
        .unwrap_err();
        assert_eq!(calls, 1);
        assert_eq!(error.downcast_ref::<ApiError>(), Some(&err));
    }
}

#[test]
fn retrying_a_log_read_preserves_the_offset_and_partial_character() {
    let api = tracti_view::jobs::sample::SampleJobs::new(chrono::Utc::now());
    let id = api.running_job();
    let mut cursor = Cursor::default();
    let mut out = Vec::new();
    api.set_log(id, b"before \xe2".to_vec());
    cursor
        .drain(&api, &api.get(id).unwrap(), false, &mut out, None)
        .unwrap();
    api.append_log(id, b"\x9c\x93\n");
    api.fail_logs(Some(ApiError::unavailable("restarting")));
    let mut polls = 0;
    let code = monitor(id, true, || {
        polls += 1;
        let detail = api.get(id)?;
        let result = cursor.drain(&api, &detail, false, &mut out, None);
        api.fail_logs(None);
        result?;
        Ok(Some(0))
    })
    .unwrap();
    assert_eq!((code, polls), (0, 2));
    assert_eq!(out, "before ✓\n".as_bytes());
}
