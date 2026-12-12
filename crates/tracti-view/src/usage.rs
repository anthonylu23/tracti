//! Usage as every client shows it: the chart's buckets, share panels and
//! the provider legend (docs/dev/ui.md "Share panel", "Provider legend",
//! "Stacked column chart").

use chrono::{DateTime, Utc};
use tracti_model::{Bucket, Cost, Dim, Provider, UsageRow, UsageTable};

/// One bucket of the chart: each provider's tokens and cost, in
/// [`Provider::ALL`] order.
pub type Bar = (DateTime<Utc>, Vec<(Provider, u64, f64)>);

/// Rows (grouped by provider, bucketed) as one bar per bucket, missing
/// buckets filled with zero so the chart has one column per period.
pub fn fill_buckets(
    rows: &[UsageRow],
    from: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    bucket: Bucket,
    tz_offset_secs: i32,
) -> Vec<Bar> {
    let step = match bucket {
        Bucket::Hour => 3600,
        Bucket::Day => 86_400,
        Bucket::Week => 7 * 86_400,
    };
    let off = if bucket == Bucket::Hour {
        0
    } else {
        tz_offset_secs as i64
    };
    // Same alignment as the store (weeks aside, which only need consistent steps).
    let align = |t: DateTime<Utc>| -> i64 {
        let s = t.timestamp();
        (s + off).div_euclid(step) * step - off
    };
    let starts = || {
        rows.iter()
            .filter_map(|r| r.bucket_start)
            .map(|t| t.timestamp())
    };
    let Some(first) = starts().min() else {
        return Vec::new();
    };
    let start = from.map_or(first, |f| align(f).min(first));
    let end = align(now).max(starts().max().unwrap_or(first));
    let mut out = Vec::new();
    let mut t = start;
    while t <= end && out.len() < 5000 {
        let mut parts: Vec<(Provider, u64, f64)> = Vec::new();
        for p in Provider::ALL {
            let (mut tok, mut cost) = (0, 0.0);
            for r in rows.iter().filter(|r| {
                r.bucket_start
                    .is_some_and(|b| (b.timestamp() - t).abs() < step / 2)
                    && row_provider(r) == Some(p)
            }) {
                tok += r.tokens.total();
                cost += r.cost.total();
            }
            parts.push((p, tok, cost));
        }
        if let Some(dt) = DateTime::from_timestamp(t, 0) {
            out.push((dt, parts));
        }
        t += step;
    }
    out
}

/// The provider a row is keyed by.
pub fn row_provider(r: &UsageRow) -> Option<Provider> {
    r.key.get(&Dim::Provider)?.parse().ok()
}

/// Match a raw account ID to the escaped grouping key returned by usage.
/// Pass `None` for requests that have no owner.
pub fn account_row<'a>(
    rows: &'a [UsageRow],
    provider: Provider,
    id: Option<&str>,
) -> Option<&'a UsageRow> {
    rows.iter().find(|r| {
        r.key.get(&Dim::Provider).map(String::as_str) == Some(provider.as_str())
            && r.key
                .get(&Dim::Account)
                .is_some_and(|key| tracti_model::ids::account_id(key) == id)
    })
}

/// A share as text: `41%`, `1.4%`, `<0.1%`.
pub fn share_pct(frac: f64) -> String {
    let p = frac * 100.0;
    if p <= 0.0 {
        "0%".into()
    } else if p < 0.1 {
        "<0.1%".into()
    } else if p < 10.0 {
        format!("{p:.1}%")
    } else {
        format!("{p:.0}%")
    }
}

/// One row of a share panel.
#[derive(Debug, Clone, PartialEq)]
pub struct Share {
    pub name: String,
    pub cost: Cost,
    /// Muted name (`no project`).
    pub quiet: bool,
    /// The misc estimate: muted, light bar, `~`.
    pub misc: bool,
}

/// A share panel's rows: each value of `d` with a cost, named by `name`
/// (project ids to names, and so on).
pub fn shares(t: &UsageTable, d: Dim, name: impl Fn(Dim, &str) -> String) -> Vec<Share> {
    t.rows
        .iter()
        .filter(|r| r.cost.total() > 0.0)
        .map(|r| {
            let v = r.key.get(&d).map_or("", String::as_str);
            Share {
                name: name(d, v),
                cost: r.cost,
                quiet: d == Dim::Project && v == "unassigned",
                misc: false,
            }
        })
        .collect()
}

/// Misc (plan use outside local logs) as its own last share, when estimated.
pub fn with_misc(mut rows: Vec<Share>, usd: Option<f64>) -> Vec<Share> {
    if let Some(v) = usd.filter(|v| *v > 0.0) {
        rows.push(Share {
            name: "misc".into(),
            cost: Cost {
                other: v,
                estimated: true,
                ..Default::default()
            },
            quiet: true,
            misc: true,
        });
    }
    rows
}

/// One provider's line of the legend.
#[derive(Debug, Clone, PartialEq)]
pub struct LegendRow<'a> {
    pub provider: Provider,
    pub row: &'a UsageRow,
    /// Share of all tokens in range.
    pub frac: f64,
}

/// The legend's providers, in [`Provider::ALL`] order, with any requests.
pub fn legend(by_provider: &UsageTable) -> Vec<LegendRow<'_>> {
    let total = by_provider.total.tokens.total();
    Provider::ALL
        .iter()
        .filter_map(|p| {
            let row = by_provider
                .rows
                .iter()
                .find(|r| row_provider(r) == Some(*p))?;
            Some(LegendRow {
                provider: *p,
                row,
                frac: if total > 0 {
                    row.tokens.total() as f64 / total as f64
                } else {
                    0.0
                },
            })
        })
        .filter(|l| l.row.requests > 0)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machines_and_cards_distinguish_missing_and_literal_unknown_accounts() {
        let rows = ["unknown", "=unknown", "==unknown"].map(|key| UsageRow {
            key: [(Dim::Provider, "claude".into()), (Dim::Account, key.into())].into(),
            bucket_start: None,
            tokens: Default::default(),
            cost: Default::default(),
            requests: 1,
            unpriced_requests: 0,
            estimated_requests: 0,
            last_at: None,
            sessions: 1,
        });
        for (id, expected) in [None, Some("unknown"), Some("=unknown")]
            .into_iter()
            .zip(&rows)
        {
            assert_eq!(account_row(&rows, Provider::Claude, id), Some(expected));
            assert_eq!(account_row(&rows, Provider::Codex, id), None);
        }
    }
}
