//! Antigravity plan quota from the agy CLI: `agy usage --json`, the
//! headless form of its quota display. It sends no prompt (no turn, no
//! tokens) and answers in about a second and a half.
//!
//! The quota comes in groups of models, each with a weekly and a 5-hour
//! limit: "Gemini Models" (bucket ids `gemini-weekly`, `gemini-5h`) are
//! read as the plan's own windows (scope `""`), any other group as
//! `group:<id prefix>` (`3p-…`: the Claude and GPT models, `group:3p`).
//!
//! The answer names no account. agy logs the signed-in Google account
//! (`applyAuthResult: email=…`) in its own log, so the run is pointed at a
//! private temporary log (`--log-file`, which also keeps agy's log folder
//! from growing a file per poll), and the account id is a hash of that
//! email ([`account_from_log`]). The email itself is never returned,
//! stored or logged. tracti runs the CLI rather than calling Google's API, so
//! it never handles agy's tokens.

use super::{Failure, MAX_BODY, pct, plausible_reset, valid_account};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;
use tracti_model::{MeterReading, Provider};

/// The reading's source.
pub const SOURCE: &str = "agy_usage";
/// Longest a run may take before it is killed.
const TIMEOUT: Duration = Duration::from_secs(20);
/// Largest log read for the account line.
const MAX_LOG: u64 = 1024 * 1024;

/// What one `agy usage --json` run gave.
#[derive(Debug, Clone, PartialEq)]
pub struct AgyOutput {
    pub stdout: Vec<u8>,
    /// The account the run was signed in as ([`account_from_log`]).
    pub account_id: Option<String>,
}

/// The agy CLI. [`AgyCli`] runs it; tests answer from memory.
pub trait Agy {
    /// Whether agy is installed here (nothing to poll otherwise).
    fn available(&self) -> bool;
    /// Run `agy usage --json` once.
    fn usage(&self) -> Result<AgyOutput, Failure>;
}

/// The installed agy: `$TRACTI_AGY`, else `agy` on `PATH`, else
/// `~/.local/bin/agy` (where its installer puts it; a GUI- or
/// service-started tracti may lack it on `PATH`).
pub struct AgyCli {
    bin: Option<PathBuf>,
}

impl AgyCli {
    pub fn locate(home: &Path) -> AgyCli {
        let from_env = std::env::var_os("TRACTI_AGY").map(PathBuf::from);
        let on_path = || {
            std::env::var_os("PATH").and_then(|p| {
                std::env::split_paths(&p)
                    .map(|d| d.join("agy"))
                    .find(|f| f.is_file())
            })
        };
        let local = home.join(".local/bin/agy");
        let bin = from_env
            .or_else(on_path)
            .or_else(|| local.is_file().then_some(local));
        AgyCli { bin }
    }
}

impl Agy for AgyCli {
    fn available(&self) -> bool {
        self.bin.is_some()
    }

    fn usage(&self) -> Result<AgyOutput, Failure> {
        let bin = self.bin.as_ref().ok_or_else(|| Failure::new("not-found"))?;
        let dir = private_dir().ok_or_else(|| Failure::new("io"))?;
        let log = dir.join("agy.log");
        let out = run(bin, &log);
        let account_id = read_capped(&log).and_then(|t| account_from_log(&t));
        let _ = std::fs::remove_dir_all(&dir);
        Ok(AgyOutput {
            stdout: out?,
            account_id,
        })
    }
}

/// A fresh directory only this user can read, for agy's log (it names the
/// signed-in account).
fn private_dir() -> Option<PathBuf> {
    let nanos = Utc::now().timestamp_nanos_opt().unwrap_or_default();
    let dir = std::env::temp_dir().join(format!("tracti-agy-{}-{nanos}", std::process::id()));
    let mut b = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(&dir).ok()?;
    Some(dir)
}

/// `agy --log-file LOG usage --json`: stdout, bounded in size and time.
/// Errors are fixed codes; agy's stderr is never read.
fn run(bin: &Path, log: &Path) -> Result<Vec<u8>, Failure> {
    let mut child = Command::new(bin)
        .arg("--log-file")
        .arg(log)
        .args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| Failure::new("not-found"))?;
    let stdout = child.stdout.take().ok_or_else(|| Failure::new("io"))?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(MAX_BODY + 1).read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let out = rx.recv_timeout(TIMEOUT);
    if !matches!(child.try_wait(), Ok(Some(_))) {
        let _ = child.kill();
    }
    let status = child.wait();
    let out = out.map_err(|_| Failure::new("timeout"))?;
    if out.len() as u64 > MAX_BODY {
        return Err(Failure::new("too-large"));
    }
    match status {
        Ok(s) if s.success() => Ok(out),
        Ok(s) => Err(Failure::new(&match s.code() {
            Some(c) => format!("exit-{c}"),
            None => "exit-signal".to_string(),
        })),
        Err(_) => Err(Failure::new("io")),
    }
}

