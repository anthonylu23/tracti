//! Allocation checks on synthetic stores: a hub engine with no logs of its
//! own ingests a batch from a `laptop` peer, with timestamps relative to now.

use super::*;
use crate::{Engine, EngineOptions};
use chrono::TimeZone;
use tracti_collect::Roots;
use tracti_model::{
    ApiErrorKind, DirMapping, MachineInfo, MeterReading, Project, ResolveMethod, SessionKind,
    SessionObservation, SyncBatch, TokenCounts, UsageEvent,
};

pub(crate) const PROJ: &str = "github.com/me/app";

pub(crate) fn hub(dir: &std::path::Path) -> Engine {
    std::fs::write(dir.join("config.toml"), "").unwrap();
    Engine::open(EngineOptions {
        db: Some(dir.join("tracti.db")),
        config: Some(dir.join("config.toml")),
        roots: Some(Roots::under(dir)),
        machine: Some("hub".into()),
    })
    .unwrap()
}

/// One Claude request of `usd` dollars (Opus input is $4 per 1M tokens).
pub(crate) fn event(
    key: &str,
    session: &str,
    account: &str,
    ago: Duration,
    usd: f64,
) -> UsageEvent {
    UsageEvent {
        key: format!("claude:{session}:{key}"),
        provider: Provider::Claude,
        session_id: session.into(),
        account_id: Some(account.into()),
        ts: Utc::now() - ago,
        model: "claude-opus-5-5".into(),
        tokens: TokenCounts {
            input: (usd / 4.0 * 1_000_000.0).round() as u64,
            ..Default::default()
        },
    }
}

pub(crate) fn session(id: &str, parent: Option<&str>, account: &str) -> SessionObservation {
    SessionObservation {
        provider: Some(Provider::Claude),
        session_id: id.into(),
        kind: Some(if parent.is_some() {
            SessionKind::Subagent
        } else {
            SessionKind::Main
        }),
        parent_session_id: parent.map(str::to_string),
        account_id: Some(account.into()),
        cwd: Some("/w/app".into()),
        ..Default::default()
    }
}

fn weekly_reading(account: &str, used: f64, resets_in: Duration) -> MeterReading {
    let now = Utc::now();
    MeterReading {
        provider: Provider::Claude,
        account_id: Some(account.into()),
        window_minutes: 10080,
        scope: String::new(),
        used_percent: used,
        resets_at: Some(now + resets_in),
        observed_at: now - Duration::minutes(10),
        plan: None,
        source: "claude_oauth_usage".into(),
    }
}

pub(crate) fn ingest(
    e: &mut Engine,
    events: Vec<UsageEvent>,
    sessions: Vec<SessionObservation>,
    meters: Vec<MeterReading>,
) {
    let batch = SyncBatch {
        protocol: tracti_model::SYNC_PROTOCOL,
        machine: MachineInfo {
            name: "laptop".into(),
            ..Default::default()
        },
        db_id: "laptop-db".into(),
        events,
        sessions,
        meters,
        mappings: vec![DirMapping {
            cwd: "/w/app".into(),
            project: Some(Project {
                id: PROJ.into(),
                name: "app".into(),
                root: Some("/w/app".into()),
                remote: None,
            }),
            method: ResolveMethod::Git,
        }],
        ..Default::default()
    };
    e.ingest(&batch).unwrap();
}

pub(crate) fn acct(id: &str) -> NodeId {
    NodeId::Account {
        provider: Provider::Claude,
        account_id: id.into(),
    }
}

fn sess(id: &str) -> NodeId {
    NodeId::Session {
        provider: Provider::Claude,
        session_id: id.into(),
    }
}

pub(crate) fn put(e: &Engine, node: NodeId, window: AllocWindow, limit: Limit) {
    e.put_allocation(&AllocationInput {
        node,
        window,
        limit,
        note: None,
    })
    .unwrap();
}

pub(crate) fn check(e: &Engine, node: NodeId) -> CheckResult {
    e.check(&CheckQuery::new(node)).unwrap()
}

