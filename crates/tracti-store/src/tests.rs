use super::*;
use chrono::TimeZone;
use tracti_model::{Bucket, Dim, NodeId, SessionKind, UsageQuery};

fn ts(h: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 1, h, 0, 0).unwrap()
}

fn ev(
    key: &str,
    provider: Provider,
    session: &str,
    h: u32,
    model: &str,
    input: u64,
    cost: Option<f64>,
) -> PricedEvent {
    PricedEvent {
        event: UsageEvent {
            key: key.into(),
            provider,
            session_id: session.into(),
            account_id: Some("A".into()),
            ts: ts(h),
            model: model.into(),
            tokens: TokenCounts {
                input,
                output: 1,
                ..Default::default()
            },
        },
        cost: cost.map(|c| Cost {
            input: c,
            ..Default::default()
        }),
    }
}

fn seeded() -> Store {
    let mut s = Store::open_in_memory().unwrap();
    s.tx(|tx| {
        tx.seed_events(
            &[
                ev(
                    "k1",
                    Provider::Claude,
                    "S1",
                    1,
                    "claude-opus-5-5",
                    100,
                    Some(1.0),
                ),
                ev(
                    "k2",
                    Provider::Claude,
                    "S1/agent-x",
                    2,
                    "claude-haiku-5-5",
                    50,
                    Some(0.5),
                ),
                ev("k3", Provider::Codex, "T1", 3, "gpt-6.2-sol", 10, None),
            ],
            "box1",
        )?;
        for (p, id, parent, cwd) in [
            (Provider::Claude, "S1", None, "/w/repo"),
            (Provider::Claude, "S1/agent-x", Some("S1"), "/w/repo"),
            (Provider::Codex, "T1", None, "/w/other"),
        ] {
            tx.upsert_session(
                &SessionObservation {
                    provider: Some(p),
                    session_id: id.into(),
                    kind: Some(if parent.is_some() {
                        SessionKind::Subagent
                    } else {
                        SessionKind::Main
                    }),
                    parent_session_id: parent.map(str::to_string),
                    cwd: Some(cwd.into()),
                    ..Default::default()
                },
                "box1",
            )?;
        }
        let proj = Project {
            id: "github.com/me/repo".into(),
            name: "repo".into(),
            root: None,
            remote: None,
        };
        tx.set_project_map("box1", "/w/repo", Some(&proj), ResolveMethod::Git)?;
        tx.set_project_map("box1", "/w/other", None, ResolveMethod::Unresolved)?;
        Ok(())
    })
    .unwrap();
    s
}

#[test]
fn duplicate_events_merge_by_max() {
    let mut s = Store::open_in_memory().unwrap();
    s.tx(|tx| {
        tx.seed_events(
            &[ev("k", Provider::Claude, "S", 1, "m", 0, Some(0.0))],
            "m1",
        )?;
        tx.seed_events(
            &[ev("k", Provider::Claude, "S", 2, "m", 7, Some(2.0))],
            "m1",
        )?;
        Ok(())
    })
    .unwrap();
    let t = s.usage(&UsageQuery::default()).unwrap();
    assert_eq!(t.total.requests, 1);
    assert_eq!(t.total.tokens.input, 7);
    assert_eq!(t.total.cost.total(), 2.0);
}

