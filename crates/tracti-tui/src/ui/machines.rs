//! Machines & compute: each machine's resources (see [`super::compute`]),
//! where the data comes from, each machine's freshness and usage in range,
//! and the detected accounts with theirs.

use super::theme::{self, glyph};
use super::widgets::{self, Col, left_styled, right_styled, section};
use crate::app::App;
use crate::fmt;
use crate::worker::Slot;
use chrono::{Duration, Utc};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row, Table};
use tracti_model::{DataSource, Dim, Provider, UsageRow, UsageTable};

/// The row of `t` whose key matches every `(dim, value)`.
fn find<'a>(t: &'a UsageTable, key: &[(Dim, &str)]) -> Option<&'a UsageRow> {
    t.rows.iter().find(|r| {
        key.iter()
            .all(|(d, v)| r.key.get(d).map(String::as_str) == Some(*v))
    })
}

/// The usage block for a row; blanks (and `–` sessions) without usage.
fn usage_cells(u: widgets::UsageCols, r: Option<&UsageRow>) -> Vec<Cell<'static>> {
    match r {
        Some(r) => u.cells(
            Some(r.sessions),
            Some(r.tokens.total()),
            widgets::cost_cell(&r.cost, r.unpriced_requests),
        ),
        None => u.cells(Some(0), None, right_styled("–", theme::muted())),
    }
}

fn account_usage<'a>(
    m: &'a crate::worker::MachinesData,
    p: Provider,
    id: &str,
) -> Option<&'a UsageRow> {
    find(
        &m.by_account,
        &[(Dim::Provider, p.as_str()), (Dim::Account, id)],
    )
}

