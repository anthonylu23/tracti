//! Claude: `GET https://api.anthropic.com/api/oauth/usage`.
//!
//! The login is `~/.claude/.credentials.json` → `claudeAiOauth`
//! (`accessToken`, `accountUuid`, `expiresAt` in ms, `subscriptionType`,
//! `rateLimitTier`). On macOS Claude Code keeps it in the Keychain: no file,
//! no polling there.
//!
//! Readings (source `claude_oauth_usage`):
//!
//! | Response                                   | Window | Scope            |
//! |--------------------------------------------|--------|------------------|
//! | `five_hour`                                | 300    | `""`             |
//! | `seven_day`                                | 10080  | `""`             |
//! | `limits[]` `kind: weekly_scoped` (model)   | 10080  | `model:<name>`   |
//! | `seven_day_opus` / `seven_day_sonnet`      | 10080  | `model:opus` / `model:sonnet` |
//! | `seven_day_breakdown.rows[]`               | 10080  | `surface:<key>`  |
//!
//! A `null` window means the plan has no such limit: nothing is stored for
//! it. A present but malformed window is skipped.

use super::{
    Credentials, Failure, Request, pct, plausible_reset, read_json_file, valid_account,
    valid_label, valid_token,
};
use crate::Roots;
use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use serde_json::Value;
use tracti_model::{MeterReading, Provider};

pub const URL: &str = "https://api.anthropic.com/api/oauth/usage";
pub const SOURCE: &str = "claude_oauth_usage";
const WEEK: u64 = 10080;

