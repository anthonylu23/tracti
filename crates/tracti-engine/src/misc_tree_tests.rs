//! Misc nodes in the usage tree, end to end on a synthetic hub (see
//! [`crate::alloc::tests::misc_fixture`]).

use crate::alloc::tests::{PROJ, acct, event, hub, ingest, misc_fixture, session};
use chrono::{Duration, Utc};
use tracti_model::{
    ApiErrorKind, Confidence, NodeId, Provider, TractiApi, TreeNode, TreeNodeKind, TreeQuery,
    UsageQuery,
};

fn account<'a>(tree: &'a TreeNode, id: &str) -> &'a TreeNode {
    tree.children
        .iter()
        .find(|c| c.id == Some(acct(id)))
        .unwrap_or_else(|| panic!("no account {id} in {tree:#?}"))
}

fn misc_child(a: &TreeNode) -> Option<&TreeNode> {
    a.children.iter().find(|c| c.kind == TreeNodeKind::Misc)
}

#[test]
fn a_range_across_a_reset_sums_both_windows() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = hub(dir.path());
    misc_fixture(&mut e);
    let tree = e
        .tree(&TreeQuery {
            from: Some(Utc::now() - Duration::days(5)),
            ..Default::default()
        })
        .unwrap();
    let a = account(&tree, "A");
    // The previous window rose 10 → 50 (baseline: the reading before the
    // range), the current one 0 → 20 (it started in the range).
    let plan = a.plan.as_ref().expect("A has readings");
    assert_eq!(plan.window_minutes, 10080);
    assert_eq!(plan.used_percent, Some(60.0));
    assert_eq!((plan.readings, plan.windows), (4, 2));
    assert_eq!(plan.misc_percent, None, "the account carries only used %");

    let m = misc_child(a).expect("misc child");
    assert_eq!(
        a.children.last().map(|c| c.kind),
        Some(TreeNodeKind::Misc),
        "misc sorts last"
    );
    assert_eq!(
        m.id,
        Some(NodeId::Misc {
            scope: String::new(),
            provider: Provider::Claude,
            account_id: "A".into()
        })
    );
    let share = m.plan.as_ref().unwrap();
    assert_eq!(share.used_percent, Some(60.0));
    // Measured stretches: after the 9d − 1h reading to 3d ago ($10 + $5),
    // and the current window to 1d ago ($4).
    let cost = share.local_cost_usd.unwrap();
    assert!((cost - 19.0).abs() < 1e-6, "{share:?}");
    let cal = e.calibration(Provider::Claude, "A", 10080).unwrap();
    assert_eq!(share.percent_per_usd, Some(cal.percent_per_usd));
    let misc = share.misc_percent.unwrap();
    assert!((misc - (60.0 - cal.percent_per_usd * cost).max(0.0)).abs() < 1e-9);
    assert!(misc > 0.0, "{share:?}");
    assert!(share.misc_low.unwrap() <= misc && misc <= share.misc_high.unwrap());
    assert!((share.est_cost_usd.unwrap() - misc / cal.percent_per_usd).abs() < 1e-9);
    assert_ne!(share.confidence, Some(Confidence::None));
}

#[test]
fn totals_are_measured_usage_only() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = hub(dir.path());
    misc_fixture(&mut e);
    let from = Utc::now() - Duration::days(5);
    let tree = e
        .tree(&TreeQuery {
            from: Some(from),
            ..Default::default()
        })
        .unwrap();
    let a = account(&tree, "A");
    let m = misc_child(a).unwrap();
    assert_eq!(m.cost.total(), 0.0);
    assert_eq!((m.tokens.total(), m.requests), (0, 0));
    assert!(m.plan.as_ref().unwrap().est_cost_usd.unwrap() > 0.0);
    // $10 + $5 + $4 in range, the same as `usage` and the projects.
    assert!((a.cost.total() - 19.0).abs() < 1e-6);
    let measured: f64 = a
        .children
        .iter()
        .filter(|c| c.kind != TreeNodeKind::Misc)
        .map(|c| c.cost.total())
        .sum();
    assert!((a.cost.total() - measured).abs() < 1e-9);
    let usage = e
        .usage(&UsageQuery {
            from: Some(from),
            ..Default::default()
        })
        .unwrap();
    assert!((tree.cost.total() - usage.total.cost.total()).abs() < 1e-9);
    assert_eq!(tree.requests, usage.total.requests);
}

#[test]
fn without_a_calibration_misc_is_unknown_but_used_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = hub(dir.path());
    misc_fixture(&mut e);
    let tree = e.tree(&TreeQuery::default()).unwrap();
    let b = account(&tree, "B");
    assert_eq!(b.plan.as_ref().unwrap().used_percent, Some(25.0));
    let share = misc_child(b).unwrap().plan.as_ref().unwrap();
    assert_eq!(share.used_percent, Some(25.0));
    assert_eq!(share.misc_percent, None);
    assert_eq!(share.est_cost_usd, None);
    assert_eq!(share.confidence, Some(Confidence::None));
}

#[test]
fn no_misc_child_without_readings_in_or_before_the_range() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = hub(dir.path());
    misc_fixture(&mut e);
    ingest(
        &mut e,
        vec![event("c", "RC", "C", Duration::hours(2), 1.0)],
        vec![session("RC", None, "C")],
        vec![],
    );
    let tree = e.tree(&TreeQuery::default()).unwrap();
    let c = account(&tree, "C");
    assert!(c.plan.is_none());
    assert!(misc_child(c).is_none());

    // B's first reading is 1.5 days ago: a range ending 2 days ago has
    // B's $2 of usage but nothing to estimate misc from.
    let tree = e
        .tree(&TreeQuery {
            to: Some(Utc::now() - Duration::days(2)),
            ..Default::default()
        })
        .unwrap();
    let b = account(&tree, "B");
    assert!(b.plan.is_none() && misc_child(b).is_none(), "{b:#?}");

    // A project subtree has no misc: misc is not part of any project.
    let tree = e
        .tree(&TreeQuery {
            root: Some(NodeId::Project(PROJ.into())),
            ..Default::default()
        })
        .unwrap();
    assert!(misc_child(account(&tree, "A")).is_none());
    // Rooted at the account, it has.
    let tree = e
        .tree(&TreeQuery {
            root: Some(acct("A")),
            ..Default::default()
        })
        .unwrap();
    assert!(misc_child(account(&tree, "A")).is_some());
}

#[test]
fn usage_cannot_be_filtered_by_misc() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = hub(dir.path());
    misc_fixture(&mut e);
    let misc = NodeId::Misc {
        scope: String::new(),
        provider: Provider::Claude,
        account_id: "A".into(),
    };
    let err = e
        .usage(&UsageQuery {
            filter: vec![misc.clone()],
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err.kind, ApiErrorKind::InvalidArgument);
    assert!(err.message.contains("tracti tree"), "{}", err.message);
    let err = e
        .tree(&TreeQuery {
            root: Some(misc),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err.kind, ApiErrorKind::InvalidArgument);
}
