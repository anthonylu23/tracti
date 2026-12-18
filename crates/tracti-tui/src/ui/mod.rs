//! Rendering. Pure functions of [`App`] state (table scroll offsets aside).
//!
//! The look is one small system, described in `docs/dev/ui.md`: tokens in
//! [`theme`], components in [`widgets`], one module per tab. Every screen
//! is a header line, the tab bar, the body, and a footer of key hints.

mod compute;
mod efficiency;
mod explore;
mod machines;
mod models;
mod overview;
mod projects;
mod sessions;
pub mod theme;
mod tree;
pub mod widgets;

pub use efficiency::short_model;
pub use overview::{Bar, fill_buckets, forecast_label};

use crate::app::{App, Tab, TreeEdit};
use crate::fmt;
use chrono::Duration;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use theme::glyph;
use tracti_model::{AllocState, DataSource};
use widgets::spans_width;

/// Sessions active this recently are live.
pub(crate) const LIVE_MINUTES: i64 = 10;

/// The screen is never laid out wider than this. Past it, everything from
/// header to footer sits in a column this wide, centered, so a row is
/// never too long to follow across and a wide terminal shows the layout
/// it would at this width.
pub const MAX_WIDTH: u16 = 160;

/// The part of the terminal the UI uses: all of it up to [`MAX_WIDTH`],
/// then a centered column.
pub fn screen(area: Rect) -> Rect {
    let width = area.width.min(MAX_WIDTH);
    Rect {
        x: area.x + (area.width - width) / 2,
        width,
        ..area
    }
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let [top, tabs, body, foot] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(1),
    ])
    .areas(screen(f.area()));
    draw_header(f, top, app);
    draw_tabs(f, tabs, app);
    // A blank line under the tabs and a one-cell margin each side.
    let gap = u16::from(body.height > 12);
    let margin = u16::from(body.width > 40);
    let body = Rect {
        x: body.x + margin,
        y: body.y + gap,
        width: body.width.saturating_sub(2 * margin),
        height: body.height.saturating_sub(gap),
    };
    match app.tab {
        Tab::Overview => overview::draw(f, body, app),
        Tab::Sessions if app.sessions.flat => sessions::draw(f, body, app),
        Tab::Sessions => tree::draw(f, body, app),
        Tab::Projects => projects::draw(f, body, app),
        Tab::Models => models::draw(f, body, app),
        Tab::Machines => machines::draw(f, body, app),
        Tab::Compute => compute::draw(f, body, app),
        Tab::Explore => explore::draw(f, body, app),
        Tab::Efficiency => efficiency::draw(f, body, app),
    }
    draw_footer(f, foot, app);
    if app.show_help {
        draw_help(f, f.area());
    } else if app.show_update
        && let Some(release) = &app.update
    {
        draw_update(f, release, app.can_install);
    }
}

fn draw_update(f: &mut Frame, release: &tracti_model::Release, can_install: bool) {
    let height = if f.area().width < 64 { 18 } else { 14 };
    let area = f
        .area()
        .centered(Constraint::Length(94), Constraint::Length(height));
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::accent())
        .title(Span::styled(" Update available ", theme::strong()));
    let inner = block.inner(area).inner(ratatui::layout::Margin::new(1, 0));
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    let lines = vec![
        Line::styled(
            format!("tracti v{} → {}", tracti_release::VERSION, release.tag),
            theme::strong(),
        ),
        Line::raw(""),
        Line::raw("Downloads and release notes"),
        Line::styled(release.url(), theme::accent()),
        Line::raw(""),
        Line::raw(if release.github_tag() == "development" {
            "Download the matching CLI archive and checksums"
        } else {
            "To install from source, run"
        }),
        Line::styled(crate::app::install_instructions(release), theme::accent()),
        Line::raw(""),
        if can_install {
            Line::styled("enter  update and restart", theme::strong())
        } else {
            Line::raw("")
        },
        Line::raw("q  quit and print instructions"),
        Line::raw("esc  back    d  dismiss"),
    ];
    f.render_widget(
        Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: false }),
        inner,
    );
}

// ---------------------------------------------------------------- header

