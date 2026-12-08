//! Efficiency: cache hit ratio, cache savings, subagent share and model
//! mix per grouping, with the selected row's detail.

use super::theme::{self, glyph};
use super::widgets::{self, Col, hbar, key_chip, kv_wrapped, right_styled};
use crate::app::{App, EFFICIENCY_DIMS};
use crate::fmt;
use crate::worker::Slot;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row, Table, Wrap};
use tracti_model::EfficiencyRow;

/// The detail sits beside the table from this width, else below it.
const SIDE_FROM: u16 = 140;
/// A ratio: a bar and a percentage.
const RATIO_BAR: usize = 6;
const RATIO_W: u16 = RATIO_BAR as u16 + 5;
const SAVED_W: u16 = 9;
const NAME_MIN: u16 = 12;
const MODELS_MIN: u16 = 16;

/// `claude-opus-5-5-20261001` → `opus-5-5`.
pub fn short_model(m: &str) -> &str {
    let m = m.strip_prefix("claude-").unwrap_or(m);
    match m.rsplit_once('-') {
        Some((head, tail)) if tail.len() == 8 && tail.chars().all(|c| c.is_ascii_digit()) => head,
        _ => m,
    }
}

/// Signed dollars (cache savings can be negative).
fn signed_usd(v: f64) -> String {
    if v < 0.0 && -v >= 0.005 {
        format!("-{}", fmt::usd(-v))
    } else {
        fmt::usd(v.max(0.0))
    }
}

/// A share as a short bar and a percentage: `████▌ 82%`.
fn share_cell(v: Option<f64>, bar_w: usize) -> Cell<'static> {
    let Some(v) = v else {
        return right_styled("–", theme::muted());
    };
    Cell::from(
        Line::from(vec![
            hbar(v, bar_w, theme::accent()),
            Span::raw(format!("{:>5}", fmt::pct(Some(v)))),
        ])
        .right_aligned(),
    )
}

/// A model's share of cost; `<1%` for a sliver.
fn model_share(share: f64) -> String {
    if share > 0.0 && share < 0.005 {
        "<1%".to_string()
    } else {
        format!("{:.0}%", share * 100.0)
    }
}

/// Up to two models with their share, `+n` for the rest.
fn top_models(r: &EfficiencyRow) -> String {
    let mut parts: Vec<String> = r
        .models
        .iter()
        .take(2)
        .map(|m| format!("{} {}", short_model(&m.model), model_share(m.share)))
        .collect();
    if r.models.len() > 2 {
        parts.push(format!("+{}", r.models.len() - 2));
    }
    parts.join(" · ")
}

fn saved_style(r: &EfficiencyRow) -> Style {
    if r.cache_savings_usd <= -0.005 {
        theme::danger()
    } else {
        theme::text()
    }
}

fn cells(
    name: Cell<'static>,
    r: &EfficiencyRow,
    usage: widgets::UsageCols,
    models_w: usize,
) -> Vec<Cell<'static>> {
    let mut cells = vec![name];
    cells.push(share_cell(r.cache_hit_ratio, RATIO_BAR));
    cells.push(right_styled(
        signed_usd(r.cache_savings_usd),
        saved_style(r),
    ));
    cells.push(share_cell(r.subagent_cost_share, RATIO_BAR));
    if models_w > 0 {
        cells.push(Cell::from(Span::styled(
            fmt::trunc(&top_models(r), models_w),
            theme::muted(),
        )));
    }
    cells.extend(usage.cells(
        None,
        Some(r.tokens.total()),
        widgets::cost_cell(&r.cost, r.unpriced_requests),
    ));
    cells
}

