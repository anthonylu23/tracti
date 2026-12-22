//! Plain-text rendering of API responses.

use crate::fmt;
use anyhow::Result;
use chrono::{DateTime, Utc};
use comfy_table::presets::NOTHING;
use comfy_table::{Cell, CellAlignment, Table};
use std::collections::HashMap;
use tracti_engine::ScanReport;
use tracti_model::{
    Account, Confidence, DataSource, Dim, Machine, MeterWindow, NodeId, PlanShare, ProjectSummary,
    Session, Status, TractiApi, TreeNode, TreeNodeKind, UnresolvedDir, UsageQuery, UsageTable,
};

/// The most characters a project name or id takes in a table; a directory
/// path keeps its end. `--json` has them whole.
const PROJECT_CHARS: usize = 40;

pub(crate) fn table(headers: &[&str]) -> Table {
    let mut t = Table::new();
    t.load_style(NOTHING);
    t.set_header(headers.iter().map(|h| Cell::new(h.to_uppercase())));
    t
}

pub(crate) fn right(t: &mut Table, from: usize) {
    let n = t.column_count();
    for i in from..n {
        if let Some(c) = t.column_mut(i) {
            c.set_cell_alignment(CellAlignment::Right);
        }
    }
}

/// Display names for project ids and account ids.
pub(crate) struct Names {
    projects: HashMap<String, String>,
    accounts: HashMap<String, String>,
}

impl Names {
    pub(crate) fn load(engine: &dyn TractiApi) -> Result<Names> {
        let projects = engine
            .projects(&Default::default())
            .map_err(|e| anyhow::anyhow!(e.message))?
            .into_iter()
            .map(|p| (p.project.id, p.project.name))
            .collect();
        let accounts = engine
            .accounts()
            .map_err(|e| anyhow::anyhow!(e.message))?
            .into_iter()
            .map(|a| {
                let short: String = a.account_id.chars().take(8).collect();
                let name = match (&a.label, &a.plan) {
                    (Some(l), _) => l.clone(),
                    (None, Some(p)) => format!("{} {p} ({short})", a.provider),
                    (None, None) => format!("{} {short}", a.provider),
                };
                (a.account_id, name)
            })
            .collect();
        Ok(Names { projects, accounts })
    }

    pub(crate) fn dim(&self, d: Dim, v: &str) -> String {
        match d {
            Dim::Project if v == "unassigned" => "no project".into(),
            Dim::Project => self.projects.get(v).map_or_else(
                || tracti_view::fmt::trunc_id(v, PROJECT_CHARS),
                |name| tracti_view::fmt::trunc_project(name, PROJECT_CHARS),
            ),
            Dim::Account => tracti_model::ids::account_id(v)
                .and_then(|id| self.accounts.get(id))
                .cloned()
                .unwrap_or_else(|| fmt::short_id(v)),
            Dim::Session => fmt::short_id(v),
            Dim::Branch if v.is_empty() => "–".into(),
            Dim::Tag if v.is_empty() => "(untagged)".into(),
            Dim::Pane if v.is_empty() => "(no pane)".into(),
            Dim::Pane => fmt::short_id(v),
            _ => v.to_string(),
        }
    }

    /// A key value of a usage table: a pane's label where the table has
    /// one, else [`Names::dim`].
    pub(crate) fn key(&self, t: &UsageTable, d: Dim, v: &str) -> String {
        match t.label(d, v) {
            Some(l) => l.to_string(),
            None => self.dim(d, v),
        }
    }
}

pub fn scan_report(r: &ScanReport, db: &std::path::Path) {
    println!(
        "scanned {} of {} log files on {} in {:.1}s: {} requests, {} sessions, {} meter readings, {} new directories",
        r.files_scanned,
        r.files_seen,
        r.machine,
        r.duration.as_secs_f64(),
        r.events,
        r.sessions,
        r.meter_readings,
        r.new_dirs
    );
    println!(
        "accounts detected: {}   database: {}",
        r.accounts_detected,
        db.display()
    );
    if r.launches > 0 || r.launches_malformed > 0 {
        println!(
            "session launches read: {} ({} malformed lines skipped)",
            r.launches, r.launches_malformed
        );
    }
    for e in &r.errors {
        eprintln!("  error: {e}");
    }
}