pub(crate) fn status<'a>(r: &'a CheckResult, node: &NodeId) -> &'a AllocationStatus {
    r.statuses
        .iter()
        .find(|s| &s.allocation.node == node)
        .unwrap_or_else(|| panic!("no status for {node} in {r:#?}"))
}

#[test]
fn edits_in_quick_succession_all_apply() {
    // Edit times are whole milliseconds: edits within one must not tie.
    let dir = tempfile::tempdir().unwrap();
    let e = hub(dir.path());
    let node = NodeId::Project(PROJ.into());
    for round in 0..20 {
        put(&e, node.clone(), AllocWindow::Day, Limit::Usd(round as f64));
        put(&e, node.clone(), AllocWindow::Day, Limit::Usd(100.0));
        assert_eq!(e.allocations().unwrap()[0].limit, Limit::Usd(100.0));
        e.delete_allocation(&AllocationKey {
            node: node.clone(),
            window: AllocWindow::Day,
        })
        .unwrap();
        assert!(e.allocations().unwrap().is_empty(), "round {round}");
    }
}

#[test]
fn no_allocations_means_ok() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = hub(dir.path());
    ingest(
        &mut e,
        vec![event("1", "R", "A", Duration::hours(1), 4.0)],
        vec![session("R", None, "A")],
        vec![],
    );
    let r = check(&e, NodeId::Project(PROJ.into()));
    assert_eq!(r.state, AllocState::Ok);
    assert!(r.statuses.is_empty() && r.warnings.is_empty());
    assert_eq!(
        r.chain,
        vec![
            NodeId::Project(PROJ.into()),
            acct("A"),
            NodeId::Provider(Provider::Claude)
        ]
    );
    // Only allocatable nodes can be checked.
    let err = e
        .check(&CheckQuery::new(NodeId::Model("x".into())))
        .unwrap_err();
    assert_eq!(err.kind, ApiErrorKind::InvalidArgument);
}

#[test]
fn usd_limits_ok_warn_over_along_the_chain_of_a_subagent() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = hub(dir.path());
    // R spawned C, which spawned G; $1 + $1 + $2 of usage an hour ago.
    ingest(
        &mut e,
        vec![
            event("1", "R", "A", Duration::hours(1), 1.0),
            event("2", "C", "A", Duration::hours(1), 1.0),
            event("3", "G", "A", Duration::hours(1), 2.0),
        ],
        vec![
            session("R", None, "A"),
            session("C", Some("R"), "A"),
            session("G", Some("C"), "A"),
        ],
        vec![],
    );
    let w = AllocWindow::Weekly;
    put(&e, sess("G"), w, Limit::Usd(10.0)); // $2 of $10: ok
    put(&e, sess("C"), w, Limit::Usd(3.5)); // $3 of $3.50: warn
    put(&e, NodeId::Project(PROJ.into()), w, Limit::Usd(4.0)); // $4 of $4: over
    put(
        &e,
        NodeId::Machine("laptop".into()),
        AllocWindow::Day,
        Limit::Usd(100.0),
    );
    put(&e, NodeId::Machine("other".into()), w, Limit::Usd(0.0)); // not an ancestor

    let r = check(&e, sess("G"));
    assert_eq!(
        r.chain,
        vec![
            sess("G"),
            sess("C"),
            sess("R"),
            NodeId::Project(PROJ.into()),
            acct("A"),
            NodeId::Machine("laptop".into()),
            NodeId::Provider(Provider::Claude),
        ]
    );
    let got: Vec<(String, AllocState)> = r
        .statuses
        .iter()
        .map(|s| (s.allocation.node.to_string(), s.state))
        .collect();
    assert_eq!(
        got,
        vec![
            ("sess:claude:G".into(), AllocState::Ok),
            ("sess:claude:C".into(), AllocState::Warn),
            (format!("proj:{PROJ}"), AllocState::Over),
            ("machine:laptop".into(), AllocState::Ok),
        ]
    );
    assert_eq!(r.state, AllocState::Over);
    let c = status(&r, &sess("C"));
    assert!((c.used_usd - 3.0).abs() < 1e-6, "{c:?}");
    assert!((c.fraction.unwrap() - 3.0 / 3.5).abs() < 1e-6);
    // No meter: the weekly window is the last 7 days.
    assert_eq!(c.basis, WindowBasis::Rolling);
    assert_eq!(c.account, Some(acct("A")));
    assert!(c.note.as_deref().unwrap().contains("no weekly reading"));
    assert_eq!(r.warnings.len(), 2);
    assert!(r.warnings[0].contains("close to"), "{:?}", r.warnings);
    assert!(r.warnings[1].contains("over"), "{:?}", r.warnings);

    // own_only: just the node's allocations.
    let own = e
        .check(&CheckQuery {
            own_only: true,
            ..CheckQuery::new(sess("C"))
        })
        .unwrap();
    assert_eq!(own.chain, vec![sess("C")]);
    assert_eq!(own.statuses.len(), 1);
    assert_eq!(own.state, AllocState::Warn);
}

