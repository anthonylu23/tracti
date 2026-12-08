//! Polling the providers' plan usage (Claude `oauth/usage`, Codex
//! `wham/usage`, Antigravity `agy usage --json`) into meter readings.
//!
//! Any machine holding a login polls it, but only when the newest reading
//! of that account, from any machine and any source, is older than
//! `[meters] min_interval_secs`: since peers are pulled first, a reading
//! another machine took recently suppresses polling here. Readings are
//! stored under this machine's name, so peers pull them like any other.
//!
//! Failures back off (doubling from `min_interval_secs` up to 15 minutes,
//! honoring `Retry-After`) in the local `meter_polls` table. Errors are
//! fixed codes; tokens are never logged or stored (see
//! [`tracti_collect::plan_meters`]).

use crate::Engine;
use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};
use tracti_collect::plan_meters::antigravity::{self, Agy, AgyCli};
use tracti_collect::plan_meters::{self, MAX_BACKOFF_SECS, Transport};
use tracti_model::Provider;

/// What one [`Engine::poll_meters`] pass did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MeterPollReport {
    /// `(provider:account, readings stored)` for each endpoint polled.
    pub polled: Vec<(String, usize)>,
    /// `(provider:account, error code)` for each poll that failed.
    pub errors: Vec<(String, String)>,
    /// Accounts skipped because a fresh reading exists or backoff is active.
    pub skipped: usize,
}

impl MeterPollReport {
    /// Readings stored by this pass.
    pub fn stored(&self) -> usize {
        self.polled.iter().map(|(_, n)| n).sum()
    }
}

/// One account to poll, and how.
enum How {
    /// The provider's usage endpoint, with this machine's login.
    Http(plan_meters::Credentials),
    /// `agy usage --json`; `detected` is the account from agy's logs.
    Agy { detected: Option<String> },
}

impl Engine {
    /// Poll the plan usage of every account this machine can (a login's
    /// endpoint; agy's CLI), unless the newest reading (from any machine)
    /// is fresh or the account is backing off. `force` ignores freshness
    /// (not backoff). Call after scanning and pulling.
    pub fn poll_meters(&mut self, force: bool) -> Result<MeterPollReport> {
        let agy = AgyCli::locate(&self.roots.home);
        self.poll_meters_with(force, &plan_meters::Https::default(), &agy, Utc::now())
    }

    /// [`Engine::poll_meters`] over `transport` and `agy`, at `now`.
    pub fn poll_meters_with(
        &mut self,
        force: bool,
        transport: &dyn Transport,
        agy: &dyn Agy,
        now: DateTime<Utc>,
    ) -> Result<MeterPollReport> {
        let cfg = self.config.meters.clone();
        let min_interval = cfg.min_interval_secs;
        let mut report = MeterPollReport::default();
        // (provider, poll-state account key, report key, how)
        let mut targets: Vec<(Provider, String, String, How)> = Vec::new();
        for (provider, enabled) in [(Provider::Claude, cfg.claude), (Provider::Codex, cfg.codex)] {
            if !enabled {
                continue;
            }
            match plan_meters::credentials(provider, &self.roots) {
                Ok(Some(c)) => {
                    targets.push((provider, c.account_id.clone(), c.key(), How::Http(c)))
                }
                Ok(None) => {}
                Err(f) => report.errors.push((provider.as_str().to_string(), f.code)),
            }
        }
        if cfg.antigravity && self.roots.antigravity.is_dir() && agy.available() {
            let p = Provider::Antigravity;
            let detected = self.store.sole_account(p, &self.machine)?;
            // Without a known account, poll state is kept under "".
            let account = detected.clone().unwrap_or_default();
            let key = match &detected {
                Some(a) => format!("{}:{a}", p.as_str()),
                None => p.as_str().to_string(),
            };
            targets.push((p, account, key, How::Agy { detected }));
        }
        for (provider, account, key, how) in targets {
            let state = self
                .store
                .meter_poll(provider, &account)?
                .unwrap_or_default();
            // Backing off (a `next_at` beyond the longest backoff means the
            // clock went back: ignore it).
            let max_wait = TimeDelta::seconds(MAX_BACKOFF_SECS as i64 + 60);
            if state
                .next_at
                .is_some_and(|t| now < t && t <= now + max_wait)
            {
                report.skipped += 1;
                continue;
            }
            if !force {
                let interval = TimeDelta::seconds(min_interval.min(i64::MAX as u64 / 1000) as i64);
                let newest = self
                    .store
                    .newest_meter_reading(provider, &account)?
                    .max(state.last_ok);
                if newest.is_some_and(|t| t > now - interval && t <= now + interval) {
                    report.skipped += 1;
                    continue;
                }
            }
            let polled = match &how {
                How::Http(creds) => plan_meters::poll(creds, transport, now),
                How::Agy { detected } => antigravity::poll(agy, detected.as_deref(), now),
            };
            match polled {
                Ok(mut readings) => {
                    if let Some(plan) = self.account_plan(provider, &account)? {
                        for r in &mut readings {
                            r.plan = Some(plan.clone());
                        }
                    }
                    let machine = self.machine.clone();
                    self.store.tx(|tx| {
                        for r in &readings {
                            tx.insert_meter(r, &machine)?;
                        }
                        tx.record_meter_poll_ok(provider, &account, now)
                    })?;
                    report.polled.push((key, readings.len()));
                }
                Err(f) => {
                    let backoff = (state.backoff_secs.saturating_mul(2))
                        .max(min_interval)
                        .min(MAX_BACKOFF_SECS);
                    let wait = backoff.max(f.retry_after.unwrap_or(0).min(MAX_BACKOFF_SECS));
                    self.store.record_meter_poll_failure(
                        provider,
                        &account,
                        now,
                        &f.code,
                        backoff,
                        now + TimeDelta::seconds(wait as i64),
                    )?;
                    tracing::debug!(account = key, code = f.code, "plan meter poll failed");
                    report.errors.push((key, f.code));
                }
            }
        }
        Ok(report)
    }

