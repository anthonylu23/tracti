//! Tags and Rex panes: usage attributed through the launch in effect.

use crate::Engine;
use crate::alloc::tests::{PROJ, acct, check, event, hub, ingest, put, session, status};
use chrono::{DateTime, Duration, Utc};
use tracti_model::{
    AllocState, AllocWindow, Dim, Limit, NodeId, Provider, SessionLaunch, SessionQuery, TractiApi,
    TreeQuery, UsageQuery,
};

fn launch(session: &str, at: DateTime<Utc>, tags: &[&str], block: Option<&str>) -> SessionLaunch {
    SessionLaunch {
        provider: Provider::Claude,
        session_id: session.into(),
        started_at: at,
        source: Some("startup".into()),
        tags: tags.iter().map(|t| t.to_string()).collect(),
        rex_block: block.map(str::to_string),
        rex_label: block.map(|b| format!("cc:{}", b.trim_start_matches("block:"))),
        rex_session: block.map(|_| "session:s1".into()),
        ancestry: vec!["zsh".into(), "rex".into()],
    }
}

fn add_launches(e: &mut Engine, launches: &[SessionLaunch]) {
    e.store_mut()
        .tx(|tx| {
            for l in launches {
                tx.insert_launch(l, "laptop")?;
            }
            Ok(())
        })
        .unwrap();
}

fn usage(e: &Engine, group_by: &[Dim], filter: &[NodeId]) -> tracti_model::UsageTable {
    e.usage(&UsageQuery {
        group_by: group_by.to_vec(),
        filter: filter.to_vec(),
        ..Default::default()
    })
    .unwrap()
}

/// `(key of d, dollars)` per row.
fn by(t: &tracti_model::UsageTable, d: Dim) -> Vec<(String, f64)> {
    let mut v: Vec<(String, f64)> = t
        .rows
        .iter()
        .map(|r| (r.key[&d].clone(), (r.cost.total() * 100.0).round() / 100.0))
        .collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

fn tag(t: &str) -> NodeId {
    NodeId::Tag(t.into())
}

fn pane(b: &str) -> NodeId {
    NodeId::Pane(b.into())
}

/// Session `R` (with subagent `C`) started 10 h ago in pane `block:a`
/// tagged `team/lane-1` and `exp`, then was resumed 5 h ago in pane
/// `block:b` tagged `team/lane-2`. Session `U` has no launch.
///
/// Usage: R $1 at 11 h (before its first launch), $2 at 8 h, $4 at 2 h;
/// C $8 at 7 h, $16 at 1 h; U $32 at 3 h.
fn fixture(e: &mut Engine) -> DateTime<Utc> {
    let now = Utc::now();
    let h = Duration::hours;
    ingest(
        e,
        vec![
            event("1", "R", "A", h(11), 1.0),
            event("2", "R", "A", h(8), 2.0),
            event("3", "R", "A", h(2), 4.0),
            event("4", "C", "A", h(7), 8.0),
            event("5", "C", "A", h(1), 16.0),
            event("6", "U", "A", h(3), 32.0),
        ],
        vec![
            session("R", None, "A"),
            session("C", Some("R"), "A"),
            session("U", None, "A"),
        ],
        vec![],
    );
    let mut resumed = launch("R", now - h(5), &["team/lane-2"], Some("block:b"));
    resumed.source = Some("resume".into());
    add_launches(
        e,
        &[
            launch("R", now - h(10), &["team/lane-1", "exp"], Some("block:a")),
            resumed,
        ],
    );
    now
}

#[test]
fn a_resume_into_another_pane_splits_usage_and_subagents_follow_their_root() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = hub(dir.path());
    fixture(&mut e);

    // Before the resume: R's $1 (before any launch: the earliest launch),
    // $2, and C's $8 → pane a; after: R's $4 and C's $16 → pane b.
    let t = usage(&e, &[Dim::Pane], &[]);
    assert_eq!(
        by(&t, Dim::Pane),
        vec![
            (String::new(), 32.0),
            ("block:a".into(), 11.0),
            ("block:b".into(), 20.0),
        ]
    );
    assert_eq!(t.label(Dim::Pane, "block:a"), Some("cc:a"));
    assert_eq!(t.label(Dim::Pane, "block:b"), Some("cc:b"));
    assert_eq!(t.label(Dim::Pane, ""), None);
    assert_eq!(t.panes.len(), 2);
    assert_eq!(t.panes[0].rex_session.as_deref(), Some("session:s1"));
    assert!((t.total.cost.total() - 63.0).abs() < 1e-6);

    // Filtering by pane: the same split, per session (C under its root).
    let t = usage(&e, &[Dim::Session], &[pane("block:b")]);
    assert_eq!(by(&t, Dim::Session), vec![("R".into(), 20.0)]);
    let s = e
        .sessions(&SessionQuery {
            filter: vec![pane("block:a")],
            include_children: true,
            ..Default::default()
        })
        .unwrap();
    let mut got: Vec<(String, f64)> = s
        .iter()
        .map(|s| (s.session_id.clone(), s.cost.total()))
        .collect();
    got.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(got, vec![("C".into(), 8.0), ("R".into(), 3.0)]);

    // Pane and tag together.
    let t = usage(&e, &[], &[pane("block:a"), tag("team")]);
    assert!((t.total.cost.total() - 11.0).abs() < 1e-6);
    let t = usage(&e, &[], &[pane("block:a"), tag("team/lane-2")]);
    assert_eq!(t.total.requests, 0);
}