pub fn usage(engine: &dyn TractiApi, t: &UsageTable) -> Result<()> {
    let names = Names::load(engine)?;
    let dims = &t.query.group_by;
    let mut headers: Vec<String> = dims.iter().map(|d| d.to_string()).collect();
    if t.query.bucket.is_some() {
        headers.insert(0, "period".into());
    }
    let first_num = headers.len();
    headers.extend(
        [
            "requests",
            "input",
            "cache read",
            "cache write",
            "output",
            "cache hit",
            "api cost",
        ]
        .map(String::from),
    );
    let mut tab = table(&headers.iter().map(String::as_str).collect::<Vec<_>>());

    let with_time = matches!(t.query.bucket, Some(tracti_model::Bucket::Hour));
    let row_cells = |key: Vec<String>, r: &tracti_model::UsageRow| {
        let mut cells = key;
        cells.extend([
            r.requests.to_string(),
            fmt::tokens(r.tokens.input),
            fmt::tokens(r.tokens.cache_read),
            fmt::tokens(r.tokens.cache_write_short + r.tokens.cache_write_long),
            fmt::tokens(r.tokens.output),
            fmt::pct(r.tokens.cache_hit_ratio()),
            if r.unpriced_requests > 0 {
                format!("{}*", fmt::cost(&r.cost))
            } else {
                fmt::cost(&r.cost)
            },
        ]);
        cells
    };
    for r in &t.rows {
        let mut key: Vec<String> = dims.iter().map(|d| names.key(t, *d, &r.key[d])).collect();
        if let Some(b) = r.bucket_start {
            key.insert(0, fmt::local(b, with_time));
        }
        tab.add_row(row_cells(key, r));
    }
    let mut total_key = vec![String::new(); first_num];
    if let Some(k) = total_key.first_mut() {
        *k = "TOTAL".into();
    }
    if t.rows.len() > 1 || first_num == 0 {
        if first_num == 0 {
            tab.add_row(row_cells(vec![], &t.total));
        } else {
            tab.add_row(row_cells(total_key, &t.total));
        }
    }
    right(&mut tab, first_num);
    println!("{tab}");
    if dims.contains(&Dim::Tag) && !t.rows.is_empty() {
        println!(
            "rows overlap: a request counts under each tag of its session's launch; TOTAL counts it once"
        );
    }
    if t.total.estimated_requests > 0 {
        println!(
            "~ {} request(s) include cache tokens with no published price, metered at the standard input rate (estimate)",
            t.total.estimated_requests
        );
    }
    if t.total.unpriced_requests > 0 {
        println!(
            "* {} request(s) use models with no known price{}; they are excluded from cost (see `tracti pricing`)",
            t.total.unpriced_requests,
            unpriced_models(engine, t.query.from, t.query.to, &t.query.filter)
        );
    }
    if t.rows.is_empty() {
        println!("no usage in this range");
    }
    Ok(())
}

/// Which models the unpriced requests used: ` (gpt-7, claude-x and 2 more)`,
/// most requests first. Empty if the follow-up query fails: the answer is
/// already printed.
pub fn unpriced_models(
    engine: &dyn TractiApi,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    filter: &[NodeId],
) -> String {
    let query = UsageQuery {
        from,
        to,
        group_by: vec![Dim::Model],
        filter: filter.to_vec(),
        ..Default::default()
    };
    let mut rows = engine.usage(&query).map(|t| t.rows).unwrap_or_default();
    rows.retain(|r| r.unpriced_requests > 0);
    rows.sort_by_key(|r| std::cmp::Reverse(r.unpriced_requests));
    let models: Vec<&str> = rows.iter().map(|r| r.key[&Dim::Model].as_str()).collect();
    model_list(&models)
}

fn model_list(models: &[&str]) -> String {
    const NAMED: usize = 3;
    match models {
        [] => String::new(),
        _ if models.len() <= NAMED => format!(" ({})", models.join(", ")),
        _ => format!(
            " ({} and {} more)",
            models[..NAMED].join(", "),
            models.len() - NAMED
        ),
    }
}

fn session_label(s: &Session) -> String {
    let base = s
        .title
        .clone()
        .or_else(|| s.agent_name.clone())
        .unwrap_or_default();
    let mut label: String = base.chars().take(48).collect();
    if base.chars().count() > 48 {
        label.push('…');
    }
    label
}

