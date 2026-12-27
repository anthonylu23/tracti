//! The window: a sidebar of views (Settings at its foot), a toolbar (the
//! view's title, limit alerts, the range and Refresh), the current view,
//! and a message line that shows only while there is a message.
//! Roles follow docs/dev/ui.md; the layout is the desktop's own (docs/dev/ui.md
//! "Desktop").

mod compute;
mod efficiency;
mod explore;
mod jobs;
mod machines;
mod models;
mod overview;
mod projects;
mod sessions;
mod settings;
pub mod widgets;

use crate::state::{State, View};
use crate::theme::{self, Paint};
use rune::{Color, Cx, El, Icon, LoopSpec, Pixels, ScrollSpec, col, el, icon, row, text};
use tracti_model::{AllocState, DataSource};
use tracti_view::fmt;
use widgets::segmented;

/// The cactus logo (`assets/tracti.svg`), rasterized once at 3x its 22 pt.
fn logo() -> Pixels {
    thread_local! {
        static LOGO: Pixels = {
            let svg = include_bytes!("../../../../assets/tracti.svg");
            match rune::image::svg_rgba(svg, 66) {
                Ok((w, h, rgba)) => Pixels::from_rgba(w, h, rgba),
                Err(_) => Pixels::new(),
            }
        };
    }
    LOGO.with(Pixels::clone)
}

/// Everything a view needs to draw.
#[derive(Clone, Copy)]
pub struct Ctx {
    pub p: Paint,
    /// The body's width in points.
    pub width: f32,
    /// What the window's own controls take (macOS traffic lights).
    pub chrome: rune::ChromeInsets,
}

impl Ctx {
    /// Wide enough for every column of the usage block.
    pub fn wide(&self) -> bool {
        self.width >= widgets::NARROW
    }
}

/// The toolbar's height, and the titlebar band's on macOS.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const TITLEBAR_H: f32 = 52.0;
const SIDEBAR_W: f32 = 196.0;
const PAD: f32 = 28.0;
/// Widest the content gets: past it, the toolbar and the view stay this
/// wide and centre in the window, so rows stay readable end to end.
const MAX_CONTENT: f32 = 1320.0;

pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    let dark = s.dark.unwrap_or_else(|| cx.system_dark());
    let p = Paint::new(dark, cx.accent());
    let (w, h) = cx.window_size();
    let c = Ctx {
        p,
        chrome: cx.chrome_insets(),
        width: (w - SIDEBAR_W - 2.0 * PAD).clamp(320.0, MAX_CONTENT),
    };
    let body = match s.view {
        View::Overview => overview::view(s, c),
        View::Sessions => sessions::view(s, c),
        View::Projects => projects::view(s, c),
        View::Models => models::view(s, c),
        View::Machines => machines::view(s, c),
        View::Compute => compute::view(s, c),
        View::Jobs => jobs::view(s, c),
        View::Explore => explore::view(s, c),
        View::Efficiency => efficiency::view(s, c),
        View::Settings => settings::view(s, c),
    };
    let mut main = col()
        .key("main")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .child(toolbar(s, c))
        .child(
            col()
                .key(format!("body-{}", s.view.key()))
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .items_center()
                // The margins sit on the content, not the scroll view: a
                // scroll view's own padding is not part of what it scrolls,
                // so the last row would stop flush with the window's edge.
                .child(
                    col()
                        .px(PAD)
                        .pt(6.0)
                        .pb(PAD)
                        .child(col().w(c.width).gap(28.0).child(body)),
                ),
        );
    // Keep the target and both actions visible even on a long, scrolled tree.
    if s.view == View::Sessions
        && !s.flat
        && let Some(editor) = sessions::alloc_editor(s, c)
    {
        main = main.child(
            col()
                .key("limit-editor")
                .fill(p.card)
                .items_center()
                .py(14.0)
                .child(col().w(c.width).child(editor)),
        );
    }
    if let Some(m) = message(s, p) {
        main = main.child(m);
    }
    row()
        .key("window")
        .w_full()
        .h_full()
        .fill(p.bg)
        .child(sidebar(s, c, h))
        .child(main)
}