#[test]
fn tags_filter_by_prefix_and_group_under_each_tag() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = hub(dir.path());
    fixture(&mut e);

    // tag:team covers both lanes; tag:tea covers nothing.
    let total = |f: &[NodeId]| usage(&e, &[], f).total.cost.total();
    assert!((total(&[tag("team")]) - 31.0).abs() < 1e-6);
    assert!((total(&[tag("team/lane-1")]) - 11.0).abs() < 1e-6);
    assert!((total(&[tag("team/lane-2")]) - 20.0).abs() < 1e-6);
    assert!((total(&[tag("exp")]) - 11.0).abs() < 1e-6);
    assert_eq!(usage(&e, &[], &[tag("tea")]).total.requests, 0);
    assert_eq!(usage(&e, &[], &[tag("TEAM")]).total.requests, 0);
    // OR within a kind.
    assert!((total(&[tag("exp"), tag("team/lane-2")]) - 31.0).abs() < 1e-6);

    // Grouped: pane a's $11 counts under both of its tags; U is untagged.
    // The rows sum to $74, the total stays $63.
    let t = usage(&e, &[Dim::Tag], &[]);
    assert_eq!(
        by(&t, Dim::Tag),
        vec![
            (String::new(), 32.0),
            ("exp".into(), 11.0),
            ("team/lane-1".into(), 11.0),
            ("team/lane-2".into(), 20.0),
        ]
    );
    assert!((t.total.cost.total() - 63.0).abs() < 1e-6);
    assert_eq!(t.total.requests, 6);

    // Grouped under a tag filter: only the matching tags make rows.
    let t = usage(&e, &[Dim::Tag], &[tag("team")]);
    assert_eq!(
        by(&t, Dim::Tag),
        vec![("team/lane-1".into(), 11.0), ("team/lane-2".into(), 20.0)]
    );
    assert!((t.total.cost.total() - 31.0).abs() < 1e-6);

    // With a bucket and a limit the total is still every request once.
    let t = e
        .usage(&UsageQuery {
            group_by: vec![Dim::Tag],
            bucket: Some(tracti_model::Bucket::Hour),
            limit: Some(1),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(t.rows.len(), 1);
    assert!((t.total.cost.total() - 63.0).abs() < 1e-6);

    // Untagged usage of a session without launches, and tree roots.
    let tree = e
        .tree(&TreeQuery {
            root: Some(tag("team")),
            ..Default::default()
        })
        .unwrap();
    assert!((tree.cost.total() - 31.0).abs() < 1e-6);
    assert!(
        tree.children
            .iter()
            .all(|a| !matches!(a.kind, tracti_model::TreeNodeKind::Misc))
    );

    // Efficiency can't group by tag (rows would overlap), but filters by it.
    assert!(
        e.efficiency(&tracti_model::EfficiencyQuery {
            group_by: vec![Dim::Tag],
            ..Default::default()
        })
        .is_err()
    );
    let ef = e
        .efficiency(&tracti_model::EfficiencyQuery {
            group_by: vec![Dim::Pane],
            filter: vec![tag("team")],
            ..Default::default()
        })
        .unwrap();
    assert!((ef.total.cost.total() - 31.0).abs() < 1e-6);
}

#[test]
fn session_detail_carries_its_launches() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = hub(dir.path());
    fixture(&mut e);
    let s = e.session(Provider::Claude, "R").unwrap();
    assert_eq!(s.launches.len(), 2);
    assert_eq!(s.launches[1].source.as_deref(), Some("resume"));
    assert!(
        e.session(Provider::Claude, "C")
            .unwrap()
            .launches
            .is_empty()
    );
    let list = e.sessions(&SessionQuery::default()).unwrap();
    let r = list.iter().find(|s| s.session_id == "R").unwrap();
    assert_eq!(r.launches.len(), 2);
}