#[test]
fn weekly_window_follows_the_meter_or_rolls() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = hub(dir.path());
    // The plan week started 5 days ago (it resets in 2 days): the $8 from
    // 6 days ago belongs to the previous week.
    ingest(
        &mut e,
        vec![
            event("old", "R", "A", Duration::days(6), 8.0),
            event("new", "R", "A", Duration::hours(1), 4.0),
        ],
        vec![session("R", None, "A")],
        vec![weekly_reading("A", 30.0, Duration::days(2))],
    );
    put(
        &e,
        NodeId::Project(PROJ.into()),
        AllocWindow::Weekly,
        Limit::Usd(100.0),
    );
    put(
        &e,
        NodeId::Project(PROJ.into()),
        AllocWindow::FiveHour,
        Limit::Usd(100.0),
    );
    let r = check(&e, NodeId::Project(PROJ.into()));
    let weekly = r
        .statuses
        .iter()
        .find(|s| s.allocation.window == AllocWindow::Weekly)
        .unwrap();
    assert_eq!(weekly.basis, WindowBasis::Meter);
    assert_eq!(weekly.account, Some(acct("A")));
    let end = weekly.window_end.unwrap();
    assert_eq!(weekly.window_start, Some(end - Duration::days(7)));
    assert!((weekly.used_usd - 4.0).abs() < 1e-6, "{weekly:?}");
    assert!(weekly.note.is_none());
    // The 5-hour window has no reading: rolling.
    let five = r
        .statuses
        .iter()
        .find(|s| s.allocation.window == AllocWindow::FiveHour)
        .unwrap();
    assert_eq!(five.basis, WindowBasis::Rolling);
    assert!((five.used_usd - 4.0).abs() < 1e-6);
    assert_eq!(r.state, AllocState::Ok);
}

#[test]
fn a_reading_from_a_reset_window_is_stale() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = hub(dir.path());
    ingest(
        &mut e,
        vec![
            event("old", "R", "A", Duration::days(6), 8.0),
            event("new", "R", "A", Duration::hours(1), 4.0),
        ],
        vec![session("R", None, "A")],
        vec![weekly_reading("A", 90.0, -Duration::hours(1))],
    );
    put(&e, acct("A"), AllocWindow::Weekly, Limit::Usd(100.0));
    let r = check(&e, acct("A"));
    let s = &r.statuses[0];
    assert_eq!(s.basis, WindowBasis::Rolling);
    assert!(s.note.as_deref().unwrap().contains("has reset"), "{s:?}");
    assert!((s.used_usd - 12.0).abs() < 1e-6);
    // The stale 90% is not this window's: no plan %.
    assert_eq!(s.used_percent, None);
}

