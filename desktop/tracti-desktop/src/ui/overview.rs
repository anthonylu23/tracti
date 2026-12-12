//! Overview: the range's spend, tokens and sessions; plan meters (a card
//! per account); allocation alerts; the stacked token chart and its
//! provider legend; share panels by project, machine and model; then the
//! latest sessions.

use super::Ctx;
use super::widgets::{self, dot, link, note, num, num_strong, section, share_bar};
use crate::state::{State, View};
use crate::theme::{self, Paint};
use chrono::{DateTime, Local, Utc};
use rune::{Align, Color, El, col, el, row, text};
use tracti_model::{AllocState, Bucket, Dim};
use tracti_view::fmt;
use tracti_view::nav::Range;
use tracti_view::plan::{self, Card, Tone};
use tracti_view::usage::{self, Bar, Share, share_pct};
use tracti_view::worker::{OverviewData, Slot};

const SHARE_ROWS: usize = 6;
/// Narrowest plan card.
const CARD_MIN_W: f32 = 340.0;
/// Narrowest share panel.
const SHARE_MIN_W: f32 = 340.0;
const RECENT_MAX: usize = 5;
/// The recent list shows machines from this width.
const RECENT_MACHINE_FROM: f32 = 560.0;
const CHART_H: f32 = 132.0;
const MAX_ALERTS: usize = 3;

pub fn view(s: &State, c: Ctx) -> El {
    let mut v = col().key("overview").gap(30.0);
    if let Some(st) = stats(s, c.p) {
        v = v.child(st);
    }
    v = v.child(plans(s, c));
    if let Some(a) = alerts(s, c.p) {
        v = v.child(a);
    }
    match &s.overview {
        Some(o) => {
            v = v.child(usage_section(s, c, o));
            v = v.child(shares(s, c, o));
            if !o.recent.is_empty() {
                v = v.child(recent(s, c, o));
            }
        }
        None if s.is_pending(Slot::Overview) => v = v.child(widgets::loading(c.p)),
        None => {}
    }
    v
}

// ---------------------------------------------------------------- stats

/// The range at a glance: spend, tokens, sessions (and how many are live).
fn stats(s: &State, p: Paint) -> Option<El> {
    let t = &s.header.as_ref()?.total.total;
    let stat = |label: &str, value: String, extra: Option<El>| {
        let mut v = row()
            .gap(8.0)
            .items_end()
            .child(text(value).font(theme::STAT).color(p.text).nowrap());
        if let Some(e) = extra {
            v = v.child(e.mb(4.0));
        }
        col()
            .gap(2.0)
            .min_w(140.0)
            .child(text(label.to_string()).font(theme::LABEL).color(p.muted))
            .child(v)
    };
    let unpriced = (t.unpriced_requests > 0).then(|| {
        text("some unpriced")
            .font(theme::SMALL)
            .color(p.warn)
            .help("Some requests have no list price, so they cost $0 here")
    });
    let live = s
        .overview
        .as_ref()
        .filter(|o| o.live_sessions > 0)
        .map(|o| {
            text(format!("{} live", o.live_sessions))
                .font(theme::SMALL)
                .color(p.accent)
        });
    Some(
        row()
            .key("stats")
            .gap(48.0)
            .items_end()
            .child(stat("Spend", fmt::cost_exact(&t.cost), unpriced))
            .child(stat("Tokens", fmt::tokens(t.tokens.total()), None))
            .child(stat("Sessions", t.sessions.to_string(), live)),
    )
}

// ---------------------------------------------------------------- plans

