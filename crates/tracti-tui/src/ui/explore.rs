//! Explore: usage grouped by any dimensions, filtered and time-bucketed.
//!
//! Top to bottom: where you are (the filters as a path, then the time
//! bucket), what rows are (the dimensions, the cursor on one, the grouped
//! ones reversed and numbered), the table or the value picker, the total.

use super::theme::{self, glyph};
use super::widgets::{self, Col, hbar, left_styled};
use crate::app::{App, EXPLORE_DIMS};
use crate::fmt;
use crate::worker::Slot;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row};
use tracti_model::{Bucket, Dim};

const KEY_W: usize = widgets::LABEL_W;
/// The share bar: its width with room to spare, least and most.
const SHARE: (u16, u16, u16) = (10, 6, 32);
const PERIOD_W: u16 = 11;
/// A dimension's values are truncated to no fewer cells than this.
const DIM_MIN: u16 = 10;
const PICKER_W: usize = 64;

pub fn draw(f: &mut Frame, area: Rect, app: &mut App) {
    let roomy = area.height > 12;
    // The total follows the table (header, rows, the hint when nothing is
    // grouped) directly; the picker takes the room there is.
    let table_h = match (&app.explore.picker, &app.explore.data) {
        (None, Some(d)) => {
            let hint = if app.explore.group_by.is_empty() {
                2
            } else {
                0
            };
            (d.table.rows.len() as u16 + 1 + hint).max(2)
        }
        _ => u16::MAX,
    };
    let [path_a, dims_a, _, table_a, _, total_a, _] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(u16::from(roomy)),
        Constraint::Max(table_h),
        Constraint::Length(u16::from(roomy)),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(area);
    draw_path(f, path_a, app);
    draw_dims(f, dims_a, app);
    if app.explore.picker.is_some() {
        draw_picker(f, table_a, app);
    } else {
        draw_table(f, table_a, app);
    }
    draw_total(f, total_a, app);
}

/// `all usage › claude › project alpha` and, on the right, the bucket
/// when there is one.
fn draw_path(f: &mut Frame, area: Rect, app: &App) {
    let ex = &app.explore;
    // The bucket only when there is one (`t` is in the footer).
    let bucket = match ex.bucket {
        None => None,
        Some(Bucket::Hour) => Some("per hour"),
        Some(Bucket::Day) => Some("per day"),
        Some(Bucket::Week) => Some("per week"),
    };
    let time = match bucket {
        Some(b) => vec![
            Span::styled(" t ", theme::key_letter()),
            Span::styled(b, theme::text()),
        ],
        None => Vec::new(),
    };
    let tw = widgets::spans_width(&time) as u16;
    let [path_a, time_a] =
        Layout::horizontal([Constraint::Fill(1), Constraint::Length(tw)]).areas(area);
    let mut spans = vec![Span::styled(
        "all usage",
        if ex.filters.is_empty() {
            theme::strong()
        } else {
            theme::muted()
        },
    )];
    let n = ex.filters.len();
    for (i, id) in ex.filters.iter().enumerate() {
        spans.push(Span::styled(format!(" {} ", glyph::PATH), theme::muted()));
        let label = app.filter_label(id);
        let last = i + 1 == n;
        let style = if last { theme::strong() } else { theme::text() };
        match label.split_once(':') {
            Some((kind, value)) => {
                spans.push(Span::styled(format!("{kind} "), theme::muted()));
                spans.push(Span::styled(value.to_string(), style));
            }
            None => spans.push(Span::styled(label, style)),
        }
    }
    f.render_widget(Paragraph::new(Line::from(spans)), path_a);
    f.render_widget(Paragraph::new(Line::from(time)), time_a);
}

