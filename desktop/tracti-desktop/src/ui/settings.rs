//! Settings (⌘,): grouped rows, each a label and its control, as macOS
//! lays them out. Appearance, start range, launch at login, the refresh
//! timer, and where the data comes from. Changes save
//! to `desktop.toml` at once.

use super::Ctx;
use super::widgets::{segmented, switch};
use crate::settings::{Appearance, RANGES, REFRESH_CHOICES, range_title};
use crate::state::State;
use crate::theme::{self, Paint};
use rune::{El, col, el, row, text};
use tracti_view::fmt;

const W: f32 = 620.0;

pub fn view(s: &State, c: Ctx) -> El {
    let p = c.p;
    let set = &s.settings;

    let appearance = {
        let at = Appearance::ALL.iter().position(|a| *a == set.appearance);
        let labels: Vec<&str> = Appearance::ALL.iter().map(|a| a.title()).collect();
        segmented(p, "set-appearance", &labels, at, 72.0, |s, i| {
            s.set_appearance(Appearance::ALL[i])
        })
    };
    let start = {
        let at = RANGES.iter().position(|r| *r == set.range());
        let labels: Vec<&str> = RANGES.iter().map(|r| range_title(*r)).collect();
        segmented(p, "set-range", &labels, at, 72.0, |s, i| {
            s.set_start_range(RANGES[i])
        })
    };
    let mut general = vec![
        setting(p, "Appearance", appearance),
        setting(p, "Open on", start),
    ];
    match s.login_item {
        Some(st) if st.is_supported() && st != rune::LoginItemStatus::NotFound => {
            general.push(setting(
                p,
                "Launch at login",
                switch(p, "set-login", "Launch at login", st.is_enabled(), |s| {
                    s.toggle_login_item()
                }),
            ));
        }
        Some(rune::LoginItemStatus::NotFound) => general.push(setting(
            p,
            "Launch at login",
            value(p, "Install tracti.app first (scripts/bundle-mac.sh)"),
        )),
        _ => {}
    }

    let refresh = {
        let at = REFRESH_CHOICES
            .iter()
            .position(|(secs, _)| *secs == set.refresh_secs);
        let labels: Vec<&str> = REFRESH_CHOICES.iter().map(|(_, l)| *l).collect();
        segmented(p, "set-refresh", &labels, at, 64.0, |s, i| {
            s.set_refresh_secs(REFRESH_CHOICES[i].0)
        })
    };
    let last = match s.last_sync {
        Some(t) if t.elapsed().as_secs() < 60 => "Just now".to_string(),
        Some(t) => format!(
            "{} ago",
            fmt::span(chrono::Duration::seconds(t.elapsed().as_secs() as i64))
        ),
        None if s.syncing() => "Syncing…".to_string(),
        None => "Not yet".to_string(),
    };
    let sync = vec![
        setting(p, "Refresh automatically", refresh),
        setting(p, "Last synced", value(p, last)),
    ];

    let mut groups = col().key("settings").w(W.min(c.width)).gap(26.0);
    groups = groups
        .child(group(p, "General", general))
        .child(group(p, "Sync", sync));
    groups.child(group(p, "Data", data_rows(s, p)))
}

/// Where the data comes from, this machine and its peers.
fn data_rows(s: &State, p: Paint) -> Vec<El> {
    let mut rows = Vec::new();
    let Some(st) = s.header.as_ref().map(|h| &h.status) else {
        return vec![setting(p, "Source", value(p, s.source.clone()))];
    };
    let remote = st.source == tracti_model::DataSource::Server;
    rows.push(setting(
        p,
        if remote { "Server" } else { "Database" },
        value(p, s.source.clone()),
    ));
    rows.push(setting(p, "This machine", value(p, st.machine.clone())));
    let now = chrono::Utc::now();
    for peer in &st.peers {
        let (state, color) = match (&peer.last_error, peer.last_pull) {
            (Some(_), _) => ("Unreachable".to_string(), p.warn),
            (None, Some(t)) => (
                format!("Pulled {} ago", fmt::ago_short(Some(t), now)),
                p.muted,
            ),
            (None, None) => ("Never pulled".to_string(), p.muted),
        };
        rows.push(setting(
            p,
            peer.machine.as_deref().unwrap_or(&peer.peer),
            text(state).font(theme::BODY).color(color).nowrap(),
        ));
    }
    if !remote && let Some(path) = tracti_engine::config::default_config_path() {
        rows.push(setting(
            p,
            "Peers and meters",
            value(p, path.display().to_string()),
        ));
    }
    rows.push(setting(
        p,
        "Version",
        value(p, env!("CARGO_PKG_VERSION").to_string()),
    ));
    rows
}

fn value(p: Paint, s: impl Into<String>) -> El {
    text(s.into())
        .font(theme::BODY)
        .color(p.muted)
        .truncate()
        .min_w(0.0)
}

/// One row: the label on the left, the control on the right.
fn setting(p: Paint, label: &str, control: El) -> El {
    row()
        .h(44.0)
        .px(14.0)
        .gap(16.0)
        .items_center()
        .justify_between()
        .child(
            text(label.to_string())
                .font(theme::BODY)
                .color(p.text)
                .nowrap(),
        )
        .child(control)
}

/// A titled group: rows on a card, hairlines between them.
fn group(p: Paint, title: &str, rows: Vec<El>) -> El {
    let n = rows.len();
    let mut card = col()
        .key(format!("group-{}", title.to_lowercase().replace(' ', "-")))
        .py(2.0)
        .radius(10.0)
        .fill(p.card)
        .border(1.0, p.card_border);
    for (i, r) in rows.into_iter().enumerate() {
        card = card.child(r);
        if i + 1 < n {
            card = card.child(el().h(1.0).mx(14.0).fill(p.separator));
        }
    }
    col()
        .gap(8.0)
        .child(
            text(title.to_string())
                .font(theme::HEADING)
                .color(p.muted)
                .ml(4.0),
        )
        .child(card)
}
