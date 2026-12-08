//! Polling state of the providers' plan-usage endpoints (`meter_polls`):
//! when each (provider, account) may be polled next, its backoff and last
//! error. Local to this machine, never synchronized.

use crate::{Store, Tx, from_ms, ms, provider_col};
use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use tracti_model::Provider;

/// One account's polling state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MeterPoll {
    /// Not before this time (backoff after a failure).
    pub next_at: Option<DateTime<Utc>>,
    /// Current backoff; 0 after a success.
    pub backoff_secs: u64,
    pub last_attempt: Option<DateTime<Utc>>,
    pub last_ok: Option<DateTime<Utc>>,
    /// Fixed, credential-free code of the last failure; cleared on success.
    pub last_error: Option<String>,
}

/// One polled account, for status listings.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountPoll {
    pub provider: Provider,
    pub account_id: String,
    pub poll: MeterPoll,
    /// Newest reading of the account, from any machine and source.
    pub newest_reading: Option<DateTime<Utc>>,
}

impl Store {
    /// The polling state of `provider:account_id`, if it was ever polled.
    pub fn meter_poll(&self, provider: Provider, account_id: &str) -> Result<Option<MeterPoll>> {
        Ok(self
            .conn
            .query_row(
                "SELECT next_at, backoff_secs, last_attempt, last_ok, last_error
                 FROM meter_polls WHERE provider = ?1 AND account_id = ?2",
                params![provider_col(provider), account_id],
                |r| {
                    Ok(MeterPoll {
                        next_at: r.get::<_, Option<i64>>(0)?.map(from_ms),
                        backoff_secs: r.get::<_, i64>(1)?.max(0) as u64,
                        last_attempt: r.get::<_, Option<i64>>(2)?.map(from_ms),
                        last_ok: r.get::<_, Option<i64>>(3)?.map(from_ms),
                        last_error: r.get(4)?,
                    })
                },
            )
            .optional()?)
    }

    /// Every account this machine has polled, with its state and the newest
    /// reading of that account (from any machine), by provider and account.
    pub fn meter_polls(&self) -> Result<Vec<AccountPoll>> {
        let mut stmt = self.conn.prepare(
            "SELECT p.provider, p.account_id, p.next_at, p.backoff_secs, p.last_attempt, p.last_ok,
                    p.last_error,
                    (SELECT MAX(m.observed_at) FROM meter_readings m
                      WHERE m.provider = p.provider AND IFNULL(m.account_id, '') = p.account_id)
             FROM meter_polls p ORDER BY p.provider, p.account_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                MeterPoll {
                    next_at: r.get::<_, Option<i64>>(2)?.map(from_ms),
                    backoff_secs: r.get::<_, i64>(3)?.max(0) as u64,
                    last_attempt: r.get::<_, Option<i64>>(4)?.map(from_ms),
                    last_ok: r.get::<_, Option<i64>>(5)?.map(from_ms),
                    last_error: r.get(6)?,
                },
                r.get::<_, Option<i64>>(7)?.map(from_ms),
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (p, account_id, poll, newest_reading) = row?;
            // Rows of providers this build doesn't know are skipped.
            if let Ok(provider) = p.parse::<Provider>() {
                out.push(AccountPoll {
                    provider,
                    account_id,
                    poll,
                    newest_reading,
                });
            }
        }
        Ok(out)
    }

    /// When the newest meter reading of `provider:account_id` was observed,
    /// from any machine and any source. `""` stands for readings without an
    /// account.
    pub fn newest_meter_reading(
        &self,
        provider: Provider,
        account_id: &str,
    ) -> Result<Option<DateTime<Utc>>> {
        let v: Option<i64> = self.conn.query_row(
            "SELECT MAX(observed_at) FROM meter_readings WHERE provider = ?1 AND IFNULL(account_id, '') = ?2",
            params![provider_col(provider), account_id],
            |r| r.get(0),
        )?;
        Ok(v.map(from_ms))
    }

