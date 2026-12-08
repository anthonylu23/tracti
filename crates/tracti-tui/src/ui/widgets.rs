//! Shared components: section labels, meters, bars, the column chart,
//! table helpers. Every view builds from these so the look stays one
//! system; `docs/dev/ui.md` describes each.

use super::theme::{self, Tone, ToneStyle, glyph};
use crate::app::App;
use crate::worker::Slot;
use chrono::{DateTime, Utc};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row, Table};
use tracti_model::Bucket;

/// A section label: `PLANS` with an optional muted aside.
pub fn section(title: &str, aside: Option<String>) -> Line<'static> {
    let mut spans = vec![Span::styled(title.to_uppercase(), theme::label())];
    if let Some(a) = aside.filter(|a| !a.is_empty()) {
        spans.push(Span::styled(format!("  {a}"), theme::muted()));
    }
    Line::from(spans)
}

/// A heading naming one thing (a session, a project): the name strong,
/// an optional muted aside. Unlike [`section`], never uppercased.
pub fn title(name: &str, aside: Option<String>) -> Line<'static> {
    let mut spans = vec![Span::styled(name.to_string(), theme::strong())];
    if let Some(a) = aside.filter(|a| !a.is_empty()) {
        spans.push(Span::styled(format!("  {a}"), theme::muted()));
    }
    Line::from(spans)
}

/// Placeholder text for an empty or loading area.
pub fn note(f: &mut Frame, area: Rect, text: &str) {
    f.render_widget(
        Paragraph::new(Span::styled(text.to_string(), theme::muted())),
        area,
    );
}

/// `loading…` while a slot's request is out, else `no data`.
pub fn loading(f: &mut Frame, area: Rect, app: &App, slot: Slot) {
    let text = if app.is_pending(slot) {
        "loading…"
    } else {
        "no data"
    };
    note(f, area, text);
}

/// One row below `area`'s top (under a table header).
pub fn below_header(area: Rect) -> Rect {
    Rect {
        y: area.y + 1,
        height: area.height.saturating_sub(1).min(1),
        ..area
    }
}

pub fn spans_width(spans: &[Span]) -> usize {
    spans.iter().map(|s| s.content.chars().count()).sum()
}

/// A horizontal bar of `frac` (0–1) of `width` cells, eighth-cell
/// precise, padded with spaces. Any non-zero share gets at least a sliver.
pub fn hbar(frac: f64, width: usize, style: Style) -> Span<'static> {
    let eighths = (frac.clamp(0.0, 1.0) * width as f64 * 8.0).round() as usize;
    let eighths = if frac > 0.0 { eighths.max(1) } else { 0 };
    let full = eighths / 8;
    let part = eighths % 8;
    let mut s = glyph::H_EIGHTHS[8].repeat(full);
    s.push_str(glyph::H_EIGHTHS[part]);
    let pad = width.saturating_sub(full + usize::from(part > 0));
    s.push_str(&" ".repeat(pad));
    Span::styled(s, style)
}

/// A plan meter: `used` percent filled on a light track.
pub struct Meter {
    pub used: f64,
    pub tone: Tone,
}

impl Meter {
    pub fn spans(&self, width: usize) -> Vec<Span<'static>> {
        if width == 0 {
            return Vec::new();
        }
        let used = ((self.used / 100.0).clamp(0.0, 1.0) * width as f64).round() as usize;
        // A visible sliver for any use at all.
        let used = if self.used >= 0.5 { used.max(1) } else { used };
        let mut out = Vec::new();
        if used > 0 {
            out.push(Span::styled(
                glyph::METER_FILL.repeat(used),
                self.tone.style(),
            ));
        }
        if width > used {
            out.push(Span::styled(
                glyph::METER_TRACK.repeat(width - used),
                theme::muted(),
            ));
        }
        out
    }
}

/// Widest line, in cells.
pub fn max_width(lines: &[Line]) -> usize {
    lines
        .iter()
        .map(|l| spans_width(&l.spans))
        .max()
        .unwrap_or(0)
}