fn plans(s: &State, c: Ctx) -> El {
    let p = c.p;
    let mut out = col().key("plans").gap(12.0);
    let aside = s
        .plan
        .as_ref()
        .filter(|pl| pl.legacy)
        .map(|_| "this server reports no pace".to_string());
    out = out.child(section(p, "Plans", aside));
    let Some(pl) = &s.plan else {
        return out.child(if s.is_pending(Slot::Plan) {
            note(p, "Loading…")
        } else {
            note(p, "No plan readings yet")
        });
    };
    let usage = s
        .overview
        .as_ref()
        .map_or(&[][..], |o| &o.by_account.rows[..]);
    let accounts = s.header.as_ref().map_or(&[][..], |h| &h.accounts[..]);
    let cards = plan::cards(pl, usage, accounts, Utc::now());
    if cards.is_empty() {
        return out.child(note(p, "No plan readings yet"));
    }
    let gap = 16.0;
    let (mut metered, unmetered): (Vec<&Card>, Vec<&Card>) = cards.iter().partition(|c| c.metered);
    // Accounts in use first; idle ones after.
    metered.sort_by_key(|c| c.windows.iter().all(|w| w.idle));
    if !metered.is_empty() {
        let (n, _) = widgets::columns(c.width, CARD_MIN_W, 3, gap);
        let n = n.min(metered.len());
        let card_w = (c.width - gap * (n as f32 - 1.0)) / n as f32;
        let blocks = metered
            .iter()
            .enumerate()
            .map(|(i, cd)| {
                let rows = cd.windows.iter().filter(|w| !w.idle).count().max(1) as f32;
                let weight = 2.2
                    + rows * 1.7
                    + if cd.change.is_some() { 0.9 } else { 0.0 }
                    + if cd.early.is_empty() { 0.0 } else { 0.9 };
                (card_view(p, cd, i), weight)
            })
            .collect();
        out = out.child(widgets::masonry("cards", n, card_w, gap, blocks));
    }
    // Usage without meters: one quiet line each.
    for cd in unmetered {
        out = out.child(
            row()
                .gap(8.0)
                .items_center()
                .child(text(title_case(&cd.name)).font(theme::STRONG).color(p.text))
                .child(text("no plan meters").font(theme::BODY).color(p.muted))
                .child(el().grow(1.0))
                .child(
                    text(cd.cost.clone().unwrap_or_default())
                        .font(theme::NUM)
                        .color(p.muted),
                ),
        );
    }
    out
}

