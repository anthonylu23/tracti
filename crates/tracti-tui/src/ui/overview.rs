//! Overview: plan meters (one card per account), spend over time, cost by
//! project and machine, and the latest sessions.

use super::theme::{self, Tone, ToneStyle, glyph};
use super::widgets::{self, ColumnLayout, Meter, PANEL_GAP, hbar, section};
use super::{LIVE_MINUTES, sessions};
use crate::app::App;
use crate::fmt;
use crate::worker::{AlertsData, OverviewData, PlanData, Slot};
use chrono::{DateTime, Local, Utc};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use tracti_model::{
    AllocState, AllocationStatus, Bucket, Cost, Dim, Limit, Provider, UsageRow, UsageTable,
};
pub use tracti_view::plan::forecast_label;
use tracti_view::plan::{self, limit_text, pts};
pub use tracti_view::usage::{Bar, fill_buckets};
use tracti_view::usage::{row_provider, share_pct};

/// Cards narrower than this stack instead of sitting side by side.
const CARD_MIN_BAR: usize = 20;
const CARD_MAX_BAR: usize = 40;
/// The legend beside the chart, and two share panels a row, from this
/// width; three share panels from [`THREE_COLUMNS`].
const TWO_COLUMNS: u16 = 72;
const THREE_COLUMNS: u16 = 120;
/// The chart sits beside the legend while it gets this many cells.
const CHART_MIN_W: u16 = 28;
/// Rows of the usage block (label included) when side by side.
const USAGE_H: u16 = 8;
/// Most rows a share panel lists.
const SHARE_ROWS: usize = 6;
/// Recent sessions shown when there is room (fewer when there isn't).
const RECENT_MAX: usize = 10;
/// Share bars never grow past this, so the cost stays near its bar.
const SHARE_BAR_MAX: usize = 32;
/// Names shrink before a share bar does below this.
const SHARE_BAR_MIN: usize = 8;
/// Most allocation warnings listed under the plans.
const MAX_ALERTS: usize = 2;

pub fn draw(f: &mut Frame, area: Rect, app: &mut App) {
    let now = Utc::now();
    let plans = PlanCards::build(app, area.width, now);
    // The plans get what they need, up to three fifths of the height.
    let plans_h = plans.render(
        f,
        Rect {
            height: area.height * 3 / 5,
            ..area
        },
    );
    // Sections below the plans, each while it fits, a blank line apart.
    let gap = u16::from(area.height > 14);
    let mut y = area.y + plans_h + gap;
    let mut take = |want: u16, min: u16| -> Option<Rect> {
        let room = area.bottom().saturating_sub(y);
        if room < min.max(2) {
            return None;
        }
        let r = Rect {
            y,
            height: want.min(room),
            ..area
        };
        y += r.height + gap;
        Some(r)
    };
    let Some(o) = &app.overview else {
        if let Some(a) = take(area.height, 1) {
            widgets::loading(f, a, app, Slot::Overview);
        }
        return;
    };
    let series = fill_buckets(
        &o.by_day.rows,
        o.by_day.query.from,
        now,
        o.by_day.query.bucket.unwrap_or(Bucket::Day),
        o.by_day.query.tz_offset_secs,
    );
    let cursor = app.chart_cursor.filter(|c| *c < series.len());
    let mut chart = ColumnLayout::default();
    // Beside the chart when it fits, without session counts if need be.
    let fits = |l: &[Line]| area.width >= widgets::max_width(l) as u16 + 4 + CHART_MIN_W;
    let mut legend = legend_lines(o, true);
    if !fits(&legend) {
        legend = legend_lines(o, false);
    }
    let lw = widgets::max_width(&legend) as u16;
    if fits(&legend) {
        let h = (legend.len() as u16).max(USAGE_H);
        if let Some(a) = take(h, 4) {
            let [l, _, r] = Layout::horizontal([
                Constraint::Length(lw),
                Constraint::Length(4),
                Constraint::Fill(1),
            ])
            .areas(a);
            f.render_widget(Paragraph::new(legend), l);
            chart = draw_chart(f, r, o, &series, cursor);
        }
    } else {
        if let Some(a) = take(legend.len() as u16, 2) {
            f.render_widget(Paragraph::new(legend), a);
        }
        if let Some(a) = take(USAGE_H - 1, 4) {
            chart = draw_chart(f, a, o, &series, cursor);
        }
    }
    let panels = share_panels(app, o);
    let cols = if area.width >= THREE_COLUMNS {
        3
    } else if area.width >= TWO_COLUMNS {
        2
    } else {
        1
    };
    for row in panels.chunks(cols) {
        let h = row.iter().map(SharePanel::height).max().unwrap_or(0);
        // A label and at least two rows, or nothing.
        let Some(a) = take(h, h.min(3)) else { break };
        let cw = a.width.saturating_sub((cols as u16 - 1) * PANEL_GAP) / cols as u16;
        for (i, p) in row.iter().enumerate() {
            p.render(
                f,
                Rect {
                    x: a.x + i as u16 * (cw + PANEL_GAP),
                    width: cw,
                    ..a
                },
            );
        }
    }
    let recent_n = o.recent.len().clamp(1, RECENT_MAX) as u16;
    if let Some(a) = take(recent_n + 1, 4) {
        draw_recent(f, a, app, o, now);
    }
    app.chart = chart;
    app.chart_len = series.len();
}

