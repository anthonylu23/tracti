//! Models: cost share and usage per model, and the providers each model
//! was used through (one named on the model's line; several get a line
//! each below it).

use super::theme::{self, glyph};
use super::widgets::{self, Col, hbar, left_styled, right_styled};
use crate::app::App;
use crate::fmt;
use crate::worker::Slot;
use chrono::Utc;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Row};
use tracti_model::{Provider, UsageRow};

/// The share bar: its width with room to spare, least and most.
const SHARE: (u16, u16, u16) = (14, 8, 32);
const REQS_W: u16 = 8;
const HIT_W: u16 = 4;
const LAST_W: u16 = 5;

/// `● claude` in the provider's color.
fn via_spans(providers: &[Provider]) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (i, p) in providers.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(" "));
        }
        spans.push(theme::provider_dot(*p));
        spans.push(Span::styled(p.to_string(), theme::text()));
    }
    spans
}

pub fn draw(f: &mut Frame, area: Rect, app: &mut App) {
    let Some(data) = &app.models.data else {
        return widgets::loading(f, area, app, Slot::Models);
    };
    let now = Utc::now();
    let total = data.total.cost.total();
    let lines = app.models.lines();
    let via_w = lines
        .iter()
        .map(|l| {
            let m = &data.models[l.model];
            match l.via {
                Some(j) => m.via[j].0.as_str().len() + 2,
                None if m.via.len() == 1 => m.via[0].0.as_str().len() + 2,
                None => format!("{} providers", m.via.len()).len(),
            }
        })
        .max()
        .unwrap_or(0)
        .max(3) as u16;
    // The name is truncated last; the share bar, then requests and cache
    // hit, show while they fit beside it.
    let longest = data
        .models
        .iter()
        .map(|m| widgets::cells(&m.model))
        .max()
        .unwrap_or(0)
        .max(9);
    let name = Col::fill(longest, longest.min(16));
    let usage = widgets::UsageCols::new(area.width, true);
    let layout = |medium: bool, wide: bool, at_min: bool| {
        let mut c = vec![name];
        if medium {
            let share = Col::bar(SHARE.0, SHARE.1, SHARE.2);
            c.push(if at_min { share.at_min() } else { share });
        }
        c.push(Col::fixed(via_w));
        if wide {
            c.extend([Col::fixed(REQS_W), Col::fixed(HIT_W)]);
        }
        c.push(Col::fixed(LAST_W));
        c.extend(usage.cols());
        c
    };
    let medium = widgets::fits(area.width, &layout(true, false, true));
    let wide = medium && widgets::fits(area.width, &layout(true, true, false));
    let ws = widgets::fit_cols(area.width, &layout(medium, wide, false));
    let name_w = ws[0] as usize;
    let share_w = if medium { ws[1] as usize } else { 0 };
    let rows: Vec<Row> = lines
        .iter()
        .map(|l| {
            let m = &data.models[l.model];
            let (r, sub): (&UsageRow, bool) = match l.via {
                Some(j) => (&m.via[j].1, true),
                None => (&m.total, false),
            };
            let name = if sub {
                left_styled("  └", theme::muted())
            } else if m.model.is_empty() {
                left_styled("(unknown)", theme::muted())
            } else {
                Cell::from(fmt::trunc(&m.model, name_w))
            };
            let share = if total > 0.0 {
                r.cost.total() / total
            } else {
                0.0
            };
            let mut cells = vec![name];
            if medium {
                let style = if sub { theme::muted() } else { theme::accent() };
                cells.push(Cell::from(Line::from(hbar(share, share_w, style))));
            }
            let via: Vec<Provider> = match l.via {
                Some(j) => vec![m.via[j].0],
                None if m.via.len() == 1 => vec![m.via[0].0],
                // Named on their own lines below.
                None => Vec::new(),
            };
            cells.push(if via.is_empty() {
                left_styled(format!("{} providers", m.via.len()), theme::muted())
            } else {
                Cell::from(Line::from(via_spans(&via)))
            });
            if wide {
                cells.push(right_styled(
                    fmt::group_thousands(r.requests),
                    theme::muted(),
                ));
                cells.push(right_styled(
                    fmt::pct(r.tokens.cache_hit_ratio()),
                    theme::muted(),
                ));
            }
            cells.push(right_styled(fmt::ago_short(r.last_at, now), theme::muted()));
            cells.extend(usage.cells(
                Some(r.sessions),
                Some(r.tokens.total()),
                widgets::cost_cell(&r.cost, r.unpriced_requests),
            ));
            Row::new(cells)
        })
        .collect();
    let mut hdr = vec![("model", false)];
    if medium {
        hdr.push(("share", false));
    }
    hdr.push(("via", false));
    if wide {
        hdr.extend([("requests", true), ("hit", true)]);
    }
    hdr.push(("last", true));
    hdr.extend(usage.header());
    let widths = widgets::lengths(&ws);
    let empty = rows.is_empty();
    f.render_stateful_widget(
        widgets::table(rows, widths, &hdr),
        area,
        &mut app.models.state,
    );
    if empty {
        widgets::note(
            f,
            widgets::below_header(area),
            &format!("no model usage in range {} r widens it", glyph::SEP),
        );
    }
}