#[test]
fn percent_limits_use_the_meter_on_accounts_and_are_unknown_without_calibration() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = hub(dir.path());
    ingest(
        &mut e,
        vec![event("1", "R", "A", Duration::hours(1), 4.0)],
        vec![session("R", None, "A")],
        vec![weekly_reading("A", 30.0, Duration::days(2))],
    );
    put(&e, acct("A"), AllocWindow::Weekly, Limit::Percent(35.0));
    put(
        &e,
        NodeId::Project(PROJ.into()),
        AllocWindow::Weekly,
        Limit::Percent(20.0),
    );
    let r = check(&e, NodeId::Project(PROJ.into()));

    let a = status(&r, &acct("A"));
    assert_eq!(a.used_percent, Some(30.0));
    assert_eq!(a.percent_source, Some(PercentSource::Meter));
    assert!((a.fraction.unwrap() - 30.0 / 35.0).abs() < 1e-9);
    assert_eq!(a.state, AllocState::Warn);

    let p = status(&r, &NodeId::Project(PROJ.into()));
    assert_eq!(p.state, AllocState::Unknown);
    assert_eq!(p.used_percent, None);
    assert_eq!(p.fraction, None);
    assert!((p.used_usd - 4.0).abs() < 1e-6);
    assert!(p.note.as_deref().unwrap().contains("calibration"), "{p:?}");
    assert!(
        r.warnings.iter().any(|w| w.contains("cannot be checked")),
        "{:?}",
        r.warnings
    );
    // Warn outranks unknown.
    assert_eq!(r.state, AllocState::Warn);
}

#[test]
fn day_windows_follow_the_callers_calendar() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = hub(dir.path());
    ingest(
        &mut e,
        vec![
            event("today", "R", "A", Duration::hours(1), 4.0),
            event("yesterday", "R", "A", Duration::hours(13), 8.0),
        ],
        vec![session("R", None, "A")],
        vec![],
    );
    put(
        &e,
        NodeId::Project(PROJ.into()),
        AllocWindow::Day,
        Limit::Usd(5.0),
    );
    // An offset that puts the caller at about noon: the day began ~12h ago.
    let now = Utc::now();
    let since_midnight = now.timestamp().rem_euclid(86_400) as i32;
    let tz = 12 * 3600 - since_midnight;
    let r = e
        .check(&CheckQuery {
            tz_offset_secs: tz,
            ..CheckQuery::new(NodeId::Project(PROJ.into()))
        })
        .unwrap();
    let s = &r.statuses[0];
    assert_eq!(s.basis, WindowBasis::Calendar);
    assert_eq!(s.account, None);
    assert!((s.used_usd - 4.0).abs() < 1e-6, "{s:?}");
    assert_eq!(s.state, AllocState::Warn);
    let start = s.window_start.unwrap();
    assert_eq!(s.window_end, Some(start + Duration::days(1)));
    assert!((now - start - Duration::hours(12)).num_seconds().abs() <= 2);
}

#[test]
fn calendar_periods_in_a_fixed_offset() {
    let at = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
    // 02:00 UTC is 21:00 the day before at UTC-5.
    let (s, e) = calendar_period(AllocWindow::Day, at("2026-12-06T02:00:00Z"), -5 * 3600);
    assert_eq!(
        (s, e),
        (at("2026-12-05T05:00:00Z"), at("2026-12-06T05:00:00Z"))
    );
    // 23:00 UTC on Dec 31 is already January at UTC+2.
    let (s, e) = calendar_period(AllocWindow::Month, at("2026-12-31T23:00:00Z"), 2 * 3600);
    assert_eq!(
        (s, e),
        (at("2026-12-31T22:00:00Z"), at("2027-01-31T22:00:00Z"))
    );
    let (s, e) = calendar_period(AllocWindow::Month, at("2026-12-15T12:00:00Z"), 0);
    assert_eq!(s, Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap());
    assert_eq!(e, Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap());
}

#[test]
fn percent_limits_need_a_plan_window_and_a_metered_provider() {
    let dir = tempfile::tempdir().unwrap();
    let e = hub(dir.path());
    let try_put = |node: NodeId, window, limit| {
        e.put_allocation(&AllocationInput {
            node,
            window,
            limit,
            note: None,
        })
    };
    let err = try_put(acct("A"), AllocWindow::Day, Limit::Percent(10.0)).unwrap_err();
    assert_eq!(err.kind, ApiErrorKind::InvalidArgument);
    assert!(
        err.message.contains("five_hour or weekly"),
        "{}",
        err.message
    );
    let err = try_put(
        NodeId::Provider(Provider::Antigravity),
        AllocWindow::Weekly,
        Limit::Percent(10.0),
    )
    .unwrap_err();
    assert_eq!(err.kind, ApiErrorKind::InvalidArgument);
    try_put(acct("A"), AllocWindow::Weekly, Limit::Percent(10.0)).unwrap();
    try_put(
        NodeId::Project(PROJ.into()),
        AllocWindow::Weekly,
        Limit::Percent(10.0),
    )
    .unwrap();
    try_put(
        NodeId::Provider(Provider::Antigravity),
        AllocWindow::Month,
        Limit::Usd(10.0),
    )
    .unwrap();
}