// ---------------------------------------------------------------- plans

/// One account's windows.
struct Card {
    title: Vec<Span<'static>>,
    cost: Option<String>,
    windows: Vec<WindowRow>,
    /// Lines under the meters, label then text: the early resets in range
    /// (`reset early  5h ×2 · weekly`).
    notes: Vec<(&'static str, Vec<Span<'static>>)>,
}

struct WindowRow {
    label: String,
    meter: Meter,
    pct: Span<'static>,
    /// `1.4× pace`, empty without a pace.
    pace: Span<'static>,
    tail: Span<'static>,
}

struct PlanCards {
    /// Shown instead of cards (loading, no readings).
    empty: Option<&'static str>,
    /// The server predates forecasts: meters without pace.
    legacy: bool,
    cards: Vec<Card>,
    /// Label, pace and tail widths, shared so every card lines up.
    widths: (usize, usize, usize),
    alerts: Vec<Line<'static>>,
    cols: usize,
}

impl PlanCards {
    fn build(app: &App, width: u16, now: DateTime<Utc>) -> PlanCards {
        let alerts = app
            .alerts
            .as_ref()
            .map(|a| alert_lines(app, a, width))
            .unwrap_or_default();
        let Some(p) = app.plan.as_ref() else {
            let empty = if app.is_pending(Slot::Plan) {
                "loading…"
            } else {
                "no data"
            };
            return PlanCards {
                empty: Some(empty),
                legacy: false,
                cards: Vec::new(),
                widths: (0, 0, 0),
                alerts,
                cols: 1,
            };
        };
        let cards = cards(app, p, now);
        if cards.is_empty() {
            return PlanCards {
                empty: Some("no plan readings yet"),
                legacy: p.legacy,
                cards,
                widths: (0, 0, 0),
                alerts,
                cols: 1,
            };
        }
        let all = || cards.iter().flat_map(|c| &c.windows);
        let widths = (
            all()
                .map(|w| w.label.chars().count())
                .max()
                .unwrap_or(0)
                .max(6),
            all()
                .map(|w| w.pace.content.chars().count())
                .max()
                .unwrap_or(0),
            all()
                .map(|w| w.tail.content.chars().count())
                .max()
                .unwrap_or(0),
        );
        // As many columns as fit cards with a usable bar, at most three.
        let need = (fixed_width(widths) + CARD_MIN_BAR) as u16;
        let mut cols = cards.len().clamp(1, 3);
        while cols > 1 && cols as u16 * need + (cols as u16 - 1) * PANEL_GAP > width {
            cols -= 1;
        }
        PlanCards {
            empty: None,
            legacy: p.legacy,
            cards,
            widths,
            alerts,
            cols,
        }
    }

    /// The cards in columns, top to bottom: each card goes to the
    /// shortest column so far (the leftmost on a tie), so a short card
    /// never leaves a hole beside a tall one.
    fn columns(&self) -> Vec<Vec<&Card>> {
        let mut cols: Vec<Vec<&Card>> = vec![Vec::new(); self.cols];
        let mut heights = vec![0u16; self.cols];
        for card in &self.cards {
            let i = (0..self.cols).min_by_key(|i| heights[*i]).unwrap_or(0);
            heights[i] += card.height() + u16::from(!cols[i].is_empty());
            cols[i].push(card);
        }
        cols
    }

