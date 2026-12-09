//! Sessions: the list (title first), with a detail pane beside or below.

use super::LIVE_MINUTES;
use super::theme::{self, glyph};
use super::widgets::{self, Col, kv, kv_wrapped, left_styled, section};
use crate::app::App;
use crate::fmt;
use crate::worker::Slot;
use chrono::{DateTime, Duration, Utc};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row, Wrap};
use tracti_model::{Session, SessionKind};

pub fn is_live(s: &Session, now: DateTime<Utc>) -> bool {
    s.last_at
        .is_some_and(|t| now - t <= Duration::minutes(LIVE_MINUTES))
}

pub fn session_title(s: &Session) -> String {
    fmt::one_line(s.title.as_deref().or(s.agent_name.as_deref()).unwrap_or(""))
}

/// The title column's text: the title, else provider and a short id.
fn title_text(s: &Session) -> String {
    let title = session_title(s);
    if title.is_empty() {
        format!(
            "{} {}",
            s.provider,
            s.session_id.chars().take(8).collect::<String>()
        )
    } else {
        title
    }
}

pub fn models_text(models: &[String]) -> String {
    models
        .iter()
        .map(|m| super::short_model(m))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The detail sits beside the list from this width, else below it.
const SIDE_FROM: u16 = 140;
const LAST_W: u16 = 6;
/// Optional columns show while the title keeps this many cells.
const TITLE_COMFORT: u16 = 32;
const TITLE_MIN: u16 = 16;
/// Project names are truncated to no fewer cells than this…
const PROJECT_MIN: u16 = 14;
/// …and take no more than this (a long directory path keeps its end).
const PROJECT_MAX: u16 = 28;

pub fn draw(f: &mut Frame, area: Rect, app: &mut App) {
    let area = super::view_switch(f, area, app);
    let Some(list) = &app.sessions.list else {
        return widgets::loading(f, area, app, Slot::Sessions);
    };
    let now = Utc::now();
    let side = area.width >= SIDE_FROM;
    let (table_a, detail_a) = match (&app.sessions.detail, side) {
        (None, _) => (area, None),
        (Some(_), true) => {
            let (a, b) = widgets::beside(area, 55);
            (a, Some(b))
        }
        (Some(_), false) => {
            let dh = 12.min(area.height.saturating_sub(6));
            let [a, _, b] = Layout::vertical([
                Constraint::Fill(1),
                Constraint::Length(1),
                Constraint::Length(dh),
            ])
            .areas(area);
            (a, Some(b))
        }
    };
    let w = table_a.width;
    // last, [provider], project, [machine], title (takes the room left),
    // [models], usage: the order of every session list. Provider and
    // machine show when the list has more than one; machine then models
    // show while they fit beside a title of a comfortable width.
    let distinct = |f: &dyn Fn(&Session) -> String| {
        list.iter()
            .map(f)
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    };
    let max_of = |f: &dyn Fn(&Session) -> u16| list.iter().map(f).max().unwrap_or(0);
    let show_provider = distinct(&|s| s.provider.to_string()) > 1;
    let many_machines = distinct(&|s| s.machine.clone()) > 1;
    let title_want = max_of(&|s| {
        let arrow = s.kind != SessionKind::Main && !session_title(s).is_empty();
        widgets::cells(&title_text(s)) + 2 * u16::from(arrow)
    })
    .max(7);
    let project_want = max_of(&|s| {
        widgets::cells(&app.project_name(s.project_id.as_deref().unwrap_or("unassigned")))
    })
    .clamp(7, PROJECT_MAX);
    // As wide as its header when there is room.
    let provider_want = max_of(&|s| widgets::cells(s.provider.short())).max(8);
    let machine_want = max_of(&|s| widgets::cells(fmt::short_machine(&s.machine))).max(7);
    let models_want = max_of(&|s| widgets::cells(&models_text(&s.models))).max(6);
    let usage = widgets::UsageCols::new(w, false);
    // An optional column is tested at its least width, beside the rest at
    // full width.
    let layout = |title: Col, machine: Option<bool>, models: Option<bool>| {
        let mut c = vec![Col::fixed(LAST_W)];
        if show_provider {
            c.push(Col::text(provider_want, 2));
        }
        c.push(Col::text(project_want, PROJECT_MIN));
        let at = |c: Col, min: bool| if min { c.at_min() } else { c };
        if let Some(min) = machine {
            c.push(at(Col::text(machine_want, 8), min));
        }
        c.push(title);
        if let Some(min) = models {
            c.push(at(Col::text(models_want, 12), min));
        }
        c.extend(usage.cols());
        c
    };
    let comfy = Col::fill(title_want.min(TITLE_COMFORT), TITLE_COMFORT);
    let show_machine = many_machines && widgets::fits(w, &layout(comfy, Some(true), None));
    let show_models = widgets::fits(w, &layout(comfy, show_machine.then_some(false), Some(true)));
    let ws = widgets::fit_cols(
        w,
        &layout(
            // The title keeps the width the optional columns were let
            // in on.
            Col::fill(
                title_want,
                if show_machine || show_models {
                    TITLE_COMFORT
                } else {
                    TITLE_MIN
                },
            ),
            show_machine.then_some(false),
            show_models.then_some(false),
        ),
    );
    let mut i = 1;
    let mut next = || {
        let w = ws[i] as usize;
        i += 1;
        w
    };
    let provider_w = if show_provider { next() } else { 0 };
    let proj_w = next();
    let machine_w = if show_machine { next() } else { 0 };
    let title_w = next();
    let models_w = if show_models { next() } else { 0 };
    let rows: Vec<Row> = list
        .iter()
        .map(|s| {
            let last = Line::from(vec![
                widgets::live_dot(is_live(s, now)),
                Span::styled(fmt::ago_short(s.last_at, now), theme::muted()),
            ]);
            let project = app.project_name(s.project_id.as_deref().unwrap_or("unassigned"));
            let title = session_title(s);
            // Untitled sessions (e.g. Codex) show a short id, muted.
            let title_cell = if title.is_empty() {
                left_styled(fmt::trunc(&title_text(s), title_w), theme::muted())
            } else if s.kind == SessionKind::Main {
                Cell::from(fmt::trunc(&title, title_w))
            } else {
                Cell::from(Line::from(vec![
                    Span::styled("↳ ", theme::muted()),
                    Span::raw(fmt::trunc(&title, title_w.saturating_sub(2))),
                ]))
            };
            let mut cells = vec![Cell::from(last)];
            if show_provider {
                let label = if provider_w >= s.provider.short().len() {
                    s.provider.short()
                } else {
                    s.provider.abbr()
                };
                cells.push(left_styled(label.to_string(), theme::provider(s.provider)));
            }
            // A directory outside any repository (or no project) is muted.
            let project_style = if s.project_id.is_none() || fmt::is_path_name(&project) {
                theme::muted()
            } else {
                theme::text()
            };
            cells.push(left_styled(
                fmt::trunc_project(&project, proj_w),
                project_style,
            ));
            if show_machine {
                cells.push(left_styled(
                    fmt::trunc(fmt::short_machine(&s.machine), machine_w),
                    theme::muted(),
                ));
            }
            cells.push(title_cell);
            if show_models {
                cells.push(left_styled(
                    fmt::trunc(&models_text(&s.models), models_w),
                    theme::muted(),
                ));
            }
            cells.extend(usage.cells(None, Some(s.tokens.total()), widgets::cost_cell(&s.cost, 0)));
            Row::new(cells)
        })
        .collect();
    let empty = rows.is_empty();
    let widths = widgets::lengths(&ws);
    let mut hdr = vec![("last", false)];
    if show_provider {
        hdr.push(("provider", false));
    }
    hdr.push(("project", false));
    if show_machine {
        hdr.push(("machine", false));
    }
    hdr.push(("session", false));
    if show_models {
        hdr.push(("models", false));
    }
    hdr.extend(usage.header());
    f.render_stateful_widget(
        widgets::table(rows, widths, &hdr),
        table_a,
        &mut app.sessions.state,
    );
    if empty {
        let text = if app.sessions.live {
            "no live sessions"
        } else {
            "no sessions in range"
        };
        widgets::note(f, widgets::below_header(table_a), text);
    }
    if let Some(d) = detail_a {
        draw_detail(f, d, app, now);
    }
}

fn draw_detail(f: &mut Frame, area: Rect, app: &App, now: DateTime<Utc>) {
    let Some(dv) = &app.sessions.detail else {
        return;
    };
    let mut lines = vec![section(
        "session",
        Some(format!("{} {}", dv.provider, fmt::short_id(&dv.id))),
    )];
    let Some(d) = &dv.data else {
        lines.push(Line::from(Span::styled(
            if app.is_pending(Slot::SessionDetail) {
                "loading…"
            } else {
                "no data"
            },
            theme::muted(),
        )));
        f.render_widget(Paragraph::new(lines), area);
        return;
    };
    const K: usize = 10;
    let s = &d.session;
    let t = &s.tokens;
    let sep = || Span::styled(format!(" {} ", glyph::SEP), theme::muted());
    let title = session_title(s);
    if !title.is_empty() {
        lines.push(Line::from(Span::styled(title, theme::strong())));
    }
    let mut place = vec![
        Span::raw(app.project_name(s.project_id.as_deref().unwrap_or("unassigned"))),
        sep(),
        Span::raw(s.machine.clone()),
    ];
    if let Some(b) = &s.git_branch {
        place.extend([sep(), Span::raw(b.clone())]);
    }
    match s.kind {
        SessionKind::Main => {}
        SessionKind::Subagent => place.extend([sep(), Span::styled("subagent", theme::muted())]),
        SessionKind::Continuation => {
            place.extend([sep(), Span::styled("continuation", theme::muted())])
        }
    }
    lines.push(Line::raw(""));
    let w = area.width as usize;
    let muted = |t: String| Span::styled(t, theme::muted());
    lines.extend(kv_wrapped("where", K, w, place));
    lines.push(kv("models", K, vec![Span::raw(models_text(&s.models))]));
    lines.extend(kv_wrapped(
        "active",
        K,
        w,
        vec![
            Span::raw(
                s.started_at
                    .map(|t| fmt::local(t, true))
                    .unwrap_or_else(|| "–".into()),
            ),
            Span::raw(format!(" → {}", fmt::ago(s.last_at, now))),
        ],
    ));
    lines.extend(kv_wrapped(
        "cost",
        K,
        w,
        vec![
            Span::styled(fmt::cost_exact(&s.cost), theme::strong()),
            muted(format!("  in {}", fmt::usd(s.cost.input))),
            muted(format!(
                " · cache {} / {}",
                fmt::usd(s.cost.cache_read),
                fmt::usd(s.cost.cache_write)
            )),
            muted(format!(" · out {}", fmt::usd(s.cost.output))),
        ],
    ));
    let mut tokens = vec![
        Span::raw(fmt::tokens(t.total())),
        muted(format!("  in {}", fmt::tokens(t.input))),
        muted(format!(
            " · cache {} / {}",
            fmt::tokens(t.cache_read),
            fmt::tokens(t.cache_write_short + t.cache_write_long)
        )),
        muted(format!(" · out {}", fmt::tokens(t.output))),
    ];
    if t.reasoning > 0 {
        tokens.push(muted(format!(" · reasoning {}", fmt::tokens(t.reasoning))));
    }
    lines.extend(kv_wrapped("tokens", K, w, tokens));
    let mut cache = vec![Span::raw(format!("{} hit", fmt::pct(t.cache_hit_ratio())))];
    if let Some(r) = s.reported_cost_usd {
        cache.push(muted(format!(
            " {} tool reported {}",
            glyph::SEP,
            fmt::usd(r)
        )));
    }
    lines.extend(kv_wrapped("cache", K, w, cache));
    for (i, l) in s.launches.iter().enumerate() {
        let spans = launch_parts(l)
            .into_iter()
            .enumerate()
            .map(|(j, p)| Span::raw(if j == 0 { p } else { format!(" {p}") }))
            .collect();
        lines.extend(kv_wrapped(
            if i == 0 { "launches" } else { "" },
            K,
            w,
            spans,
        ));
    }
    if !d.children.is_empty() {
        lines.push(Line::raw(""));
        lines.push(section("children", Some(d.children.len().to_string())));
        let room = (area.height as usize).saturating_sub(lines.len());
        let shown = if d.children.len() > room {
            room.saturating_sub(1)
        } else {
            d.children.len()
        };
        for c in &d.children[..shown] {
            let name = c
                .agent_name
                .clone()
                .or_else(|| c.title.clone())
                .unwrap_or_else(|| fmt::short_id(&c.session_id));
            lines.push(Line::from(vec![
                Span::styled(format!("{:>9}", fmt::cost(&c.cost)), theme::strong()),
                Span::raw(format!("  {}", fmt::one_line(&name))),
                Span::styled(format!("  {}", models_text(&c.models)), theme::muted()),
            ]));
        }
        if d.children.len() > shown && room > 0 {
            lines.push(Line::from(Span::styled(
                format!("{:>9}  {} more", glyph::MORE, d.children.len() - shown),
                theme::muted(),
            )));
        }
    }
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}

/// One launch, compactly, in parts to wrap between:
/// `12-06 14:02 resume · team/lane-3 · pane review ‹ zsh ‹ rex`.
fn launch_parts(l: &tracti_model::SessionLaunch) -> Vec<String> {
    let mut parts = vec![format!(
        "{} {}",
        l.started_at
            .with_timezone(&chrono::Local)
            .format("%m-%d %H:%M"),
        l.source.as_deref().unwrap_or("start")
    )];
    if !l.tags.is_empty() {
        parts.push(format!("{} {}", glyph::SEP, l.tags.join(",")));
    }
    if let Some(b) = &l.rex_block {
        parts.push(format!(
            "{} pane {}",
            glyph::SEP,
            l.rex_label.clone().unwrap_or_else(|| fmt::short_id(b))
        ));
    }
    // The process chain up to the terminal; the init process at its root
    // says nothing.
    parts.extend(
        l.ancestry
            .iter()
            .map(String::as_str)
            .filter(|p| !matches!(*p, "systemd" | "launchd" | "init"))
            .map(|p| format!("‹ {p}")),
    );
    parts
}