/// The Claude Code login, if this machine has one in a file.
pub fn credentials(roots: &Roots) -> Result<Option<Credentials>, Failure> {
    let Some(file) = read_json_file(&roots.claude.join(".credentials.json"))? else {
        return Ok(None);
    };
    let Some(oauth) = file.get("claudeAiOauth").filter(|v| v.is_object()) else {
        return Ok(None); // e.g. only MCP logins: no subscription to poll
    };
    let token = match oauth.get("accessToken") {
        Some(Value::String(t)) if valid_token(t) => t.clone(),
        _ => return Err(Failure::new("credentials")),
    };
    let str_at = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let account_id = str_at(oauth, "accountUuid")
        .or_else(|| {
            // Older logins keep the account only in ~/.claude.json.
            read_json_file(&roots.home.join(".claude.json"))
                .ok()
                .flatten()
                .and_then(|p| {
                    p.pointer("/oauthAccount/accountUuid")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
        })
        .filter(|a| valid_account(a))
        .ok_or_else(|| Failure::new("credentials"))?;
    let expires_at = oauth
        .get("expiresAt")
        .and_then(Value::as_i64)
        .and_then(|ms| Utc.timestamp_millis_opt(ms).single());
    let plan = crate::accounts::claude_plan_from(
        str_at(oauth, "subscriptionType").as_deref(),
        str_at(oauth, "rateLimitTier").as_deref(),
    );
    Ok(Some(Credentials {
        provider: Provider::Claude,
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
            ("anthropic-beta", "oauth-2025-04-20".into()),
        ],
    }
}

/// The response is an object naming at least one of the plan-wide windows
/// (even if `null`). Anything else means the API changed.
pub(super) fn looks_valid(payload: &Value) -> bool {
    payload
        .as_object()
        .is_some_and(|o| o.contains_key("five_hour") || o.contains_key("seven_day"))
}

/// A timestamp, rounded to the nearest second: reset times jitter by
/// sub-second amounts between responses (`05:59:59.611` and
/// `06:00:00.019` for the same window), and rounding keeps one window's
/// reset identical across readings.
fn parse_time(v: Option<&Value>) -> Result<Option<DateTime<Utc>>, ()> {
    use chrono::DurationRound;
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => DateTime::parse_from_rfc3339(s)
            .map_err(|_| ())
            .and_then(|t| {
                t.with_timezone(&Utc)
                    .duration_round(chrono::TimeDelta::seconds(1))
                    .map_err(|_| ())
            })
            .map(Some),
        Some(_) => Err(()),
    }
}

/// Readings from one usage response.
pub fn parse(
    payload: &Value,
    account_id: &str,
    plan: Option<&str>,
    observed: DateTime<Utc>,
) -> Vec<MeterReading> {
    let mut out: Vec<MeterReading> = Vec::new();
    let Some(obj) = payload.as_object() else {
        return out;
    };
    let mut push = |minutes: u64, scope: String, used: f64, resets: Option<DateTime<Utc>>| {
        if out
            .iter()
            .any(|m| m.window_minutes == minutes && m.scope == scope)
        {
            return;
        }
        out.push(MeterReading {
            provider: Provider::Claude,
            account_id: Some(account_id.to_string()),
            window_minutes: minutes,
            scope,
            used_percent: used,
            resets_at: resets,
            observed_at: observed,
            plan: plan.map(str::to_string),
            source: SOURCE.into(),
        });
    };

    // A `{utilization[_precise], resets_at}` window; `None` when null,
    // malformed or implausible.
    let window = |w: Option<&Value>, minutes: u64| -> Option<(f64, Option<DateTime<Utc>>)> {
        let w = w?.as_object()?;
        let used = pct(w.get("utilization_precise").filter(|v| !v.is_null()))
            .or_else(|| pct(w.get("utilization")))?;
        let resets = parse_time(w.get("resets_at")).ok()?;
        plausible_reset(resets, observed, minutes).then_some((used, resets))
    };

    for (key, minutes) in [("five_hour", 300), ("seven_day", WEEK)] {
        if let Some((used, resets)) = window(obj.get(key), minutes) {
            push(minutes, String::new(), used, resets);
        }
    }
    let week_reset = window(obj.get("seven_day"), WEEK).and_then(|(_, r)| r);

    // `limits[]`: model-scoped weekly limits (and the plan-wide one again).
    for l in obj
        .get("limits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let scope = match l.get("kind").and_then(Value::as_str) {
            Some("weekly_scoped") => match l
                .pointer("/scope/model/display_name")
                .and_then(Value::as_str)
                .filter(|n| valid_label(n))
            {
                Some(name) => format!("model:{name}"),
                None => continue,
            },
            // Same as `seven_day`; only used if that was missing.
            Some("weekly_all") => String::new(),
            _ => continue,
        };
        let Some(used) = pct(l.get("percent_precise").filter(|v| !v.is_null()))
            .or_else(|| pct(l.get("percent")))
        else {
            continue;
        };
        let Ok(resets) = parse_time(l.get("resets_at")) else {
            continue;
        };
        if plausible_reset(resets, observed, WEEK) {
            push(WEEK, scope, used, resets);
        }
    }

    // Older per-model windows.
    for (key, model) in [("seven_day_opus", "opus"), ("seven_day_sonnet", "sonnet")] {
        if let Some((used, resets)) = window(obj.get(key), WEEK) {
            push(WEEK, format!("model:{model}"), used, resets);
        }
    }

    // Each surface's share of the weekly window, in % of the limit.
    if let Some(b) = obj.get("seven_day_breakdown").filter(|b| b.is_object()) {
        let resets = week_reset.or_else(|| {
            parse_time(b.get("window_started_at"))
                .ok()
                .flatten()
                .map(|s| s + TimeDelta::minutes(WEEK as i64))
        });
        if resets.is_some() && plausible_reset(resets, observed, WEEK) {
            for row in b
                .get("rows")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(key) = row
                    .get("key")
                    .and_then(Value::as_str)
                    .filter(|k| valid_label(k))
                else {
                    continue;
                };
                if let Some(used) = pct(row.get("percent_of_limit")) {
                    push(WEEK, format!("surface:{key}"), used, resets);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan_meters::tests::Canned;
    use crate::plan_meters::{HttpResponse, poll};
    use serde_json::json;

    fn now() -> DateTime<Utc> {
        "2026-12-06T12:00:00Z".parse().unwrap()
    }

    /// A synthetic response in the shape observed on 2026-12-06.
    fn sample() -> Value {
        json!({
            "five_hour": null,
            "seven_day": {"utilization": 40.0, "utilization_precise": 39.6,
                          "resets_at": "2026-12-12T06:00:00.019903+00:00", "limit_dollars": null},
            "seven_day_opus": null, "seven_day_sonnet": null, "seven_day_oauth_apps": null,
            "limits": [
                {"kind": "weekly_all", "group": "weekly", "percent": 40, "percent_precise": 39.6,
                 "severity": "normal", "resets_at": "2026-12-12T06:00:00.019903+00:00",
                 "scope": null, "is_active": false},
                {"kind": "weekly_scoped", "group": "weekly", "percent": 61, "percent_precise": 60.9,
                 "resets_at": "2026-12-12T06:00:00.019903+00:00",
                 "scope": {"model": {"id": null, "display_name": "Fable"}, "surface": null},
                 "is_active": true},
                {"kind": "something_new", "percent": 5, "resets_at": null}
            ],
            "seven_day_breakdown": {"as_of": "2026-12-06T11:59:00+00:00",
                "window_started_at": "2026-12-05T06:00:00.019903+00:00",
                "rows": [
                    {"key": "claude_code", "display_name": "Claude Code", "percent": 100, "percent_of_limit": 40},
                    {"key": "chat", "percent": 0, "percent_of_limit": 0},
                    {"key": "cowork", "percent": 0, "percent_of_limit": 0},
                    {"key": "other", "percent": 0, "percent_of_limit": 0}
                ]},
            "weekly_scoped_shares": [{"limit_index": 1, "used_percent_of_weekly": 31,
                                      "allowance_percent_of_weekly": 50}],
            "extra_usage": {"is_enabled": false}, "spend": {}
        })
    }

    fn scopes(r: &[MeterReading]) -> Vec<(u64, &str, f64)> {
        r.iter()
            .map(|m| (m.window_minutes, m.scope.as_str(), m.used_percent))
            .collect()
    }

    #[test]
    fn parses_the_observed_shape() {
        let r = parse(&sample(), "acct-1", Some("Max 5x"), now());
        assert_eq!(
            scopes(&r),
            vec![
                (10080, "", 39.6),
                (10080, "model:Fable", 60.9),
                (10080, "surface:claude_code", 40.0),
                (10080, "surface:chat", 0.0),
                (10080, "surface:cowork", 0.0),
                (10080, "surface:other", 0.0),
            ]
        );
        // Rounded to the second (the endpoint jitters below it).
        let reset: DateTime<Utc> = "2026-12-12T06:00:00Z".parse().unwrap();
        assert!(r.iter().all(|m| m.resets_at == Some(reset)));
        let mut early = sample();
        early["seven_day"]["resets_at"] = "2026-12-12T05:59:59.611+00:00".into();
        let e = parse(&early, "acct-1", None, now());
        assert_eq!(e[0].resets_at, Some(reset));
        assert!(r.iter().all(|m| m.source == SOURCE
            && m.observed_at == now()
            && m.account_id.as_deref() == Some("acct-1")
            && m.plan.as_deref() == Some("Max 5x")));
    }

    #[test]
    fn five_hour_legacy_models_and_fallbacks() {
        let p = json!({
            "five_hour": {"utilization": 12, "resets_at": "2026-12-06T15:00:00+00:00"},
            "seven_day": {"utilization": 30, "resets_at": null},
            "seven_day_opus": {"utilization": 50.5, "resets_at": "2026-12-10T00:00:00+00:00"},
            "seven_day_sonnet": {"utilization": "bad"},
        });
        assert_eq!(
            scopes(&parse(&p, "a", None, now())),
            vec![
                (300, "", 12.0),
                (10080, "", 30.0),
                (10080, "model:opus", 50.5)
            ]
        );
        // Plan-wide weekly only in limits[].
        let p = json!({"seven_day": null, "limits": [{"kind": "weekly_all", "percent": 7,
                       "resets_at": "2026-12-10T00:00:00+00:00"}]});
        assert_eq!(scopes(&parse(&p, "a", None, now())), vec![(10080, "", 7.0)]);
    }

    #[test]
    fn nulls_store_nothing_and_implausible_windows_are_skipped() {
        let p = json!({"five_hour": null, "seven_day": null});
        assert!(looks_valid(&p));
        assert!(parse(&p, "a", None, now()).is_empty());
        assert!(!looks_valid(&json!({"unrelated": 1})));
        assert!(!looks_valid(&json!([1, 2])));

        let p = json!({
            // Reset already past: describes an ended window.
            "five_hour": {"utilization": 12, "resets_at": "2026-12-06T11:00:00+00:00"},
            // Reset a month away: not a weekly window.
            "seven_day": {"utilization": 30, "resets_at": "2027-01-06T00:00:00+00:00"},
            "seven_day_opus": {"utilization": 1e9, "resets_at": null},
            "seven_day_sonnet": {"utilization": 5, "resets_at": "not a time"},
            "limits": [{"kind": "weekly_scoped", "percent": 5, "resets_at": null,
                        "scope": {"model": {"display_name": "x\ny"}}}],
            "seven_day_breakdown": {"rows": [{"key": "chat", "percent_of_limit": 3}]},
        });
        assert!(parse(&p, "a", None, now()).is_empty());
    }

    fn write_creds(dir: &std::path::Path, body: &str) -> Roots {
        let roots = Roots::under(dir);
        std::fs::create_dir_all(&roots.claude).unwrap();
        std::fs::write(roots.claude.join(".credentials.json"), body).unwrap();
        roots
    }

    #[test]
    fn reads_credentials_without_leaking_the_token() {
        let dir = tempfile::tempdir().unwrap();
        assert!(credentials(&Roots::under(dir.path())).unwrap().is_none());

        let roots = write_creds(
            dir.path(),
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-SECRETSECRET","refreshToken":"sk-ant-ort01-REFRESHSECRET",
                "expiresAt":1796637600000,"accountUuid":"acct-1","subscriptionType":"max",
                "rateLimitTier":"default_claude_max_5x"}}"#,
        );
        let c = credentials(&roots).unwrap().unwrap();
        assert_eq!(c.account_id, "acct-1");
        assert_eq!(c.plan.as_deref(), Some("Max 5x"));
        assert_eq!(c.expires_at.unwrap().timestamp_millis(), 1796637600000);
        let req = c.request();
        assert_eq!(req.url, URL);
        assert!(
            req.headers
                .iter()
                .any(|(n, v)| *n == "Authorization" && v == "Bearer sk-ant-oat01-SECRETSECRET")
        );
        assert!(
            req.headers
                .contains(&("anthropic-beta", "oauth-2025-04-20".into()))
        );
        let dump = format!("{c:?} {req:?}");
        assert!(!dump.contains("SECRET"), "{dump}");

        // No subscription login: nothing to poll, silently.
        let roots = write_creds(dir.path(), r#"{"mcpOAuth":{}}"#);
        assert!(credentials(&roots).unwrap().is_none());
        // Unusable login: a fixed code.
        for bad in [
            r#"{"claudeAiOauth":{"accessToken":"has\r\nnewline","accountUuid":"a"}}"#,
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-SECRETSECRET"}}"#,
            "not json SECRET",
        ] {
            let roots = write_creds(dir.path(), bad);
            assert_eq!(credentials(&roots).unwrap_err().code, "credentials");
        }
        // Account from ~/.claude.json when the credentials lack it.
        std::fs::write(
            dir.path().join(".claude.json"),
            r#"{"oauthAccount":{"accountUuid":"acct-2"}}"#,
        )
        .unwrap();
        let roots = write_creds(
            dir.path(),
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-SECRETSECRET"}}"#,
        );
        assert_eq!(credentials(&roots).unwrap().unwrap().account_id, "acct-2");
    }

    #[test]
    fn expired_token_is_not_sent() {
        let dir = tempfile::tempdir().unwrap();
        let roots = write_creds(
            dir.path(),
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-SECRETSECRET","expiresAt":1000,"accountUuid":"a"}}"#,
        );
        let c = credentials(&roots).unwrap().unwrap();
        let t = Canned::status(200, "{}");
        assert_eq!(poll(&c, &t, now()).unwrap_err().code, "token-expired");
        assert!(t.seen.borrow().is_empty());
    }

    #[test]
    fn poll_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let roots = write_creds(
            dir.path(),
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-SECRETSECRET","accountUuid":"a"}}"#,
        );
        let c = credentials(&roots).unwrap().unwrap();
        let t = Canned::status(200, &sample().to_string());
        assert_eq!(poll(&c, &t, now()).unwrap().len(), 6);
        let t = Canned::status(200, r#"{"error": "changed"}"#);
        assert_eq!(poll(&c, &t, now()).unwrap_err().code, "bad-response");
        let t = Canned {
            answer: Ok(HttpResponse {
                status: 401,
                retry_after: None,
                body: b"{\"error\":\"SECRET echoed\"}".to_vec(),
            }),
            seen: Default::default(),
        };
        let e = poll(&c, &t, now()).unwrap_err();
        assert_eq!(e.code, "http-401");
        assert!(!format!("{e:?} {:?}", t.seen.borrow()).contains("SECRET"));
    }
}
