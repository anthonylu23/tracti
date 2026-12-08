//! Models: each model's share of cost and the provider(s) it ran through
//! (each on its own line below when several), requests, cache hit, last.

use super::Ctx;
use super::widgets::{self, dot, head, header_row, note, num, share_bar};
use crate::state::{State, View};
use crate::theme;
use chrono::Utc;
use rune::{El, col, row, text};
use tracti_model::{Dim, NodeId, Provider, UsageRow};
use tracti_view::fmt;
use tracti_view::usage::share_pct;
use tracti_view::worker::Slot;

fn cache_hit(r: &UsageRow) -> String {
    let c = r.tokens.input + r.tokens.cache_read;
    if c == 0 {
        String::new()
    } else {
        format!("{:.0}%", r.tokens.cache_read as f64 * 100.0 / c as f64)
    }
}

fn explore_model(s: &mut State, model: &str, via: Option<Provider>) {
    let mut filters = vec![NodeId::Model(model.to_string())];
    if let Some(p) = via {
        filters.insert(0, NodeId::Provider(p));
    }
    s.explore.filters = filters;
    s.explore.group_by = vec![Dim::Project];
    s.explore.bucket = None;
    s.explore.data = None;
    s.set_view(View::Explore);
}

pub fn view(s: &State, c: Ctx) -> El {
    let p = c.p;
    let now = Utc::now();
    let Some(d) = &s.models else {
        return if s.is_pending(Slot::Models) {
            widgets::loading(p)
        } else {
            note(p, "No models")
        };
    };
    if d.models.is_empty() {
        return note(p, "No usage in this range");
    }
    let wide = c.wide();
    let total = d.total.cost.total();
    let mut hdr = vec![
        head("Model", 0.0, p, false),
        head("Share", 120.0, p, false),
        head("", 44.0, p, true),
        head("Via", 130.0, p, false),
    ];
    if wide {
        hdr.push(head("Requests", 70.0, p, true));
        hdr.push(head("Cache hit", 64.0, p, true));
    }
    hdr.push(head("Active", 52.0, p, true));
    hdr.extend(widgets::usage_header(p, wide, true));
    let mut table = col().key("models").gap(1.0).child(header_row(hdr));
    let frac = |r: &UsageRow| {
        if total > 0.0 {
            r.cost.total() / total
        } else {
            0.0
        }
    };
    for (i, m) in d.models.iter().enumerate() {
        let several = m.via.len() > 1;
        let via = if several {
            text(format!("{} providers", m.via.len()))
                .font(theme::BODY)
                .color(p.muted)
                .w(130.0)
        } else {
            let pr = m.via[0].0;
            row()
                .w(130.0)
                .gap(6.0)
                .items_center()
                .child(dot(p.provider(pr)))
                .child(text(pr.as_str()).font(theme::BODY).color(p.text))
        };
        let line = |name: El, r: &UsageRow, via: El, light: bool| {
            let f = frac(r);
            let mut cells = vec![
                name,
                share_bar(p, f, 120.0, if light { p.muted } else { p.accent }, light),
                num(share_pct(f), 44.0, p.faint),
                via,
            ];
            if wide {
                cells.push(num(r.requests.to_string(), 70.0, p.muted));
                cells.push(num(cache_hit(r), 64.0, p.muted));
            }
            cells.push(num(fmt::ago_short(r.last_at, now), 52.0, p.faint));
            cells.extend(widgets::usage_block(
                p,
                wide,
                Some(r.sessions),
                &r.tokens,
                &r.cost,
                r.unpriced_requests,
            ));
            cells
        };
        let model = m.model.clone();
        let one = (!several).then(|| m.via[0].0);
        table = table.child(
            widgets::table_row(
                p,
                format!("model-{i}"),
                false,
                line(
                    widgets::cell(m.model.clone(), p.text).grow(1.0),
                    &m.total,
                    via,
                    false,
                ),
            )
            .on_press(move |s: &mut State| explore_model(s, &model, one)),
        );
        if several {
            for (j, (pr, r)) in m.via.iter().enumerate() {
                let (model, pr) = (m.model.clone(), *pr);
                let name = text("└")
                    .font(theme::BODY)
                    .color(p.faint)
                    .grow(1.0)
                    .pl(14.0);
                let via = row()
                    .w(130.0)
                    .gap(6.0)
                    .items_center()
                    .child(dot(p.provider(pr)))
                    .child(text(pr.as_str()).font(theme::BODY).color(p.muted));
                table = table.child(
                    widgets::table_row(
                        p,
                        format!("model-{i}-{j}"),
                        false,
                        line(name, r, via, true),
                    )
                    .on_press(move |s: &mut State| explore_model(s, &model, Some(pr))),
                );
            }
        }
    }
    table
}