/// `BY  provider¹  account  [machine]  model² …`: grouped dimensions
/// reversed (numbered by column order when several), the cursor's
/// underlined in the accent.
fn draw_dims(f: &mut Frame, area: Rect, app: &App) {
    let ex = &app.explore;
    let mut spans = vec![widgets::control_label("BY")];
    let several = ex.group_by.len() > 1;
    for (i, (d, _)) in EXPLORE_DIMS.iter().enumerate() {
        let order = ex.group_by.iter().position(|g| g == d);
        let mut text = d.as_str().to_string();
        if let (Some(o), true) = (order, several) {
            text.push_str(SUPERSCRIPT.get(o).copied().unwrap_or(""));
        }
        let mut style = if order.is_some() {
            theme::selected()
        } else {
            theme::muted()
        };
        if i == ex.cursor {
            style = style
                .patch(theme::accent())
                .add_modifier(Modifier::UNDERLINED | Modifier::BOLD)
                .remove_modifier(Modifier::DIM);
        }
        spans.push(Span::styled(format!(" {text} "), style));
        spans.push(Span::raw(" "));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

const SUPERSCRIPT: [&str; 9] = ["¹", "²", "³", "⁴", "⁵", "⁶", "⁷", "⁸", "⁹"];

fn draw_table(f: &mut Frame, area: Rect, app: &mut App) {
    let Some(data) = &app.explore.data else {
        return widgets::loading(f, area, app, Slot::Explore);
    };
    let t = &data.table;
    let dims: Vec<Dim> = app.explore.group_by.clone();
    let bucket = t.query.bucket;
    let usage = widgets::UsageCols::new(area.width, true);
    // Period, each dimension as wide as its longest value (the last one
    // takes the room left), the share bar while it fits, the usage block.
    let dim_wants: Vec<u16> = dims
        .iter()
        .map(|d| {
            t.rows
                .iter()
                .map(|r| {
                    widgets::cells(&app.dim_value(*d, r.key.get(d).map_or("", String::as_str)))
                })
                .chain([widgets::cells(d.as_str())])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let layout = |share: bool, at_min: bool| {
        let mut c = Vec::new();
        if bucket.is_some() {
            c.push(if dims.is_empty() {
                Col::fill(PERIOD_W, PERIOD_W)
            } else {
                Col::fixed(PERIOD_W)
            });
        }
        for (i, w) in dim_wants.iter().enumerate() {
            let min = (*w).min(DIM_MIN);
            c.push(if i + 1 == dim_wants.len() {
                Col::fill(*w, min)
            } else {
                Col::text(*w, min)
            });
        }
        if share {
            let bar = Col::bar(SHARE.0, SHARE.1, SHARE.2);
            c.push(if at_min { bar.at_min() } else { bar });
        }
        c.extend(usage.cols());
        c
    };
    let show_share = !dims.is_empty() && widgets::fits(area.width, &layout(true, true));
    let ws = widgets::fit_cols(area.width, &layout(show_share, false));
    let first_dim = usize::from(bucket.is_some());
    let dim_ws: Vec<usize> = ws[first_dim..first_dim + dims.len()]
        .iter()
        .map(|w| *w as usize)
        .collect();
    let share_w = if show_share {
        ws[first_dim + dims.len()] as usize
    } else {
        0
    };
    let total = t.total.cost.total();
    let rows: Vec<Row> = t
        .rows
        .iter()
        .map(|r| {
            let mut cells = Vec::new();
            if let Some(b) = r.bucket_start {
                cells.push(left_styled(fmt::period(b, bucket), theme::muted()));
            }
            for (d, dim_w) in dims.iter().zip(&dim_ws) {
                let dim_w = *dim_w;
                let raw = r.key.get(d).map_or("", String::as_str);
                let v = app.dim_value(*d, raw);
                let quiet = (*d == Dim::Project && raw == "unassigned")
                    || (matches!(d, Dim::Tag | Dim::Pane | Dim::Branch) && raw.is_empty());
                cells.push(if quiet {
                    left_styled(fmt::trunc(&v, dim_w), theme::muted())
                } else {
                    Cell::from(fmt::trunc(&v, dim_w))
                });
            }
            if show_share {
                let share = if total > 0.0 {
                    r.cost.total() / total
                } else {
                    0.0
                };
                cells.push(Cell::from(Line::from(hbar(
                    share,
                    share_w,
                    theme::accent(),
                ))));
            }
            cells.extend(usage.cells(
                Some(r.sessions),
                Some(r.tokens.total()),
                widgets::cost_cell(&r.cost, r.unpriced_requests),
            ));
            Row::new(cells)
        })
        .collect();
    let mut hdr: Vec<(&str, bool)> = Vec::new();
    if bucket.is_some() {
        hdr.push(("period", false));
    }
    for d in &dims {
        hdr.push((d.as_str(), false));
    }
    if show_share {
        hdr.push(("share", false));
    }
    hdr.extend(usage.header());
    let widths = widgets::lengths(&ws);
    let empty = rows.is_empty();
    let n_rows = rows.len() as u16;
    f.render_stateful_widget(
        widgets::table(rows, widths, &hdr),
        area,
        &mut app.explore.state,
    );
    if empty {
        widgets::note(f, widgets::below_header(area), "no usage matches");
    } else if dims.is_empty() && area.height > n_rows + 2 {
        // Nothing grouped: say how.
        let hint = Rect {
            y: area.y + n_rows + 2,
            height: 1,
            ..area
        };
        widgets::note(
            f,
            hint,
            "← → pick a dimension · space groups by it · / filters by one of its values",
        );
    }
}

/// `FILTER  project › alp`, then the matching values with their cost.
fn draw_picker(f: &mut Frame, area: Rect, app: &App) {
    let Some(p) = &app.explore.picker else {
        return;
    };
    if area.height == 0 {
        return;
    }
    let head = Line::from(vec![
        widgets::control_label("FILTER"),
        Span::styled(p.dim.as_str(), theme::muted()),
        Span::styled(format!(" {} ", glyph::PROMPT), theme::accent()),
        Span::raw(p.text.clone()),
    ]);
    let x = area.x + (KEY_W + p.dim.as_str().chars().count() + 3 + p.text.chars().count()) as u16;
    if x < area.right() {
        f.set_cursor_position((x, area.y));
    }
    f.render_widget(Paragraph::new(head), area);
    let body = Rect {
        y: area.y + 1,
        height: area.height.saturating_sub(1),
        ..area
    };
    let Some(data) = &p.data else {
        return widgets::loading(f, body, app, Slot::ExploreValues);
    };
    let matches = app.picker_matches();
    if matches.is_empty() {
        let text = if p.text.is_empty() {
            "no values in range"
        } else {
            "no match: ⏎ reads it as a node id (provider:codex, tag:x)"
        };
        return widgets::note(f, body, text);
    }
    let h = body.height as usize;
    let first = p.sel.saturating_sub(h.saturating_sub(1));
    // Narrow enough that each cost stays near its value.
    let w = (body.width as usize).min(PICKER_W);
    let cost_w = widgets::COST_W as usize;
    let name_w = w.saturating_sub(cost_w + 4);
    let lines: Vec<Line> = matches
        .iter()
        .enumerate()
        .skip(first)
        .take(h)
        .map(|(i, (row, label))| {
            let r = &data.table.rows[*row];
            let line = Line::from(vec![
                Span::raw(format!("  {:<name_w$}", fmt::trunc(label, name_w))),
                Span::styled(
                    format!("{:>cost_w$}  ", fmt::cost(&r.cost)),
                    theme::strong(),
                ),
            ]);
            if i == p.sel {
                line.style(theme::selected())
            } else {
                line
            }
        })
        .collect();
    f.render_widget(Paragraph::new(lines), body);
}

fn draw_total(f: &mut Frame, area: Rect, app: &App) {
    let Some(data) = &app.explore.data else {
        return;
    };
    let total = &data.table.total;
    let sep = || Span::styled(format!(" {} ", glyph::SEP), theme::muted());
    let mut spans = vec![
        widgets::control_label("TOTAL"),
        Span::styled(fmt::cost_exact(&total.cost), theme::strong()),
        sep(),
        Span::raw(fmt::tokens(total.tokens.total())),
        Span::styled(" tokens", theme::muted()),
    ];
    if total.sessions > 0 {
        spans.push(sep());
        spans.push(Span::raw(fmt::group_thousands(total.sessions)));
        spans.push(Span::styled(
            format!(" session{}", super::plural(total.sessions as usize)),
            theme::muted(),
        ));
    }
    if total.unpriced_requests > 0 {
        spans.push(sep());
        spans.push(Span::styled(
            format!("{} unpriced*", total.unpriced_requests),
            theme::warn(),
        ));
    }
    if app.explore.group_by.contains(&Dim::Tag) {
        spans.push(sep());
        spans.push(Span::styled("tags overlap", theme::warn()));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}
