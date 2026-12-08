//! Explore: a filter path (each level clickable, `All usage` clears), a
//! time breakdown, the dimensions to group by, a values picker to filter
//! by one, and the table (click a row to drill in).

use super::Ctx;
use super::widgets::{self, chip, head, header_row, label, note, num, segmented, total_label};
use crate::state::State;
use crate::theme;
use rune::{Color, El, col, el, row, text, text_input};
use tracti_model::{Bucket, Dim};
use tracti_view::fmt;
use tracti_view::nav::EXPLORE_DIMS;
use tracti_view::usage::share_pct;
use tracti_view::worker::Slot;

/// The time breakdowns, in the segmented control's order.
const BUCKETS: [(Option<Bucket>, &str); 4] = [
    (None, "Total"),
    (Some(Bucket::Hour), "Hourly"),
    (Some(Bucket::Day), "Daily"),
    (Some(Bucket::Week), "Weekly"),
];

/// `provider` → `Provider`.
fn dim_title(d: Dim) -> String {
    super::overview::title_case(d.as_str())
}

pub fn view(s: &State, c: Ctx) -> El {
    let p = c.p;
    let x = &s.explore;

    // The path: All usage › each filter (click one to go back up to it).
    let mut path = row().key("path").gap(2.0).items_center().child(chip(
        p,
        "path-all",
        "All usage",
        x.filters.is_empty(),
        |s| s.explore_clear(),
    ));
    for (i, f) in x.filters.iter().enumerate() {
        let last = i + 1 == x.filters.len();
        path = path
            .child(text("›").font(theme::BODY).color(p.faint).px(2.0))
            .child(chip(
                p,
                format!("path-{i}"),
                &s.filter_label(f),
                last,
                move |s| {
                    let keep = i + 1;
                    if s.explore.filters.len() > keep {
                        s.explore.filters.truncate(keep);
                        s.load();
                    } else {
                        s.explore_remove(i);
                    }
                },
            ));
    }
    let at = BUCKETS.iter().position(|(b, _)| *b == x.bucket);
    let labels: Vec<&str> = BUCKETS.iter().map(|(_, l)| *l).collect();
    let top = row()
        .items_center()
        .justify_between()
        .child(path)
        .child(segmented(p, "bucket", &labels, at, 64.0, |s, i| {
            s.explore.bucket = BUCKETS[i].0;
            s.load();
        }));

    // Group by, and a Filter button that lists the dimensions.
    let several = x.group_by.len() > 1;
    let mut by = row()
        .key("dims")
        .gap(2.0)
        .items_center()
        .flex_wrap()
        .child(label(p, "Group by").w(72.0));
    for (d, _) in EXPLORE_DIMS {
        let pos = x.group_by.iter().position(|g| *g == d);
        let l = match pos {
            Some(i) if several => format!("{}{}", dim_title(d), superscript(i + 1)),
            _ => dim_title(d),
        };
        by = by.child(chip(
            p,
            format!("dim-{}", d.as_str()),
            &l,
            pos.is_some(),
            move |s| s.explore_toggle(d),
        ));
    }
    let mut filter = row()
        .key("filters")
        .gap(2.0)
        .items_center()
        .flex_wrap()
        .child(label(p, "Filter").w(72.0));
    if x.filter_menu || x.picker.is_some() {
        for (d, _) in EXPLORE_DIMS {
            let open = x.picker.as_ref().is_some_and(|(pd, _)| *pd == d);
            filter = filter.child(chip(
                p,
                format!("pick-{}", d.as_str()),
                &dim_title(d),
                open,
                move |s| {
                    if s.explore.picker.as_ref().is_some_and(|(pd, _)| *pd == d) {
                        s.explore.picker = None;
                    } else {
                        s.open_picker(d);
                    }
                },
            ));
        }
        filter = filter.child(
            text("Done")
                .key("filter-done")
                .role("button")
                .font(theme::BODY)
                .color(p.accent)
                .ml(8.0)
                .on_press(|s: &mut State| {
                    s.explore.filter_menu = false;
                    s.explore.picker = None;
                }),
        );
    } else {
        filter = filter.child(widgets::button(p, "filter-add", "Add filter", |s| {
            s.explore.filter_menu = true
        }));
    }
    let mut out = col()
        .key("explore")
        .gap(12.0)
        .child(top)
        .child(by)
        .child(filter);
    if let Some((d, edit)) = &x.picker {
        out = out.child(picker(s, c, *d, edit));
    }
    out.child(table(s, c).mt(10.0))
}

fn superscript(n: usize) -> &'static str {
    match n {
        1 => "¹",
        2 => "²",
        3 => "³",
        4 => "⁴",
        5 => "⁵",
        _ => "⁺",
    }
}