    /// Rows the section takes with `gap` blank lines between cards.
    fn height(&self, gap: u16) -> u16 {
        let body = if self.empty.is_some() {
            1
        } else {
            self.columns()
                .iter()
                .map(|c| {
                    c.iter().map(|k| k.height()).sum::<u16>()
                        + c.len().saturating_sub(1) as u16 * gap
                })
                .max()
                .unwrap_or(0)
        };
        let alerts = self.alerts.len() as u16;
        1 + body + if alerts > 0 { alerts + 1 } else { 0 }
    }

    /// Draws within `area` and returns the rows used. Cards are drawn
    /// whole or not at all: when they don't all fit, the blank lines
    /// between them go first, then the cards that don't fit (counted in
    /// the label's aside).
    fn render(&self, f: &mut Frame, area: Rect) -> u16 {
        if area.height == 0 {
            return 0;
        }
        let gap = u16::from(self.height(1) <= area.height);
        let bottom = area.bottom();
        let mut used = area.y + 1;
        let mut hidden = 0;
        if let Some(e) = self.empty
            && used < bottom
        {
            widgets::note(
                f,
                Rect {
                    y: used,
                    height: 1,
                    ..area
                },
                e,
            );
            used += 1;
        }
        let cw = area
            .width
            .saturating_sub((self.cols as u16 - 1) * PANEL_GAP)
            / self.cols as u16;
        for (i, col) in self.columns().into_iter().enumerate() {
            let x = area.x + i as u16 * (cw + PANEL_GAP);
            let mut y = area.y + 1;
            for (k, card) in col.iter().enumerate() {
                if k > 0 {
                    y += gap;
                }
                let h = card.height();
                if y + h > bottom {
                    hidden += col.len() - k;
                    break;
                }
                let rect = Rect {
                    x,
                    y,
                    width: cw,
                    height: h,
                };
                f.render_widget(Paragraph::new(card.lines(cw as usize, self.widths)), rect);
                y += h;
                used = used.max(y);
            }
        }
        let mut aside = self.legacy.then(|| "no pace from this server".to_string());
        if hidden > 0 {
            aside = Some(format!("{} {hidden} more", glyph::MORE));
        }
        f.render_widget(
            Paragraph::new(section("plans", aside)),
            Rect { height: 1, ..area },
        );
        let alerts = self.alerts.len() as u16;
        if alerts > 0 && used + 1 < bottom {
            let rect = Rect {
                y: used + 1,
                height: alerts.min(bottom - used - 1),
                ..area
            };
            f.render_widget(Paragraph::new(self.alerts.clone()), rect);
            used = rect.bottom();
        }
        used - area.y
    }
}

/// Everything in a card row but the bar: label, pct, pace, tail, gaps.
fn fixed_width((lw, mw, tw): (usize, usize, usize)) -> usize {
    lw + 1 + 1 + 4 + if mw > 0 { mw + 2 } else { 0 } + 2 + tw
}

impl Card {
    fn height(&self) -> u16 {
        (1 + self.windows.len() + self.notes.len()) as u16
    }

    fn lines(&self, width: usize, widths: (usize, usize, usize)) -> Vec<Line<'static>> {
        let bar = width
            .saturating_sub(fixed_width(widths))
            .clamp(4, CARD_MAX_BAR);
        let (lw, mw, tw) = widths;
        let mut title = self.title.clone();
        if let Some(c) = &self.cost {
            let content = lw + 1 + bar + 1 + 4 + if mw > 0 { mw + 2 } else { 0 } + 2 + tw;
            let pad = content.saturating_sub(widgets::spans_width(&title) + c.chars().count());
            title.push(Span::raw(" ".repeat(pad.max(2))));
            title.push(Span::styled(c.clone(), theme::muted()));
        }
        let mut out = vec![Line::from(title)];
        for w in &self.windows {
            let mut spans = vec![Span::styled(format!("{:<lw$} ", w.label), theme::muted())];
            spans.extend(w.meter.spans(bar));
            spans.push(Span::raw(" "));
            spans.push(w.pct.clone());
            if mw > 0 {
                let pad = mw.saturating_sub(w.pace.content.chars().count());
                spans.push(Span::raw("  "));
                spans.push(w.pace.clone());
                spans.push(Span::raw(" ".repeat(pad)));
            }
            spans.push(Span::raw("  "));
            spans.push(w.tail.clone());
            out.push(Line::from(spans));
        }
        for (label, text) in &self.notes {
            let mut spans = vec![Span::styled(format!("{label:<lw$}  "), theme::muted())];
            spans.extend(text.iter().cloned());
            out.push(Line::from(spans));
        }
        out
    }
}

