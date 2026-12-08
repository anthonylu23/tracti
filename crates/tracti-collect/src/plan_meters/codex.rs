//! Codex: `GET https://chatgpt.com/backend-api/wham/usage`.
//!
//! The login is `$CODEX_HOME/auth.json` → `tokens` (`access_token`,
//! `account_id`, `id_token`). An API-key login has no `tokens`: nothing to
//! poll.
//!
//! Readings (source `codex_api`, scope `""`): `rate_limit.primary_window`
//! and `secondary_window`, each `{used_percent, limit_window_seconds,
//! reset_at (Unix s), reset_after_seconds}`; `limit_window_seconds / 60` is
//! the window (300 = 5 hours, 10080 = weekly). `limit_reached: true` (or
//! `allowed: false`) marks the fullest window as full. `plan_type` (`plus`)
//! is the plan.

use super::{
    Credentials, Failure, Request, pct, plausible_reset, read_json_file, valid_account, valid_token,
};
use crate::Roots;
use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use serde_json::Value;
use tracti_model::{MeterReading, Provider};

pub const URL: &str = "https://chatgpt.com/backend-api/wham/usage";
pub const SOURCE: &str = "codex_api";
/// Longest window accepted (31 days), in seconds.
const MAX_WINDOW_SECS: i64 = 31 * 86400;

