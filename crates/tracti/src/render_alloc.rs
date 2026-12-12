//! Rendering of allocations and checks.

use crate::render::table;
use comfy_table::Cell;
use std::collections::BTreeSet;
use tracti_model::{
    AllocState, Allocation, AllocationStatus, CheckQuery, CheckResult, Limit, NodeId,
    PercentSource, TractiApi, WindowBasis,
};

pub fn limit(l: &Limit) -> String {
    match l {
        Limit::Usd(v) => crate::fmt::usd(*v),
        Limit::Percent(v) => format!("{v}%"),
    }
}

pub fn allocations(a: &[Allocation]) {
    if a.is_empty() {
        println!("no allocations (`tracti alloc set NODE WINDOW --usd X | --percent Y`)");
        return;
    }
    let mut t = table(&["node", "window", "limit", "note", "updated", "on"]);
    let now = chrono::Utc::now();
    for x in a {
        t.add_row(vec![
            Cell::new(x.node.to_string()),
            Cell::new(x.window.to_string()),
            Cell::new(limit(&x.limit)),
            Cell::new(x.note.clone().unwrap_or_default()),
            Cell::new(crate::fmt::ago(Some(x.updated_at), now)),
            Cell::new(&x.updated_on),
        ]);
    }
    println!("{t}");
}

/// A node id short enough for a table cell (long account and session ids
/// are abbreviated).
fn short_node(n: &NodeId) -> String {
    match n {
        NodeId::Account {
            provider,
            account_id,
        } => format!("acct:{provider}:{}", crate::fmt::short_id(account_id)),
        NodeId::Session {
            provider,
            session_id,
        } => format!("sess:{provider}:{}", crate::fmt::short_id(session_id)),
        other => other.to_string(),
    }
}

fn state_str(s: AllocState) -> &'static str {
    match s {
        AllocState::Ok => "ok",
        AllocState::Warn => "warn",
        AllocState::Over => "OVER",
        AllocState::Unknown => "unknown",
    }
}

/// The used amount in the limit's unit.
fn used(s: &AllocationStatus) -> String {
    let misc = matches!(s.allocation.node, tracti_model::NodeId::Misc { .. });
    match s.allocation.limit {
        // Misc in USD is an estimate (misc % ÷ factor), unknown without one.
        Limit::Usd(_) if misc && s.used_percent.is_none() => "?".into(),
        Limit::Usd(_) if misc => format!("≈{}", crate::fmt::usd(s.used_usd)),
        Limit::Usd(_) => crate::fmt::usd(s.used_usd),
        Limit::Percent(_) => s
            .used_percent
            .map_or_else(|| "?".into(), |p| format!("{p:.1}%")),
    }
}

/// When the window ends, and how it was found.
fn period(s: &AllocationStatus, now: chrono::DateTime<chrono::Utc>) -> String {
    match s.basis {
        WindowBasis::Meter => format!(
            "plan window, resets {}",
            crate::fmt::until(s.window_end, now)
        ),
        WindowBasis::Rolling => match s.allocation.window {
            tracti_model::AllocWindow::FiveHour => "last 5 hours (rolling)".into(),
            _ => "last 7 days (rolling)".into(),
        },
        WindowBasis::Calendar => format!("ends {}", crate::fmt::until(s.window_end, now)),
    }
}

/// `tracti check NODE`: one row per allocation on the node and its ancestors.
pub fn check(r: &CheckResult) {
    if r.statuses.is_empty() {
        let chain: Vec<String> = r.chain.iter().map(short_node).collect();
        println!(
            "no allocations apply to {} (checked: {})",
            r.node,
            chain.join(", ")
        );
        return;
    }
    let now = chrono::Utc::now();
    let mut t = table(&[
        "node", "window", "limit", "used", "plan %", "of limit", "state", "period",
    ]);
    for s in &r.statuses {
        let pct = match (s.used_percent, s.percent_source) {
            (Some(p), Some(PercentSource::Calibration | PercentSource::Misc)) => {
                format!("~{p:.1}%")
            }
            (Some(p), _) => format!("{p:.1}%"),
            (None, _) => "–".into(),
        };
        t.add_row(vec![
            Cell::new(s.labeled_node(short_node(&s.allocation.node))),
            Cell::new(s.allocation.window.to_string()),
            Cell::new(limit(&s.allocation.limit)),
            Cell::new(used(s)),
            Cell::new(pct),
            Cell::new(crate::fmt::pct(s.fraction)),
            Cell::new(state_str(s.state)),
            Cell::new(period(s, now)),
        ]);
    }
    crate::render::right(&mut t, 2);
    if let Some(c) = t.column_mut(6) {
        c.set_cell_alignment(comfy_table::CellAlignment::Left);
    }
    if let Some(c) = t.column_mut(7) {
        c.set_cell_alignment(comfy_table::CellAlignment::Left);
    }
    println!("{}: {}", r.node, state_str(r.state));
    println!("{t}");
    for w in &r.warnings {
        println!("! {w}");
    }
    for s in r.statuses.iter().filter(|s| s.state == AllocState::Ok) {
        if let Some(n) = &s.note {
            println!(
                "note: {} {}: {n}",
                s.labeled_node(short_node(&s.allocation.node)),
                s.allocation.window
            );
        }
    }
}

/// One stderr line per allocation that is close to or over its limit,
/// after a local read command. Cheap when there are no allocations (one
/// query); errors are ignored, so a check never breaks a read.
pub fn warn_stderr(api: &dyn TractiApi, tz_offset_secs: i32) {
    let Ok(allocations) = api.allocations() else {
        return;
    };
    let nodes: BTreeSet<NodeId> = allocations.into_iter().map(|a| a.node).collect();
    for node in nodes {
        let q = CheckQuery {
            tz_offset_secs,
            own_only: true,
            ..CheckQuery::new(node)
        };
        let Ok(r) = api.check(&q) else { continue };
        for s in &r.statuses {
            let what = match s.state {
                AllocState::Over => "is over",
                AllocState::Warn => "is close to",
                _ => continue,
            };
            eprintln!(
                "tracti: {} {what} its {} allocation: {} of {}{}",
                s.labeled_node(s.allocation.node.to_string()),
                s.allocation.window,
                used(s),
                limit(&s.allocation.limit),
                s.fraction
                    .map(|f| format!(" ({:.0}%)", f * 100.0))
                    .unwrap_or_default(),
            );
        }
    }
}