/// The plan cards (`tracti_view::plan`) as styled lines.
fn cards(app: &App, p: &PlanData, now: DateTime<Utc>) -> Vec<Card> {
    let usage = app
        .overview
        .as_ref()
        .map_or(&[][..], |o| &o.by_account.rows[..]);
    let accounts = app.header.as_ref().map_or(&[][..], |h| &h.accounts[..]);
    plan::cards(p, usage, accounts, now)
        .into_iter()
        .map(|c| {
            let mut title = vec![Span::styled(c.name, theme::strong())];
            if let Some(plan) = c.plan {
                title.push(Span::styled(format!(" {plan}"), theme::muted()));
            }
            if let Some(id) = c.short_id {
                title.push(Span::styled(format!(" {id}"), theme::muted()));
            }
            // Usage without meters: a one-line card.
            if !c.metered {
                title.push(Span::styled(
                    format!(" {} no plan meters", glyph::SEP),
                    theme::muted(),
                ));
            }
            // Windows not started say nothing: left out, and a card with
            // only those says `idle`.
            let all_idle = !c.windows.is_empty() && c.windows.iter().all(|w| w.idle);
            if all_idle {
                title.push(Span::styled(
                    format!(" {} idle", glyph::SEP),
                    theme::muted(),
                ));
            }
            let mut notes = Vec::new();
            if let Some(change) = c.change {
                notes.push(("plan changed", vec![Span::styled(change, theme::muted())]));
            }
            if !c.early.is_empty() {
                let mut spans = Vec::new();
                for (i, e) in c.early.into_iter().enumerate() {
                    if i > 0 {
                        spans.push(Span::styled(format!(" {} ", glyph::SEP), theme::muted()));
                    }
                    spans.push(Span::styled(e.label, theme::muted()));
                    if e.count > 1 {
                        spans.push(Span::raw(format!(" ×{}", e.count)));
                    }
                }
                notes.push(("reset early", spans));
            }
            Card {
                title,
                cost: c.cost,
                windows: c
                    .windows
                    .into_iter()
                    .filter(|w| !w.idle)
                    .map(window_row)
                    .collect(),
                notes,
            }
        })
        .collect()
}

fn window_row(w: plan::WindowRow) -> WindowRow {
    let pace = match w.pace {
        Some((text, ahead)) => {
            Span::styled(text, if ahead { theme::warn() } else { theme::muted() })
        }
        None => Span::raw(""),
    };
    let pct_style = match w.pct_tone {
        Tone::Faint => theme::muted(),
        Tone::Normal => theme::strong(),
        t => t.style().add_modifier(ratatui::style::Modifier::BOLD),
    };
    WindowRow {
        label: w.label,
        meter: Meter {
            used: w.used,
            tone: w.tone,
        },
        pct: Span::styled(format!("{:>4}", w.pct), pct_style),
        pace,
        tail: Span::styled(w.tail.0, w.tail.1.style()),
    }
}

/// `▲ codex Plus  weekly 160% of 100%`, one per allocation in trouble.
fn alert_lines(app: &App, a: &AlertsData, width: u16) -> Vec<Line<'static>> {
    let warnings = a.warnings();
    let mut out: Vec<Line> = warnings
        .iter()
        .take(MAX_ALERTS)
        .map(|s| alert_line(app, s, width))
        .collect();
    if warnings.len() > MAX_ALERTS {
        out.push(Line::from(Span::styled(
            format!(
                "  {} {} more in the tree",
                glyph::MORE,
                warnings.len() - MAX_ALERTS
            ),
            theme::muted(),
        )));
    }
    out
}

