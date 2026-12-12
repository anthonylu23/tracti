//! Tree: account → project → session → subagents, with plan use, misc
//! and allocations; the allocation form and delete prompt.

use super::theme::{self, glyph};
use super::widgets::{self, Col, chip, hbar, left_styled, right, right_styled, section};
use crate::app::{App, TreeEdit};
use crate::fmt;
use crate::worker::{AlertsData, Slot};
use chrono::Utc;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row};
use tracti_model::{
    AllocState, AllocWindow, AllocationStatus, Limit, NodeId, PlanShare, TreeNodeKind,
};

/// Width of the allocation column.
const ALLOC_W: u16 = 10;
const PLAN_W: u16 = 8;
/// The tree's names are truncated to no fewer cells than this.
const NAME_MIN: u16 = 24;

pub fn draw(f: &mut Frame, area: Rect, app: &mut App) {
    let area = super::view_switch(f, area, app);
    if app.tree.root.is_none() {
        return widgets::loading(f, area, app, Slot::Tree);
    }
    // Below the table: the selected node's allocations (when it has any
    // and there is room), then the edit form or delete prompt.
    let edit_h = match &app.tree.edit {
        Some(TreeEdit::Form(_)) => 4,
        Some(TreeEdit::Delete(_)) => 3,
        None => 0,
    }
    .min(area.height);
    let node = app.tree.selected_node().and_then(|n| n.id.clone());
    let n_alloc = node.as_ref().map_or(0, |id| app.allocations_of(id).len()) as u16;
    let mut panel_h = if n_alloc > 0 { n_alloc + 2 } else { 0 };
    if area.height < edit_h + panel_h + 6 {
        panel_h = 0;
    }
    let [table_a, panel_a, edit_a] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(panel_h),
        Constraint::Length(edit_h),
    ])
    .areas(area);
    draw_table(f, table_a, app);
    if let Some(id) = &node
        && panel_h > 0
    {
        draw_alloc_panel(f, panel_a, app, id);
    }
    if edit_h > 0 {
        draw_alloc_edit(f, edit_a, app);
    }
}

/// An account's plan use over the range (`43% wk`, `5h` when only the
/// five-hour meter has readings); a misc node's estimate (`~26%`).
fn plan_cell(kind: TreeNodeKind, p: Option<&PlanShare>) -> Cell<'static> {
    let Some(p) = p else {
        return Cell::from("");
    };
    let w = if p.window_minutes == 300 { "5h" } else { "wk" };
    match kind {
        TreeNodeKind::Misc => match (p.used_percent, p.misc_percent) {
            (None, _) | (_, None) => right_styled("?", theme::muted()),
            (_, Some(m)) => right_styled(format!("~{m:.0}% {w}"), theme::muted()),
        },
        _ => match p.used_percent {
            Some(u) => right(format!("{u:.0}% {w}")),
            None => Cell::from(""),
        },
    }
}

fn draw_table(f: &mut Frame, area: Rect, app: &mut App) {
    let now = Utc::now();
    // An allocation column only when there are allocations.
    let alerts = app
        .alerts
        .as_ref()
        .filter(|a| !a.allocations.is_empty() && area.width >= 60);
    let usage = widgets::UsageCols::new(area.width, false);
    let tree = &app.tree;
    // name (takes the room left), plan, last, tokens, cost, [limit]
    let name_want = tree
        .rows
        .iter()
        .filter_map(|r| {
            let n = tree.node(&r.path)?;
            Some(2 * r.depth as u16 + 2 + widgets::cells(&fmt::one_line(&n.label)))
        })
        .max()
        .unwrap_or(0);
    let mut cols = vec![
        Col::fill(name_want, NAME_MIN),
        Col::fixed(PLAN_W),
        Col::fixed(5),
    ];
    cols.extend(usage.cols());
    if alerts.is_some() {
        cols.push(Col::fixed(ALLOC_W));
    }
    let ws = widgets::fit_cols(area.width, &cols);
    let name_w = ws[0] as usize;
    let rows: Vec<Row> = tree
        .rows
        .iter()
        .filter_map(|r| {
            let n = tree.node(&r.path)?;
            let marker = if !r.has_children {
                "  "
            } else if r.expanded {
                "▾ "
            } else {
                "▸ "
            };
            let indent = "  ".repeat(r.depth);
            let misc = n.kind == TreeNodeKind::Misc;
            let label = fmt::one_line(&n.label);
            let style = match n.kind {
                TreeNodeKind::Account => theme::strong(),
                TreeNodeKind::Misc => theme::muted(),
                TreeNodeKind::Session if r.depth > 2 => theme::muted(),
                _ => theme::text(),
            };
            // Usage no account is known for (Antigravity): the provider,
            // then a muted note in place of the account id.
            let (label, note) = match label.strip_suffix(" · unknown") {
                Some(p) if n.kind == TreeNodeKind::Account => (p.to_string(), " · no account"),
                _ => (label, ""),
            };
            let room = name_w.saturating_sub(indent.len() + 2);
            let name = Line::from(vec![
                Span::styled(format!("{indent}{marker}"), theme::muted()),
                Span::styled(fmt::trunc(&label, room), style),
                Span::styled(
                    fmt::trunc(note, room.saturating_sub(label.chars().count())),
                    theme::muted(),
                ),
            ]);
            // A misc row has no measured usage: its cost is the estimate
            // (never added into its account), the other columns are blank.
            let cost = if misc {
                let c = n
                    .plan
                    .as_ref()
                    .and_then(|p| p.est_cost_usd)
                    .map(|u| format!("≈{}", fmt::usd(u)))
                    .unwrap_or_default();
                right_styled(c, theme::muted())
            } else {
                widgets::cost_cell(&n.cost, 0)
            };
            let last = if misc {
                String::new()
            } else {
                fmt::ago_short(n.last_at, now)
            };
            let mut cells = vec![
                Cell::from(name),
                plan_cell(n.kind, n.plan.as_ref()),
                right_styled(last, theme::muted()),
            ];
            cells.extend(usage.cells(None, (!misc).then(|| n.tokens.total()), cost));
            if let Some(a) = alerts {
                cells.push(alloc_cell(a, n.id.as_ref()));
            }
            Some(Row::new(cells))
        })
        .collect();
    let mut hdr = vec![("", false), ("plan", true), ("last", true)];
    hdr.extend(usage.header());
    if alerts.is_some() {
        hdr.push(("limit", true));
    }
    let widths = widgets::lengths(&ws);
    let empty = rows.is_empty();
    f.render_stateful_widget(
        widgets::table(rows, widths, &hdr),
        area,
        &mut app.tree.state,
    );
    if empty {
        widgets::note(f, widgets::below_header(area), "no usage in range");
    }
}