#[test]
fn zero_limits_are_over_on_any_use() {
    assert_eq!(compare(0.0, 0.0), (Some(0.0), AllocState::Ok));
    assert_eq!(compare(0.5, 0.0), (None, AllocState::Over));
    assert_eq!(compare(0.79, 1.0).1, AllocState::Ok);
    assert_eq!(compare(0.8, 1.0).1, AllocState::Warn);
    assert_eq!(compare(1.0, 1.0).1, AllocState::Over);
}

/// A plan-wide weekly reading of `account` taken `ago`, in a window that
/// resets `resets_in` from now.
pub(crate) fn reading(
    account: &str,
    used: f64,
    ago: Duration,
    resets_in: Duration,
) -> MeterReading {
    MeterReading {
        observed_at: Utc::now() - ago,
        ..weekly_reading(account, used, resets_in)
    }
}

/// Account `A` over two weekly windows, with enough evidence for a
/// calibration:
///
/// - the previous window ran from 9 days ago to 2 days ago: 10% (9d − 1h
///   ago), 30% (4d ago), 50% (3d ago);
/// - the current one started 2 days ago: 4% (2d − 1h ago), 20% (1d ago).
///
/// Local usage: $5 at 9d − 30m, $10 at 4.5d, $5 at 3.5d, $4 at 1.5d ago.
///
/// Account `B` has readings but no calibration: 10% (1.5d ago) and 25%
/// (1d ago) in a window started 2 days ago; $2 at 3d and $1 at 1.2d ago.
pub(crate) fn misc_fixture(e: &mut Engine) {
    let (h, d) = (Duration::hours, Duration::days);
    ingest(
        e,
        vec![
            event("1", "R", "A", d(9) - Duration::minutes(30), 5.0),
            event("2", "R", "A", d(4) + h(12), 10.0),
            event("3", "R", "A", d(3) + h(12), 5.0),
            event("4", "R", "A", d(1) + h(12), 4.0),
            event("5", "RB", "B", d(3), 2.0),
            event("6", "RB", "B", d(1) + h(5), 1.0),
        ],
        vec![session("R", None, "A"), session("RB", None, "B")],
        vec![
            reading("A", 10.0, d(9) - h(1), -d(2)),
            reading("A", 30.0, d(4), -d(2)),
            reading("A", 50.0, d(3), -d(2)),
            reading("A", 4.0, d(2) - h(1), d(5)),
            reading("A", 20.0, d(1), d(5)),
            reading("B", 10.0, d(1) + h(12), d(5)),
            reading("B", 25.0, d(1), d(5)),
        ],
    );
}

