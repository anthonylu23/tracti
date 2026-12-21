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
use tracti_model::{ApiErrorKind, jobs::*};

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

pub(super) fn wait(api: &dyn JobsApi, id: JobId, json: bool) -> Result<i32> {
    loop {
        let detail = api.get(id)?;
        if let Some(code) = status(&detail) {
            finish(&detail, json)?;
            return Ok(code);
        }
        thread::sleep(POLL);
    }
}

#[derive(Default)]
struct Cursor {
    attempt: u32,
    offset: u64,
    emitted: bool,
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
                ..Self::default()
            };
        }
        loop {
            if interrupt.is_some_and(|i| i.load(Ordering::Acquire)) {
                return Ok(());
            }
            let chunk = api.logs(
                a.id.job,
                &LogQuery {
                    attempt: self.attempt,
                    offset: self.offset,
                    limit: MAX_CHUNK_BYTES,
                },
            )?;
            ensure!(
                chunk.bytes.len() <= MAX_CHUNK_BYTES as usize
                    && self.offset.checked_add(chunk.bytes.len() as u64) == Some(chunk.next_offset),
                "invalid log chunk"
            );
            if !chunk.bytes.is_empty() || !self.emitted {
                if json {
                    writeln!(writer, "{}", serde_json::to_string(&chunk)?)?;
                } else if self.raw {
                    writer.write_all(&chunk.bytes)?;
                } else {
                    self.carry.extend_from_slice(&chunk.bytes);
                    render_terminal(&mut writer, &mut self.carry, chunk.eof)?;
                }
                writer.flush()?;
                self.emitted = true;
            }
            self.offset = chunk.next_offset;
            if chunk.eof {
                return Ok(());
            }
            ensure!(!chunk.bytes.is_empty(), "log read made no progress");
        }
    }
}

pub(super) fn logs(
    api: &dyn JobsApi,
    id: JobId,
    json: bool,
    follow: bool,
    raw: bool,
) -> Result<()> {
    let mut cursor = Cursor {
        raw: raw || !io::stdout().is_terminal(),
        ..Default::default()
    };
    loop {
        let detail = api.get(id)?;
        cursor.drain(api, &detail, json, io::stdout().lock(), None)?;
        if !follow || status(&detail).is_some() {
            ensure!(cursor.emitted, "no retained container logs");
            return Ok(());
        }
        thread::sleep(POLL);
    }
}

pub(super) fn run(
    api: &dyn JobsApi,
    id: JobId,
    json: bool,
    interrupt: &AtomicBool,
    mut host: tracti_jobs::ForegroundHost,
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
        if cursor
            .drain(api, &detail, false, writer, Some(interrupt))
            .is_err()
            && !warned
        {
            eprintln!("tracti jobs: logs unavailable, still waiting for completion");
            warned = true;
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
    let mut pos = 0;
    while pos < data.len() {
        let (text, error) = match std::str::from_utf8(&data[pos..]) {
            Ok(s) => (s, None),
            Err(e) => (
                std::str::from_utf8(&data[pos..pos + e.valid_up_to()]).unwrap(),
                Some(e),
            ),
        };
        for ch in text.chars() {
            if (ch.is_control() && !matches!(ch, '\n' | '\t'))
                || matches!(ch,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
            {
                write!(out, "{}", ch.escape_default())?;
            } else {
                write!(out, "{ch}")?;
            }
        }
        pos += text.len();
        if let Some(e) = error {
            if e.error_len().is_none() && !eof {
                break;
            }
            let len = e.error_len().unwrap_or(data.len() - pos);
            for byte in &data[pos..pos + len] {
                write!(out, "\\x{byte:02x}")?;
            }
            pos += len;
        }
    }
    data.drain(..pos);
    Ok(())
}