fn alert_line(app: &App, s: &AllocationStatus, width: u16) -> Line<'static> {
    let style = match s.state {
        AllocState::Over => theme::danger(),
        _ => theme::warn(),
    };
    let used = match s.allocation.limit {
        Limit::Usd(_) => fmt::usd(s.used_usd),
        Limit::Percent(_) => s.used_percent.map_or_else(|| "?".into(), pts),
    };
    let name = s.labeled_node(app.filter_label(&s.allocation.node));
    let text = format!(
        "{} of {} {} allocation{}",
        used,
        limit_text(&s.allocation.limit),
        s.allocation.window.label(),
        s.fraction
            .map(|f| format!(" ({:.0}%)", f * 100.0))
            .unwrap_or_default(),
    );
    let room = (width as usize).saturating_sub(name.chars().count() + 4);
    Line::from(vec![
        Span::styled(format!("{} ", glyph::ALERT), style),
        Span::styled(name, theme::strong()),
        Span::raw("  "),
        Span::styled(fmt::trunc(&text, room), style),
    ])
}

// ---------------------------------------------------------------- usage

/// `USAGE`, then one line per provider: dot, name, sessions (with
/// `sessions`), tokens, share of tokens, cost.
fn legend_lines(o: &OverviewData, sessions: bool) -> Vec<Line<'static>> {
    let t = &o.by_provider;
    let total_tok = t.total.tokens.total();
    let with_sessions = t.rows.iter().any(|r| r.sessions > 0);
    let per_row = sessions && with_sessions;
    // The totals are in the header.
    let head = vec![Span::styled("USAGE", theme::label())];
    let mut out = vec![Line::from(head)];
    let rows: Vec<(Provider, &UsageRow)> = Provider::ALL
        .iter()
        .filter_map(|p| Some((*p, t.rows.iter().find(|r| row_provider(r) == Some(*p))?)))
        .filter(|(_, r)| r.requests > 0)
        .collect();
    if rows.is_empty() {
        out.push(Line::from(Span::styled(
            "no usage in range",
            theme::muted(),
        )));
    }
    let name_w = rows
        .iter()
        .map(|(p, _)| p.as_str().len())
        .max()
        .unwrap_or(0);
    for (p, r) in rows {
        let frac = if total_tok > 0 {
            r.tokens.total() as f64 / total_tok as f64
        } else {
            0.0
        };
        let mut spans = vec![
            theme::provider_dot(p),
            Span::raw(format!("{:<name_w$}", p.as_str())),
        ];
        if per_row {
            spans.push(Span::styled(
                format!("{:>5} sess", r.sessions),
                theme::muted(),
            ));
        }
        spans.push(Span::raw(format!("{:>8}", fmt::tokens(r.tokens.total()))));
        spans.push(Span::styled(
            format!("{:>7}", share_pct(frac)),
            theme::muted(),
        ));
        spans.push(Span::styled(
            format!("{:>10}", fmt::cost_flagged(&r.cost, r.unpriced_requests)),
            theme::strong(),
        ));
        out.push(Line::from(spans));
    }
    out
}