fn window_abbrev(w: AllocWindow) -> &'static str {
    match w {
        AllocWindow::FiveHour => "5h",
        AllocWindow::Weekly => "wk",
        AllocWindow::Day => "day",
        AllocWindow::Month => "mo",
    }
}

fn state_style(s: AllocState) -> Style {
    match s {
        AllocState::Over => theme::danger(),
        AllocState::Warn => theme::warn(),
        AllocState::Ok | AllocState::Unknown => theme::muted(),
    }
}

/// A node's own allocations: the worst one as `wk 82%`, colored by state,
/// with `+n` for the others.
fn alloc_cell(a: &AlertsData, id: Option<&NodeId>) -> Cell<'static> {
    let Some(id) = id else {
        return Cell::from("");
    };
    let Some((s, others)) = a.limit_summary(id) else {
        return Cell::from("");
    };
    let mut text = format!(
        "{} {}",
        window_abbrev(s.allocation.window),
        s.fraction
            .map_or_else(|| "?".into(), |f| format!("{:.0}%", f * 100.0))
    );
    if others > 0 {
        text.push_str(&format!(" +{others}"));
    }
    right_styled(text, state_style(s.state))
}

fn limit_text(l: &Limit) -> String {
    match l {
        Limit::Usd(v) => fmt::usd(*v),
        Limit::Percent(v) => format!("{v}%"),
    }
}

/// The used amount in the allocation's unit.
fn alloc_used(s: &AllocationStatus) -> String {
    match s.allocation.limit {
        Limit::Usd(_) => fmt::usd(s.used_usd),
        Limit::Percent(_) => s
            .used_percent
            .map_or_else(|| "?".into(), |v| format!("{v:.1}%")),
    }
}

