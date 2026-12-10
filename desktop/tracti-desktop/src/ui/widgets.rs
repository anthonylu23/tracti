//! docs/dev/ui.md's components, drawn with Rune: section titles, meters, share
//! bars, chips, segmented controls, switches, cards, table rows and the
//! usage block.

use crate::state::State;
use crate::theme::{self, Paint};
use rune::{Align, Color, El, col, el, row, text};
use tracti_model::{Cost, TokenCounts};
use tracti_view::fmt;

/// A section's title (`Plans`), optionally a muted aside.
pub fn section(p: Paint, title: &str, aside: Option<String>) -> El {
    let mut r = row()
        .items_center()
        .gap(10.0)
        .child(text(title.to_string()).font(theme::HEADING).color(p.text));
    if let Some(a) = aside {
        r = r.child(text(a).font(theme::BODY).color(p.muted).truncate());
    }
    r
}

/// A raised surface: plan cards, settings groups.
pub fn card(p: Paint) -> El {
    col()
        .padding(16.0)
        .radius(10.0)
        .fill(p.card)
        .border(1.0, p.card_border)
}

/// A quiet text link (`See all`).
pub fn link(
    p: Paint,
    key: impl Into<String>,
    label: &str,
    on: impl Fn(&mut State) + 'static,
) -> El {
    text(label.to_string())
        .key(key.into())
        .role("link")
        .font(theme::BODY)
        .color(p.accent)
        .nowrap()
        .on_press(on)
}

/// A label before a row of controls (`Group by`).
pub fn label(p: Paint, s: &str) -> El {
    text(s.to_string())
        .font(theme::LABEL)
        .color(p.muted)
        .nowrap()
}

/// `Total`, at the start of a table's last row.
pub fn total_label(p: Paint) -> El {
    text("Total").font(theme::STRONG).color(p.muted).grow(1.0)
}