/// The stacked token chart with its label line: the peak, or the bucket
/// under the cursor (hover or ←/→) with each provider's tokens and cost.
fn draw_chart(
    f: &mut Frame,
    area: Rect,
    o: &OverviewData,
    series: &[Bar],
    cursor: Option<usize>,
) -> ColumnLayout {
    if area.height == 0 {
        return ColumnLayout::default();
    }
    let bucket = o.by_day.query.bucket.unwrap_or(Bucket::Day);
    let title = match bucket {
        Bucket::Hour => "tokens per hour",
        Bucket::Day => "daily tokens",
        Bucket::Week => "weekly tokens",
    };
    let label = || Span::styled(title.to_uppercase(), theme::label());
    let head = match cursor.and_then(|c| series.get(c)) {
        // The bucket under the cursor, shortened until it fits: without
        // the title, then a short date and no cost.
        Some((t, parts)) => {
            let l = t.with_timezone(&Local);
            let (long, short) = match bucket {
                Bucket::Hour => (l.format("%a %H:00"), l.format("%H:00")),
                Bucket::Day => (l.format("%a %b %d"), l.format("%b %d")),
                Bucket::Week => (l.format("week of %b %d"), l.format("wk %b %d")),
            };
            let cost: f64 = parts.iter().map(|p| p.2).sum();
            let readout = |when: String, with_cost: bool| {
                let mut v = vec![Span::styled(when, theme::strong())];
                for (p, tok, _) in parts.iter().filter(|p| p.1 > 0) {
                    v.push(Span::raw("  "));
                    v.push(theme::provider_dot(*p));
                    v.push(Span::raw(fmt::tokens(*tok)));
                }
                if with_cost {
                    v.push(Span::styled(
                        format!("  {} {}", glyph::SEP, fmt::usd(cost)),
                        theme::muted(),
                    ));
                }
                v
            };
            let mut titled = vec![label(), Span::raw("  ")];
            titled.extend(readout(long.to_string(), true));
            [
                titled,
                readout(long.to_string(), true),
                readout(short.to_string(), true),
                readout(short.to_string(), false),
            ]
            .into_iter()
            .find(|v| widgets::spans_width(v) <= area.width as usize)
            .unwrap_or_else(|| {
                // Too narrow for the split: the total.
                let tok: u64 = parts.iter().map(|p| p.1).sum();
                vec![
                    Span::styled(short.to_string(), theme::strong()),
                    Span::raw(format!("  {}", fmt::tokens(tok))),
                    Span::styled(
                        format!("  {} {}", glyph::SEP, fmt::usd(cost)),
                        theme::muted(),
                    ),
                ]
            })
        }
        None => {
            let mut head = vec![label()];
            let peak = series
                .iter()
                .map(|(_, ps)| ps.iter().map(|p| p.1).sum::<u64>())
                .max()
                .unwrap_or(0);
            if peak > 0 {
                head.push(Span::styled(
                    format!("  peak {}", fmt::tokens(peak)),
                    theme::muted(),
                ));
            }
            head
        }
    };
    f.render_widget(Paragraph::new(Line::from(head)), area);
    let body = Rect {
        y: area.y + 1,
        height: area.height.saturating_sub(1),
        ..area
    };
    if series.iter().all(|(_, ps)| ps.iter().all(|p| p.1 == 0)) {
        widgets::note(f, body, "no usage in range");
        return ColumnLayout::default();
    }
    let data: Vec<widgets::StackedColumn> = series
        .iter()
        .map(|(t, ps)| {
            (
                *t,
                ps.iter()
                    .map(|(p, tok, _)| (theme::provider_color(*p), *tok as f64))
                    .collect(),
            )
        })
        .collect();
    widgets::stacked_columns(f.buffer_mut(), body, &data, bucket, cursor)
}

// ---------------------------------------------------------------- shares

/// One row of a share panel.
struct Share {
    name: String,
    cost: Cost,
    /// Muted name (`no project`).
    quiet: bool,
    /// The misc estimate: muted, light bar, `~`.
    misc: bool,
}

/// `PROJECTS` and its rows: each row's share of the panel's total cost.
struct SharePanel {
    title: &'static str,
    rows: Vec<Share>,
}

impl SharePanel {
    fn from_table(app: &App, title: &'static str, t: &UsageTable, d: Dim) -> SharePanel {
        let rows = t
            .rows
            .iter()
            .filter(|r| r.cost.total() > 0.0)
            .map(|r| {
                let v = r.key.get(&d).map_or("", String::as_str);
                Share {
                    name: app.dim_value(d, v),
                    cost: r.cost,
                    quiet: d == Dim::Project && v == "unassigned",
                    misc: false,
                }
            })
            .collect();
        SharePanel { title, rows }
    }

    fn with_misc(mut self, usd: Option<f64>) -> SharePanel {
        if let Some(v) = usd.filter(|v| *v > 0.0) {
            self.rows.push(Share {
                name: "misc".into(),
                cost: Cost {
                    other: v,
                    estimated: true,
                    ..Default::default()
                },
                quiet: true,
                misc: true,
            });
        }
        self
    }

    fn height(&self) -> u16 {
        1 + self.rows.len().clamp(1, SHARE_ROWS) as u16
    }