#[test]
fn misc_nodes_are_checked_against_the_current_windows_misc() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = hub(dir.path());
    misc_fixture(&mut e);
    let misc = |a: &str| NodeId::Misc {
        provider: Provider::Claude,
        account_id: a.into(),
    };
    put(&e, misc("A"), AllocWindow::Weekly, Limit::Percent(10.0));
    put(&e, misc("A"), AllocWindow::FiveHour, Limit::Usd(1000.0));
    put(&e, acct("A"), AllocWindow::Weekly, Limit::Percent(90.0));
    put(&e, misc("B"), AllocWindow::Weekly, Limit::Usd(5.0));

    let r = check(&e, misc("A"));
    assert_eq!(
        r.chain,
        vec![misc("A"), acct("A"), NodeId::Provider(Provider::Claude)]
    );
    let est = e
        .misc(&MiscQuery {
            account_id: Some("A".into()),
            window_minutes: Some(10080),
            ..Default::default()
        })
        .unwrap()
        .remove(0);
    let cal = est.calibration.clone().expect("A is calibrated");
    let m = est.misc_percent.unwrap();
    // The current window: 20% used, $4 of local usage.
    assert!((m - (20.0 - cal.percent_per_usd * 4.0).max(0.0)).abs() < 1e-9);
    let weekly = r
        .statuses
        .iter()
        .find(|s| s.allocation.node == misc("A") && s.allocation.window == AllocWindow::Weekly)
        .unwrap();
    assert_eq!(weekly.basis, WindowBasis::Meter);
    assert_eq!(weekly.account, Some(acct("A")));
    assert_eq!(weekly.used_percent, Some(m));
    assert_eq!(weekly.percent_source, Some(PercentSource::Misc));
    assert!((weekly.used_usd - m / cal.percent_per_usd).abs() < 1e-9);
    assert_eq!(weekly.state, compare(m, 10.0).1);
    assert_eq!(weekly.window_end, est.resets_at);
    // No 5-hour reading: unknown, whatever the limit.
    let five = r
        .statuses
        .iter()
        .find(|s| s.allocation.window == AllocWindow::FiveHour)
        .unwrap();
    assert_eq!(five.state, AllocState::Unknown);
    assert_eq!(five.basis, WindowBasis::Rolling);
    assert!(five.note.as_deref().unwrap().contains("misc is unknown"));
    // The account's own allocation still uses its meter.
    let a = status(&r, &acct("A"));
    assert_eq!(a.used_percent, Some(20.0));
    assert_eq!(a.state, AllocState::Ok);

    // Without a calibration a misc limit cannot be checked.
    let r = check(&e, misc("B"));
    let b = status(&r, &misc("B"));
    assert_eq!(b.state, AllocState::Unknown);
    assert_eq!(b.used_percent, None);
    assert!(b.note.as_deref().unwrap().contains("calibration"), "{b:?}");
    assert_eq!(r.state, AllocState::Unknown);
}

#[test]
fn calibration_and_allocations_follow_subscription_changes() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = hub(dir.path());
    let days = Duration::days;
    let hours = Duration::hours;
    let mut history = vec![
        reading("A", 10., days(9) - hours(1), -days(2)),
        reading("A", 30., days(4), -days(2)),
        reading("A", 50., days(3), -days(2)),
        reading("A", 20., days(1), days(5)),
    ];
    for r in &mut history {
        r.plan = Some("Pro".into());
    }
    let mut short = weekly_reading("A", 98., hours(2));
    short.plan = Some("Pro".into());
    short.observed_at = Utc::now() - hours(2);
    short.window_minutes = 300;
    history.push(short);
    ingest(
        &mut e,
        vec![
            event("1", "R", "A", days(9) - Duration::minutes(30), 5.),
            event("2", "R", "A", days(4) + hours(12), 10.),
            event("3", "R", "A", days(3) + hours(12), 5.),
        ],
        vec![session("R", None, "A")],
        history,
    );
    assert!(e.calibration(Provider::Claude, "A", 10080).is_some());
    put(&e, acct("A"), AllocWindow::FiveHour, Limit::Percent(90.));
    assert_eq!(
        status(&check(&e, acct("A")), &acct("A")).used_percent,
        Some(98.)
    );
    let mut next = reading("A", 1., hours(1), days(5));
    next.plan = Some("Ultra".into());
    ingest(&mut e, vec![], vec![], vec![next]);
    assert!(e.calibration(Provider::Claude, "A", 10080).is_none());
    let estimates = e
        .misc(&MiscQuery {
            past_windows: 2,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(estimates[0].plan.as_deref(), Some("Ultra"));
    assert_eq!(estimates[0].used_percent, 1.);
    assert!(estimates[0].calibration.is_none());
    assert_eq!(estimates[1].plan.as_deref(), Some("Pro"));
    assert!(estimates[1].calibration.is_some());
    let r = check(&e, acct("A"));
    let s = status(&r, &acct("A"));
    assert_eq!(s.state, AllocState::Unknown);
    assert_eq!(s.used_percent, None);
    assert_eq!(e.allocations().unwrap().len(), 1);
}