/// The Codex CLI's ChatGPT login, if this machine has one.
pub fn credentials(roots: &Roots) -> Result<Option<Credentials>, Failure> {
    let Some(auth) = read_json_file(&roots.codex.join("auth.json"))? else {
        return Ok(None);
    };
    let Some(tokens) = auth.get("tokens").filter(|v| v.is_object()) else {
        return Ok(None); // API-key login
    };
    let token = match tokens.get("access_token") {
        Some(Value::String(t)) if valid_token(t) => t.clone(),
        None | Some(Value::Null) => return Ok(None),
        _ => return Err(Failure::new("credentials")),
    };
    let claims = tokens
        .get("id_token")
        .and_then(Value::as_str)
        .and_then(crate::accounts::jwt_claims);
    let account_id = tokens
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            claims.as_ref().and_then(|c| {
                c.pointer("/https:~1~1api.openai.com~1auth/chatgpt_account_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
        })
        .filter(|a| valid_account(a))
        .ok_or_else(|| Failure::new("credentials"))?;
    let plan = claims.as_ref().and_then(|c| {
        c.pointer("/https:~1~1api.openai.com~1auth/chatgpt_plan_type")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    // The access token is a JWT: its `exp` says whether it is still valid
    // (only that claim is read).
    let expires_at = crate::accounts::jwt_claims(&token)
        .and_then(|c| c.get("exp").and_then(Value::as_i64))
        .and_then(|s| Utc.timestamp_opt(s, 0).single());
    Ok(Some(Credentials {
        provider: Provider::Codex,
        account_id,
        plan,
        expires_at,
        token,
    }))
}

pub(super) fn request(c: &Credentials) -> Request {
    Request {
        url: URL,
        headers: vec![
            ("Authorization", format!("Bearer {}", c.token)),
            ("ChatGPT-Account-Id", c.account_id.clone()),
            ("Accept", "application/json".into()),
        ],
    }
}

pub(super) fn looks_valid(payload: &Value) -> bool {
    payload.get("rate_limit").is_some_and(Value::is_object)
}

fn epoch(v: Option<&Value>) -> Option<DateTime<Utc>> {
    let s = v?.as_f64()?;
    (s.is_finite() && s > 0.0 && s < 1e11)
        .then(|| Utc.timestamp_millis_opt((s * 1000.0) as i64).single())
        .flatten()
}

/// Readings from one usage response.
pub fn parse(
    payload: &Value,
    account_id: &str,
    plan: Option<&str>,
    observed: DateTime<Utc>,
) -> Vec<MeterReading> {
    let mut out: Vec<MeterReading> = Vec::new();
    let Some(rl) = payload.get("rate_limit").filter(|v| v.is_object()) else {
        return out;
    };
    let plan = payload
        .get("plan_type")
        .and_then(Value::as_str)
        .filter(|p| super::valid_label(p))
        .or(plan);
    for slot in ["primary_window", "secondary_window"] {
        let Some(w) = rl.get(slot).filter(|v| v.is_object()) else {
            continue;
        };
        let Some(secs) = w
            .get("limit_window_seconds")
            .and_then(Value::as_i64)
            .filter(|s| *s > 0 && *s <= MAX_WINDOW_SECS && s % 60 == 0)
        else {
            continue;
        };
        let minutes = (secs / 60) as u64;
        if out.iter().any(|m| m.window_minutes == minutes) {
            continue;
        }
        let resets = epoch(w.get("reset_at")).or_else(|| {
            w.get("reset_after_seconds")
                .and_then(Value::as_f64)
                .filter(|s| s.is_finite() && *s >= 0.0 && *s <= (secs + 3600) as f64)
                .map(|s| observed + TimeDelta::milliseconds((s * 1000.0) as i64))
        });
        let Some(used) = pct(w.get("used_percent")) else {
            continue;
        };
        if resets.is_none() || !plausible_reset(resets, observed, minutes) {
            continue;
        }
        out.push(MeterReading {
            provider: Provider::Codex,
            account_id: Some(account_id.to_string()),
            window_minutes: minutes,
            scope: String::new(),
            used_percent: used,
            resets_at: resets,
            observed_at: observed,
            plan: plan.map(str::to_string),
            source: SOURCE.into(),
        });
    }
    let blocked = rl.get("limit_reached").and_then(Value::as_bool) == Some(true)
        || rl.get("allowed").and_then(Value::as_bool) == Some(false);
    if blocked && !out.iter().any(|m| m.used_percent >= 100.0) {
        // The fullest window (the longer one on a tie) is the one that hit.
        if let Some(m) = out.iter_mut().max_by(|a, b| {
            a.used_percent
                .total_cmp(&b.used_percent)
                .then(a.window_minutes.cmp(&b.window_minutes))
        }) {
            m.used_percent = 100.0;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan_meters::poll;
    use crate::plan_meters::tests::Canned;
    use base64::Engine as _;
    use serde_json::json;

    fn now() -> DateTime<Utc> {
        "2026-12-06T12:00:00Z".parse().unwrap()
    }

    /// A synthetic response in the shape observed on 2026-12-06.
    fn sample() -> Value {
        let t = now().timestamp();
        json!({
            "user_id": "u", "account_id": "acct-1", "email": "someone@example.com",
            "plan_type": "plus",
            "rate_limit": {
                "allowed": true, "limit_reached": false,
                "primary_window": {"used_percent": 3, "limit_window_seconds": 18000,
                                   "reset_after_seconds": 3600, "reset_at": t + 3600},
                "secondary_window": {"used_percent": 91, "limit_window_seconds": 604800,
                                     "reset_after_seconds": 86400, "reset_at": t + 86400}
            },
            "code_review_rate_limit": null, "additional_rate_limits": null,
            "credits": {"has_credits": false, "balance": "0"},
        })
    }

    #[test]
    fn parses_the_observed_shape() {
        let r = parse(&sample(), "acct-1", Some("other"), now());
        assert_eq!(r.len(), 2);
        assert_eq!((r[0].window_minutes, r[0].used_percent), (300, 3.0));
        assert_eq!((r[1].window_minutes, r[1].used_percent), (10080, 91.0));
        assert_eq!(r[0].resets_at, Some(now() + TimeDelta::hours(1)));
        assert!(r.iter().all(|m| m.scope.is_empty()
            && m.source == SOURCE
            && m.plan.as_deref() == Some("plus")
            && m.account_id.as_deref() == Some("acct-1")));
    }

    #[test]
    fn fallbacks_and_implausible_windows() {
        let p = json!({"rate_limit": {
            "primary_window": {"used_percent": 10, "limit_window_seconds": 18000, "reset_after_seconds": 60},
            // Reset already past.
            "secondary_window": {"used_percent": 20, "limit_window_seconds": 604800,
                                 "reset_at": now().timestamp() - 10},
        }});
        let r = parse(&p, "a", Some("pro"), now());
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].resets_at, Some(now() + TimeDelta::seconds(60)));
        assert_eq!(r[0].plan.as_deref(), Some("pro"));

        let p = json!({"rate_limit": {
            "primary_window": {"used_percent": 10, "limit_window_seconds": 18000},
            "secondary_window": {"used_percent": "x", "limit_window_seconds": 604800, "reset_after_seconds": 60},
        }});
        assert!(parse(&p, "a", None, now()).is_empty());
        assert!(!looks_valid(&json!({"detail": "x"})));
    }

    #[test]
    fn limit_reached_marks_the_fullest_window() {
        let mut p = sample();
        p["rate_limit"]["limit_reached"] = json!(true);
        let r = parse(&p, "a", None, now());
        assert_eq!(r[0].used_percent, 3.0);
        assert_eq!(r[1].used_percent, 100.0);
    }

    fn jwt(claims: Value) -> String {
        let b = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
        format!("eyJhbGciOiJub25lIn0.{b}.SECRETSIG")
    }

    #[test]
    fn reads_credentials_without_leaking_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let roots = Roots::under(dir.path());
        assert!(credentials(&roots).unwrap().is_none());
        std::fs::create_dir_all(&roots.codex).unwrap();
        let write =
            |v: Value| std::fs::write(roots.codex.join("auth.json"), v.to_string()).unwrap();

        write(json!({"OPENAI_API_KEY": "sk-SECRET", "tokens": null}));
        assert!(credentials(&roots).unwrap().is_none());

        let access = jwt(json!({"exp": now().timestamp() + 3600, "secret": "SECRET"}));
        let id = jwt(
            json!({"https://api.openai.com/auth": {"chatgpt_plan_type": "plus",
                                                            "chatgpt_account_id": "acct-9"}}),
        );
        write(json!({"tokens": {"access_token": access, "id_token": id,
                                "refresh_token": "rt-SECRET", "account_id": "acct-1"}}));
        let c = credentials(&roots).unwrap().unwrap();
        assert_eq!(c.account_id, "acct-1");
        assert_eq!(c.plan.as_deref(), Some("plus"));
        assert_eq!(c.expires_at, Some(now() + TimeDelta::hours(1)));
        let req = c.request();
        assert!(
            req.headers
                .contains(&("ChatGPT-Account-Id", "acct-1".into()))
        );
        assert!(
            req.headers
                .iter()
                .any(|(n, v)| *n == "Authorization" && v.ends_with("SECRETSIG"))
        );
        let dump = format!("{c:?} {req:?}");
        assert!(!dump.contains("SECRET"), "{dump}");

        // Account from the id_token when `account_id` is missing.
        write(json!({"tokens": {"access_token": access, "id_token": id}}));
        assert_eq!(credentials(&roots).unwrap().unwrap().account_id, "acct-9");

        write(json!({"tokens": {"access_token": "bad token SECRET", "account_id": "a"}}));
        let e = credentials(&roots).unwrap_err();
        assert_eq!(e.code, "credentials");

        // An expired token is never sent.
        let old = jwt(json!({"exp": now().timestamp() - 1}));
        write(json!({"tokens": {"access_token": old, "account_id": "a"}}));
        let c = credentials(&roots).unwrap().unwrap();
        let t = Canned::status(200, &sample().to_string());
        assert_eq!(poll(&c, &t, now()).unwrap_err().code, "token-expired");
        assert!(t.seen.borrow().is_empty());
    }
}
