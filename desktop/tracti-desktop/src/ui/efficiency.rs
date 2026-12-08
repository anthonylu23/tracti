//! Efficiency: cache hit and subagent share as bars and cache savings per
//! group; a total; the selected row's model mix.

use super::Ctx;
use super::overview::title_case;
use super::widgets::{
    self, chip, head, header_row, label, note, num, num_strong, section, share_bar, total_label,
};
use crate::state::State;
use crate::theme;
use rune::{Color, El, col, el, row, text};
use tracti_model::EfficiencyRow;
use tracti_view::fmt;
use tracti_view::nav::EFFICIENCY_DIMS;
use tracti_view::worker::Slot;

/// Narrowest a bar column gets (a short bar and its percent).
const BAR_MIN_W: f32 = 84.0;

pub fn view(s: &State, c: Ctx) -> El {
    let p = c.p;
    let mut groups = row()
        .key("groups")
        .gap(2.0)
        .items_center()
        .child(label(p, "Group by").w(72.0));
    for (d, _) in EFFICIENCY_DIMS {
        groups = groups.child(chip(
            p,
            format!("group-{}", d.as_str()),
            &title_case(d.as_str()),
            s.efficiency_group == d,
            move |s| {
                s.efficiency_group = d;
                s.efficiency_sel = None;
                s.load();
            },
        ));
    }
    let mut out = col().key("efficiency").gap(18.0).child(groups);
    if let Some(e) = &s.efficiency_error {
        return out.child(text(e.clone()).font(theme::BODY).color(p.danger));
    }
    let Some(d) = &s.efficiency else {
        return out.child(if s.is_pending(Slot::Efficiency) {
            widgets::loading(p)
        } else {
            note(p, "No usage in this range")
        });
    };
    let wide = c.wide();
    let g = s.efficiency_group;
    let hdr_name = title_case(g.as_str());
    let mut hdr = vec![
        head(&hdr_name, 0.0, p, false).min_w(widgets::NAME_MIN_W),
        head("Cache hit", 150.0, p, false).shrink().min_w(BAR_MIN_W),
        head("Subagents", 150.0, p, false).shrink().min_w(BAR_MIN_W),
        head("Cache saved", 96.0, p, true),
    ];
    hdr.extend(widgets::usage_header(p, wide, false));
    let mut table = col().gap(1.0).child(header_row(hdr));
    let line = |r: &EfficiencyRow, name: El| -> Vec<El> {
        let bar = |v: Option<f64>| {
            // Narrowing, the bar gives way before the name does.
            let f = v.unwrap_or(0.0).clamp(0.0, 1.0) as f32;
            row()
                .w(150.0)
                .shrink()
                .min_w(BAR_MIN_W)
                .gap(8.0)
                .items_center()
                .child(
                    el().grow(1.0)
                        .min_w(0.0)
                        .max_w(96.0)
                        .h(8.0)
                        .radius(2.0)
                        .fill(p.track)
                        .child(el().w_frac(f).h(8.0).radius(2.0).fill(p.accent)),
                )
                .child(
                    text(fmt::pct(v))
                        .font(theme::NUM)
                        .color(p.text)
                        .w(40.0)
                        .nowrap(),
                )
        };
        let mut cells = vec![
            name,
            bar(r.cache_hit_ratio),
            bar(r.subagent_cost_share),
            num(
                fmt::usd(r.cache_savings_usd),
                96.0,
                if r.cache_savings_usd < 0.0 {
                    p.danger
                } else {
                    p.text
                },
            ),
        ];
        cells.extend(widgets::usage_block(
            p,
            wide,
            None,
            &r.tokens,
            &r.cost,
            r.unpriced_requests,
        ));
        cells
    };
    let name_of = |r: &EfficiencyRow| {
        let v = r.key.get(&g).cloned().unwrap_or_default();
        s.dim_value(g, &v, None)
    };
    if d.table.rows.is_empty() {
        table = table.child(note(p, "No usage in this range"));
    }
    for (i, r) in d.table.rows.iter().enumerate() {
        let sel = s.efficiency_sel == Some(i);
        let name = widgets::cell(name_of(r), p.text)
            .grow(1.0)
            .min_w(widgets::NAME_MIN_W);
        table = table.child(
            widgets::table_row(p, format!("eff-{i}"), sel, line(r, name))
                .on_press(move |s: &mut State| s.efficiency_sel = Some(i)),
        );
    }
    let total_name = total_label(p).min_w(widgets::NAME_MIN_W);
    table = table.child(
        widgets::table_row(
            p,
            "eff-total".into(),
            false,
            line(&d.table.total, total_name),
        )
        .fill(Color::TRANSPARENT)
        .mt(4.0),
    );
    out = out.child(table);
    if let Some(r) = s.efficiency_sel.and_then(|i| d.table.rows.get(i)) {
        let mut mix = col()
            .key("mix")
            .gap(7.0)
            .child(section(p, "Model mix", Some(name_of(r))));
        for m in &r.models {
            mix = mix.child(
                row()
                    .gap(10.0)
                    .items_center()
                    .child(
                        text(m.model.clone())
                            .font(theme::BODY)
                            .color(p.text)
                            .w(200.0)
                            .truncate(),
                    )
                    .child(share_bar(p, m.share, 160.0, p.accent, false))
                    .child(num(format!("{:.0}%", m.share * 100.0), 44.0, p.faint))
                    .child(num_strong(fmt::usd(m.cost_usd), widgets::W_COST, p.text)),
            );
        }
        out = out.child(mix);
    }
    out
}