fn nav_row(s: &State, p: Paint, v: View, height: f32) -> El {
    let active = s.view == v;
    row()
        .key(format!("nav-{}", v.key()))
        .role("tab")
        .label(v.title())
        .checked(active)
        .h(height)
        .px(10.0)
        .items_center()
        .radius(7.0)
        .fill(if active {
            p.selected
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(if active { p.selected } else { p.hover })
        .on_press(move |s: &mut State| s.set_view(v))
        .child(
            text(v.title())
                .font(if active { theme::STRONG } else { theme::BODY })
                .color(if active { p.text } else { p.muted }),
        )
}

fn sidebar(s: &State, c: Ctx, height: f32) -> El {
    let p = c.p;
    // Leave room for the update prompt, peer errors and Settings below nine tabs.
    let compact = height - c.chrome.height < 530.0;
    let gap = if compact { 8.0 } else { 18.0 };
    let tab_height = if compact { 26.0 } else { 30.0 };
    let mut nav = col().key("nav").gap(2.0).px(10.0);
    for v in View::ALL {
        nav = nav.child(nav_row(s, p, v, tab_height));
    }
    let mut bottom = col().gap(8.0);
    if let Some(action) = s.updates.action() {
        let detail = if let Some(release) = &s.updates.installed {
            format!("{} installed", release.tag)
        } else if s.updates.failure.is_some() {
            "Update failed · Retry".into()
        } else if s.updates.desktop_needed()
            && s.settings.include_cli()
            && s.updates.cli.as_ref().is_some_and(|cli| {
                s.updates
                    .available
                    .as_ref()
                    .is_some_and(|r| cli.needs(r, s.settings.channel))
            })
        {
            "Desktop + CLI".into()
        } else {
            s.updates.status()
        };
        bottom = bottom.child(
            col().key("update").px(10.0).child(
                col()
                    .key("update-available")
                    .role("button")
                    .label(action)
                    .px(10.0)
                    .py(8.0)
                    .gap(3.0)
                    .radius(7.0)
                    .fill(p.accent.alpha(0.10))
                    .hover_fill(p.selected)
                    .on_press(|s: &mut State| s.updates.manual(s.settings.include_cli()))
                    .child(text(action).font(theme::STRONG).color(p.text).nowrap())
                    .child(text(detail).font(theme::LABEL).color(p.accent).truncate()),
            ),
        );
    } else if s.updates.busy() && s.updates.available.is_some() {
        bottom = bottom.child(
            col()
                .key("update")
                .px(20.0)
                .child(text("Updating…").font(theme::STRONG).color(p.accent)),
        );
    } else if let Some(release) = &s.updates.available {
        bottom = bottom.child(update_button(release, p).key("update"));
    }
    col()
        .key("sidebar")
        .w(SIDEBAR_W)
        .h_full()
        .fill(p.sidebar)
        .pb(12.0)
        .gap(gap)
        // Under the traffic lights: a band that moves the window.
        .child(
            el().h(c.chrome.height.max(gap) - gap)
                .w_full()
                .window_drag(),
        )
        .child(
            row()
                .px(20.0)
                .gap(8.0)
                .items_center()
                .child(el().size(22.0, 22.0).pixels(&logo()))
                .child(text("tracti").font(theme::BRAND).color(p.text)),
        )
        .child(nav)
        .child(el().grow(1.0))
        .child(
            bottom
                .child(machines_line(s, p))
                .child(col().px(10.0).child(nav_row(s, p, View::Settings, 30.0))),
        )
}

fn update_button(release: &tracti_model::Release, p: Paint) -> El {
    let url = release.url();
    let button = col()
        .key("update-available")
        .role("button")
        .label(format!("Update available. View {} on GitHub", release.tag))
        .px(10.0)
        .py(8.0)
        .gap(3.0)
        .radius(7.0)
        .fill(p.accent.alpha(0.10))
        .hover_fill(p.selected)
        .on_press_tx(move |s: &mut State, tx| {
            if tx.open_url(&url).is_err() {
                s.error(format!("Open {url} in a browser"));
            }
        })
        .child(text("Update available").font(theme::STRONG).color(p.text))
        .child(
            text(format!("{} · View release ↗", release.tag))
                .font(theme::LABEL)
                .color(p.accent)
                .nowrap(),
        );
    col().px(10.0).child(button)
}

/// `3 machines` or `via host`, and peers that failed to pull.
fn machines_line(s: &State, p: Paint) -> El {
    let mut c = col().px(20.0).gap(4.0);
    let Some(st) = s.header.as_ref().map(|h| &h.status) else {
        return c;
    };
    let label = match st.source {
        DataSource::Server => format!("via {}", st.machine),
        DataSource::Local => {
            let n = st.peers.len() + 1;
            if n == 1 {
                st.machine.clone()
            } else {
                format!("{n} machines")
            }
        }
    };
    c = c.child(
        text(label)
            .key("machines-line")
            .font(theme::SMALL)
            .color(p.faint)
            .nowrap()
            .on_press(|s: &mut State| s.set_view(View::Machines)),
    );
    let down = st.peers.iter().filter(|x| x.last_error.is_some()).count();
    if down > 0 {
        c = c.child(
            text(format!("{down} unreachable"))
                .font(theme::SMALL)
                .color(p.warn)
                .nowrap(),
        );
    }
    c
}

/// Allocations near or over their limit, as one button to the tree.
fn alerts(s: &State, p: Paint) -> Option<El> {
    let w = s.alerts.as_ref()?.warnings();
    let over = w.iter().filter(|x| x.state == AllocState::Over).count();
    let near = w.len() - over;
    let (label, color) = match (over, near) {
        (0, 0) => return None,
        (0, n) => (format!("{n} near limit"), p.warn),
        (o, 0) => (format!("{o} over limit"), p.danger),
        (o, n) => (format!("{o} over, {n} near limit"), p.danger),
    };
    Some(
        row()
            .key("alerts")
            .role("button")
            .label(label.clone())
            .h(24.0)
            .px(10.0)
            .items_center()
            .radius(12.0)
            .fill(color.alpha(0.14))
            .on_press(|s: &mut State| {
                s.flat = false;
                s.set_view(View::Sessions);
            })
            .child(text(label).font(theme::STRONG).color(color).nowrap()),
    )
}

fn toolbar(s: &State, c: Ctx) -> El {
    let p = c.p;
    let mut left = row()
        .gap(12.0)
        .items_center()
        .child(text(s.view.title()).font(theme::TITLE).color(p.text));
    if let Some(a) = alerts(s, p) {
        left = left.child(a);
    }
    let mut right = row().gap(10.0).items_center();
    if !matches!(s.view, View::Settings | View::Compute | View::Jobs) {
        let ranges = crate::settings::RANGES;
        let labels: Vec<&str> = ranges.iter().map(|r| range_short(*r)).collect();
        let at = ranges.iter().position(|r| *r == s.range);
        right = right.child(segmented(p, "range", &labels, at, 44.0, move |s, i| {
            s.set_range(ranges[i])
        }));
    }
    right = right.child(refresh_button(s, p));
    row()
        .key("toolbar")
        .window_drag()
        .h(if c.chrome.height > 0.0 {
            c.chrome.height
        } else {
            56.0
        })
        .pl(PAD)
        .pr(PAD + c.chrome.trailing)
        .items_center()
        .justify_center()
        .child(
            row()
                .w(c.width)
                .items_center()
                .justify_between()
                .child(left)
                .child(right),
        )
}

fn range_short(r: tracti_view::nav::Range) -> &'static str {
    match r {
        tracti_view::nav::Range::All => "All",
        r => r.label(),
    }
}

/// A circular arrow, clockwise (the Refresh button's icon).
static REFRESH: Icon = Icon {
    name: "tracti-refresh",
    view: 24.0,
    body: r#"<g fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M20 12a8 8 0 1 1-2.34-5.66"/><path d="M20 4v4.5h-4.5"/></g>"#,
};

/// Refresh: pulls peers, polls meters and rescans now. While a sync runs its
/// icon turns and it reads `Syncing…`; its tooltip says when data last
/// synced.
fn refresh_button(s: &State, p: Paint) -> El {
    let syncing = s.spinning();
    let label = if syncing { "Syncing…" } else { "Refresh" };
    let help = match s.last_sync {
        Some(t) => {
            let secs = t.elapsed().as_secs();
            if secs < 60 {
                "Synced just now".to_string()
            } else {
                format!(
                    "Synced {} ago",
                    fmt::span(chrono::Duration::seconds(secs as i64))
                )
            }
        }
        None => "Pull peers, poll plan meters and rescan logs".to_string(),
    };
    let mut b = row()
        .key("refresh")
        .role("button")
        .label(label)
        .help(help)
        // As wide for `Syncing…` as for `Refresh`: the range stays put.
        .w(106.0)
        .h(26.0)
        .gap(6.0)
        .items_center()
        .justify_center()
        .radius(7.0)
        .fill(p.control_track)
        .child({
            let i = icon(&REFRESH, 14.0).key("refresh-icon").color(if syncing {
                p.accent
            } else {
                p.muted
            });
            if syncing {
                i.looping(LoopSpec::rotation(crate::state::SPIN_SECS))
            } else {
                i
            }
        })
        .child(
            text(label)
                .font(theme::BODY)
                .color(if syncing { p.muted } else { p.text })
                .nowrap(),
        );
    if !syncing {
        b = b.hover_fill(p.hover).on_press(|s: &mut State| s.sync_now());
    }
    b
}

/// The last message, while it lasts (errors in the danger hue).
fn message(s: &State, p: Paint) -> Option<El> {
    let m = s.message.as_ref()?;
    Some(
        row().key("message").h(30.0).px(PAD).items_center().child(
            text(m.text.clone())
                .font(theme::SMALL)
                .color(if m.error { p.danger } else { p.muted })
                .truncate(),
        ),
    )
}