fn read_capped(path: &Path) -> Option<String> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_LOG)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The account id of the last sign-in an agy log records
/// (`applyAuthResult: email=<e>, …`): `g-` and 16 hex digits of the
/// SHA-256 of the trimmed, lowercased email. Stable across machines, and
/// the email cannot be read back from it.
pub fn account_from_log(log: &str) -> Option<String> {
    let line = log.lines().rev().find(|l| l.contains("applyAuthResult:"))?;
    let rest = &line[line.find("email=")? + "email=".len()..];
    let email = rest.split([',', ' ']).next()?.trim().to_lowercase();
    if email.is_empty() || !email.contains('@') {
        return None;
    }
    let digest = Sha256::digest(email.as_bytes());
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    let id = format!("g-{hex}");
    valid_account(&id).then_some(id)
}

/// Poll once: run agy and parse its answer. The account is the run's own
/// sign-in, else `fallback` (the one detected from agy's logs).
pub fn poll(
    agy: &dyn Agy,
    fallback: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Vec<MeterReading>, Failure> {
    let out = agy.usage()?;
    // serde_json rejects NaN/Infinity and bounds nesting depth.
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|_| Failure::new("bad-json"))?;
    let account = out.account_id.or_else(|| fallback.map(str::to_string));
    parse(&v, account.as_deref(), now)
}

/// Readings from an `agy usage --json` answer, observed at `observed`.
/// `status` other than `SUCCESS` (e.g. signed out) is `credentials`; an
/// answer without any usable bucket is `bad-response`.
pub fn parse(
    v: &Value,
    account_id: Option<&str>,
    observed: DateTime<Utc>,
) -> Result<Vec<MeterReading>, Failure> {
    if v.get("status").and_then(Value::as_str) != Some("SUCCESS") {
        return Err(Failure::new("credentials"));
    }
    let groups = v
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .ok_or_else(|| Failure::new("bad-response"))?;
    let mut out: Vec<MeterReading> = Vec::new();
    for b in groups
        .iter()
        .filter_map(|g| g.get("buckets").and_then(Value::as_array))
        .flatten()
    {
        let Some(id) = b.get("id").and_then(Value::as_str) else {
            continue;
        };
        let minutes = match b.get("window").and_then(Value::as_str) {
            Some("5h") => 300,
            Some("weekly") => 10080,
            _ => continue,
        };
        let Some(scope) = scope_of(id) else {
            continue;
        };
        let remaining = b.get("remaining_fraction").and_then(Value::as_f64);
        let Some(used) = remaining
            .filter(|r| (0.0..=1.0).contains(r))
            .and_then(|r| pct(Some(&Value::from((1.0 - r) * 100.0))))
        else {
            continue;
        };
        // The epoch marks a group never used; any time not ahead is no
        // reset either.
        let resets = b
            .get("reset_time")
            .and_then(Value::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.with_timezone(&Utc))
            .filter(|t| *t > observed);
        if !plausible_reset(resets, observed, minutes) {
            continue;
        }
        if out
            .iter()
            .any(|r| r.window_minutes == minutes && r.scope == scope)
        {
            continue;
        }
        out.push(MeterReading {
            provider: Provider::Antigravity,
            account_id: account_id.map(str::to_string),
            window_minutes: minutes,
            scope,
            // Two decimals: the fraction is a float.
            used_percent: (used * 100.0).round() / 100.0,
            resets_at: resets
                .map(|t| DateTime::from_timestamp(t.timestamp(), 0).expect("valid timestamp")),
            observed_at: observed,
            plan: None,
            source: SOURCE.to_string(),
        });
    }
    if out.is_empty() {
        return Err(Failure::new("bad-response"));
    }
    Ok(out)
}