/// A bar of `frac` in a light shade, muted: an estimate beside measured
/// bars. Whole cells; any non-zero share gets one.
pub fn light_bar(frac: f64, width: usize) -> Span<'static> {
    let n = (frac.clamp(0.0, 1.0) * width as f64).round() as usize;
    let n = if frac > 0.0 { n.max(1) } else { 0 }.min(width);
    Span::styled(
        format!("{}{}", glyph::LIGHT.repeat(n), " ".repeat(width - n)),
        theme::muted(),
    )
}

/// Where a column chart put its data, for hit tests (hover) and cursor
/// moves: `shown` columns of `slot` cells from `area.x`, the first being
/// data index `first`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ColumnLayout {
    pub area: Rect,
    pub first: usize,
    pub shown: usize,
    pub slot: u16,
}

impl ColumnLayout {
    /// The latest columns that fit `area`, as wide as it allows so the
    /// chart spans it: one cell gap between columns once there is room.
    pub fn new(area: Rect, n: usize) -> ColumnLayout {
        let shown = n.min(area.width as usize);
        let slot = (area.width as usize)
            .checked_div(shown)
            .map_or(1, |w| w.max(1) as u16);
        ColumnLayout {
            area,
            first: n - shown,
            shown,
            slot,
        }
    }

    /// The data index under a cell, if any.
    pub fn index_at(&self, x: u16, y: u16) -> Option<usize> {
        let a = self.area;
        if y < a.y || y >= a.bottom() || x < a.x {
            return None;
        }
        let i = ((x - a.x) / self.slot) as usize;
        (i < self.shown).then_some(self.first + i)
    }

    fn bar_w(&self) -> u16 {
        if self.slot >= 2 { self.slot - 1 } else { 1 }
    }
}

/// One column of [`stacked_columns`]: its bucket and colored parts.
pub type StackedColumn = (DateTime<Utc>, Vec<(Color, f64)>);

/// Stacked vertical columns, eighth-cell precise: each column's parts in
/// order, bottom up, each in its color. Where two parts meet inside a
/// cell the glyph's foreground is the lower part and its background the
/// upper. Any non-zero part gets at least an eighth. X labels on the last
/// row; the `cursor` column's label is drawn reversed.
pub fn stacked_columns(
    buf: &mut Buffer,
    area: Rect,
    data: &[StackedColumn],
    bucket: Bucket,
    cursor: Option<usize>,
) -> ColumnLayout {
    if area.height < 2 || area.width < 4 || data.is_empty() {
        return ColumnLayout::default();
    }
    let chart_h = area.height - 1;
    let lay = ColumnLayout::new(area, data.len());
    let shown = &data[lay.first..];
    let max = shown
        .iter()
        .map(|(_, parts)| parts.iter().map(|p| p.1).sum::<f64>())
        .fold(0.0, f64::max);
    let full = chart_h as u32 * 8;
    for (i, (_, parts)) in shown.iter().enumerate() {
        // Segment ends in eighths, bottom up.
        let mut segs: Vec<(Color, u32, u32)> = Vec::new();
        let (mut cum, mut end) = (0.0, 0u32);
        for (color, v) in parts {
            if *v <= 0.0 || max <= 0.0 {
                continue;
            }
            cum += v;
            let start = end;
            end = (((cum / max) * full as f64).round() as u32)
                .max(start + 1)
                .min(full);
            if end > start {
                segs.push((*color, start, end));
            }
        }
        let at = |e: u32| segs.iter().find(|s| s.1 <= e && e < s.2);
        let x0 = area.x + i as u16 * lay.slot;
        for row in 0..chart_h {
            let base = row as u32 * 8;
            let Some(&(lower, _, lower_end)) = at(base) else {
                continue;
            };
            let level = (lower_end - base).min(8) as usize;
            let mut style = Style::new().fg(lower);
            if level < 8
                && let Some(&(upper, _, _)) = at(base + level as u32)
            {
                style = style.bg(upper);
            }
            let y = area.y + chart_h - 1 - row;
            for dx in 0..lay.bar_w() {
                if x0 + dx < area.right() {
                    buf[(x0 + dx, y)]
                        .set_symbol(glyph::V_EIGHTHS[level])
                        .set_style(style);
                }
            }
        }
    }
    // Labels: every column when they fit, else every few, never overlapping.
    let y = area.y + chart_h;
    let label = |t: &DateTime<Utc>| -> String {
        let l = t.with_timezone(&chrono::Local);
        match bucket {
            Bucket::Hour => l.format("%H").to_string(),
            _ => l.format("%d").to_string(),
        }
    };
    let n = shown.len();
    let every = 3usize.div_ceil(lay.slot as usize).max(1);
    // Under the middle of its column (columns are wide when few).
    let label_x = |i: usize| area.x + i as u16 * lay.slot + lay.bar_w().saturating_sub(2) / 2;
    for (i, (t, _)) in shown.iter().enumerate() {
        if !(n - 1 - i).is_multiple_of(every) {
            continue;
        }
        buf.set_stringn(label_x(i), y, label(t), 2, theme::muted());
    }
    if let Some(c) = cursor.and_then(|c| c.checked_sub(lay.first))
        && c < n
    {
        let x = label_x(c);
        // Clear the neighbours' labels the reversed one would touch.
        let x_end = (x + 2).min(area.right());
        for cx in x.saturating_sub(1)..(x_end + 1).min(area.right()) {
            buf[(cx, y)].set_symbol(" ").set_style(Style::new());
        }
        buf.set_stringn(
            x,
            y,
            label(&shown[c].0),
            (area.right() - x) as usize,
            theme::selected(),
        );
    }
    ColumnLayout {
        area: Rect {
            height: chart_h + 1,
            ..area
        },
        ..lay
    }
}