#[test]
fn groups_by_project_and_counts_unpriced() {
    let s = seeded();
    let t = s
        .usage(&UsageQuery {
            group_by: vec![Dim::Project],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(t.rows.len(), 2);
    assert_eq!(t.rows[0].key[&Dim::Project], "github.com/me/repo");
    assert_eq!(t.rows[0].requests, 2);
    assert_eq!(t.rows[1].key[&Dim::Project], "unassigned");
    assert_eq!(t.rows[1].unpriced_requests, 1);
    assert_eq!(t.total.cost.total(), 1.5);
}

#[test]
fn counts_distinct_top_level_sessions() {
    let mut s = seeded();
    s.tx(|tx| tx.update_session_roots().map(|_| ())).unwrap();
    let q = |group_by: Vec<Dim>| UsageQuery {
        group_by,
        ..Default::default()
    };
    // S1 and its subagent count once; T1 once.
    let t = s.usage(&q(vec![])).unwrap();
    assert_eq!(t.total.sessions, 2);
    let t = s.usage(&q(vec![Dim::Provider])).unwrap();
    let claude = t
        .rows
        .iter()
        .find(|r| r.key[&Dim::Provider] == "claude")
        .unwrap();
    assert_eq!(claude.sessions, 1);
    assert_eq!(t.total.sessions, 2);
    // Rows share S1 (two models): the total counts it once.
    let t = s.usage(&q(vec![Dim::Model])).unwrap();
    assert_eq!(t.rows.iter().map(|r| r.sessions).sum::<u64>(), 3);
    assert_eq!(t.total.sessions, 2);
    let t = s
        .usage(&UsageQuery {
            bucket: Some(Bucket::Hour),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(t.total.sessions, 2);
    // Re-ingesting the same events changes nothing.
    s.tx(|tx| {
        tx.seed_events(
            &[ev(
                "k2",
                Provider::Claude,
                "S1/agent-x",
                2,
                "claude-haiku-5-5",
                50,
                Some(0.5),
            )],
            "box1",
        )
    })
    .unwrap();
    assert_eq!(s.usage(&q(vec![])).unwrap().total.sessions, 2);
}

#[test]
fn filters_or_within_kind_and_across_kinds() {
    let s = seeded();
    let q = |filter: Vec<&str>| UsageQuery {
        filter: filter.into_iter().map(|f| f.parse().unwrap()).collect(),
        ..Default::default()
    };
    assert_eq!(
        s.usage(&q(vec!["provider:codex"])).unwrap().total.requests,
        1
    );
    assert_eq!(
        s.usage(&q(vec!["provider:codex", "provider:claude"]))
            .unwrap()
            .total
            .requests,
        3
    );
    assert_eq!(
        s.usage(&q(vec!["provider:codex", "proj:github.com/me/repo"]))
            .unwrap()
            .total
            .requests,
        0
    );
    assert_eq!(
        s.usage(&q(vec!["proj:unassigned"])).unwrap().total.requests,
        1
    );
    // A session filter includes its subagents.
    assert_eq!(
        s.usage(&q(vec!["sess:claude:S1"])).unwrap().total.requests,
        2
    );
    // No launches: nothing is tagged. Misc has no per-request rows.
    assert_eq!(s.usage(&q(vec!["tag:x"])).unwrap().total.requests, 0);
    assert!(s.usage(&q(vec!["misc:claude:A"])).is_err());
    let _ = NodeId::Machine("box1".into());
}

#[test]
fn launches_tag_and_place_usage() {
    let mut s = seeded();
    let launch = |id: &str, h: u32, tags: &[&str], block: &str| tracti_model::SessionLaunch {
        provider: Provider::Claude,
        session_id: id.into(),
        started_at: ts(h),
        source: None,
        tags: tags.iter().map(|t| t.to_string()).collect(),
        rex_block: Some(block.into()),
        rex_label: Some(format!("cc:{block}")),
        rex_session: None,
        ancestry: Vec::new(),
    };
    // S1 (and its subagent, at 2h) launched at 0h tagged `a_b/x`; T1 none.
    s.tx(|tx| {
        tx.update_session_roots()?;
        tx.insert_launch(&launch("S1", 0, &["a_b/x", "k"], "b1"), "box1")?;
        // A later launch of S1 in another pane, after all its usage.
        tx.insert_launch(&launch("S1", 5, &[], "b2"), "box1")
    })
    .unwrap();
    let q = |group_by: Vec<Dim>, filter: Vec<&str>| UsageQuery {
        group_by,
        filter: filter.into_iter().map(|f| f.parse().unwrap()).collect(),
        ..Default::default()
    };
    let n = |filter: Vec<&str>| s.usage(&q(vec![], filter)).unwrap().total.requests;
    assert_eq!(n(vec!["tag:a_b"]), 2);
    assert_eq!(n(vec!["tag:a_b/x"]), 2);
    // `_` is not a wildcard, and the match is by whole segments.
    assert_eq!(n(vec!["tag:axb"]), 0);
    assert_eq!(n(vec!["tag:a_"]), 0);
    assert_eq!(n(vec!["pane:b1"]), 2);
    assert_eq!(n(vec!["pane:b2"]), 0);
    let t = s.usage(&q(vec![Dim::Tag], vec![])).unwrap();
    let rows: Vec<(String, u64)> = t
        .rows
        .iter()
        .map(|r| (r.key[&Dim::Tag].clone(), r.requests))
        .collect();
    assert_eq!(
        rows,
        vec![("a_b/x".into(), 2), ("k".into(), 2), ("".into(), 1)]
    );
    assert_eq!(t.total.requests, 3);
    let t = s.usage(&q(vec![Dim::Pane], vec![])).unwrap();
    assert_eq!(t.label(Dim::Pane, "b1"), Some("cc:b1"));
    assert_eq!(t.panes.len(), 1, "only the panes shown");
    // The launch in effect, directly.
    let l = s
        .launch_in_effect(Provider::Claude, "S1/agent-x", ts(3))
        .unwrap();
    assert_eq!(l.map(|l| l.rex_block), Some(Some("b1".into())));
    let l = s.launch_in_effect(Provider::Claude, "S1", ts(6)).unwrap();
    assert_eq!(l.map(|l| l.rex_block), Some(Some("b2".into())));
    assert!(
        s.launch_in_effect(Provider::Codex, "T1", ts(6))
            .unwrap()
            .is_none()
    );
    let panes = s.panes().unwrap();
    assert_eq!(
        panes.iter().map(|p| p.block.as_str()).collect::<Vec<_>>(),
        vec!["b2", "b1"]
    );
}

#[test]
fn hour_buckets_and_range() {
    let s = seeded();
    let t = s
        .usage(&UsageQuery {
            from: Some(ts(2)),
            bucket: Some(Bucket::Hour),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(t.rows.len(), 2);
    assert_eq!(t.rows[0].bucket_start, Some(ts(2)));
    assert_eq!(t.rows[1].bucket_start, Some(ts(3)));
}

#[test]
fn session_totals_and_metadata() {
    let s = seeded();
    let totals = s.session_totals(None, None, &[]).unwrap();
    assert_eq!(totals[&(Provider::Claude, "S1".to_string())].requests, 1);
    let sessions = s.all_sessions().unwrap();
    let child = sessions
        .iter()
        .find(|x| x.session_id == "S1/agent-x")
        .unwrap();
    assert_eq!(child.kind, SessionKind::Subagent);
    assert_eq!(child.project_id.as_deref(), Some("github.com/me/repo"));
}

#[test]
fn latest_meter_per_window() {
    let mut s = Store::open_in_memory().unwrap();
    s.tx(|tx| {
        for (h, used) in [(1, 10.0), (2, 20.0)] {
            tx.insert_meter(
                &MeterReading {
                    provider: Provider::Codex,
                    account_id: Some("A".into()),
                    window_minutes: 300,
                    scope: String::new(),
                    used_percent: used,
                    resets_at: None,
                    observed_at: ts(h),
                    plan: Some("plus".into()),
                    source: "codex_log".into(),
                },
                "box1",
            )?;
        }
        Ok(())
    })
    .unwrap();
    let m = s.meters().unwrap();
    assert_eq!(m.len(), 1);
    assert_eq!(m[0].used_percent, 20.0);
    assert_eq!(m[0].window, WindowKind::FiveHour);
}

#[test]
fn reopening_keeps_schema() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("tracti.db");
    Store::open(&p).unwrap().meta_set("k", "v").unwrap();
    assert_eq!(
        Store::open(&p).unwrap().meta_get("k").unwrap().as_deref(),
        Some("v")
    );
}

#[test]
fn plan_ties_missing_labels_and_separate_accounts() {
    let mut s = Store::open_in_memory().unwrap();
    let mut add = |id: &str, h, minutes, plan: Option<&str>, source: &str| {
        s.tx(|tx| {
            tx.insert_meter(
                &MeterReading {
                    provider: Provider::Codex,
                    account_id: Some(id.into()),
                    observed_at: ts(h),
                    window_minutes: minutes,
                    scope: String::new(),
                    used_percent: 1.,
                    resets_at: None,
                    plan: plan.map(str::to_owned),
                    source: source.into(),
                },
                "local",
            )
        })
        .unwrap();
    };
    add("A", 1, 300, Some("plus"), "codex_log");
    add("A", 2, 300, Some("plus"), "codex_log");
    add("A", 2, 10080, Some("prolite"), "codex_api");
    add("A", 3, 10080, None, "codex_api");
    add("B", 1, 300, Some("plus"), "codex_log");
    add("B", 2, 10080, Some("plus"), "codex_log");
    add("B", 3, 10080, None, "codex_log");
    let v = s.meters().unwrap();
    assert_eq!(v.len(), 3);
    assert_eq!(v[0].plan.as_deref(), Some("prolite"));
    assert_eq!(v[1].window_minutes, 300);
    assert_eq!(s.plan_history(Provider::Codex, "B").unwrap().len(), 1);
    let a = s.plan_history(Provider::Codex, "A").unwrap();
    assert_eq!(a.len(), 2);
    assert_eq!(a[1].source, "codex_api");
}

#[test]
fn login_only_changes_are_stable_across_scans_and_peer_imports() {
    let mut s = Store::open_in_memory().unwrap();
    let account = |name: &str| DetectedAccount {
        provider: Provider::Claude,
        account_id: "x".into(),
        plan: Some(name.into()),
        tier: None,
        source: "profile".into(),
    };
    s.tx(|tx| {
        tx.observe_login(&account("Pro"), "a", ts(1))?;
        tx.observe_login(&account("Ultra"), "a", ts(2))?;
        tx.observe_login(&account("Ultra"), "a", ts(3))?;
        tx.insert_plan(&account("Pro"), "b", ts(0))?;
        tx.insert_plan(&account("Pro"), "b", ts(0))
    })
    .unwrap();
    let h = s.plan_history(Provider::Claude, "x").unwrap();
    assert_eq!(h.len(), 2);
    assert_eq!(h[0].since, ts(0));
    assert_eq!(h[1].since, ts(2));
    assert_eq!(
        s.export_plans("a", Default::default(), 10).unwrap().len(),
        2
    );
    assert_eq!(
        s.export_plans("b", Default::default(), 10).unwrap().len(),
        1
    );
}

#[test]
fn same_display_plan_with_different_internal_tiers_is_one_period() {
    let mut s = Store::open_in_memory().unwrap();
    s.tx(|tx| {
        for (hour, machine, name, tier) in [
            (1, "linux", "Ultra", "5x"),
            (2, "mac", "Ultra", "20x"),
            (3, "linux", "Max 5x", "5x"),
            (4, "linux", "Max 20x", "20x"),
        ] {
            tx.observe_login(
                &DetectedAccount {
                    provider: Provider::Claude,
                    account_id: "a".into(),
                    plan: Some(name.into()),
                    tier: Some(tier.into()),
                    source: "profile".into(),
                },
                machine,
                ts(hour),
            )?;
        }
        Ok(())
    })
    .unwrap();
    let h = s.plan_history(Provider::Claude, "a").unwrap();
    assert_eq!(
        h.iter().map(|p| p.plan.as_str()).collect::<Vec<_>>(),
        ["Ultra", "Max 5x", "Max 20x"]
    );
    assert_eq!(h[0].since, ts(1));
    assert_eq!(h[0].tier.as_deref(), Some("20x"));
}

#[test]
fn codex_only_retires_expired_unidentified_windows_on_the_reporting_machine() {
    let mut store = Store::open_in_memory().unwrap();
    let reading = |account: Option<&str>, observed, reset: Option<u32>| MeterReading {
        provider: Provider::Codex,
        account_id: account.map(str::to_owned),
        window_minutes: 300,
        scope: String::new(),
        used_percent: 20.,
        resets_at: reset.map(ts),
        observed_at: ts(observed),
        plan: Some("plus".into()),
        source: "codex_log".into(),
    };
    store
        .tx(|tx| {
            // Import the newer data first. Early as-of reads must ignore it.
            tx.insert_meter(&reading(Some("A"), 7, Some(10)), "mac")?;
            tx.insert_meter(&reading(Some("B"), 5, Some(9)), "mac")?;
            tx.insert_meter(&reading(None, 2, Some(7)), "mac")?;
            tx.insert_meter(&reading(None, 1, Some(6)), "other")?;
            Ok(())
        })
        .unwrap();
    let anonymous = |at| {
        store
            .meters_at(ms(ts(at)))
            .unwrap()
            .into_iter()
            .find(|m| m.account_id.is_none())
            .unwrap()
            .machine
    };
    assert_eq!(anonymous(2), "mac");
    assert_eq!(anonymous(6), "mac", "the window is still active");
    assert_eq!(
        anonymous(7),
        "other",
        "filter before ranking across machines"
    );
    assert_eq!(
        store.meters().unwrap().len(),
        3,
        "both identified logins remain"
    );

    store
        .tx(|tx| {
            tx.insert_meter(&reading(Some("C"), 9, Some(13)), "other")?;
            tx.insert_meter(&reading(None, 8, None), "mac")?;
            tx.insert_meter(&reading(Some("A"), 12, Some(16)), "mac")?;
            Ok(())
        })
        .unwrap();
    assert!(
        store
            .meters()
            .unwrap()
            .iter()
            .any(|m| m.account_id.is_none())
    );
    store
        .tx(|tx| tx.insert_meter(&reading(Some("A"), 13, Some(17)), "mac"))
        .unwrap();
    assert!(
        store
            .meters()
            .unwrap()
            .iter()
            .all(|m| m.account_id.is_some())
    );
}