pub fn sessions(engine: &dyn TractiApi, sessions: &[Session]) -> Result<()> {
    let names = Names::load(engine)?;
    let now = Utc::now();
    let mut tab = table(&[
        "last active",
        "provider",
        "project",
        "machine",
        "session",
        "title",
        "models",
        "tokens",
        "api cost",
    ]);
    for s in sessions {
        tab.add_row(vec![
            fmt::ago(s.last_at, now),
            s.provider.to_string(),
            names.dim(
                Dim::Project,
                s.project_id.as_deref().unwrap_or("unassigned"),
            ),
            s.machine.clone(),
            fmt::short_id(&s.session_id),
            session_label(s),
            s.models.join(","),
            fmt::tokens(s.tokens.total()),
            fmt::cost(&s.cost),
        ]);
    }
    right(&mut tab, 7);
    println!("{tab}");
    if sessions.is_empty() {
        println!("no sessions in this range");
    }
    Ok(())
}

pub fn session_detail(engine: &dyn TractiApi, s: &Session) -> Result<()> {
    let names = Names::load(engine)?;
    let now = Utc::now();
    let row = |k: &str, v: String| println!("{k:>16}  {v}");
    row("session", format!("sess:{}:{}", s.provider, s.session_id));
    row("kind", format!("{:?}", s.kind).to_lowercase());
    if let Some(p) = &s.parent_session_id {
        row("parent", format!("sess:{}:{p}", s.provider));
    }
    if let Some(t) = &s.title {
        row("title", t.clone());
    }
    row(
        "project",
        names.dim(
            Dim::Project,
            s.project_id.as_deref().unwrap_or("unassigned"),
        ),
    );
    row(
        "account",
        s.account_id
            .as_deref()
            .map(|a| names.dim(Dim::Account, &tracti_model::ids::account_key(a)))
            .unwrap_or_else(|| "unknown".into()),
    );
    row("machine", s.machine.clone());
    row("cwd", s.cwd.clone().unwrap_or_default());
    row("branch", s.git_branch.clone().unwrap_or_default());
    row("models", s.models.join(", "));
    row(
        "started",
        s.started_at
            .map(|t| fmt::local(t, true))
            .unwrap_or_default(),
    );
    row("last active", fmt::ago(s.last_at, now));
    let t = &s.tokens;
    row(
        "tokens",
        format!(
            "input {} · cache read {} · cache write {} · output {} (reasoning {})",
            fmt::tokens(t.input),
            fmt::tokens(t.cache_read),
            fmt::tokens(t.cache_write_short + t.cache_write_long),
            fmt::tokens(t.output),
            fmt::tokens(t.reasoning)
        ),
    );
    row("cache hit", fmt::pct(t.cache_hit_ratio()));
    let c = &s.cost;
    row(
        "api cost",
        format!(
            "{} (input {} · cache read {} · cache write {} · output {})",
            fmt::cost(c),
            fmt::usd(c.input),
            fmt::usd(c.cache_read),
            fmt::usd(c.cache_write),
            fmt::usd(c.output)
        ),
    );
    if let Some(r) = s.reported_cost_usd {
        row(
            "tool reported",
            format!("{} (the tool's own estimate)", fmt::usd(r)),
        );
    }
    for (i, l) in s.launches.iter().enumerate() {
        row(if i == 0 { "launches" } else { "" }, launch_line(l));
    }
    Ok(())
}

/// One launch: when, why, tags, Rex pane and the launching programs.
pub(crate) fn launch_line(l: &tracti_model::SessionLaunch) -> String {
    let mut parts = vec![format!(
        "{} {}",
        fmt::local(l.started_at, true),
        l.source.as_deref().unwrap_or("start")
    )];
    if !l.tags.is_empty() {
        parts.push(format!("tags {}", l.tags.join(", ")));
    }
    if let Some(b) = &l.rex_block {
        let mut pane = format!("pane {}", l.rex_label.as_deref().unwrap_or(b));
        if l.rex_label.is_some() {
            pane.push_str(&format!(" (pane:{b})"));
        }
        parts.push(pane);
    }
    if !l.ancestry.is_empty() {
        parts.push(format!("from {}", l.ancestry.join(" ‹ ")));
    }
    parts.join(" · ")
}