/// `key  value…` with the key muted in a fixed column.
pub fn kv(key: &str, width: usize, value: Vec<Span<'static>>) -> Line<'static> {
    let mut s = vec![Span::styled(format!("{key:<width$}"), theme::muted())];
    s.extend(value);
    Line::from(s)
}

/// [`kv`] wrapped to `total` cells: the value breaks between its spans and
/// continues under itself, never under the key. A span that starts a
/// continuation line drops its leading separator (` · `) and spaces.
pub fn kv_wrapped(
    key: &str,
    width: usize,
    total: usize,
    value: Vec<Span<'static>>,
) -> Vec<Line<'static>> {
    let room = total.saturating_sub(width).max(1);
    let mut out: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut used = 0;
    for s in value {
        let w = s.content.chars().count();
        if used > 0 && used + w > room {
            let trimmed = s
                .content
                .trim_start_matches([' ', '·'])
                .trim_start()
                .to_string();
            used = trimmed.chars().count();
            out.push(vec![Span::styled(trimmed, s.style)]);
        } else {
            used += w;
            out.last_mut().expect("a line").push(s);
        }
    }
    out.into_iter()
        .enumerate()
        .map(|(i, spans)| kv(if i == 0 { key } else { "" }, width, spans))
        .collect()
}

/// A chip: ` text `, reversed when on.
pub fn chip(text: &str, on: bool) -> Span<'static> {
    Span::styled(
        format!(" {text} "),
        if on { theme::selected() } else { theme::text() },
    )
}

/// A chip whose key letter is underlined: `provider` with `p`.
pub fn key_chip(name: &str, key: char, on: bool) -> Vec<Span<'static>> {
    let base = if on {
        theme::selected()
    } else {
        theme::muted()
    };
    let i = name.find(key).unwrap_or(0);
    vec![
        Span::styled(format!(" {}", &name[..i]), base),
        Span::styled(
            name[i..i + 1].to_string(),
            base.add_modifier(Modifier::UNDERLINED | Modifier::BOLD),
        ),
        Span::styled(format!("{} ", &name[i + 1..]), base),
    ]
}

pub fn right(s: impl Into<String>) -> Cell<'static> {
    Cell::from(Line::from(s.into()).right_aligned())
}

pub fn right_styled(s: impl Into<String>, style: Style) -> Cell<'static> {
    Cell::from(Line::from(Span::styled(s.into(), style)).right_aligned())
}

pub fn left(s: impl Into<String>) -> Cell<'static> {
    Cell::from(s.into())
}

pub fn left_styled(s: impl Into<String>, style: Style) -> Cell<'static> {
    Cell::from(Span::styled(s.into(), style))
}

/// A table header: muted, right-aligned where the column is numeric.
pub fn header_row(cols: &[(&str, bool)]) -> Row<'static> {
    Row::new(cols.iter().map(|(h, r)| {
        let l = Line::from(h.to_string()).style(theme::muted());
        Cell::from(if *r { l.right_aligned() } else { l })
    }))
}