/// The selected node's own allocations: window, used of limit as a bar,
/// state note.
fn draw_alloc_panel(f: &mut Frame, area: Rect, app: &App, id: &NodeId) {
    let [_, head_a, rows_a] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(area);
    f.render_widget(
        Paragraph::new(section("allocations", Some(app.filter_label(id)))),
        head_a,
    );
    let statuses: Vec<&AllocationStatus> = app
        .alerts
        .as_ref()
        .map(|a| a.for_node(id).collect())
        .unwrap_or_default();
    const BAR: usize = 16;
    let rows: Vec<Row> = app
        .allocations_of(id)
        .into_iter()
        .map(|a| {
            let st = statuses.iter().find(|s| s.allocation.window == a.window);
            let style = st.map_or(theme::muted(), |s| match s.state {
                AllocState::Ok => theme::accent(),
                other => state_style(other),
            });
            let frac = st.and_then(|s| s.fraction);
            let used = st.map_or_else(|| "–".into(), |s| alloc_used(s));
            let mut note = match st.map(|s| s.state) {
                Some(AllocState::Over) => "over".to_string(),
                Some(AllocState::Warn) => "near".to_string(),
                _ => String::new(),
            };
            if let Some(label) = st.and_then(|s| s.pool_label()) {
                note = format!("{label} {note}").trim_end().to_owned();
                for other in statuses
                    .iter()
                    .filter(|s| s.allocation.window == a.window)
                    .skip(1)
                {
                    if let Some(pool) = other.pool_label() {
                        note.push_str(&format!(" {} {pool} {}", glyph::SEP, alloc_used(other)));
                    }
                }
            }
            if let Some(n) = st.and_then(|s| s.note.as_deref()) {
                if !note.is_empty() {
                    note.push_str(&format!(" {} ", glyph::SEP));
                }
                note.push_str(&fmt::one_line(n));
            }
            Row::new(vec![
                left_styled(a.window.to_string(), theme::muted()),
                Cell::from(Line::from(hbar(frac.unwrap_or(0.0), BAR, style))),
                right_styled(
                    frac.map_or_else(|| "?".into(), |x| format!("{:.0}%", x * 100.0)),
                    theme::strong(),
                ),
                Cell::from(Line::from(vec![
                    Span::raw(used),
                    Span::styled(format!(" of {}", limit_text(&a.limit)), theme::muted()),
                ])),
                left_styled(
                    note,
                    if frac.is_some() {
                        style
                    } else {
                        theme::muted()
                    },
                ),
            ])
        })
        .collect();
    let widths = [
        Constraint::Length(7),
        Constraint::Length(BAR as u16),
        Constraint::Length(5),
        Constraint::Length(18),
        Constraint::Fill(1),
    ];
    f.render_widget(
        ratatui::widgets::Table::new(rows, widths).column_spacing(widgets::COL_GAP),
        rows_a,
    );
}

/// The allocation form (`a`) or delete prompt (`x`).
fn draw_alloc_edit(f: &mut Frame, area: Rect, app: &App) {
    let Some(edit) = &app.tree.edit else {
        return;
    };
    let line = |i: u16| Rect {
        y: area.y + i,
        height: 1,
        ..area
    };
    const KEY_W: usize = 8;
    if let Some(problem) = app.alloc_problem() {
        let (node, window, _) = edit.target();
        if area.height >= 3 {
            f.render_widget(
                Paragraph::new(section(
                    "limit draft",
                    Some(format!("{} {window}", app.filter_label(node))),
                )),
                line(1),
            );
            f.render_widget(Paragraph::new(problem).style(theme::warn()), line(2));
        }
        return;
    }
    match edit {
        TreeEdit::Form(form) => {
            let label = app.filter_label(&form.node);
            f.render_widget(
                Paragraph::new(section("set allocation", Some(label))),
                line(1),
            );
            if area.height < 4 {
                return;
            }
            let mut spans = vec![Span::styled(
                format!("{:<KEY_W$}", "window"),
                theme::muted(),
            )];
            for w in AllocWindow::ALL {
                spans.push(chip(&w.to_string(), w == form.window));
                if let Some(a) = app
                    .allocations_of(&form.node)
                    .into_iter()
                    .find(|a| a.window == w)
                {
                    spans.push(Span::styled(format!("{} ", a.limit), theme::muted()));
                }
            }
            f.render_widget(Paragraph::new(Line::from(spans)), line(2));
            let mut spans = vec![
                Span::styled(format!("{:<KEY_W$}", "limit"), theme::muted()),
                Span::styled("› ", theme::accent()),
                Span::raw(form.input.clone()),
            ];
            if form.saving.is_some() {
                spans.push(Span::styled("  saving…", theme::muted()));
            } else {
                let at = line(3);
                let x = at.x + KEY_W as u16 + 2 + form.input.chars().count() as u16;
                if x < at.right() {
                    f.set_cursor_position((x, at.y));
                }
                if form.input.is_empty() {
                    spans.push(Span::styled(" $50, 50 or 20%", theme::muted()));
                }
            }
            f.render_widget(Paragraph::new(Line::from(spans)), line(3));
        }
        TreeEdit::Delete(d) => {
            let label = app.filter_label(&d.node);
            f.render_widget(
                Paragraph::new(section("delete allocation", Some(label))),
                line(1),
            );
            if area.height < 3 {
                return;
            }
            let spans = if let [a] = d.choices.as_slice() {
                vec![
                    Span::styled(
                        format!("delete the {} limit {}? ", a.window, a.limit),
                        theme::danger(),
                    ),
                    Span::styled("y/n", theme::strong()),
                ]
            } else {
                let mut spans = vec![Span::styled(
                    format!("{:<KEY_W$}", "window"),
                    theme::muted(),
                )];
                for (i, a) in d.choices.iter().enumerate() {
                    spans.push(chip(&format!("{} {}", a.window, a.limit), i == d.index));
                }
                spans.push(Span::styled(
                    format!("  {} delete? ", glyph::SEP),
                    theme::danger(),
                ));
                spans.push(Span::styled("y/n", theme::strong()));
                spans
            };
            f.render_widget(Paragraph::new(Line::from(spans)), line(2));
        }
    }
}
