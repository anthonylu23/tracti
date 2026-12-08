//! Parsing of `--since` / `--from` / `--to` values.

use anyhow::{Result, bail};
use chrono::{DateTime, Local, NaiveDate, TimeZone, Utc};

/// `30m`, `24h`, `7d`, `2w` → that long before `now`; `all` → unbounded.
pub fn parse_since(s: &str, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>> {
    if s == "all" {
        return Ok(None);
    }
    if s == "today" {
        return Ok(Some(start_of_local_day(now)));
    }
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: i64 = num.parse().map_err(|_| {
        anyhow::anyhow!("invalid duration `{s}` (e.g. 30m, 24h, 7d, 2w, today, all)")
    })?;
    let d = match unit {
        "m" | "min" => chrono::Duration::minutes(n),
        "h" => chrono::Duration::hours(n),
        "d" => chrono::Duration::days(n),
        "w" => chrono::Duration::weeks(n),
        _ => bail!("invalid duration unit in `{s}` (use m, h, d or w)"),
    };
    Ok(Some(now - d))
}

/// `2026-12-01` (local midnight) or an RFC 3339 timestamp.
pub fn parse_instant(s: &str) -> Result<DateTime<Utc>> {
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Ok(t.with_timezone(&Utc));
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        let local = Local
            .from_local_datetime(&d.and_hms_opt(0, 0, 0).expect("midnight"))
            .earliest()
            .ok_or_else(|| anyhow::anyhow!("`{s}` does not exist in the local time zone"))?;
        return Ok(local.with_timezone(&Utc));
    }
    bail!("invalid time `{s}` (use YYYY-MM-DD or RFC 3339)")
}

pub fn start_of_local_day(now: DateTime<Utc>) -> DateTime<Utc> {
    let local = now
        .with_timezone(&Local)
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .expect("midnight");
    Local
        .from_local_datetime(&local)
        .earliest()
        .map_or(now, |t| t.with_timezone(&Utc))
}

pub fn local_offset_secs() -> i32 {
    Local::now().offset().local_minus_utc()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        let now = Utc.with_ymd_and_hms(2026, 12, 5, 12, 0, 0).unwrap();
        assert_eq!(
            parse_since("7d", now).unwrap(),
            Some(now - chrono::Duration::days(7))
        );
        assert_eq!(
            parse_since("30m", now).unwrap(),
            Some(now - chrono::Duration::minutes(30))
        );
        assert_eq!(parse_since("all", now).unwrap(), None);
        assert!(parse_since("7x", now).is_err());
        assert!(parse_since("d", now).is_err());
        assert!(parse_instant("2026-12-01").is_ok());
        assert!(parse_instant("2026-12-01T00:00:00Z").is_ok());
        assert!(parse_instant("yesterday").is_err());
    }
}