/// Space between table columns.
pub const COL_GAP: u16 = 2;

/// Space between side-by-side panels (cards, share panels, a table and
/// its detail).
pub const PANEL_GAP: u16 = 4;

/// Width of the label in a control line (`VIEW`, `GROUP`, `BY`, `FILTER`,
/// `TOTAL`), so what follows starts in one column on every tab.
pub const LABEL_W: usize = 7;

/// A control line's label, padded to [`LABEL_W`].
pub fn control_label(text: &str) -> Span<'static> {
    Span::styled(format!("{text:<LABEL_W$}"), theme::label())
}

/// One column for [`fit_cols`]: the width its content wants, the least it
/// may be truncated to, and the most it may grow to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Col {
    pub want: u16,
    pub min: u16,
    pub max: u16,
}

impl Col {
    /// Always this wide (numbers, times, the usage block).
    pub const fn fixed(w: u16) -> Col {
        Col {
            want: w,
            min: w,
            max: w,
        }
    }

    /// Text as wide as its longest value, truncated down to `min` when
    /// space is short; never wider than its content.
    pub fn text(want: u16, min: u16) -> Col {
        Col {
            want,
            min: min.min(want),
            max: want,
        }
    }

    /// The row's name: like [`Col::text`], and it takes the width the
    /// other columns leave, so the table spans its area.
    pub fn fill(want: u16, min: u16) -> Col {
        Col {
            want,
            min: min.min(want),
            max: u16::MAX,
        }
    }

    /// A bar: `want` cells, down to `min` when space is short, up to `max`
    /// when there is room.
    pub fn bar(want: u16, min: u16, max: u16) -> Col {
        Col {
            want,
            min: min.min(want),
            max: max.max(want),
        }
    }

    /// The column at its least width (to test whether it fits at all).
    pub fn at_min(self) -> Col {
        Col {
            want: self.min,
            ..self
        }
    }
}

/// Whether every column gets its `want` within `total`.
pub fn fits(total: u16, cols: &[Col]) -> bool {
    let gaps = cols.len().saturating_sub(1) * COL_GAP as usize;
    cols.iter().map(|c| c.want as usize).sum::<usize>() + gaps <= total as usize
}