#[test]
fn checks_include_the_current_tags_and_pane() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = hub(dir.path());
    fixture(&mut e);
    let w = AllocWindow::Weekly;
    put(&e, tag("team"), w, Limit::Usd(30.0)); // $31 of $30: over
    put(&e, tag("exp"), w, Limit::Usd(100.0)); // not current: not checked
    put(&e, pane("block:b"), w, Limit::Usd(24.0)); // $20 of $24: warn

    // C's root's current launch is the resume: lane-2 in pane b.
    let sess = |id: &str| NodeId::Session {
        provider: Provider::Claude,
        session_id: id.into(),
    };
    let r = check(&e, sess("C"));
    assert_eq!(
        r.chain,
        vec![
            sess("C"),
            sess("R"),
            tag("team/lane-2"),
            tag("team"),
            pane("block:b"),
            NodeId::Project(PROJ.into()),
            acct("A"),
            NodeId::Machine("laptop".into()),
            NodeId::Provider(Provider::Claude),
        ]
    );
    assert_eq!(status(&r, &tag("team")).state, AllocState::Over);
    assert_eq!(status(&r, &pane("block:b")).state, AllocState::Warn);
    assert!(r.statuses.iter().all(|s| s.allocation.node != tag("exp")));

    // A tag's own chain: the tags above it, then accounts and providers.
    let r = check(&e, tag("team/lane-1"));
    assert_eq!(
        r.chain,
        vec![
            tag("team/lane-1"),
            tag("team"),
            acct("A"),
            NodeId::Provider(Provider::Claude),
        ]
    );
    let r = check(&e, pane("block:a"));
    assert_eq!(
        r.chain,
        vec![
            pane("block:a"),
            acct("A"),
            NodeId::Provider(Provider::Claude)
        ]
    );
    // An untagged session has no tag in its chain.
    let r = check(&e, sess("U"));
    assert!(
        !r.chain
            .iter()
            .any(|n| matches!(n, NodeId::Tag(_) | NodeId::Pane(_)))
    );

    // Percent limits on a tag go through the reference account (no
    // calibration here: unknown, with a note).
    put(&e, tag("exp"), AllocWindow::FiveHour, Limit::Percent(10.0));
    let r = e
        .check(&tracti_model::CheckQuery {
            own_only: true,
            ..tracti_model::CheckQuery::new(tag("exp"))
        })
        .unwrap();
    let s = r
        .statuses
        .iter()
        .find(|s| s.allocation.window == AllocWindow::FiveHour)
        .unwrap();
    assert_eq!(s.account, Some(acct("A")));
    assert_eq!(s.state, AllocState::Unknown);
}
