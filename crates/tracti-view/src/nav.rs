//! Navigation shared by the clients: the time range, the dimensions
//! Explore and Efficiency offer, and how a usage row becomes a filter.

use chrono::{DateTime, Utc};
use std::collections::BTreeMap;
use tracti_model::{Account, Dim, NodeId, TreeNodeKind};

/// The time range every view is restricted to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Range {
    Day,
    Week,
    Month,
    All,
}

impl Range {
    pub fn next(self) -> Range {
        match self {
            Range::Day => Range::Week,
            Range::Week => Range::Month,
            Range::Month => Range::All,
            Range::All => Range::Day,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Range::Day => "24h",
            Range::Week => "7d",
            Range::Month => "30d",
            Range::All => "all",
        }
    }

    pub fn from(self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let d = match self {
            Range::Day => chrono::Duration::hours(24),
            Range::Week => chrono::Duration::days(7),
            Range::Month => chrono::Duration::days(30),
            Range::All => return None,
        };
        Some(now - d)
    }
}

/// The node a row's value of `d` stands for (provider comes from the row's
/// provider column, grouped hidden where needed). `None` for branches and
/// unknown accounts, which have no node id.
pub fn node_for(key: &BTreeMap<Dim, String>, d: Dim) -> Option<NodeId> {
    let provider = key.get(&Dim::Provider).and_then(|p| p.parse().ok());
    let v = key.get(&d).cloned().unwrap_or_default();
    match d {
        Dim::Provider => v.parse().ok().map(NodeId::Provider),
        Dim::Account if v != "unknown" => provider.map(|provider| NodeId::Account {
            provider,
            account_id: v,
        }),
        Dim::Machine => Some(NodeId::Machine(v)),
        Dim::Project => Some(NodeId::Project(v)),
        Dim::Session => provider.map(|provider| NodeId::Session {
            provider,
            session_id: v,
        }),
        Dim::Model => Some(NodeId::Model(v)),
        Dim::Tag if !v.is_empty() => Some(NodeId::Tag(v)),
        Dim::Pane if !v.is_empty() => Some(NodeId::Pane(v)),
        _ => None,
    }
}

/// The grouping one level below `d` (drilling in).
pub fn next_dim(d: Dim) -> Dim {
    match d {
        Dim::Provider => Dim::Model,
        Dim::Account | Dim::Machine | Dim::Model => Dim::Project,
        Dim::Project | Dim::Branch | Dim::Tag | Dim::Pane => Dim::Session,
        Dim::Session => Dim::Model,
    }
}

/// The groupings Efficiency offers, in cycle order, with their keys (the
/// same letters as Explore).
pub const EFFICIENCY_DIMS: [(Dim, char); 6] = [
    (Dim::Project, 'o'),
    (Dim::Machine, 'm'),
    (Dim::Account, 'a'),
    (Dim::Session, 's'),
    (Dim::Branch, 'b'),
    (Dim::Provider, 'p'),
];

/// Default grouping when jumping to Explore from a node of this kind.
pub fn explore_group_for(kind: TreeNodeKind) -> Vec<Dim> {
    match kind {
        TreeNodeKind::Account | TreeNodeKind::Machine => vec![Dim::Project],
        TreeNodeKind::Project => vec![Dim::Session],
        TreeNodeKind::Session => vec![Dim::Model],
        TreeNodeKind::Root | TreeNodeKind::Misc => vec![Dim::Provider],
    }
}

pub fn account_label(a: &Account) -> String {
    let short: String = a.account_id.chars().take(8).collect();
    match (&a.label, &a.plan) {
        (Some(l), _) => l.clone(),
        (None, Some(p)) => format!("{} {p} ({short})", a.provider),
        (None, None) => format!("{} {short}", a.provider),
    }
}

/// The dimensions Explore offers, with their toggle keys.
pub const EXPLORE_DIMS: [(Dim, char); 9] = [
    (Dim::Provider, 'p'),
    (Dim::Account, 'a'),
    (Dim::Machine, 'm'),
    (Dim::Project, 'o'),
    (Dim::Session, 's'),
    (Dim::Model, 'd'),
    (Dim::Branch, 'b'),
    (Dim::Tag, 'g'),
    (Dim::Pane, 'n'),
];