/// Column widths for a table `total` cells wide, [`COL_GAP`] apart.
///
/// Every column gets its `want` when they all fit. When they don't, the
/// widest gives up a cell at a time (never going below its `min`), so long
/// values are truncated before short ones are touched. Room left over
/// grows the bars (evenly, up to their `max`), then the fill columns (the
/// row's name), so a table spans its area and its last columns (the usage
/// block) end at the right edge in every view.
pub fn fit_cols(total: u16, cols: &[Col]) -> Vec<u16> {
    let mut w: Vec<u16> = cols.iter().map(|c| c.want).collect();
    let gaps = cols.len().saturating_sub(1) * COL_GAP as usize;
    let avail = (total as usize).saturating_sub(gaps);
    let sum: usize = w.iter().map(|x| *x as usize).sum();
    if sum > avail {
        let mut over = sum - avail;
        while over > 0 {
            // The widest that can still give; the rightmost on a tie, so
            // the row's name (usually first) is the last of equals cut.
            let Some(i) = (0..cols.len())
                .filter(|i| w[*i] > cols[*i].min)
                .max_by_key(|i| (w[*i], *i))
            else {
                break;
            };
            w[i] -= 1;
            over -= 1;
        }
        return w;
    }
    let mut slack = avail - sum;
    // Bars first, a cell each in turn.
    while slack > 0 {
        let mut grew = false;
        for (x, c) in w.iter_mut().zip(cols) {
            if slack > 0 && c.max != u16::MAX && *x < c.max && c.max > c.want {
                *x += 1;
                slack -= 1;
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    // Then the fill columns, evenly.
    let fills: Vec<usize> = (0..cols.len())
        .filter(|i| cols[*i].max == u16::MAX)
        .collect();
    if !fills.is_empty() {
        let each = slack / fills.len();
        let extra = slack % fills.len();
        for (k, i) in fills.iter().enumerate() {
            w[*i] += (each + usize::from(k < extra)) as u16;
        }
    }
    w
}

/// Columns as table constraints.
pub fn lengths(widths: &[u16]) -> Vec<Constraint> {
    widths.iter().map(|w| Constraint::Length(*w)).collect()
}

/// Cells in a string (for column wants).
pub fn cells(s: &str) -> u16 {
    s.chars().count().min(u16::MAX as usize) as u16
}

/// A table and a detail panel beside it, [`PANEL_GAP`] apart: the table
/// gets `table_pct` percent.
pub fn beside(area: Rect, table_pct: u16) -> (Rect, Rect) {
    let tw = (area.width.saturating_sub(PANEL_GAP) as u32 * table_pct as u32 / 100) as u16;
    let table = Rect { width: tw, ..area };
    let x = area.x + tw + PANEL_GAP;
    let detail = Rect {
        x: x.min(area.right()),
        width: area.right().saturating_sub(x),
        ..area
    };
    (table, detail)
}

/// A table in the house style: muted header, reversed selection, two-cell
/// column gaps.
pub fn table<'a>(
    rows: Vec<Row<'a>>,
    widths: Vec<Constraint>,
    header: &[(&str, bool)],
) -> Table<'a> {
    Table::new(rows, widths)
        .header(header_row(header))
        .column_spacing(COL_GAP)
        .row_highlight_style(theme::selected())
}

/// Below this width tables drop the tokens column (the same in every tab).
pub const NARROW: u16 = 72;
pub const SESSIONS_W: u16 = 8;
pub const TOKENS_W: u16 = 7;
pub const COST_W: u16 = 9;

/// The block every detailed table ends with, in this order and format:
/// `sessions` (where a row spans sessions), `tokens` (processed, all
/// kinds; dropped below [`NARROW`]), `cost` (strong).
#[derive(Debug, Clone, Copy)]
pub struct UsageCols {
    pub sessions: bool,
    pub tokens: bool,
}

impl UsageCols {
    pub fn new(width: u16, sessions: bool) -> UsageCols {
        UsageCols {
            sessions,
            tokens: width >= NARROW,
        }
    }

    pub fn widths(&self) -> Vec<u16> {
        let mut w = Vec::new();
        if self.sessions {
            w.push(SESSIONS_W);
        }
        if self.tokens {
            w.push(TOKENS_W);
        }
        w.push(COST_W);
        w
    }

    /// The block's columns for [`fit_cols`].
    pub fn cols(&self) -> Vec<Col> {
        self.widths().into_iter().map(Col::fixed).collect()
    }

    pub fn header(&self) -> Vec<(&'static str, bool)> {
        let mut h = Vec::new();
        if self.sessions {
            h.push(("sessions", true));
        }
        if self.tokens {
            h.push(("tokens", true));
        }
        h.push(("cost", true));
        h
    }

    /// Cells for one row; `None` leaves a column blank (a misc row has no
    /// measured usage). `cost` is the finished cell ([`cost_cell`]).
    pub fn cells(
        &self,
        sessions: Option<u64>,
        tokens: Option<u64>,
        cost: Cell<'static>,
    ) -> Vec<Cell<'static>> {
        let mut c = Vec::new();
        if self.sessions {
            c.push(right_styled(
                sessions.map_or_else(String::new, |n| match n {
                    0 => "–".into(),
                    n => crate::fmt::group_thousands(n),
                }),
                theme::muted(),
            ));
        }
        if self.tokens {
            c.push(right_styled(
                tokens.map(crate::fmt::tokens).unwrap_or_default(),
                theme::muted(),
            ));
        }
        c.push(cost);
        c
    }
}

/// The cost cell of a row: strong, `~` when estimated, `*` with unpriced
/// requests.
pub fn cost_cell(c: &tracti_model::Cost, unpriced: u64) -> Cell<'static> {
    right_styled(crate::fmt::cost_flagged(c, unpriced), theme::strong())
}

/// The live marker or a blank of the same width.
pub fn live_dot(live: bool) -> Span<'static> {
    if live {
        Span::styled(format!("{} ", glyph::LIVE), theme::accent())
    } else {
        Span::raw("  ")
    }
}