pub fn draw(f: &mut Frame, area: Rect, app: &mut App) {
    let [group_a, _, body] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(u16::from(area.height > 12)),
        Constraint::Fill(1),
    ])
    .areas(area);

    let ef = &app.efficiency;
    let mut spans = vec![widgets::control_label("GROUP")];
    for (d, k) in EFFICIENCY_DIMS {
        spans.extend(key_chip(d.as_str(), k, ef.group == d));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), group_a);

    if let Some(e) = &ef.error {
        let text = format!("efficiency unavailable: {e}");
        f.render_widget(
            Paragraph::new(Span::styled(text, theme::muted())).wrap(Wrap { trim: false }),
            body,
        );
        return;
    }
    let Some(data) = &ef.data else {
        return widgets::loading(f, body, app, Slot::Efficiency);
    };

    // Detail of the selected row: beside the table when wide, else below.
    let detail_h = ef
        .selected()
        .map_or(0, |r| 7 + r.models.len().min(6) as u16);
    let side = body.width >= SIDE_FROM;
    let (table_a, detail_a) = if detail_h == 0 {
        (body, None)
    } else if side {
        let (a, b) = widgets::beside(body, 55);
        (a, Some(b))
    } else {
        // The detail follows the table (header, rows, total) directly.
        let dh = detail_h.min(body.height / 2);
        let table_h = (data.table.rows.len() as u16 + 2).min(body.height.saturating_sub(dh + 1));
        let [a, _, b, _] = Layout::vertical([
            Constraint::Length(table_h),
            Constraint::Length(u16::from(dh > 0)),
            Constraint::Length(dh),
            Constraint::Fill(1),
        ])
        .areas(body);
        (a, Some(b))
    };

    let w = table_a.width;
    let usage = widgets::UsageCols::new(w, false);
    // name (takes the room left), the ratios, top models while they fit,
    // the usage block.
    let group = ef.group;
    let name_want = data
        .table
        .rows
        .iter()
        .map(|r| {
            widgets::cells(&app.dim_value(group, r.key.get(&group).map_or("", String::as_str)))
        })
        .chain([widgets::cells(group.as_str())])
        .max()
        .unwrap_or(0);
    let models_want = data
        .table
        .rows
        .iter()
        .chain([&data.table.total])
        .map(|r| widgets::cells(&top_models(r)))
        .max()
        .unwrap_or(0)
        .max(10);
    let layout = |models: bool, at_min: bool| {
        let mut c = vec![
            Col::fill(name_want, name_want.min(NAME_MIN)),
            Col::fixed(RATIO_W),
            Col::fixed(SAVED_W),
            Col::fixed(RATIO_W),
        ];
        if models {
            let m = Col::text(models_want, MODELS_MIN);
            c.push(if at_min { m.at_min() } else { m });
        }
        c.extend(usage.cols());
        c
    };
    let models = widgets::fits(w, &layout(true, true));
    let ws = widgets::fit_cols(w, &layout(models, false));
    let name_w = ws[0] as usize;
    let models_w = if models { ws[4] as usize } else { 0 };
    let group = ef.group;
    let rows: Vec<Row> = data
        .table
        .rows
        .iter()
        .map(|r| {
            let v = app.dim_value(group, r.key.get(&group).map_or("", String::as_str));
            Row::new(cells(
                Cell::from(fmt::trunc(&v, name_w)),
                r,
                usage,
                models_w,
            ))
        })
        .collect();
    let mut hdr: Vec<(&str, bool)> = vec![(group.as_str(), false)];
    hdr.extend([("cache hit", true), ("saved", true), ("subagents", true)]);
    if models {
        hdr.push(("top models", false));
    }
    hdr.extend(usage.header());
    let widths = widgets::lengths(&ws);
    let empty = rows.is_empty();
    // The total row follows the rows, pinned to the bottom when they scroll.
    let rows_h = (rows.len() as u16 + 1).min(table_a.height.saturating_sub(1));
    let [rows_a, total_a, _] = Layout::vertical([
        Constraint::Length(rows_h),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(table_a);
    let total = cells(
        Cell::from(Span::styled("total", theme::label())),
        &data.table.total,
        usage,
        models_w,
    );
    let total_table =
        Table::new(vec![Row::new(total)], widths.clone()).column_spacing(widgets::COL_GAP);
    let total_row = data.table.total.clone();
    let selected_row = ef.selected().cloned();
    f.render_stateful_widget(
        widgets::table(rows, widths, &hdr),
        rows_a,
        &mut app.efficiency.state,
    );
    if empty {
        widgets::note(f, widgets::below_header(rows_a), "no usage in range");
    } else {
        f.render_widget(total_table, total_a);
    }
    if let (Some(d), Some(r)) = (detail_a, selected_row) {
        let name = app.dim_value(group, r.key.get(&group).map_or("", String::as_str));
        draw_detail(f, d, &name, &r, &total_row);
    }
}

/// The selected row: costs and tokens by kind, cache and subagent
/// figures, and the full model mix.
fn draw_detail(f: &mut Frame, area: Rect, name: &str, r: &EfficiencyRow, total: &EfficiencyRow) {
    let share = (total.cost.total() > 0.0).then(|| {
        format!(
            "{:.0}% of cost",
            r.cost.total() / total.cost.total() * 100.0
        )
    });
    let mut lines = vec![widgets::title(&fmt::one_line(name), share)];
    const K: usize = 10;
    let w = area.width as usize;
    let muted = |t: String| Span::styled(t, theme::muted());
    let c = &r.cost;
    lines.extend(kv_wrapped(
        "cost",
        K,
        w,
        vec![
            Span::styled(fmt::cost_exact(c), theme::strong()),
            muted(format!("  in {}", fmt::usd(c.input))),
            muted(format!(
                " · cache {} / {}",
                fmt::usd(c.cache_read),
                fmt::usd(c.cache_write)
            )),
            muted(format!(" · out {}", fmt::usd(c.output))),
        ],
    ));
    let t = &r.tokens;
    lines.extend(kv_wrapped(
        "tokens",
        K,
        w,
        vec![
            Span::raw(fmt::tokens(t.total())),
            muted(format!("  in {}", fmt::tokens(t.input))),
            muted(format!(
                " · cache {} / {}",
                fmt::tokens(t.cache_read),
                fmt::tokens(t.cache_write_short + t.cache_write_long)
            )),
            muted(format!(" · out {}", fmt::tokens(t.output))),
            muted(format!(" · {} req", fmt::group_thousands(r.requests))),
        ],
    ));
    lines.extend(kv_wrapped(
        "cache",
        K,
        w,
        vec![
            Span::raw(format!("{} hit", fmt::pct(r.cache_hit_ratio))),
            Span::styled(format!(" {} saved ", glyph::SEP), theme::muted()),
            Span::styled(signed_usd(r.cache_savings_usd), saved_style(r)),
        ],
    ));
    let mut sub = vec![
        Span::raw(fmt::pct(r.subagent_cost_share)),
        Span::styled(" of cost", theme::muted()),
    ];
    if r.unpriced_requests > 0 {
        sub.push(Span::styled(
            format!(" {} {} unpriced*", glyph::SEP, r.unpriced_requests),
            theme::warn(),
        ));
    }
    lines.extend(kv_wrapped("subagents", K, w, sub));
    lines.push(Line::raw(""));
    let room = (area.height as usize).saturating_sub(lines.len());
    let shown = if r.models.len() > room {
        room.saturating_sub(1)
    } else {
        r.models.len()
    };
    let mw = r
        .models
        .iter()
        .map(|m| short_model(&m.model).chars().count())
        .max()
        .unwrap_or(0)
        .clamp(6, 22);
    for (i, m) in r.models[..shown].iter().enumerate() {
        lines.push(Line::from(vec![
            Span::styled(
                format!("{:<K$}", if i == 0 { "models" } else { "" }),
                theme::muted(),
            ),
            Span::raw(format!("{:<mw$}  ", fmt::trunc(short_model(&m.model), mw))),
            hbar(m.share, 14, theme::accent()),
            Span::styled(format!("{:>5}", model_share(m.share)), theme::muted()),
            Span::styled(format!("{:>10}", fmt::usd(m.cost_usd)), theme::strong()),
        ]));
    }
    if r.models.len() > shown && room > 0 {
        lines.push(Line::from(Span::styled(
            format!("{:K$}{} {} more", "", glyph::MORE, r.models.len() - shown),
            theme::muted(),
        )));
    }
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}