    fn render(&self, f: &mut Frame, area: Rect) {
        if area.height == 0 {
            return;
        }
        let total: f64 = self.rows.iter().map(|r| r.cost.total()).sum();
        let mut lines = vec![section(self.title, None)];
        if self.rows.is_empty() {
            lines.push(Line::from(Span::styled(
                "no usage in range",
                theme::muted(),
            )));
        }
        // Misc stays visible; the rest fold into `… n more` past the room.
        let room = (area.height.saturating_sub(1) as usize).min(SHARE_ROWS);
        let (local, misc): (Vec<&Share>, Vec<&Share>) = self.rows.iter().partition(|r| !r.misc);
        let fit = room.saturating_sub(misc.len());
        let (shown, rest) = if local.len() > fit {
            local.split_at(fit.saturating_sub(1))
        } else {
            (&local[..], &[][..])
        };
        let w = area.width as usize;
        const PCT_W: usize = 6;
        const COST_W: usize = 9;
        // Names whole while the bar keeps a few cells, else a third.
        let figures = 2 + 1 + PCT_W + COST_W;
        let name_w = shown
            .iter()
            .chain(&misc)
            .map(|r| r.name.chars().count())
            .max()
            .unwrap_or(0)
            .clamp(
                4,
                (w / 3)
                    .max(w.saturating_sub(figures + SHARE_BAR_MIN))
                    .max(4),
            );
        let bar_w = w
            .saturating_sub(name_w + 2 + 1 + PCT_W + COST_W)
            .min(SHARE_BAR_MAX);
        let frac = |c: f64| if total > 0.0 { c / total } else { 0.0 };
        let row = |r: &Share| -> Line<'static> {
            let f = frac(r.cost.total());
            let (bar, pct) = if r.misc {
                (widgets::light_bar(f, bar_w), format!("~{}", share_pct(f)))
            } else {
                (hbar(f, bar_w, theme::accent()), share_pct(f))
            };
            let name_style = if r.quiet {
                theme::muted()
            } else {
                theme::text()
            };
            Line::from(vec![
                Span::styled(
                    format!("{:<name_w$}  ", fmt::trunc(&r.name, name_w)),
                    name_style,
                ),
                bar,
                Span::styled(format!("{pct:>PCT_W$}"), theme::muted()),
                Span::styled(
                    format!("{:>COST_W$}", fmt::cost(&r.cost)),
                    if r.misc {
                        theme::muted()
                    } else {
                        theme::strong()
                    },
                ),
            ])
        };
        lines.extend(shown.iter().map(|r| row(r)));
        if !rest.is_empty() {
            let more: f64 = rest.iter().map(|r| r.cost.total()).sum();
            let label = format!("{} {} more", glyph::MORE, rest.len());
            lines.push(Line::from(vec![
                Span::styled(
                    format!("{label:<0$}", name_w + 2 + bar_w + PCT_W),
                    theme::muted(),
                ),
                Span::styled(format!("{:>COST_W$}", fmt::usd(more)), theme::muted()),
            ]));
        }
        lines.extend(misc.iter().map(|r| row(r)));
        f.render_widget(Paragraph::new(lines), area);
    }
}

/// Projects and machines (each with misc as its own share), then models.
fn share_panels(app: &App, o: &OverviewData) -> Vec<SharePanel> {
    vec![
        SharePanel::from_table(app, "projects", &o.by_project, Dim::Project).with_misc(o.misc_usd),
        SharePanel::from_table(app, "machines", &o.by_machine, Dim::Machine).with_misc(o.misc_usd),
        SharePanel::from_table(app, "models", &o.by_model, Dim::Model),
    ]
}

// ---------------------------------------------------------------- recent