    /// Claude: the plan `tracti accounts` shows (e.g. the display name from
    /// `~/.claude.json`) wins over the one derived from the credentials.
    /// Codex readings keep the response's `plan_type`, like `codex_log`.
    fn account_plan(&self, provider: Provider, account: &str) -> Result<Option<String>> {
        if provider != Provider::Claude {
            return Ok(None);
        }
        Ok(self
            .store
            .accounts()?
            .into_iter()
            .find(|a| a.provider == provider && a.account_id == account)
            .and_then(|a| a.plan))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EngineOptions;
    use std::cell::RefCell;
    use std::path::Path;
    use tracti_collect::Roots;
    use tracti_collect::plan_meters::antigravity::AgyOutput;
    use tracti_collect::plan_meters::{Failure, HttpResponse, Request};
    use tracti_model::TractiApi;

    /// Answers from a queue (the last answer repeats); counts requests.
    struct Fake {
        answers: RefCell<Vec<Result<HttpResponse, Failure>>>,
        seen: RefCell<Vec<String>>,
    }

    impl Fake {
        fn new(answers: Vec<Result<HttpResponse, Failure>>) -> Fake {
            Fake {
                answers: RefCell::new(answers),
                seen: RefCell::default(),
            }
        }
        fn calls(&self) -> usize {
            self.seen.borrow().len()
        }
    }

    impl Transport for Fake {
        fn get(&self, req: &Request) -> Result<HttpResponse, Failure> {
            self.seen.borrow_mut().push(format!("{req:?} {}", req.url));
            let mut a = self.answers.borrow_mut();
            if a.len() > 1 {
                a.remove(0)
            } else {
                a[0].clone()
            }
        }
    }

    /// No agy installed.
    struct NoAgy;

    impl Agy for NoAgy {
        fn available(&self) -> bool {
            false
        }
        fn usage(&self) -> Result<AgyOutput, Failure> {
            panic!("agy is not installed")
        }
    }

    /// agy answering from a queue (the last answer repeats); counts runs.
    struct FakeAgy {
        answers: RefCell<Vec<Result<AgyOutput, Failure>>>,
        calls: RefCell<usize>,
    }

    impl FakeAgy {
        fn new(answers: Vec<Result<AgyOutput, Failure>>) -> FakeAgy {
            FakeAgy {
                answers: RefCell::new(answers),
                calls: RefCell::new(0),
            }
        }
        fn calls(&self) -> usize {
            *self.calls.borrow()
        }
    }

    impl Agy for FakeAgy {
        fn available(&self) -> bool {
            true
        }
        fn usage(&self) -> Result<AgyOutput, Failure> {
            *self.calls.borrow_mut() += 1;
            let mut a = self.answers.borrow_mut();
            if a.len() > 1 {
                a.remove(0)
            } else {
                a[0].clone()
            }
        }
    }

    /// `agy usage --json` at [`t0`]: Gemini 5h at 30%, weekly at 12%, the
    /// Claude/GPT group never used.
    fn agy_answer(account: Option<&str>) -> Result<AgyOutput, Failure> {
        let b = |id: &str, window: &str, remaining: f64, reset: &str| {
            serde_json::json!({"id": id, "window": window,
                               "remaining_fraction": remaining, "reset_time": reset})
        };
        let v = serde_json::json!({"status": "SUCCESS", "command": {"name": "usage", "data": {"groups": [
            {"name": "Gemini Models", "buckets": [
                b("gemini-weekly", "weekly", 0.88, "2026-12-10T00:00:00Z"),
                b("gemini-5h", "5h", 0.7, "2026-12-06T14:00:00Z")]},
            {"name": "Claude and GPT models", "buckets": [
                b("3p-weekly", "weekly", 1.0, "1970-01-01T00:00:00Z"),
                b("3p-5h", "5h", 1.0, "1970-01-01T00:00:00Z")]}]}}});
        Ok(AgyOutput {
            stdout: v.to_string().into_bytes(),
            account_id: account.map(str::to_string),
        })
    }

    fn with_agy(home: &Path) {
        std::fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
    }

    fn ok(body: &str) -> Result<HttpResponse, Failure> {
        status(200, body, None)
    }

    fn status(code: u16, body: &str, retry: Option<&str>) -> Result<HttpResponse, Failure> {
        Ok(HttpResponse {
            status: code,
            retry_after: retry.map(str::to_string),
            body: body.as_bytes().to_vec(),
        })
    }

    fn t0() -> DateTime<Utc> {
        "2026-12-06T12:00:00Z".parse().unwrap()
    }

    fn claude_body() -> String {
        serde_json::json!({
            "five_hour": null,
            "seven_day": {"utilization": 40.0, "utilization_precise": 39.6,
                          "resets_at": "2026-12-12T06:00:00+00:00"},
            "limits": [{"kind": "weekly_scoped", "percent": 61, "percent_precise": 60.9,
                        "resets_at": "2026-12-12T06:00:00+00:00",
                        "scope": {"model": {"display_name": "Fable"}}}],
        })
        .to_string()
    }

    fn engine(home: &Path, machine: &str, config: &str) -> crate::Engine {
        std::fs::write(home.join("config.toml"), config).unwrap();
        crate::Engine::open(EngineOptions {
            db: Some(home.join("tracti.db")),
            config: Some(home.join("config.toml")),
            roots: Some(Roots::under(home)),
            machine: Some(machine.into()),
        })
        .unwrap()
    }

    fn with_claude_login(home: &Path) {
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::write(
            home.join(".claude/.credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-SECRETSECRET","refreshToken":"sk-ant-ort01-SECRETREFRESH",
                "expiresAt":4102444800000,"accountUuid":"acct-c","subscriptionType":"max",
                "rateLimitTier":"default_claude_max_5x"}}"#,
        )
        .unwrap();
    }