pub fn tree(root: &TreeNode, top: usize) {
    println!(
        "{}  {}  {}",
        root.label,
        fmt::cost(&root.cost),
        fmt::tokens(root.tokens.total())
    );
    enum Row<'a> {
        Node(&'a TreeNode),
        More(usize, f64),
        Misc(&'a TreeNode),
    }
    fn walk(n: &TreeNode, prefix: &str, top: usize) {
        // Misc nodes are always shown, last (after any collapsed rest).
        let (misc, measured): (Vec<&TreeNode>, Vec<&TreeNode>) = n
            .children
            .iter()
            .partition(|c| c.kind == TreeNodeKind::Misc);
        let shown = measured.len().min(top);
        let hidden = &measured[shown..];
        let mut rows: Vec<Row> = measured[..shown].iter().map(|c| Row::Node(c)).collect();
        if !hidden.is_empty() {
            let cost: f64 = hidden.iter().map(|c| c.cost.total()).sum();
            rows.push(Row::More(hidden.len(), cost));
        }
        rows.extend(misc.into_iter().map(Row::Misc));
        let count = rows.len();
        for (i, row) in rows.into_iter().enumerate() {
            let (branch, cont) = if i + 1 == count {
                ("└─ ", "   ")
            } else {
                ("├─ ", "│  ")
            };
            let c = match row {
                Row::Node(c) => c,
                Row::More(k, cost) => {
                    println!("{prefix}{branch}… {k} more  {}", fmt::usd(cost));
                    continue;
                }
                Row::Misc(c) => {
                    println!("{prefix}{branch}{}", misc_row(&c.label, c.plan.as_ref()));
                    continue;
                }
            };
            let share = if n.cost.total() > 0.0 {
                format!("{:>4.0}%", c.cost.total() / n.cost.total() * 100.0)
            } else {
                String::new()
            };
            let mut label: String = c.label.chars().take(56).collect();
            if c.label.chars().count() > 56 {
                label.push('…');
            }
            let plan = c.plan.as_ref().map(plan_used).unwrap_or_default();
            println!(
                "{prefix}{branch}{label}  {}  {}  {share}{plan}",
                fmt::cost(&c.cost),
                fmt::tokens(c.tokens.total())
            );
            walk(c, &format!("{prefix}{cont}"), top);
        }
    }
    walk(root, "", top);
}

/// `  plan 34% wk`: an account's plan use over the range (`over 3 windows`
/// when it spans resets, so a sum above 100% reads as such).
fn plan_used(p: &PlanShare) -> String {
    let window = if p.window_minutes == 300 { "5h" } else { "wk" };
    let spans = if p.windows > 1 {
        format!(" over {} windows", p.windows)
    } else {
        String::new()
    };
    match p.used_percent {
        Some(u) => format!("  plan {u:.0}% {window}{spans}"),
        None => format!("  plan – {window}"),
    }
}

/// `misc (est.)  12% (8–17%)  ≈$34  medium confidence`.
fn misc_row(label: &str, p: Option<&PlanShare>) -> String {
    let Some(p) = p else {
        return format!("{label}  unknown");
    };
    if p.used_percent.is_none() {
        return format!("{label}  unknown (no plan readings in range)");
    }
    if p.incomplete {
        return format!("{label}  unknown (unidentified or unpriced requests)");
    }
    let Some(m) = p.misc_percent else {
        return format!("{label}  learning (no calibration yet)");
    };
    let band = match (p.misc_low, p.misc_high) {
        (Some(l), Some(h)) if (h - l).abs() >= 0.5 => format!(" ({l:.0}–{h:.0}%)"),
        _ => String::new(),
    };
    let usd = p
        .est_cost_usd
        .map(|u| format!("  ≈{}", fmt::usd(u)))
        .unwrap_or_default();
    let conf = match p.confidence {
        Some(Confidence::High) => "  high confidence",
        Some(Confidence::Medium) => "  medium confidence",
        Some(Confidence::Low) => "  low confidence",
        _ => "",
    };
    format!("{label} (est.)  {m:.0}%{band}{usd}{conf}")
}

pub fn projects(projects: &[ProjectSummary]) {
    let now = Utc::now();
    let mut tab = table(&[
        "project",
        "id",
        "sessions",
        "machines",
        "tokens",
        "cache hit",
        "api cost",
        "last active",
    ]);
    for p in projects {
        tab.add_row(vec![
            tracti_view::fmt::trunc_project(&p.project.name, PROJECT_CHARS),
            tracti_view::fmt::trunc_id(&p.project.id, PROJECT_CHARS + 8),
            p.sessions.to_string(),
            p.machines.join(","),
            fmt::tokens(p.tokens.total()),
            fmt::pct(p.tokens.cache_hit_ratio()),
            fmt::cost(&p.cost),
            fmt::ago(p.last_active, now),
        ]);
    }
    right(&mut tab, 4);
    println!("{tab}");
}

pub fn unresolved(dirs: &[UnresolvedDir]) {
    let mut tab = table(&["directory", "machine", "sessions", "api cost"]);
    for d in dirs {
        tab.add_row(vec![
            d.cwd.clone(),
            d.machine.clone(),
            d.sessions.to_string(),
            fmt::cost(&d.cost),
        ]);
    }
    right(&mut tab, 2);
    println!("{tab}");
    if !dirs.is_empty() {
        println!(
            "\nmap these with [[rules]] in the config (path glob → project), then run `tracti resolve`"
        );
    }
}

pub fn accounts(accounts: &[Account], history: bool) {
    if history {
        let mut tab = table(&[
            "provider",
            "account",
            "plan",
            "first observed",
            "until",
            "source",
            "machine",
        ]);
        for a in accounts {
            let mut end = "present".to_string();
            for p in a.plan_history.iter().rev() {
                let start = p
                    .since
                    .with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string();
                tab.add_row(vec![
                    a.provider.to_string(),
                    a.label.clone().unwrap_or_else(|| a.account_id.clone()),
                    p.plan.clone(),
                    start.clone(),
                    end,
                    p.source.clone(),
                    p.machine.clone(),
                ]);
                end = start;
            }
        }
        println!("{tab}");
        return;
    }
    let mut tab = table(&[
        "provider", "account", "plan", "tier", "since", "label", "machines", "source",
    ]);
    for a in accounts {
        tab.add_row(vec![
            a.provider.to_string(),
            a.account_id.clone(),
            a.plan.clone().unwrap_or_else(|| "?".into()),
            a.tier.clone().unwrap_or_default(),
            a.plan_history
                .last()
                .map(|p| fmt::local(p.since, true))
                .unwrap_or_default(),
            a.label.clone().unwrap_or_default(),
            a.machines.join(","),
            a.source.clone().unwrap_or_default(),
        ]);
    }
    println!("{tab}");
    if accounts.is_empty() {
        println!("no logins detected");
    }
}

pub fn machines(machines: &[Machine]) {
    let now = Utc::now();
    let mut tab = table(&[
        "machine",
        "hostname",
        "os",
        "version",
        "first seen",
        "last seen",
        "last pull",
    ]);
    for m in machines {
        tab.add_row(vec![
            m.name.clone(),
            m.hostname.clone(),
            m.os.clone().unwrap_or_default(),
            m.version.clone().unwrap_or_default(),
            fmt::local(m.first_seen, true),
            fmt::ago(Some(m.last_seen), now),
            m.last_sync
                .map(|t| fmt::ago(Some(t), now))
                .unwrap_or_default(),
        ]);
    }
    println!("{tab}");
}

pub fn status(st: &Status) {
    let source = match st.source {
        DataSource::Local => format!("{}'s database", st.machine),
        DataSource::Server => format!("tracti serve on {}", st.machine),
    };
    println!("source   {source}");
    println!("version  {}", st.version);
    println!("database {}", st.db_id);
    println!();
    machines(&st.machines);
    println!();
    let now = Utc::now();
    meter_polls(&st.meter_polls, now);
    if st.peers.is_empty() {
        println!("no peers: `tracti peers` finds machines to pull other usage from");
        return;
    }
    let mut tab = table(&["peer", "machine", "last pull", "last attempt", "error"]);
    for p in &st.peers {
        tab.add_row(vec![
            p.peer.clone(),
            p.machine.clone().unwrap_or_default(),
            fmt::ago(p.last_pull, now),
            fmt::ago(p.last_attempt, now),
            p.last_error.clone().unwrap_or_default(),
        ]);
    }
    println!("{tab}");
}

/// `tracti peers`: configured peers first, then machines that could be added.
pub fn peer_candidates(found: &[tracti_model::PeerCandidate]) {
    use tracti_view::peers;
    if found.is_empty() {
        println!(
            "no peers and nothing found: no tailnet nodes and no hosts in ~/.ssh/config (`tracti peers add HOST` adds one by hand)"
        );
        return;
    }
    let mut tab = table(&["", "target", "machine", "found in", "state", "note"]);
    for c in found {
        tab.add_row(vec![
            if c.configured { "peer" } else { "" }.to_string(),
            c.target.clone(),
            c.label.clone(),
            peers::sources(c),
            c.probe.as_ref().map(peers::state).unwrap_or_default(),
            peers::note(c),
        ]);
    }
    println!("{tab}");
    if found.iter().any(|c| !c.configured) {
        println!("\nadd one with `tracti peers add TARGET`");
    }
}

/// `tracti peers probe`.
pub fn probe(target: &str, p: &tracti_model::Probe) {
    println!("{target}: {}", tracti_view::peers::state(p));
    if let Some(m) = &p.machine {
        println!("  machine  {m}");
    }
    if let Some(d) = &p.detail {
        println!("  detail   {d}");
    }
    if let Some(h) = tracti_view::peers::hint(p.state, target) {
        println!("  next     {h}");
    }
}

/// This machine's polling of the plan-usage endpoints.
fn meter_polls(polls: &[tracti_model::MeterPollStatus], now: chrono::DateTime<Utc>) {
    if polls.is_empty() {
        println!("plan meters: not polled from this machine");
        println!();
        return;
    }
    let mut tab = table(&[
        "polls",
        "account",
        "last ok",
        "last attempt",
        "newest reading",
        "backoff",
        "error",
    ]);
    for p in polls {
        let backoff = match p.next_at {
            Some(next) if next > now => {
                format!("{}s, {}", p.backoff_secs, fmt::until(Some(next), now))
            }
            _ => String::new(),
        };
        tab.add_row(vec![
            p.provider.to_string(),
            fmt::short_id(&p.account_id),
            fmt::ago(p.last_ok, now),
            fmt::ago(p.last_attempt, now),
            fmt::ago(p.newest_reading, now),
            backoff,
            p.last_error.clone().unwrap_or_default(),
        ]);
    }
    println!("{tab}");
    println!();
}

pub fn meters(meters: &[MeterWindow]) {
    let now = Utc::now();
    let mut tab = table(&[
        "provider", "account", "plan", "window", "used", "", "resets", "observed", "source",
    ]);
    for m in meters {
        let window =
            crate::render_meters::window_label(m.provider, m.window, m.window_minutes, &m.scope);
        let filled = ((m.used_percent / 100.0) * 20.0).round().clamp(0.0, 20.0) as usize;
        tab.add_row(vec![
            m.provider.to_string(),
            m.account_id
                .as_deref()
                .map(fmt::short_id)
                .unwrap_or_default(),
            m.plan.clone().unwrap_or_default(),
            window,
            format!("{:.0}%", m.used_percent),
            format!("{}{}", "█".repeat(filled), "░".repeat(20 - filled)),
            fmt::until(m.resets_at, now),
            fmt::ago(Some(m.observed_at), now),
            m.source.clone(),
        ]);
    }
    println!("{tab}");
    if meters.is_empty() {
        println!(
            "no plan readings yet (from Codex logs, the Claude and Codex usage endpoints and `agy usage`: `tracti meters --refresh`)"
        );
    } else if meters.iter().any(|m| m.resets_at.is_some_and(|r| r < now)) {
        println!("readings whose window already reset are stale until the tool is used again");
    }
    if meters.iter().any(|m| m.scope.starts_with("surface:")) {
        println!("(name): a surface's share of the window, e.g. (chat); `tracti misc` splits it");
    }
}

pub fn pricing(tables: &[tracti_model::PricingTable]) {
    use tracti_model::PriceSource;
    let mut tab = table(&[
        "provider",
        "models",
        "input",
        "cache write (short/long)",
        "cache read",
        "output",
        "long context",
        "source",
    ]);
    for file in tables {
        for model in &file.models {
            let rates = &model.rates;
            let source = match model.source {
                PriceSource::Bundled => "bundled",
                PriceSource::Override => "override",
                PriceSource::ModelsDev
                    if model.last_seen != file.feed.as_ref().and_then(|f| f.last_success) =>
                {
                    "retained"
                }
                PriceSource::ModelsDev => "models.dev",
            };
            tab.add_row(vec![
                file.provider.to_string(),
                model.patterns.join(", "),
                format!("${}", rates.input),
                format!(
                    "{} / {}",
                    rate(rates.cache_write_short),
                    rate(rates.cache_write_long)
                ),
                rate(rates.cache_read),
                format!("${}", rates.output),
                model
                    .long_context_above
                    .map(|n| format!("> {} tokens", fmt::tokens(n)))
                    .unwrap_or_default(),
                source.to_owned(),
            ]);
        }
    }
    println!("{tab}");
    for file in tables {
        if let Some(feed) = &file.feed {
            let success = feed
                .last_success
                .map_or_else(|| "never".into(), |t| t.to_rfc3339());
            let catalog = feed
                .url
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .trim_end_matches(".json");
            let mut status = format!(
                "{} models.dev ({catalog}) last success {success}",
                file.provider
            );
            if let Some(error) = &feed.error {
                status.push_str(&format!(" (last attempt failed, {error})"));
            }
            if !feed.retained_models.is_empty() {
                status.push_str(&format!(
                    ", {} retained from earlier refreshes",
                    feed.retained_models.len()
                ));
            }
            if !feed.auto_refresh {
                status.push_str(" (automatic refresh off)");
            }
            if let Some(date) = &file.as_of {
                status.push_str(&format!(", bundled {date}"));
            }
            println!("{status}");
        }
        if !file.priced_from.is_empty() {
            let from: Vec<String> = file.priced_from.iter().map(|p| p.to_string()).collect();
            println!(
                "{} also uses the {} tables for third-party models.",
                file.provider,
                from.join(", ")
            );
        }
    }
    println!("USD per 1M tokens. ~ means unpublished and estimated at the input rate.");
    println!("Use `tracti pricing --json` for full tier rates and individual refresh times.");
}

fn rate(r: Option<f64>) -> String {
    r.map_or_else(|| "~".into(), |v| format!("${v}"))
}

/// JSON Schemas for the API contract (`tracti schema`).
pub fn schemas() -> serde_json::Value {
    use schemars::schema_for;
    use tracti_model::jobs;
    let mut schemas = serde_json::json!({
        "NodeId": schema_for!(tracti_model::NodeId),
        "PricingTable": schema_for!(tracti_model::PricingTable),
        "UsageQuery": schema_for!(tracti_model::UsageQuery),
        "UsageTable": schema_for!(tracti_model::UsageTable),
        "SessionQuery": schema_for!(tracti_model::SessionQuery),
        "Session": schema_for!(tracti_model::Session),
        "TreeQuery": schema_for!(tracti_model::TreeQuery),
        "TreeNode": schema_for!(tracti_model::TreeNode),
        "Account": schema_for!(tracti_model::Account),
        "Release": schema_for!(tracti_model::Release),
        "Machine": schema_for!(tracti_model::Machine),
        "ProjectSummary": schema_for!(tracti_model::ProjectSummary),
        "UnresolvedDir": schema_for!(tracti_model::UnresolvedDir),
        "MeterWindow": schema_for!(tracti_model::MeterWindow),
        "MeterHistoryQuery": schema_for!(tracti_model::MeterHistoryQuery),
        "MeterSeries": schema_for!(tracti_model::MeterSeries),
        "ForecastQuery": schema_for!(tracti_model::ForecastQuery),
        "WindowForecast": schema_for!(tracti_model::WindowForecast),
        "MiscQuery": schema_for!(tracti_model::MiscQuery),
        "MiscEstimate": schema_for!(tracti_model::MiscEstimate),
        "EfficiencyQuery": schema_for!(tracti_model::EfficiencyQuery),
        "EfficiencyTable": schema_for!(tracti_model::EfficiencyTable),
        "Allocation": schema_for!(tracti_model::Allocation),
        "AllocationInput": schema_for!(tracti_model::AllocationInput),
        "AllocationKey": schema_for!(tracti_model::AllocationKey),
        "CheckQuery": schema_for!(tracti_model::CheckQuery),
        "CheckResult": schema_for!(tracti_model::CheckResult),
        "IngestBatch": schema_for!(tracti_model::IngestBatch),
        "DiscoverQuery": schema_for!(tracti_model::DiscoverQuery),
        "PeerCandidate": schema_for!(tracti_model::PeerCandidate),
        "PeerInput": schema_for!(tracti_model::PeerInput),
        "PeerKey": schema_for!(tracti_model::PeerKey),
        "Probe": schema_for!(tracti_model::Probe),
        "ApiError": schema_for!(tracti_model::ApiError),
    });
    macro_rules! job_schemas {
        ($($ty:ident),* $(,)?) => {
            $(schemas[stringify!($ty)] = schema_for!(jobs::$ty).into(); )*
        };
    }
    job_schemas!(
        JobSpec,
        Source,
        SourceMode,
        Placement,
        Priority,
        Network,
        Volume,
        Resources,
        SecretName,
        Environment,
        JobId,
        AttemptId,
        SubmissionContext,
        SourceArtifact,
        SubmitJob,
        ResolvedJob,
        JobPlan,
        JobState,
        AttemptState,
        PendingReason,
        Job,
        Attempt,
        JobEvent,
        JobDetail,
        JobListQuery,
        JobStatsQuery,
        JobStats,
        JobTotals,
        JobClientSettings,
        JobSummary,
        NodeCapacity,
        NodeGpu,
        JobNode,
        JobNodeInput,
        Collection,
        ArtifactChunk,
        OutputQuery,
        OutputManifest,
        OutputFile,
        OutputPath,
        OutputChunk,
        LogQuery,
        LogChunk,
        WorkerPolicy,
        WorkerStatus,
        WorkerVolume,
        ResourcePool,
        OrchestratorSettings,
        Capabilities,
        GpuEvidence,
        AdmissionEvidence,
        Reservation,
        ExitStatus,
        OomEvidence,
        Container,
        Inventory,
        Launch,
        AgentRequest,
        AgentCommand,
        AgentResponse,
        AgentReply,
    );
    schemas
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracti_model::{PaneInfo, Provider, SessionLaunch, UsageRow};

    #[test]
    fn schema_command_includes_jobs_and_flat_log_and_output_contracts() {
        let schemas = schemas();
        for name in [
            "JobSpec",
            "JobNodeInput",
            "JobDetail",
            "AgentRequest",
            "AgentResponse",
            "OutputManifest",
            "OutputFile",
            "OutputPath",
            "OutputChunk",
            "UsageQuery",
        ] {
            assert!(schemas[name].is_object(), "{name}");
        }
        assert_eq!(
            schemas["LogQuery"]["properties"]["attempt"]["type"],
            "integer"
        );
        assert!(schemas["LogQuery"]["properties"].get("job").is_none());
        for name in ["LogChunk", "OutputChunk"] {
            assert_eq!(schemas[name]["properties"]["bytes"]["type"], "string");
        }
        assert_eq!(schemas["JobSpec"]["additionalProperties"], false);
    }

    #[test]
    fn tag_and_pane_keys_show_labels_and_placeholders() {
        let names = Names {
            projects: HashMap::new(),
            accounts: HashMap::new(),
        };
        let row = UsageRow {
            key: Default::default(),
            bucket_start: None,
            tokens: Default::default(),
            cost: Default::default(),
            requests: 0,
            unpriced_requests: 0,
            estimated_requests: 0,
            last_at: None,
            sessions: 0,
        };
        let t = UsageTable {
            query: UsageQuery::default(),
            rows: Vec::new(),
            total: row,
            panes: vec![PaneInfo {
                block: "block:01a2b3c4d5e6f7".into(),
                label: Some("cc:review".into()),
                rex_session: None,
                last_launch: Utc::now(),
            }],
        };
        assert_eq!(
            names.key(&t, Dim::Pane, "block:01a2b3c4d5e6f7"),
            "cc:review"
        );
        assert_eq!(
            names.key(&t, Dim::Pane, "block:99887766554433"),
            "block:998877…"
        );
        assert_eq!(names.key(&t, Dim::Pane, ""), "(no pane)");
        assert_eq!(names.key(&t, Dim::Tag, ""), "(untagged)");
        assert_eq!(names.key(&t, Dim::Tag, "team/lane-3"), "team/lane-3");
    }

    #[test]
    fn long_lists_of_unpriced_models_are_cut_short() {
        assert_eq!(model_list(&[]), "");
        assert_eq!(model_list(&["a", "b", "c"]), " (a, b, c)");
        assert_eq!(model_list(&["a", "b", "c", "d"]), " (a, b, c and 1 more)");
    }

    #[test]
    fn launch_lines_name_tags_pane_and_launchers() {
        let l = SessionLaunch {
            provider: Provider::Claude,
            session_id: "s".into(),
            started_at: Utc::now(),
            source: Some("resume".into()),
            tags: vec!["team/lane-3".into(), "exp".into()],
            rex_block: Some("block:1".into()),
            rex_label: Some("cc:review".into()),
            rex_session: None,
            ancestry: vec!["zsh".into(), "rex".into()],
        };
        let s = launch_line(&l);
        assert!(
            s.ends_with(
                "resume · tags team/lane-3, exp · pane cc:review (pane:block:1) · from zsh ‹ rex"
            ),
            "{s}"
        );
        let bare = SessionLaunch {
            source: None,
            tags: Vec::new(),
            rex_block: None,
            rex_label: None,
            ancestry: Vec::new(),
            ..l
        };
        assert!(launch_line(&bare).ends_with(" start"));
    }
}