/// The latest sessions, one aligned line each: live dot, age, provider,
/// project, machine, title, cost. Provider and machine show only when the
/// list has more than one; when the line is narrow the title shrinks
/// first, then the machine goes, then the provider shortens to two letters.
fn draw_recent(f: &mut Frame, area: Rect, app: &App, o: &OverviewData, now: DateTime<Utc>) {
    if area.height == 0 {
        return;
    }
    let live = o.live_sessions;
    let aside = (live > 0).then(|| format!("{live} live"));
    let mut lines = vec![section("recent", aside)];
    if o.recent.is_empty() {
        lines.push(Line::from(Span::styled("none in range", theme::muted())));
    }
    const COST_W: usize = 9;
    const GAP: usize = 2;
    const TITLE_MIN: usize = 12;
    const PROJECT_MAX: usize = 24;
    const MACHINE_MAX: usize = 14;
    let n = (area.height.saturating_sub(1) as usize).min(RECENT_MAX);
    let shown = &o.recent[..n.min(o.recent.len())];
    let rows: Vec<_> = shown
        .iter()
        .map(|s| {
            let project = app.project_name(s.project_id.as_deref().unwrap_or("unassigned"));
            (s, project)
        })
        .collect();
    let distinct = |f: &dyn Fn(&tracti_model::Session) -> String| {
        shown
            .iter()
            .map(f)
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    };
    let max_w =
        |f: &dyn Fn(&tracti_model::Session) -> usize| shown.iter().map(f).max().unwrap_or(0);
    let mut prov_w = if distinct(&|s| s.provider.to_string()) > 1 {
        max_w(&|s| s.provider.short().len())
    } else {
        0
    };
    let mut mach_w = if distinct(&|s| s.machine.clone()) > 1 {
        max_w(&|s| fmt::short_machine(&s.machine).chars().count()).min(MACHINE_MAX)
    } else {
        0
    };
    let proj_want = rows
        .iter()
        .map(|(_, p)| p.chars().count())
        .max()
        .unwrap_or(0)
        .min(PROJECT_MAX);
    // Room between the age and the cost.
    let rest = (area.width as usize).saturating_sub(2 + 4 + GAP + COST_W);
    let col = |w: usize| if w > 0 { w + GAP } else { 0 };
    let others = |p: usize, m: usize| col(p) + col(m);
    if others(prov_w, mach_w) + col(proj_want) + TITLE_MIN > rest {
        mach_w = 0;
    }
    if prov_w > 0 && others(prov_w, mach_w) + col(proj_want) + TITLE_MIN > rest {
        prov_w = 2;
    }
    let proj_w = proj_want.min(rest.saturating_sub(others(prov_w, mach_w) + GAP));
    let title_w = rest.saturating_sub(others(prov_w, mach_w) + col(proj_w));
    let pad = |t: String, w: usize| {
        let n = t.chars().count();
        t + &" ".repeat(w.saturating_sub(n))
    };
    for (s, project) in &rows {
        let is_live = s
            .last_at
            .is_some_and(|t| now - t <= chrono::Duration::minutes(LIVE_MINUTES));
        let mut spans = vec![
            widgets::live_dot(is_live),
            Span::styled(
                format!("{:<4}", fmt::ago_short(s.last_at, now)),
                theme::muted(),
            ),
            Span::raw(" ".repeat(GAP)),
        ];
        let mut used = 0;
        if prov_w > 0 {
            let label = if prov_w >= s.provider.short().len() {
                s.provider.short()
            } else {
                s.provider.abbr()
            };
            spans.push(Span::styled(
                pad(label.to_string(), prov_w + GAP),
                theme::provider(s.provider),
            ));
            used += prov_w + GAP;
        }
        let project_style = if fmt::is_path_name(project) || s.project_id.is_none() {
            theme::muted()
        } else {
            theme::text()
        };
        spans.push(Span::styled(
            pad(fmt::trunc_project(project, proj_w), col(proj_w)),
            project_style,
        ));
        used += col(proj_w);
        if mach_w > 0 {
            spans.push(Span::styled(
                pad(
                    fmt::trunc(fmt::short_machine(&s.machine), mach_w),
                    mach_w + GAP,
                ),
                theme::muted(),
            ));
            used += mach_w + GAP;
        }
        let title = sessions::session_title(s);
        spans.push(Span::styled(
            pad(fmt::trunc(&title, title_w), title_w),
            theme::muted(),
        ));
        used += title_w;
        spans.push(Span::raw(" ".repeat(rest.saturating_sub(used))));
        spans.push(Span::styled(
            format!("{:>COST_W$}", fmt::cost(&s.cost)),
            theme::strong(),
        ));
        lines.push(Line::from(spans));
    }
    f.render_widget(Paragraph::new(lines), area);
}