/// `claude` → `Claude`: provider names as titles.
pub fn title_case(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// An account's card: per window, its label, pace and percent on one line,
/// the meter (the card's width) and when it resets on the next.
fn card_view(p: Paint, card: &Card, i: usize) -> El {
    let mut title = row().gap(6.0).items_center().child(
        text(title_case(&card.name))
            .font(theme::HEADING)
            .color(p.text)
            .nowrap(),
    );
    if let Some(plan) = &card.plan {
        title = title.child(text(plan.clone()).font(theme::BODY).color(p.muted).nowrap());
    }
    if let Some(id) = &card.short_id {
        title = title.child(text(id.clone()).font(theme::SMALL).color(p.faint).nowrap());
    }
    title = title.child(el().grow(1.0));
    if let Some(cost) = &card.cost {
        title = title.child(text(cost.clone()).font(theme::NUM).color(p.muted).nowrap());
    }
    let mut col_ = widgets::card(p)
        .key(format!("card-{i}"))
        .gap(14.0)
        .child(title.mb(2.0));
    if let Some(change) = &card.change {
        col_ = col_.child(note(p, format!("Plan changed {change}")));
    }
    // Windows that haven't started say nothing: fold them.
    let live: Vec<_> = card.windows.iter().filter(|w| !w.idle).collect();
    if live.is_empty() {
        col_ = col_.child(note(p, "Idle: no window has started"));
    }
    for w in live {
        let pct_color = match w.pct_tone {
            Tone::Faint => p.faint,
            Tone::Normal => p.text,
            t => p.tone(t),
        };
        let pct_font = if w.pct_tone == Tone::Faint {
            theme::NUM
        } else {
            theme::NUM_STRONG
        };
        let (pace, pace_color) = match &w.pace {
            Some((t, ahead)) => (t.clone(), if *ahead { p.warn } else { p.faint }),
            None => (String::new(), p.faint),
        };
        let label = text(title_case(&w.label))
            .font(theme::BODY)
            .color(p.muted)
            .truncate();
        let pct = text(w.pct.clone())
            .font(pct_font)
            .color(pct_color)
            .w(40.0)
            .align(Align::End)
            .nowrap();
        let pace = text(pace).font(theme::SMALL).color(pace_color).nowrap();
        let tail = text(w.tail.0.clone())
            .font(theme::SMALL_NUM)
            .color(p.tone(w.tail.1))
            .nowrap();
        let meter = widgets::meter(p, w.used, p.tone(w.tone));
        col_ = col_.child(
            col()
                .gap(4.0)
                .child(
                    row()
                        .gap(10.0)
                        .items_center()
                        .child(label.grow(1.0).min_w(0.0))
                        .child(pace)
                        .child(pct),
                )
                .child(
                    row()
                        .gap(10.0)
                        .items_center()
                        .child(meter)
                        .child(tail.w(96.0).align(Align::End)),
                ),
        );
    }
    if !card.early.is_empty() {
        let list = card
            .early
            .iter()
            .map(|e| match e.count {
                1 => e.label.clone(),
                n => format!("{} ×{n}", e.label),
            })
            .collect::<Vec<_>>()
            .join(", ");
        col_ = col_.child(
            text(format!("Reset early: {list}"))
                .font(theme::SMALL)
                .color(p.muted)
                .help("Windows the provider reset before their scheduled time in this range")
                .mt(2.0),
        );
    }
    col_
}

// --------------------------------------------------------------- alerts

fn alerts(s: &State, p: Paint) -> Option<El> {
    let a = s.alerts.as_ref()?;
    let warnings = a.warnings();
    if warnings.is_empty() {
        return None;
    }
    let mut out = col()
        .key("alerts")
        .gap(6.0)
        .child(section(p, "Limits", None));
    for st in warnings.iter().take(MAX_ALERTS) {
        let color = if st.state == AllocState::Over {
            p.danger
        } else {
            p.warn
        };
        let used = match st.allocation.limit {
            tracti_model::Limit::Usd(_) => fmt::usd(st.used_usd),
            tracti_model::Limit::Percent(_) => {
                st.used_percent.map_or_else(|| "?".into(), plan::pts)
            }
        };
        let detail = format!(
            "{used} of {} {} allocation{}",
            plan::limit_text(&st.allocation.limit),
            st.allocation.window.label(),
            st.fraction
                .map(|f| format!(" ({:.0}%)", f * 100.0))
                .unwrap_or_default(),
        );
        out = out.child(
            row()
                .gap(8.0)
                .items_center()
                .child(text("▲").font(theme::BODY).color(color))
                .child(
                    text(st.labeled_node(s.filter_label(&st.allocation.node)))
                        .font(theme::STRONG)
                        .color(p.text),
                )
                .child(text(detail).font(theme::BODY).color(color).truncate()),
        );
    }
    if warnings.len() > MAX_ALERTS {
        out = out.child(note(
            p,
            format!("{} more in Sessions", warnings.len() - MAX_ALERTS),
        ));
    }
    Some(out)
}

// ---------------------------------------------------------------- usage

fn usage_section(s: &State, c: Ctx, o: &OverviewData) -> El {
    let p = c.p;
    let bucket = if s.range == Range::Day {
        Bucket::Hour
    } else {
        Bucket::Day
    };
    let bars = usage::fill_buckets(
        &o.by_day.rows,
        s.from(),
        Utc::now(),
        bucket,
        s.tz_offset_secs,
    );
    let title = if bucket == Bucket::Hour {
        "Tokens by hour"
    } else {
        "Tokens by day"
    };
    // Title, and on its right the peak (or the hovered column's numbers).
    let head = row()
        .items_center()
        .justify_between()
        .gap(16.0)
        .child(section(p, title, None))
        .child(chart_label(s, p, &bars, bucket));
    col()
        .key("usage")
        .gap(14.0)
        .child(head)
        .child(legend(p, o))
        .child(chart(s, p, &bars, bucket, c.width))
}

/// One entry per provider, side by side: its tokens and cost in range.
fn legend(p: Paint, o: &OverviewData) -> El {
    let mut out = row().key("legend").gap(28.0).flex_wrap().items_center();
    let rows = usage::legend(&o.by_provider);
    if rows.is_empty() {
        return out.child(note(p, "No usage in this range"));
    }
    for l in rows {
        out = out.child(
            row()
                .key(format!("legend-{}", l.provider.as_str()))
                .gap(8.0)
                .items_center()
                .child(dot(p.provider(l.provider)))
                .child(
                    text(title_case(l.provider.as_str()))
                        .font(theme::BODY)
                        .color(p.text)
                        .nowrap(),
                )
                .child(
                    text(fmt::tokens(l.row.tokens.total()))
                        .font(theme::NUM)
                        .color(p.muted)
                        .nowrap(),
                )
                .child(
                    text(fmt::cost_flagged(&l.row.cost, l.row.unpriced_requests))
                        .font(theme::NUM_STRONG)
                        .color(p.text)
                        .nowrap(),
                ),
        );
    }
    out
}

/// The x label of a bucket: `Dec 3`, or `14:00` for hours.
fn bucket_label(t: DateTime<Utc>, bucket: Bucket) -> String {
    let l = t.with_timezone(&Local);
    match bucket {
        Bucket::Hour => l.format("%H:%M").to_string(),
        _ => l.format("%b %-d").to_string(),
    }
}

/// The chart's label line: the peak, or the hovered column's numbers.
fn chart_label(s: &State, p: Paint, bars: &[Bar], bucket: Bucket) -> El {
    let total = |b: &Bar| b.1.iter().map(|x| x.1).sum::<u64>();
    let peak = bars.iter().map(total).max().unwrap_or(0).max(1);
    let hover = s.chart_hover.filter(|i| *i < bars.len());
    // The label line: the peak, or the hovered bucket.
    match hover {
        Some(i) => {
            let b = &bars[i];
            let mut r = row().gap(8.0).items_center().child(
                text(bucket_label(b.0, bucket))
                    .font(theme::STRONG)
                    .color(p.text),
            );
            for (pr, tok, _) in b.1.iter().filter(|x| x.1 > 0) {
                r = r
                    .child(dot(p.provider(*pr)))
                    .child(text(fmt::tokens(*tok)).font(theme::NUM).color(p.text));
            }
            let cost: f64 = b.1.iter().map(|x| x.2).sum();
            r.child(text("·").color(p.faint))
                .child(text(fmt::usd(cost)).font(theme::NUM_STRONG).color(p.text))
        }
        // Until a column is hovered: the busiest one, for scale.
        None => row().gap(8.0).items_center().child(
            text(format!("Peak {}", fmt::tokens(peak)))
                .font(theme::SMALL_NUM)
                .color(p.faint),
        ),
    }
}

/// Stacked columns, one per bucket, split bottom up by provider; hovering
/// (or ← →) a column puts its numbers in the label line.
fn chart(s: &State, p: Paint, bars: &[Bar], bucket: Bucket, w: f32) -> El {
    let mut out = col().key("chart").w(w).gap(8.0);
    if bars.is_empty() {
        return out;
    }
    let total = |b: &Bar| b.1.iter().map(|x| x.1).sum::<u64>();
    let peak = bars.iter().map(total).max().unwrap_or(0).max(1);
    let hover = s.chart_hover.filter(|i| *i < bars.len());

    let n = bars.len();
    let gap = if n > 60 { 1.0 } else { 3.0 };
    let col_w = ((w - gap * (n as f32 - 1.0)) / n as f32).max(1.0);
    let mut cols = row().key("columns").h(CHART_H).gap(gap).items_end();
    for (i, b) in bars.iter().enumerate() {
        let hovered = hover == Some(i);
        let mut stack = col().w(col_w).h(CHART_H).justify_end().items_stretch();
        // Top first: providers in reverse order.
        for (pr, tok, _) in b.1.iter().rev() {
            if *tok == 0 {
                continue;
            }
            let h = ((*tok as f64 / peak as f64) * CHART_H as f64).max(1.5) as f32;
            let mut color = p.provider(*pr);
            if hover.is_some() && !hovered {
                color = color.alpha(0.45);
            }
            stack = stack.child(el().h(h).fill(color));
        }
        if total(b) == 0 {
            stack = stack.child(el().h(1.0).fill(p.track));
        }
        cols = cols.child(stack.key(format!("col-{i}")).on_hover_change(
            move |s: &mut State, inside, _| {
                if inside {
                    s.chart_hover = Some(i);
                } else if s.chart_hover == Some(i) {
                    s.chart_hover = None;
                }
            },
        ));
    }
    out = out.child(cols);
    // X labels, thinned so they never overlap.
    let every = ((46.0 / (col_w + gap)).ceil() as usize).max(1);
    let mut xs = row().h(16.0).gap(gap);
    for (i, b) in bars.iter().enumerate() {
        let show = i % every == 0;
        let t = if show {
            bucket_label(b.0, bucket)
        } else {
            String::new()
        };
        let color = if hover == Some(i) { p.text } else { p.faint };
        xs = xs.child(
            el().w(col_w)
                .h(16.0)
                .child(text(t).font(theme::SMALL_NUM).color(color).nowrap()),
        );
    }
    out.child(xs)
}

// --------------------------------------------------------------- shares

fn shares(s: &State, c: Ctx, o: &OverviewData) -> El {
    let name = |d: Dim, v: &str| s.dim_value(d, v, None);
    let panels = [
        (
            "Projects",
            usage::with_misc(usage::shares(&o.by_project, Dim::Project, name), o.misc_usd),
            Some(View::Projects),
        ),
        (
            "Machines",
            usage::with_misc(usage::shares(&o.by_machine, Dim::Machine, name), o.misc_usd),
            Some(View::Machines),
        ),
        (
            "Models",
            usage::shares(&o.by_model, Dim::Model, name),
            Some(View::Models),
        ),
    ];
    let gap = 36.0;
    let (n, w) = widgets::columns(c.width, SHARE_MIN_W, 3, gap);
    let blocks = panels
        .into_iter()
        .map(|(title, rows, go)| {
            let weight = 1.5 + rows.len().min(SHARE_ROWS) as f32;
            (share_panel(c.p, title, &rows, w, go), weight)
        })
        .collect();
    widgets::masonry("shares", n, w, gap, blocks)
}

fn share_panel(p: Paint, title: &'static str, rows: &[Share], w: f32, go: Option<View>) -> El {
    let key = title.to_lowercase();
    let mut head = row()
        .items_center()
        .justify_between()
        .child(section(p, title, None));
    if let Some(v) = go {
        head = head.child(link(
            p,
            format!("go-{key}"),
            "See all",
            move |s: &mut State| s.set_view(v),
        ));
    }
    let mut out = col()
        .key(format!("share-{key}"))
        .gap(8.0)
        .child(head.mb(2.0));
    if rows.is_empty() {
        return out.child(note(p, "No usage in this range"));
    }
    let total: f64 = rows.iter().map(|r| r.cost.total()).sum();
    let frac = |c: f64| if total > 0.0 { c / total } else { 0.0 };
    let (local, misc): (Vec<&Share>, Vec<&Share>) = rows.iter().partition(|r| !r.misc);
    let fit = SHARE_ROWS.saturating_sub(misc.len());
    let (shown, rest) = if local.len() > fit {
        local.split_at(fit.saturating_sub(1))
    } else {
        (&local[..], &[][..])
    };
    let name_w = (w * 0.34).clamp(70.0, 200.0);
    let bar_w = (w - name_w - 48.0 - 76.0 - 3.0 * 10.0).clamp(24.0, 220.0);
    let line = |r: &Share| {
        let f = frac(r.cost.total());
        let pct = if r.misc {
            format!("~{}", share_pct(f))
        } else {
            share_pct(f)
        };
        row()
            .gap(10.0)
            .items_center()
            .child(
                text(r.name.clone())
                    .font(theme::BODY)
                    .color(if r.quiet { p.muted } else { p.text })
                    .w(name_w)
                    .truncate(),
            )
            .child(share_bar(
                p,
                f,
                bar_w,
                if r.misc { p.muted } else { p.accent },
                r.misc,
            ))
            .child(num(pct, 48.0, p.faint))
            .child(if r.misc {
                num(fmt::cost(&r.cost), 76.0, p.muted)
            } else {
                num_strong(fmt::cost(&r.cost), 76.0, p.text)
            })
    };
    for r in shown {
        out = out.child(line(r));
    }
    if !rest.is_empty() {
        let more: f64 = rest.iter().map(|r| r.cost.total()).sum();
        out = out.child(
            row()
                .gap(10.0)
                .items_center()
                .child(
                    text(format!("{} more", rest.len()))
                        .font(theme::BODY)
                        .color(p.muted)
                        .grow(1.0),
                )
                .child(num(fmt::usd(more), 76.0, p.muted)),
        );
    }
    for r in misc {
        out = out.child(line(r));
    }
    out
}

// --------------------------------------------------------------- recent

/// The latest sessions: live dot, age, provider, project, machine, title,
/// cost (the order of every session list). Provider and machine show when
/// the list has more than one; the machine goes first when narrow.
fn recent(s: &State, c: Ctx, o: &OverviewData) -> El {
    let p = c.p;
    let now = Utc::now();
    let mut out = col()
        .key("recent")
        .gap(4.0)
        .child(section(p, "Recent sessions", None).mb(6.0));
    let shown = &o.recent[..o.recent.len().min(RECENT_MAX)];
    let distinct = |f: &dyn Fn(&tracti_model::Session) -> String| {
        shown
            .iter()
            .map(f)
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    };
    let show_provider = distinct(&|x| x.provider.to_string()) > 1;
    let show_machine = distinct(&|x| x.machine.clone()) > 1 && c.width >= RECENT_MACHINE_FROM;
    for (i, sess) in shown.iter().enumerate() {
        let live = sess
            .last_at
            .is_some_and(|t| (now - t).num_minutes() < crate::ui::sessions::LIVE_MINUTES);
        let title =
            sess.title.as_deref().map(fmt::one_line).unwrap_or_else(|| {
                format!("{} {}", sess.provider, fmt::short_id(&sess.session_id))
            });
        let project = sess
            .project_id
            .as_deref()
            .map(|id| s.project_name(id))
            .unwrap_or_else(|| "no project".into());
        // A directory outside any repository (or no project) is muted.
        let quiet = sess.project_id.is_none() || fmt::is_path_name(&project);
        let (provider, id) = (sess.provider, sess.session_id.clone());
        let mut cells = vec![
            dot(if live { p.accent } else { Color::TRANSPARENT }),
            text(fmt::ago_short(sess.last_at, now))
                .font(theme::SMALL_NUM)
                .color(p.faint)
                .w(36.0),
        ];
        if show_provider {
            cells.push(
                text(sess.provider.short())
                    .font(theme::BODY)
                    .color(p.provider(sess.provider))
                    .w(56.0),
            );
        }
        cells.push(
            text(fmt::trunc_project(&project, 16))
                .font(theme::BODY)
                .color(if quiet { p.muted } else { p.text })
                .w(150.0)
                .truncate(),
        );
        if show_machine {
            cells.push(
                text(fmt::short_machine(&sess.machine))
                    .font(theme::BODY)
                    .color(p.muted)
                    .w(104.0)
                    .truncate(),
            );
        }
        cells.push(widgets::cell(title, p.muted).grow(1.0));
        cells.push(num_strong(fmt::cost(&sess.cost), widgets::W_COST, p.text));
        out = out.child(
            widgets::table_row(p, format!("recent-{i}"), false, cells).on_press(
                move |s: &mut State| {
                    s.flat = true;
                    s.select_session(provider, id.clone());
                    s.set_view(View::Sessions);
                },
            ),
        );
    }
    out
}