/// `gemini-5h` → `""` (the plan's own windows), `3p-weekly` →
/// `group:3p`. `None` for an id that is not `<group>-<window>`.
fn scope_of(id: &str) -> Option<String> {
    let (group, _) = id.rsplit_once('-')?;
    let ok = (1..=32).contains(&group.len())
        && group
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b));
    match group {
        _ if !ok => None,
        "gemini" => Some(String::new()),
        g => Some(format!("group:{g}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn now() -> DateTime<Utc> {
        "2026-12-07T10:25:09Z".parse().unwrap()
    }

    /// The answer's shape as observed on 2026-12-07 (agy 1.5.25), Gemini
    /// partly used, the Claude/GPT group never used.
    pub(crate) fn sample() -> Value {
        let bucket = |id: &str, window: &str, remaining: f64, reset: &str| {
            serde_json::json!({"id": id, "name": "Limit Remaining", "window": window,
                               "remaining_fraction": remaining, "reset_time": reset})
        };
        serde_json::json!({
            "conversation_id": "", "status": "SUCCESS", "response": "…",
            "usage": {"input_tokens": 0, "output_tokens": 0, "total_tokens": 0},
            "command": {"name": "usage", "data": {"description": "…", "groups": [
                {"name": "Gemini Models", "description": "Models within this group: …",
                 "buckets": [bucket("gemini-weekly", "weekly", 0.82, "2026-12-11T08:00:00Z"),
                             bucket("gemini-5h", "5h", 0.4, "2026-12-07T13:00:00.5Z")]},
                {"name": "Claude and GPT models", "description": "…",
                 "buckets": [bucket("3p-weekly", "weekly", 1.0, "1970-01-01T00:00:00Z"),
                             bucket("3p-5h", "5h", 1.0, "1970-01-01T00:00:00Z")]}]}}
        })
    }

    #[test]
    fn parses_the_observed_shape() {
        let r = parse(&sample(), Some("g-0123456789abcdef"), now()).unwrap();
        let get = |m: u64, s: &str| {
            r.iter()
                .find(|x| x.window_minutes == m && x.scope == s)
                .unwrap()
        };
        assert_eq!(r.len(), 4);
        let w = get(10080, "");
        assert_eq!(w.used_percent, 18.0);
        assert_eq!(w.resets_at, Some("2026-12-11T08:00:00Z".parse().unwrap()));
        assert_eq!(w.source, SOURCE);
        assert_eq!(w.provider, Provider::Antigravity);
        assert_eq!(w.account_id.as_deref(), Some("g-0123456789abcdef"));
        assert_eq!(w.plan, None);
        // Reset times are whole seconds.
        assert_eq!(
            get(300, "").resets_at,
            Some("2026-12-07T13:00:00Z".parse().unwrap())
        );
        assert_eq!(get(300, "").used_percent, 60.0);
        // The never-used group: 0%, no reset.
        let g = get(10080, "group:3p");
        assert_eq!((g.used_percent, g.resets_at), (0.0, None));
        assert_eq!(get(300, "group:3p").resets_at, None);
    }

    #[test]
    fn idle_windows_keep_their_moving_reset() {
        // An idle window reports a reset one full window ahead; the reading
        // keeps it, and `effective_reset_ms` reads it as not started.
        let mut v = sample();
        v["command"]["data"]["groups"][0]["buckets"][1] = serde_json::json!({
            "id": "gemini-5h", "window": "5h", "remaining_fraction": 1,
            "reset_time": "2026-12-07T15:25:09Z"});
        let r = parse(&v, None, now()).unwrap();
        let five = r
            .iter()
            .find(|x| x.window_minutes == 300 && x.scope.is_empty())
            .unwrap();
        assert_eq!(five.used_percent, 0.0);
        let reset = five.resets_at.unwrap().timestamp_millis();
        assert_eq!(
            tracti_model::effective_reset_ms(0.0, now().timestamp_millis(), Some(reset), 300),
            None
        );
    }

    #[test]
    fn bad_answers_are_fixed_codes() {
        let code = |v: Value| parse(&v, None, now()).unwrap_err().code;
        assert_eq!(code(serde_json::json!({"status": "ERROR"})), "credentials");
        assert_eq!(code(serde_json::json!({})), "credentials");
        assert_eq!(
            code(serde_json::json!({"status": "SUCCESS"})),
            "bad-response"
        );
        let mut v = sample();
        for b in v["command"]["data"]["groups"][0]["buckets"]
            .as_array_mut()
            .unwrap()
        {
            b["window"] = "monthly".into();
        }
        v["command"]["data"]["groups"][1]["buckets"] = serde_json::json!([]);
        assert_eq!(code(v), "bad-response");
    }

    #[test]
    fn implausible_buckets_are_left_out() {
        let mut v = sample();
        let b = &mut v["command"]["data"]["groups"][0]["buckets"];
        b[0]["remaining_fraction"] = serde_json::json!(1.5);
        b[1]["reset_time"] = "2026-12-20T00:00:00Z".into();
        v["command"]["data"]["groups"][1]["buckets"][0]["id"] = "bad id!-weekly".into();
        let r = parse(&v, None, now()).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].scope, "group:3p");
        assert_eq!(r[0].window_minutes, 300);
    }

    #[test]
    fn account_is_a_hash_of_the_logged_email() {
        let log = "I1207 04:25:08.150 cache.go:269] not logged in\n\
                   I1207 04:25:08.174560 1 server_oauth.go:221] applyAuthResult: email=Someone@Example.com, authMethod=consumer, quotaProject=\n";
        let id = account_from_log(log).unwrap();
        assert!(id.starts_with("g-") && id.len() == 18, "{id}");
        assert!(!id.to_lowercase().contains("someone"));
        // Case and surrounding space do not matter; another email differs.
        let same = log.replace("Someone@Example.com", "someone@example.com");
        assert_eq!(account_from_log(&same), Some(id.clone()));
        let other = log.replace("Someone@Example.com", "other@example.com");
        assert_ne!(account_from_log(&other), Some(id));
        // No sign-in line, or no email in it: no account.
        assert_eq!(account_from_log("I1207 nothing here\n"), None);
        assert_eq!(
            account_from_log("applyAuthResult: email=, authMethod=consumer"),
            None
        );
    }

    struct Fake {
        out: Result<AgyOutput, Failure>,
        calls: Cell<usize>,
    }

    impl Agy for Fake {
        fn available(&self) -> bool {
            true
        }
        fn usage(&self) -> Result<AgyOutput, Failure> {
            self.calls.set(self.calls.get() + 1);
            self.out.clone()
        }
    }

    #[test]
    fn poll_prefers_the_runs_own_account() {
        let fake = |account: Option<&str>, stdout: &str| Fake {
            out: Ok(AgyOutput {
                stdout: stdout.as_bytes().to_vec(),
                account_id: account.map(str::to_string),
            }),
            calls: Cell::new(0),
        };
        let body = sample().to_string();
        let r = poll(&fake(Some("g-run"), &body), Some("g-detected"), now()).unwrap();
        assert!(r.iter().all(|m| m.account_id.as_deref() == Some("g-run")));
        let r = poll(&fake(None, &body), Some("g-detected"), now()).unwrap();
        assert!(
            r.iter()
                .all(|m| m.account_id.as_deref() == Some("g-detected"))
        );
        let r = poll(&fake(None, &body), None, now()).unwrap();
        assert!(r.iter().all(|m| m.account_id.is_none()));
        assert_eq!(
            poll(&fake(None, "{nope"), None, now()).unwrap_err().code,
            "bad-json"
        );
    }

    #[cfg(unix)]
    #[test]
    fn runs_a_cli_and_reads_its_log() {
        // A stand-in agy: writes a log where --log-file says, prints JSON.
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("agy");
        let body = sample().to_string().replace('\'', "");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\n[ \"$1\" = --log-file ] || exit 3\n\
                 echo 'applyAuthResult: email=a@b.c, authMethod=consumer' > \"$2\"\n\
                 [ \"$3 $4\" = 'usage --json' ] || exit 4\n\
                 echo '{body}'\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let cli = AgyCli {
            bin: Some(bin.clone()),
        };
        assert!(cli.available());
        let out = cli.usage().unwrap();
        let expected = account_from_log("applyAuthResult: email=a@b.c, authMethod=consumer");
        assert!(expected.is_some());
        assert_eq!(out.account_id, expected);
        assert!(parse(&serde_json::from_slice(&out.stdout).unwrap(), None, now()).is_ok());

        std::fs::write(&bin, "#!/bin/sh\nexit 2\n").unwrap();
        assert_eq!(cli.usage().unwrap_err().code, "exit-2");
        let none = AgyCli { bin: None };
        assert!(!none.available());
        assert_eq!(none.usage().unwrap_err().code, "not-found");
    }
}