    #[test]
    fn no_logins_no_requests() {
        let dir = tempfile::tempdir().unwrap();
        let mut e = engine(dir.path(), "m1", "");
        let fake = Fake::new(vec![ok("{}")]);
        let r = e.poll_meters_with(true, &fake, &NoAgy, t0()).unwrap();
        assert_eq!(r, MeterPollReport::default());
        assert_eq!(fake.calls(), 0);
    }

    #[test]
    fn polls_stores_and_respects_freshness() {
        let dir = tempfile::tempdir().unwrap();
        with_claude_login(dir.path());
        let mut e = engine(dir.path(), "m1", "");
        let fake = Fake::new(vec![ok(&claude_body())]);

        let r = e.poll_meters_with(false, &fake, &NoAgy, t0()).unwrap();
        assert_eq!(r.polled, vec![("claude:acct-c".to_string(), 2)]);
        assert_eq!(r.stored(), 2);
        assert_eq!(fake.calls(), 1);
        let meters = e.meters().unwrap();
        assert_eq!(meters.len(), 2);
        assert!(meters.iter().all(|m| m.machine == "m1"
            && m.source == "claude_oauth_usage"
            && m.plan.as_deref() == Some("Max 5x")
            && m.account_id.as_deref() == Some("acct-c")));
        assert!(
            meters
                .iter()
                .any(|m| m.scope == "model:Fable" && m.used_percent == 60.9)
        );

        // Fresh: not polled again within min_interval, unless forced.
        let later = t0() + TimeDelta::seconds(299);
        let r = e.poll_meters_with(false, &fake, &NoAgy, later).unwrap();
        assert_eq!((r.skipped, fake.calls()), (1, 1));
        let r = e.poll_meters_with(true, &fake, &NoAgy, later).unwrap();
        assert_eq!((r.polled.len(), fake.calls()), (1, 2));
        // Stale again after the interval.
        let r = e
            .poll_meters_with(false, &fake, &NoAgy, later + TimeDelta::seconds(301))
            .unwrap();
        assert_eq!((r.polled.len(), fake.calls()), (1, 3));
        // Re-polling never duplicates a reading.
        let n: i64 = e
            .store()
            .conn()
            .query_row("SELECT COUNT(*) FROM meter_readings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 6);
    }

    #[test]
    fn a_recent_reading_from_another_machine_suppresses_polling() {
        let dir = tempfile::tempdir().unwrap();
        with_claude_login(dir.path());
        let mut e = engine(dir.path(), "m1", "[meters]\nmin_interval_secs = 600\n");
        let pulled = tracti_model::MeterReading {
            provider: Provider::Claude,
            account_id: Some("acct-c".into()),
            window_minutes: 10080,
            scope: String::new(),
            used_percent: 10.0,
            resets_at: None,
            observed_at: t0() - TimeDelta::seconds(500),
            plan: None,
            source: "claude_oauth_usage".into(),
        };
        e.store_mut()
            .tx(|tx| tx.insert_meter(&pulled, "other-machine"))
            .unwrap();
        let fake = Fake::new(vec![ok(&claude_body())]);
        let r = e.poll_meters_with(false, &fake, &NoAgy, t0()).unwrap();
        assert_eq!((r.skipped, fake.calls()), (1, 0));
        let r = e
            .poll_meters_with(false, &fake, &NoAgy, t0() + TimeDelta::seconds(101))
            .unwrap();
        assert_eq!((r.polled.len(), fake.calls()), (1, 1));
    }

    #[test]
    fn failures_back_off_and_never_leak_tokens() {
        let dir = tempfile::tempdir().unwrap();
        with_claude_login(dir.path());
        let mut e = engine(dir.path(), "m1", "");
        let fake = Fake::new(vec![
            status(429, "{\"error\":\"SECRET\"}", Some("700")),
            status(500, "", None),
            Err(Failure::new("network")),
            ok(&claude_body()),
        ]);
        let poll = |e: &mut crate::Engine, at| e.poll_meters_with(true, &fake, &NoAgy, at).unwrap();

        let r = poll(&mut e, t0());
        assert_eq!(r.errors, vec![("claude:acct-c".into(), "http-429".into())]);
        let st = e
            .store()
            .meter_poll(Provider::Claude, "acct-c")
            .unwrap()
            .unwrap();
        assert_eq!(st.backoff_secs, 300);
        // Retry-After (700 s) wins over the 300 s backoff; force does not
        // bypass it.
        assert_eq!(st.next_at, Some(t0() + TimeDelta::seconds(700)));
        let r = poll(&mut e, t0() + TimeDelta::seconds(699));
        assert_eq!((r.skipped, fake.calls()), (1, 1));

        let t = t0() + TimeDelta::seconds(700);
        let r = poll(&mut e, t);
        assert_eq!(r.errors[0].1, "http-500");
        let st = e
            .store()
            .meter_poll(Provider::Claude, "acct-c")
            .unwrap()
            .unwrap();
        assert_eq!(
            (st.backoff_secs, st.next_at),
            (600, Some(t + TimeDelta::seconds(600)))
        );

        let t = t + TimeDelta::seconds(600);
        assert_eq!(poll(&mut e, t).errors[0].1, "network");
        let st = e
            .store()
            .meter_poll(Provider::Claude, "acct-c")
            .unwrap()
            .unwrap();
        assert_eq!(st.backoff_secs, 900, "capped at 15 minutes");
        assert_eq!(st.last_error.as_deref(), Some("network"));

        let t = t + TimeDelta::seconds(900);
        let r = poll(&mut e, t);
        assert_eq!(r.polled.len(), 1);
        let st = e
            .store()
            .meter_poll(Provider::Claude, "acct-c")
            .unwrap()
            .unwrap();
        assert_eq!(
            (st.backoff_secs, st.next_at, st.last_error),
            (0, None, None)
        );
        assert_eq!(st.last_ok, Some(t));

        // Nothing token-like anywhere a user or peer could see.
        let dump = format!(
            "{r:?} {:?} {:?} {:?}",
            e.store().meter_poll(Provider::Claude, "acct-c").unwrap(),
            e.meters().unwrap(),
            fake.seen.borrow()
        );
        assert!(!dump.contains("SECRET"), "{dump}");
        let db = std::fs::read(dir.path().join("tracti.db")).unwrap();
        let wal = std::fs::read(dir.path().join("tracti.db-wal")).unwrap_or_default();
        for bytes in [db, wal] {
            assert!(!bytes.windows(6).any(|w| w == b"SECRET"));
        }
    }

    #[test]
    fn credential_problems_and_disabled_providers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
        std::fs::write(
            dir.path().join(".claude/.credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-SECRETSECRET","expiresAt":1000,"accountUuid":"acct-c"}}"#,
        )
        .unwrap();
        let mut e = engine(dir.path(), "m1", "");
        let fake = Fake::new(vec![ok(&claude_body())]);
        let r = e.poll_meters_with(false, &fake, &NoAgy, t0()).unwrap();
        assert_eq!(
            r.errors,
            vec![("claude:acct-c".into(), "token-expired".into())]
        );
        assert_eq!(fake.calls(), 0);