/// Compute on top, then machines and accounts.
pub fn draw(f: &mut Frame, area: Rect, app: &App) {
    let [compute, _, rest] = Layout::vertical([
        Constraint::Length(super::compute::height(app).min(area.height)),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(area);
    super::compute::draw(f, compute, app);
    draw_machines(f, rest, app);
}

fn draw_machines(f: &mut Frame, area: Rect, app: &App) {
    let Some(m) = &app.machines else {
        return widgets::loading(f, area, app, Slot::Machines);
    };
    let now = Utc::now();
    let st = &m.status;
    let n_m = st.machines.len().max(1) as u16;
    // Peers that failed to pull: one line each under the table.
    let errors: Vec<Line> = st
        .peers
        .iter()
        .filter_map(|p| {
            let e = p.last_error.as_deref()?;
            let name = p.machine.clone().unwrap_or_else(|| p.peer.clone());
            Some(Line::from(vec![
                Span::styled(format!("{} ", glyph::ALERT), theme::warn()),
                Span::styled(format!("{name}  "), theme::strong()),
                Span::styled(fmt::one_line(e), theme::warn()),
            ]))
        })
        .collect();
    let n_err = errors.len() as u16;
    let [mh, mt, me, _, ah, at] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(n_m + 1),
        Constraint::Length(n_err),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(area);
    let src = match st.source {
        DataSource::Local if st.peers.is_empty() => format!("{}'s database", st.machine),
        DataSource::Local => format!(
            "{}'s database {} pulls {} peer{}",
            st.machine,
            glyph::SEP,
            st.peers.len(),
            super::plural(st.peers.len())
        ),
        DataSource::Server => format!("tracti serve on {}", st.machine),
    };
    f.render_widget(Paragraph::new(section("machines", Some(src))), mh);
    let usage = widgets::UsageCols::new(area.width, true);
    // Both tables: one name width, so the columns after it start
    // together; the last text column takes the room left, so the usage
    // blocks end at the right edge.
    let longest = |v: &mut dyn Iterator<Item = u16>| v.max().unwrap_or(0);
    let account_names = m
        .accounts
        .iter()
        .map(|a| a.provider)
        .chain(m.unaccounted.iter().map(|(p, _)| *p))
        .map(|p| widgets::cells(p.as_str()));
    let name_want = longest(
        &mut st
            .machines
            .iter()
            .map(|m| widgets::cells(&m.name) + 2)
            .chain(account_names),
    )
    .max(8);
    let mut cols = vec![
        Col::text(name_want, 10),
        Col::text(
            longest(
                &mut st
                    .machines
                    .iter()
                    .map(|m| widgets::cells(m.os.as_deref().unwrap_or("–"))),
            )
            .max(2),
            5,
        ),
        Col::fill(
            longest(
                &mut st
                    .machines
                    .iter()
                    .map(|m| widgets::cells(m.version.as_deref().unwrap_or("–"))),
            )
            .max(7),
            5,
        ),
        Col::fixed(5),
        Col::fixed(5),
    ];
    cols.extend(usage.cols());
    let ws = widgets::fit_cols(area.width, &cols);
    let (name_w, os_w, ver_w) = (ws[0] as usize, ws[1] as usize, ws[2] as usize);
    let rows: Vec<Row> = st
        .machines
        .iter()
        .map(|mm| {
            let synced = mm.last_sync.unwrap_or(mm.last_seen);
            let peer_error = st
                .peers
                .iter()
                .find(|p| p.machine.as_deref() == Some(mm.name.as_str()))
                .and_then(|p| p.last_error.as_deref());
            let lag = now - synced;
            let (dot, dot_style) = if peer_error.is_some() {
                (glyph::ALERT, theme::warn())
            } else if lag > Duration::hours(1) {
                (glyph::LIVE, theme::warn())
            } else {
                (glyph::LIVE, theme::accent())
            };
            let mut cells = vec![
                Cell::from(Line::from(vec![
                    Span::styled(format!("{dot} "), dot_style),
                    Span::styled(
                        fmt::trunc(&mm.name, name_w.saturating_sub(2)),
                        theme::strong(),
                    ),
                ])),
                left_styled(
                    fmt::trunc(mm.os.as_deref().unwrap_or("–"), os_w),
                    theme::muted(),
                ),
                left_styled(
                    fmt::trunc(mm.version.as_deref().unwrap_or("–"), ver_w),
                    theme::muted(),
                ),
                right_styled(fmt::ago_short(Some(mm.last_seen), now), theme::text()),
                right_styled(
                    fmt::span(lag),
                    if lag > Duration::hours(1) {
                        theme::warn()
                    } else {
                        theme::muted()
                    },
                ),
            ];
            cells.extend(usage_cells(
                usage,
                find(&m.by_machine, &[(Dim::Machine, mm.name.as_str())]),
            ));
            Row::new(cells)
        })
        .collect();
    let widths = widgets::lengths(&ws);
    let mut hdr = vec![
        ("", false),
        ("os", false),
        ("version", false),
        ("seen", true),
        ("lag", true),
    ];
    hdr.extend(usage.header());
    f.render_widget(widgets::table(rows, widths, &hdr), mt);
    f.render_widget(Paragraph::new(errors), me);
    f.render_widget(Paragraph::new(section("accounts", None)), ah);
    // provider, plan, account, machines, usage.
    let account_text = |a: &tracti_model::Account| {
        a.label
            .clone()
            .unwrap_or_else(|| a.account_id.chars().take(8).collect())
    };
    let names = m
        .accounts
        .iter()
        .map(|a| {
            (
                a.provider.to_string(),
                a.plan.clone(),
                account_text(a),
                a.machines.join(", "),
            )
        })
        .chain(m.unaccounted.iter().map(|(p, machines)| {
            (
                p.to_string(),
                None,
                "none on disk".to_string(),
                machines.join(", "),
            )
        }))
        .collect::<Vec<_>>();
    let mut cols = vec![
        Col::text(name_want, 8),
        Col::text(
            longest(
                &mut names
                    .iter()
                    .map(|n| widgets::cells(n.1.as_deref().unwrap_or("–"))),
            )
            .max(4),
            4,
        ),
        Col::text(
            longest(&mut names.iter().map(|n| widgets::cells(&n.2))).max(7),
            8,
        ),
        Col::fill(
            longest(&mut names.iter().map(|n| widgets::cells(&n.3))).max(8),
            10,
        ),
    ];
    cols.extend(usage.cols());
    let aw = widgets::fit_cols(area.width, &cols);
    let tr = |s: &str, i: usize| fmt::trunc(s, aw[i] as usize);
    let mut rows: Vec<Row> = m
        .accounts
        .iter()
        .map(|a| {
            let mut cells = vec![
                left_styled(tr(&a.provider.to_string(), 0), theme::strong()),
                match &a.plan {
                    Some(p) => left_styled(tr(p, 1), theme::text()),
                    None => left_styled("–", theme::muted()),
                },
                left_styled(tr(&account_text(a), 2), theme::muted()),
                left_styled(tr(&a.machines.join(", "), 3), theme::muted()),
            ];
            cells.extend(usage_cells(
                usage,
                account_usage(m, a.provider, &a.account_id),
            ));
            Row::new(cells)
        })
        .collect();
    // Usage without a login on disk (Antigravity names no account).
    rows.extend(m.unaccounted.iter().map(|(p, machines)| {
        let mut cells = vec![
            left_styled(tr(&p.to_string(), 0), theme::strong()),
            left_styled("–", theme::muted()),
            left_styled(tr("none on disk", 2), theme::muted()),
            left_styled(tr(&machines.join(", "), 3), theme::muted()),
        ];
        cells.extend(usage_cells(usage, account_usage(m, *p, "unknown")));
        Row::new(cells)
    }));
    let empty = rows.is_empty();
    let widths = widgets::lengths(&aw);
    let mut hdr = vec![
        ("", false),
        ("plan", false),
        ("account", false),
        ("machines", false),
    ];
    hdr.extend(usage.header());
    let t: Table = widgets::table(rows, widths, &hdr);
    let history: Vec<_> = m
        .accounts
        .iter()
        .filter(|a| a.plan_history.len() > 1)
        .flat_map(|a| {
            tracti_view::plan::history_lines(a).map(move |line| {
                Line::styled(
                    format!("{}  {}  {line}", a.provider, account_text(a)),
                    theme::muted(),
                )
            })
        })
        .collect();
    let table_height = (m.accounts.len() + m.unaccounted.len() + 1) as u16;
    if !history.is_empty() && at.height > table_height + 1 {
        let [_, header, body] = Layout::vertical([
            Constraint::Length(table_height),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .areas(at);
        f.render_widget(Paragraph::new(section("plan history", None)), header);
        f.render_widget(Paragraph::new(history), body);
    }
    f.render_widget(
        t,
        Rect {
            height: at.height.min(table_height),
            ..at
        },
    );
    if empty {
        widgets::note(f, widgets::below_header(at), "no logins detected");
    }
}