/// Left: the total in range. Right: allocation alerts, machines, freshness.
fn draw_header(f: &mut Frame, area: Rect, app: &App) {
    let mut left = vec![Span::styled(
        " tracti ",
        theme::accent().add_modifier(ratatui::style::Modifier::BOLD),
    )];
    if let Some(release) = &app.update {
        left.push(Span::styled(
            format!(" U update {} ", release.tag),
            theme::accent(),
        ));
    }
    if let Some(h) = &app.header {
        let t = &h.total.total;
        left.push(Span::raw("  "));
        left.push(Span::styled(fmt::cost_exact(&t.cost), theme::strong()));
        if t.unpriced_requests > 0 {
            left.push(Span::styled("*", theme::warn()));
        }
    }
    left.push(Span::styled(
        format!(" {} {}", glyph::SEP, app.range.label()),
        theme::muted(),
    ));

    let mut right: Vec<Span> = Vec::new();
    let gap = |r: &mut Vec<Span>| {
        if !r.is_empty() {
            r.push(Span::raw("   "));
        }
    };
    if let Some(a) = &app.alerts {
        let w = a.warnings();
        let over = w.iter().filter(|s| s.state == AllocState::Over).count();
        let near = w.len() - over;
        if over + near > 0 {
            let (text, style) = match (over, near) {
                (0, n) => (format!("{} {n} near limit", glyph::ALERT), theme::warn()),
                (o, 0) => (format!("{} {o} over limit", glyph::ALERT), theme::danger()),
                (o, n) => (
                    format!("{} {o} over, {n} near", glyph::ALERT),
                    theme::danger(),
                ),
            };
            right.push(Span::styled(text, style));
        }
    }
    match app.header.as_ref().map(|h| &h.status) {
        Some(st) => {
            let down = st.peers.iter().filter(|p| p.last_error.is_some()).count();
            if down > 0 {
                gap(&mut right);
                right.push(Span::styled(format!("{down} unreachable"), theme::warn()));
            }
            gap(&mut right);
            let live = app.has_events && app.events_live;
            right.push(Span::styled(
                format!("{} ", glyph::LIVE),
                if live {
                    theme::accent()
                } else {
                    theme::muted()
                },
            ));
            let text = match st.source {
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
            right.push(Span::styled(text, theme::muted()));
        }
        None => right.push(Span::styled("connecting…", theme::muted())),
    }
    // Only an actual sync, not a view loading.
    let status = if app.scanning {
        Some(Span::styled("syncing", theme::accent()))
    } else {
        app.last_update.map(|t| {
            let s = t.elapsed().as_secs();
            let text = if s < 2 {
                "now".to_string()
            } else {
                fmt::span(Duration::seconds(s as i64))
            };
            Span::styled(text, theme::muted())
        })
    };
    if let Some(s) = status {
        right.push(Span::styled(format!(" {} ", glyph::SEP), theme::muted()));
        // Fixed width so the line doesn't shift as the age changes.
        right.push(Span::styled(format!("{:<7}", s.content), s.style));
    }
    // Drop the right side's least important parts until both fit.
    while spans_width(&left) + spans_width(&right) + 2 > area.width as usize && !right.is_empty() {
        right.remove(right.len() - 1);
    }
    let rw = spans_width(&right) as u16;
    let [l, r] = Layout::horizontal([Constraint::Fill(1), Constraint::Length(rw)]).areas(area);
    f.render_widget(Paragraph::new(Line::from(left)), l);
    f.render_widget(Paragraph::new(Line::from(right)), r);
}

fn draw_tabs(f: &mut Frame, area: Rect, app: &App) {
    let full: usize = Tab::ALL.iter().map(|t| t.title().len() + 2).sum::<usize>() + 1;
    // Keep all eight names on an 80-column terminal by dropping one
    // padding cell per tab before abbreviating inactive names.
    let compact = full > area.width as usize;
    let short = full - Tab::ALL.len() > area.width as usize;
    let mut spans = vec![Span::raw(" ")];
    for t in Tab::ALL {
        let name = if short && t != app.tab {
            t.title().chars().take(4).collect()
        } else {
            t.title().to_string()
        };
        let style = if t == app.tab {
            theme::accent().add_modifier(ratatui::style::Modifier::BOLD)
        } else {
            theme::muted()
        };
        let pad = if compact && !short { "" } else { " " };
        spans.push(Span::styled(format!(" {name}{pad}"), style));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

// ---------------------------------------------------------------- footer

/// The Sessions tab's view switch, `VIEW  tree  flat` (`v` in the
/// footer); returns the area below it.
pub fn view_switch(f: &mut Frame, area: Rect, app: &App) -> Rect {
    if area.height < 3 {
        return area;
    }
    let flat = app.sessions.flat;
    let chip = |name: &str, on: bool| {
        Span::styled(
            format!(" {name} "),
            if on {
                theme::selected()
            } else {
                theme::muted()
            },
        )
    };
    let mut spans = vec![
        widgets::control_label("VIEW"),
        chip("tree", !flat),
        Span::raw(" "),
        chip("flat", flat),
    ];
    if flat && app.sessions.live {
        spans.push(Span::styled(
            format!("   {} live only", glyph::LIVE),
            theme::accent(),
        ));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
    let gap = u16::from(area.height > 12);
    Rect {
        y: area.y + 1 + gap,
        height: area.height - 1 - gap,
        ..area
    }
}

/// Key hints for the current view; global keys live in the help.
fn hints(app: &App) -> Vec<(&'static str, &'static str)> {
    match app.tab {
        Tab::Overview => vec![("← →", "inspect a day")],
        Tab::Machines | Tab::Compute => vec![],
        Tab::Sessions if !app.sessions.flat => match &app.tree.edit {
            Some(_) if app.alloc_problem().is_some() => vec![("esc", "discard")],
            Some(TreeEdit::Form(_)) => vec![
                ("tab", "window"),
                ("⏎", "save"),
                ("esc", "cancel"),
                ("e.g.", "$50 · 50 · 20%"),
            ],
            Some(TreeEdit::Delete(d)) => {
                let mut h = vec![("y", "delete"), ("n", "cancel")];
                if d.choices.len() > 1 {
                    h.insert(0, ("tab", "window"));
                }
                h
            }
            None => vec![
                ("v", "flat"),
                ("⏎", "open"),
                ("a", "allocate"),
                ("x", "delete"),
                ("e/c", "expand/collapse"),
                ("f", "explore"),
            ],
        },
        Tab::Sessions => {
            let mut h = vec![("v", "tree"), ("⏎", "details"), ("l", "live")];
            if app.sessions.detail.is_some() {
                h[1] = ("esc", "close");
            }
            h
        }
        Tab::Projects => vec![("⏎", "sessions")],
        Tab::Models => vec![("⏎", "explore by project")],
        Tab::Explore => {
            if app.explore.picker.is_some() {
                vec![("↑↓", "pick"), ("⏎", "filter"), ("esc", "cancel")]
            } else {
                vec![
                    ("← → space", "group"),
                    ("/", "filter"),
                    ("⏎", "drill in"),
                    ("⌫", "up"),
                    ("t", "time"),
                ]
            }
        }
        Tab::Efficiency => vec![("←→", "group"), ("⏎", "explore")],
    }
}

fn draw_footer(f: &mut Frame, area: Rect, app: &App) {
    if let Some(m) = &app.message {
        let ttl = if m.error { 15 } else { 4 };
        if m.at.elapsed().as_secs() < ttl {
            let (prefix, style) = if m.error {
                (format!(" {} ", glyph::ALERT), theme::danger())
            } else {
                (" ".to_string(), theme::muted())
            };
            f.render_widget(
                Paragraph::new(Span::styled(format!("{prefix}{}", m.text), style)),
                area,
            );
            return;
        }
    }
    let pair = |k: &str, d: &str| {
        vec![
            Span::raw(k.to_string()),
            Span::styled(format!(" {d}"), theme::muted()),
        ]
    };
    let mut right = pair("r", "range");
    right.push(Span::raw("   "));
    right.extend(pair("?", "help"));
    right.push(Span::raw(" "));
    let room = (area.width as usize).saturating_sub(spans_width(&right) + 2);
    let mut left = vec![Span::raw(" ")];
    for (k, d) in hints(app) {
        let p = pair(k, d);
        if spans_width(&left) + spans_width(&p) + 3 > room {
            break;
        }
        left.extend(p);
        left.push(Span::raw("   "));
    }
    let rw = spans_width(&right) as u16;
    let [l, r] = Layout::horizontal([Constraint::Fill(1), Constraint::Length(rw)]).areas(area);
    f.render_widget(Paragraph::new(Line::from(left)), l);
    if area.width as usize > spans_width(&right) + 10 {
        f.render_widget(Paragraph::new(Line::from(right)), r);
    }
}

// ---------------------------------------------------------------- help

fn draw_help(f: &mut Frame, area: Rect) {
    let lines: Vec<(&str, &str)> = vec![
        ("", "everywhere"),
        ("1–8  tab", "switch view (shift-tab back)"),
        ("r", "range: 24h → 7d → 30d → all"),
        ("R", "sync now: logs, peers, plan meters"),
        ("j k ↑ ↓", "move · PgUp PgDn · g G ends"),
        ("U", "update details when available"),
        ("q", "quit (also ctrl-c)"),
        ("", "reading the numbers"),
        ("$", "API-equivalent cost at list prices"),
        ("~$", "partly estimated"),
        ("$*", "some requests have no price"),
        ("●", "live: active in the last 10 min"),
        ("", "plan meters"),
        ("━━━", "plan used"),
        ("1.4× pace", "using it 1.4× faster than even"),
        ("", "  (yellow above 1.2×)"),
        ("↻ 2h 10m", "the window resets in"),
        ("out Wed", "runs out then at this pace (~ rough)"),
        ("idle", "no window open: starts at the next use"),
        ("reset early", "reset ahead of schedule in range (×n)"),
        ("", "overview"),
        ("← → / esc", "inspect a chart bucket / let go"),
        ("mouse", "hover the chart (shift-drag selects)"),
        ("misc ░", "plan use not in local logs (web,"),
        ("", "  cloud, other machines), estimated"),
        ("", "sessions"),
        ("v", "tree ⇄ flat list"),
        ("", "  tree: account → project → session"),
        ("⏎ → / ←", "open / close a node"),
        ("e / c", "expand / collapse everything"),
        ("a", "allocate $50, 50 or 20% (tab: window)"),
        ("x", "delete one of the node's allocations"),
        ("f", "explore usage under the node"),
        ("", "  flat: every session, latest first"),
        ("⏎ / esc", "details / close them"),
        ("l", "live sessions only"),
        ("", "projects"),
        ("⏎", "explore the project's sessions"),
        ("", "models"),
        ("via", "the provider (harness) the model ran in"),
        ("", "  several: a line each below the model"),
        ("⏎", "explore the model (or line) by project"),
        ("", "explore"),
        ("← → space", "pick a dimension · group by it"),
        ("p a m o s", "or toggle: provider account machine"),
        ("d b g n", "  project session model branch tag pane"),
        ("/", "filter by a value of the dimension"),
        ("⏎", "drill into the row (adds filters)"),
        ("⌫ / X", "up a level · back to all usage"),
        ("t", "time: none → hour → day → week"),
        ("", "efficiency"),
        ("←→ omasbp", "cycle / pick the grouping"),
        ("⏎", "explore the row's usage"),
    ];
    const KEY_W: usize = 12;
    const COL_W: u16 = 53;
    let to_lines = |part: &[(&str, &str)]| -> Vec<Line<'static>> {
        part.iter()
            .enumerate()
            .flat_map(|(i, (k, d))| {
                if k.is_empty() && !d.starts_with(' ') {
                    let mut v = Vec::new();
                    if i > 0 {
                        v.push(Line::raw(""));
                    }
                    v.push(widgets::section(d, None));
                    v
                } else {
                    vec![Line::from(vec![
                        Span::raw(format!(" {k:<KEY_W$} ")),
                        Span::styled(d.trim_start().to_string(), theme::muted()),
                    ])]
                }
            })
            .collect()
    };
    let all = to_lines(&lines);
    // Two columns when one is too tall and there is room, split at the
    // section nearest the middle.
    let two = all.len() as u16 + 4 > area.height && area.width >= 2 * COL_W + 7;
    let (a, b) = if two {
        let split = (0..lines.len())
            .filter(|i| lines[*i].0.is_empty() && !lines[*i].1.starts_with(' '))
            .min_by_key(|i| i.abs_diff(lines.len() / 2))
            .unwrap_or(lines.len());
        let (x, y) = lines.split_at(split);
        (to_lines(x), to_lines(y))
    } else {
        (all, Vec::new())
    };
    let rows = a.len().max(b.len()) as u16;
    let h = (rows + 4).min(area.height);
    let w = if two { 2 * COL_W + 7 } else { COL_W + 4 }.min(area.width);
    let r = area.centered(Constraint::Length(w), Constraint::Length(h));
    f.render_widget(Clear, r);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::muted())
        .title(Span::styled(" keys ", theme::strong()))
        .title_bottom(Line::from(Span::styled(" any key closes ", theme::muted())).right_aligned());
    let inner = block.inner(r).inner(ratatui::layout::Margin::new(1, 1));
    f.render_widget(block, r);
    if two {
        let [l, _, rt] = Layout::horizontal([
            Constraint::Length(COL_W),
            Constraint::Length(3),
            Constraint::Fill(1),
        ])
        .areas(inner);
        f.render_widget(Paragraph::new(a), l);
        f.render_widget(Paragraph::new(b), rt);
    } else {
        f.render_widget(Paragraph::new(a), inner);
    }
}

pub(crate) fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}