        std::fs::write(dir.path().join(".claude/.credentials.json"), "{SECRET").unwrap();
        let r = e.poll_meters_with(false, &fake, &NoAgy, t0()).unwrap();
        assert_eq!(r.errors, vec![("claude".into(), "credentials".into())]);
        assert!(!format!("{r:?}").contains("SECRET"));

        with_claude_login(dir.path());
        let mut e = engine(dir.path(), "m1", "[meters]\nclaude = false\n");
        let r = e.poll_meters_with(true, &fake, &NoAgy, t0()).unwrap();
        assert_eq!(r, MeterPollReport::default());
        assert_eq!(fake.calls(), 0);
    }

    #[test]
    fn codex_login_is_polled_too() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".codex")).unwrap();
        std::fs::write(
            dir.path().join(".codex/auth.json"),
            r#"{"tokens":{"access_token":"opaque-SECRET-token","account_id":"acct-x"}}"#,
        )
        .unwrap();
        let mut e = engine(dir.path(), "m1", "");
        let at = t0().timestamp();
        let body = serde_json::json!({"plan_type": "plus", "rate_limit": {
            "primary_window": {"used_percent": 3, "limit_window_seconds": 18000, "reset_at": at + 3600},
            "secondary_window": {"used_percent": 91, "limit_window_seconds": 604800, "reset_at": at + 86400}}});
        let fake = Fake::new(vec![ok(&body.to_string())]);
        let r = e.poll_meters_with(false, &fake, &NoAgy, t0()).unwrap();
        assert_eq!(r.polled, vec![("codex:acct-x".to_string(), 2)]);
        assert!(fake.seen.borrow()[0].contains("wham/usage"));
        let m = e.meters().unwrap();
        assert!(
            m.iter()
                .all(|m| m.source == "codex_api" && m.plan.as_deref() == Some("plus"))
        );
    }

    #[test]
    fn agy_is_polled_without_an_account_and_respects_freshness() {
        let dir = tempfile::tempdir().unwrap();
        with_agy(dir.path());
        let mut e = engine(dir.path(), "m1", "");
        let http = Fake::new(vec![ok("{}")]);
        let agy = FakeAgy::new(vec![agy_answer(None)]);

        let r = e.poll_meters_with(false, &http, &agy, t0()).unwrap();
        assert_eq!(r.polled, vec![("antigravity".to_string(), 4)]);
        assert_eq!((agy.calls(), http.calls()), (1, 0));
        let m = e.meters().unwrap();
        assert!(m.iter().all(|m| m.provider == Provider::Antigravity
            && m.account_id.is_none()
            && m.source == "agy_usage"));
        let five = m
            .iter()
            .find(|m| m.window_minutes == 300 && m.scope.is_empty())
            .unwrap();
        assert_eq!(five.used_percent, 30.0);
        assert!(
            m.iter()
                .any(|m| m.scope == "group:3p" && m.resets_at.is_none())
        );

        // Readings without an account still count as fresh.
        let later = t0() + TimeDelta::seconds(299);
        let r = e.poll_meters_with(false, &http, &agy, later).unwrap();
        assert_eq!((r.skipped, agy.calls()), (1, 1));
        let r = e
            .poll_meters_with(false, &http, &agy, later + TimeDelta::seconds(2))
            .unwrap();
        assert_eq!((r.polled.len(), agy.calls()), (1, 2));
    }

    #[test]
    fn agy_account_comes_from_its_log_and_never_the_email() {
        let dir = tempfile::tempdir().unwrap();
        with_agy(dir.path());
        let log = dir.path().join(".gemini/antigravity-cli/log");
        std::fs::create_dir_all(&log).unwrap();
        let line = "I1207 server_oauth.go:221] applyAuthResult: email=SECRET-person@example.com, authMethod=consumer\n";
        std::fs::write(log.join("cli-20261206_110000.log"), line).unwrap();
        let mut e = engine(dir.path(), "m1", "");
        e.scan(false).unwrap();
        let id = tracti_collect::plan_meters::antigravity::account_from_log(line).unwrap();
        assert!(
            e.accounts()
                .unwrap()
                .iter()
                .any(|a| a.provider == Provider::Antigravity && a.account_id == id)
        );
        // The run reports the same account; poll state is kept under it.
        let agy = FakeAgy::new(vec![agy_answer(Some(&id))]);
        let r = e
            .poll_meters_with(false, &Fake::new(vec![ok("{}")]), &agy, t0())
            .unwrap();
        assert_eq!(r.polled, vec![(format!("antigravity:{id}"), 4)]);
        assert!(
            e.store()
                .meter_poll(Provider::Antigravity, &id)
                .unwrap()
                .is_some()
        );
        assert!(
            e.meters()
                .unwrap()
                .iter()
                .all(|m| m.account_id.as_deref() == Some(id.as_str()))
        );
        drop(e);
        let db = std::fs::read(dir.path().join("tracti.db")).unwrap();
        let wal = std::fs::read(dir.path().join("tracti.db-wal")).unwrap_or_default();
        for bytes in [db, wal] {
            assert!(!bytes.windows(6).any(|w| w == b"SECRET"));
        }
    }

    #[test]
    fn agy_failures_back_off_and_absence_is_silent() {
        let dir = tempfile::tempdir().unwrap();
        let http = Fake::new(vec![ok("{}")]);
        let agy = FakeAgy::new(vec![Err(Failure::new("exit-1")), agy_answer(None)]);
        // No agy state directory: not polled.
        let mut e = engine(dir.path(), "m1", "");
        let r = e.poll_meters_with(true, &http, &agy, t0()).unwrap();
        assert_eq!((r, agy.calls()), (MeterPollReport::default(), 0));
        // Not installed: not polled, no error.
        with_agy(dir.path());
        let r = e.poll_meters_with(true, &http, &NoAgy, t0()).unwrap();
        assert_eq!(r, MeterPollReport::default());
        // Disabled in the config.
        let mut off = engine(dir.path(), "m1", "[meters]\nantigravity = false\n");
        let r = off.poll_meters_with(true, &http, &agy, t0()).unwrap();
        assert_eq!((r, agy.calls()), (MeterPollReport::default(), 0));

        let mut e = engine(dir.path(), "m1", "");
        let r = e.poll_meters_with(true, &http, &agy, t0()).unwrap();
        assert_eq!(r.errors, vec![("antigravity".into(), "exit-1".into())]);
        let st = e
            .store()
            .meter_poll(Provider::Antigravity, "")
            .unwrap()
            .unwrap();
        assert_eq!(st.backoff_secs, 300);
        let r = e
            .poll_meters_with(true, &http, &agy, t0() + TimeDelta::seconds(299))
            .unwrap();
        assert_eq!((r.skipped, agy.calls()), (1, 1));
        let r = e
            .poll_meters_with(true, &http, &agy, t0() + TimeDelta::seconds(300))
            .unwrap();
        assert_eq!(r.polled, vec![("antigravity".to_string(), 4)]);
    }
}