/// A segmented control: equal segments on a track, the chosen one raised.
pub fn segmented(
    p: Paint,
    key: &str,
    labels: &[&str],
    selected: Option<usize>,
    seg_w: f32,
    on: impl Fn(&mut State, usize) + Clone + 'static,
) -> El {
    let (h, pad) = (26.0, 2.0);
    let mut segs = row().key(format!("{key}-segments"));
    for (i, l) in labels.iter().enumerate() {
        let chosen = selected == Some(i);
        let on = on.clone();
        segs = segs.child(
            row()
                .key(format!("{key}-{i}"))
                .role("radio")
                .label(l.to_string())
                .checked(chosen)
                .w(seg_w)
                .h(h - 2.0 * pad)
                .items_center()
                .justify_center()
                .radius(5.0)
                .fill(if chosen {
                    p.indicator
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(if chosen { p.indicator } else { p.hover })
                .on_press(move |s: &mut State| on(s, i))
                .child(
                    text(l.to_string())
                        .font(if chosen { theme::STRONG } else { theme::BODY })
                        .color(if chosen { p.text } else { p.muted })
                        .nowrap(),
                ),
        );
    }
    row()
        .key(key.to_string())
        .role("radiogroup")
        .h(h)
        .padding(pad)
        .radius(7.0)
        .fill(p.control_track)
        .child(segs)
}

/// An on/off switch.
pub fn switch(
    p: Paint,
    key: &str,
    label: &str,
    on: bool,
    flip: impl Fn(&mut State) + 'static,
) -> El {
    let (w, h, k) = (36.0, 20.0, 16.0);
    let inset = (h - k) / 2.0;
    el().key(key.to_string())
        .role("switch")
        .label(label.to_string())
        .checked(on)
        .size(w, h)
        .radius(h / 2.0)
        .fill(if on { p.accent } else { p.control_off })
        .on_press(flip)
        .child(
            el().size(k, k)
                .absolute(if on { w - k - inset } else { inset }, inset)
                .radius(k / 2.0)
                .fill(p.knob)
                .shadow(1.0, 3.0, p.shadow),
        )
}

/// A muted line (`no usage in range`, `loading…`).
pub fn note(p: Paint, s: impl Into<String>) -> El {
    text(s.into()).font(theme::BODY).color(p.muted)
}

/// Text cut to its column with "…".
pub fn cell(s: impl Into<String>, color: Color) -> El {
    text(s.into())
        .font(theme::BODY)
        .color(color)
        .truncate()
        .min_w(0.0)
}

/// A right-aligned figure in a fixed-width column.
pub fn num(s: impl Into<String>, w: f32, color: Color) -> El {
    text(s.into())
        .font(theme::NUM)
        .color(color)
        .w(w)
        .align(Align::End)
        .nowrap()
}

pub fn num_strong(s: impl Into<String>, w: f32, color: Color) -> El {
    text(s.into())
        .font(theme::NUM_STRONG)
        .color(color)
        .w(w)
        .align(Align::End)
        .nowrap()
}

/// A plan meter: fill on a light track, nothing else drawn on it.
pub fn meter(p: Paint, used_pct: f64, color: Color) -> El {
    let f = (used_pct / 100.0).clamp(0.0, 1.0) as f32;
    el().grow(1.0)
        .min_w(40.0)
        .h(6.0)
        .radius(3.0)
        .fill(p.track)
        .child(el().w_frac(f).h(6.0).radius(3.0).fill(color))
}

/// A horizontal share bar `w` wide; `light` for an estimate (misc).
pub fn share_bar(p: Paint, frac: f64, w: f32, color: Color, light: bool) -> El {
    let f = frac.clamp(0.0, 1.0) as f32;
    let fill = if light { color.alpha(0.35) } else { color };
    el().w(w)
        .h(8.0)
        .radius(2.0)
        .fill(p.track)
        .child(el().w_frac(f).h(8.0).radius(2.0).fill(fill))
}

/// A share as a bar that takes the room its column has (up to `max_bar`)
/// and its percent: the bar gives way first when the window narrows.
pub fn share_cell(p: Paint, frac: f64, pct: String, color: Color, light: bool, max_bar: f32) -> El {
    let f = frac.clamp(0.0, 1.0) as f32;
    let fill = if light { color.alpha(0.35) } else { color };
    row()
        .grow(1.0)
        .min_w(0.0)
        .gap(8.0)
        .items_center()
        .child(
            el().grow(1.0)
                .min_w(0.0)
                .max_w(max_bar)
                .h(8.0)
                .radius(2.0)
                .fill(p.track)
                .child(el().w_frac(f).h(8.0).radius(2.0).fill(fill)),
        )
        .child(num(pct, 44.0, p.faint))
}

/// How many columns of at least `min` fit in `width` (at most `max`), and
/// their width.
pub fn columns(width: f32, min: f32, max: usize, gap: f32) -> (usize, f32) {
    let n = (((width + gap) / (min + gap)).floor() as usize).clamp(1, max.max(1));
    (n, (width - gap * (n as f32 - 1.0)) / n as f32)
}

/// Blocks in `n` columns, each block going to the shortest column so far
/// (`weight` estimates its height): no row-sized holes when one block is
/// taller, and every block keeps its own height.
pub fn masonry(key: &str, n: usize, col_w: f32, gap: f32, blocks: Vec<(El, f32)>) -> El {
    let mut cols: Vec<(f32, Vec<El>)> = (0..n).map(|_| (0.0, Vec::new())).collect();
    for (b, weight) in blocks {
        let i = (0..n)
            .min_by(|a, b| cols[*a].0.total_cmp(&cols[*b].0))
            .unwrap_or(0);
        cols[i].0 += weight;
        cols[i].1.push(b);
    }
    let mut out = row().key(key.to_string()).gap(gap).items_start();
    for (i, (_, blocks)) in cols.into_iter().enumerate() {
        out = out.child(
            col()
                .key(format!("{key}-col-{i}"))
                .w(col_w)
                .gap(gap)
                .children(blocks),
        );
    }
    out
}

/// A provider's dot.
pub fn dot(color: Color) -> El {
    el().size(8.0, 8.0).radius(4.0).fill(color)
}

/// A chip: ` text `, filled when active.
pub fn chip(
    p: Paint,
    key: impl Into<String>,
    label: &str,
    active: bool,
    on: impl Fn(&mut State) + 'static,
) -> El {
    let label = label.to_string();
    row()
        .key(key.into())
        .role("button")
        .label(label.clone())
        .h(24.0)
        .px(9.0)
        .items_center()
        .radius(6.0)
        .fill(if active {
            p.selected
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(if active { p.selected } else { p.hover })
        .on_press(on)
        .child(
            text(label)
                .font(if active { theme::STRONG } else { theme::BODY })
                .color(if active { p.text } else { p.muted })
                .nowrap(),
        )
}

/// A small push button.
pub fn button(p: Paint, key: &str, label: &str, on: impl Fn(&mut State) + 'static) -> El {
    row()
        .key(key.to_string())
        .role("button")
        .label(label.to_string())
        .h(26.0)
        .px(12.0)
        .items_center()
        .radius(6.0)
        .fill(p.control_track)
        .hover_fill(p.hover)
        .on_press(on)
        .child(
            text(label.to_string())
                .font(theme::STRONG)
                .color(p.text)
                .nowrap(),
        )
}

/// Column widths of the usage block, the same in every view.
pub const W_SESSIONS: f32 = 64.0;
pub const W_TOKENS: f32 = 72.0;
pub const W_COST: f32 = 84.0;
/// Narrowest a table's name column gets before other columns give way.
pub const NAME_MIN_W: f32 = 96.0;
/// Below this body width, tokens drop (docs/dev/ui.md: 72 cells).
pub const NARROW: f32 = 680.0;

/// `sessions · tokens · cost`: a row's usage, in that order.
pub fn usage_block(
    p: Paint,
    wide: bool,
    sessions: Option<u64>,
    tokens: &TokenCounts,
    cost: &Cost,
    unpriced: u64,
) -> Vec<El> {
    let mut v = Vec::new();
    if let Some(n) = sessions {
        v.push(num(n.to_string(), W_SESSIONS, p.muted));
    }
    if wide {
        v.push(num(fmt::tokens(tokens.total()), W_TOKENS, p.muted));
    }
    v.push(num_strong(
        fmt::cost_flagged(cost, unpriced),
        W_COST,
        p.text,
    ));
    v
}

/// The usage block's header cells.
pub fn usage_header(p: Paint, wide: bool, sessions: bool) -> Vec<El> {
    let mut v = Vec::new();
    if sessions {
        v.push(head("Sessions", W_SESSIONS, p, true));
    }
    if wide {
        v.push(head("Tokens", W_TOKENS, p, true));
    }
    v.push(head("Cost", W_COST, p, true));
    v
}

/// A muted column header.
pub fn head(s: &str, w: f32, p: Paint, right: bool) -> El {
    let t = text(s.to_string())
        .font(theme::SMALL)
        .color(p.faint)
        .nowrap();
    if w > 0.0 {
        t.w(w).align(if right { Align::End } else { Align::Start })
    } else {
        t.grow(1.0).min_w(0.0)
    }
}

/// How far a row's fill reaches past its text on each side. Rows bleed
/// into the margin by as much, so their text lines up with the titles and
/// controls above them rather than sitting indented.
pub const ROW_INSET: f32 = 8.0;

/// A table row: cells with gaps, selection filled, hover tinted.
pub fn table_row(p: Paint, key: String, selected: bool, cells: Vec<El>) -> El {
    row()
        .key(key)
        .h(28.0)
        .px(ROW_INSET)
        .mx(-ROW_INSET)
        .gap(12.0)
        .items_center()
        .radius(6.0)
        .fill(if selected {
            p.selected
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(if selected { p.selected } else { p.hover })
        .children(cells)
}

pub fn header_row(cells: Vec<El>) -> El {
    row()
        .h(22.0)
        .px(ROW_INSET)
        .mx(-ROW_INSET)
        .gap(12.0)
        .items_center()
        .children(cells)
}

/// A key and its value, the key muted in a fixed column.
pub fn kv(p: Paint, key: &str, value: El) -> El {
    row()
        .gap(12.0)
        .items_start()
        .child(
            text(key.to_string())
                .font(theme::BODY)
                .color(p.muted)
                .w(88.0)
                .nowrap(),
        )
        .child(value.grow(1.0).min_w(0.0))
}

/// `Loading…`, while a view's first data is on its way.
pub fn loading(p: Paint) -> El {
    col().py(24.0).child(note(p, "Loading…"))
}