fn picker(s: &State, c: Ctx, d: Dim, edit: &rune::TextEdit) -> El {
    let p = c.p;
    let field = row()
        .key("picker-field")
        .w(280.0)
        .h(28.0)
        .px(8.0)
        .items_center()
        .radius(6.0)
        .fill(p.control_track)
        .child(
            text_input(edit, theme::BODY)
                .key("picker-text")
                .label(format!("Filter {}", d.as_str()))
                .single_line()
                .autofocus()
                .color(p.text)
                .grow(1.0)
                .on_edit(|s: &mut State| &mut s.explore.picker.as_mut().expect("picker open").1)
                .on_submit(|s: &mut State, _| {
                    if let Some((id, _, _)) = s.picker_matches().into_iter().next() {
                        s.pick(id);
                    }
                }),
        );
    let mut list = col().key("picker-list").gap(1.0);
    let matches = s.picker_matches();
    if s.explore.picker_data.is_none() {
        list = list.child(note(p, "Loading…"));
    } else if matches.is_empty() {
        list = list.child(note(p, "No values match"));
    }
    for (i, (id, name, cost)) in matches.into_iter().take(12).enumerate() {
        list = list.child(
            widgets::table_row(
                p,
                format!("pick-{i}"),
                false,
                vec![
                    widgets::cell(name, p.text).grow(1.0),
                    num(fmt::usd(cost), widgets::W_COST, p.muted),
                ],
            )
            .w(420.0)
            .on_press(move |s: &mut State| s.pick(id.clone())),
        );
    }
    col()
        .key("picker")
        .gap(8.0)
        .pl(72.0)
        .child(
            row()
                .gap(10.0)
                .items_center()
                .child(text(dim_title(d)).font(theme::STRONG).color(p.text))
                .child(field),
        )
        .child(list)
}

/// When the window narrows, dimension columns give way to this, keeping
/// the share column at least `SHARE_MIN_W` (a bar and its percent).
const DIM_MIN_W: f32 = 64.0;
const SHARE_MIN_W: f32 = 120.0;

fn table(s: &State, c: Ctx) -> El {
    let p = c.p;
    let x = &s.explore;
    let Some(d) = &x.data else {
        return if s.is_pending(Slot::Explore) {
            widgets::loading(p)
        } else {
            el()
        };
    };
    if x.group_by.is_empty() && x.bucket.is_none() {
        return note(p, "Group by a dimension, or break the range down by time");
    }
    let wide = c.wide();
    let t = &d.table;
    let total = t.total.cost.total();
    let dims: Vec<Dim> = x.group_by.clone();
    let dim_w = |d: Dim| match d {
        Dim::Session => 240.0,
        Dim::Project | Dim::Model | Dim::Pane => 170.0,
        _ => 120.0,
    };
    let mut hdr = Vec::new();
    if x.bucket.is_some() {
        hdr.push(head("Period", 110.0, p, false));
    }
    for d in &dims {
        hdr.push(
            head(&dim_title(*d), dim_w(*d), p, false)
                .shrink()
                .min_w(DIM_MIN_W),
        );
    }
    hdr.push(head("Share", 0.0, p, false).min_w(SHARE_MIN_W));
    hdr.extend(widgets::usage_header(p, wide, true));
    let mut table = col().key("explore-table").gap(1.0).child(header_row(hdr));
    if t.rows.is_empty() {
        table = table.child(note(p, "No usage matches"));
    }
    for (i, r) in t.rows.iter().enumerate() {
        let f = if total > 0.0 {
            r.cost.total() / total
        } else {
            0.0
        };
        let mut cells = Vec::new();
        if let Some(b) = r.bucket_start {
            cells.push(
                text(fmt::period(b, x.bucket))
                    .font(theme::NUM)
                    .color(p.muted)
                    .w(110.0),
            );
        }
        for d in &dims {
            let v = r.key.get(d).cloned().unwrap_or_default();
            let name = s.dim_value(*d, &v, Some(d_data(s)));
            let quiet = name == "no project" || name.starts_with('(') || name == "–";
            cells.push(
                text(name)
                    .font(theme::BODY)
                    .color(if quiet { p.muted } else { p.text })
                    .w(dim_w(*d))
                    .shrink()
                    .min_w(DIM_MIN_W)
                    .truncate(),
            );
        }
        cells.push(
            widgets::share_cell(p, f, share_pct(f), p.accent, false, 200.0).min_w(SHARE_MIN_W),
        );
        cells.extend(widgets::usage_block(
            p,
            wide,
            Some(r.sessions),
            &r.tokens,
            &r.cost,
            r.unpriced_requests,
        ));
        table = table.child(
            widgets::table_row(p, format!("x-{i}"), false, cells)
                .on_press(move |s: &mut State| s.explore_drill(i)),
        );
    }
    let mut cells = vec![total_label(p)];
    cells.extend(widgets::usage_block(
        p,
        wide,
        Some(t.total.sessions),
        &t.total.tokens,
        &t.total.cost,
        t.total.unpriced_requests,
    ));
    table.child(
        widgets::table_row(p, "x-total".into(), false, cells)
            .fill(Color::TRANSPARENT)
            .mt(4.0),
    )
}

fn d_data(s: &State) -> &tracti_view::worker::ExploreData {
    s.explore.data.as_ref().expect("checked by the caller")
}