    /// Record a failed poll at `at`: back off until `next_at`.
    pub fn record_meter_poll_failure(
        &self,
        provider: Provider,
        account_id: &str,
        at: DateTime<Utc>,
        code: &str,
        backoff_secs: u64,
        next_at: DateTime<Utc>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meter_polls(provider, account_id, next_at, backoff_secs, last_attempt, last_error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(provider, account_id) DO UPDATE SET next_at = excluded.next_at,
               backoff_secs = excluded.backoff_secs, last_attempt = excluded.last_attempt,
               last_error = excluded.last_error",
            params![
                provider_col(provider),
                account_id,
                ms(next_at),
                backoff_secs.min(i64::MAX as u64) as i64,
                ms(at),
                code
            ],
        )?;
        Ok(())
    }
}

impl Tx<'_> {
    /// Record a successful poll at `at`: clear backoff and error.
    pub fn record_meter_poll_ok(
        &self,
        provider: Provider,
        account_id: &str,
        at: DateTime<Utc>,
    ) -> Result<()> {
        self.tx.execute(
            "INSERT INTO meter_polls(provider, account_id, next_at, backoff_secs, last_attempt, last_ok, last_error)
             VALUES (?1, ?2, NULL, 0, ?3, ?3, NULL)
             ON CONFLICT(provider, account_id) DO UPDATE SET next_at = NULL, backoff_secs = 0,
               last_attempt = excluded.last_attempt, last_ok = excluded.last_ok, last_error = NULL",
            params![provider_col(provider), account_id, ms(at)],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracti_model::MeterReading;

    #[test]
    fn failure_then_success() {
        let mut s = Store::open_in_memory().unwrap();
        let t0: DateTime<Utc> = "2026-12-06T12:00:00Z".parse().unwrap();
        assert_eq!(s.meter_poll(Provider::Claude, "a").unwrap(), None);
        s.record_meter_poll_failure(
            Provider::Claude,
            "a",
            t0,
            "http-429",
            600,
            t0 + chrono::TimeDelta::seconds(600),
        )
        .unwrap();
        let p = s.meter_poll(Provider::Claude, "a").unwrap().unwrap();
        assert_eq!(p.backoff_secs, 600);
        assert_eq!(p.last_error.as_deref(), Some("http-429"));
        assert_eq!(p.next_at, Some(t0 + chrono::TimeDelta::seconds(600)));
        assert_eq!(p.last_ok, None);
        // Other accounts are independent.
        assert_eq!(s.meter_poll(Provider::Codex, "a").unwrap(), None);
        let all = s.meter_polls().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(
            (all[0].provider, all[0].account_id.as_str()),
            (Provider::Claude, "a")
        );
        assert_eq!(all[0].poll.last_error.as_deref(), Some("http-429"));
        assert_eq!(all[0].newest_reading, None, "no readings yet");

        s.tx(|tx| tx.record_meter_poll_ok(Provider::Claude, "a", t0))
            .unwrap();
        let p = s.meter_poll(Provider::Claude, "a").unwrap().unwrap();
        assert_eq!(
            p,
            MeterPoll {
                next_at: None,
                backoff_secs: 0,
                last_attempt: Some(t0),
                last_ok: Some(t0),
                last_error: None,
            }
        );
    }

    #[test]
    fn newest_reading_of_any_machine_and_source() {
        let mut s = Store::open_in_memory().unwrap();
        assert_eq!(s.newest_meter_reading(Provider::Codex, "a").unwrap(), None);
        let t: DateTime<Utc> = "2026-12-06T12:00:00Z".parse().unwrap();
        let r = |at: DateTime<Utc>, source: &str| MeterReading {
            provider: Provider::Codex,
            account_id: Some("a".into()),
            window_minutes: 300,
            scope: String::new(),
            used_percent: 1.0,
            resets_at: None,
            observed_at: at,
            plan: None,
            source: source.into(),
        };
        s.tx(|tx| {
            tx.insert_meter(&r(t, "codex_log"), "m1")?;
            tx.insert_meter(&r(t + chrono::TimeDelta::minutes(1), "codex_api"), "m2")
        })
        .unwrap();
        assert_eq!(
            s.newest_meter_reading(Provider::Codex, "a").unwrap(),
            Some(t + chrono::TimeDelta::minutes(1))
        );
        assert_eq!(s.newest_meter_reading(Provider::Claude, "a").unwrap(), None);
    }
}
