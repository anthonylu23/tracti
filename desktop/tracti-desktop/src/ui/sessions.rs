//! Sessions: the usage tree (account → project → session → subagents,
//! with plan use and allocations, edited below it) or a flat list of
//! sessions with the selected one's details.

use super::Ctx;
use super::widgets::{
    self, button, chip, head, header_row, note, num, num_strong, section, share_bar,
};
use crate::state::State;
use crate::theme::{self, Paint};
use chrono::{DateTime, Utc};
use rune::{Color, El, col, el, row, text, text_input};
use tracti_model::{
    AllocState, AllocWindow, AllocationStatus, Limit, NodeId, PlanShare, Session, SessionKind,
    TreeNodeKind,
};
use tracti_view::fmt;
use tracti_view::plan::limit_text;
use tracti_view::worker::{AlertsData, Slot};

/// Active in the last this many minutes: live.
pub const LIVE_MINUTES: i64 = 10;

pub fn view(s: &State, c: Ctx) -> El {
    let p = c.p;
    let switch = widgets::segmented(
        p,
        "view-switch",
        &["Tree", "List"],
        Some(usize::from(s.flat)),
        64.0,
        |s, i| {
            if s.flat != (i == 1) {
                s.toggle_flat()
            }
        },
    );
    let body = if s.flat { flat(s, c) } else { tree(s, c) };
    col()
        .key("sessions")
        .gap(18.0)
        .child(row().child(switch))
        .child(body)
}

// ----------------------------------------------------------------- tree

fn plan_text(kind: TreeNodeKind, p: Option<&PlanShare>) -> (String, bool) {
    let Some(p) = p else {
        return (String::new(), false);
    };
    let w = if p.window_minutes == 300 {
        "5h"
    } else {
        "week"
    };
    match kind {
        TreeNodeKind::Misc => match (p.used_percent, p.misc_percent) {
            (None, _) | (_, None) => (String::new(), true),
            (_, Some(m)) => (format!("~{m:.0}% {w}"), true),
        },
        _ => match p.used_percent {
            Some(u) => (format!("{u:.0}% {w}"), false),
            None => (String::new(), false),
        },
    }
}

fn window_abbrev(w: AllocWindow) -> &'static str {
    match w {
        AllocWindow::FiveHour => "5h",
        AllocWindow::Weekly => "Week",
        AllocWindow::Day => "Day",
        AllocWindow::Month => "Month",
    }
}

fn state_color(p: Paint, s: AllocState) -> Color {
    match s {
        AllocState::Over => p.danger,
        AllocState::Warn => p.warn,
        AllocState::Ok | AllocState::Unknown => p.muted,
    }
}

/// A node's own allocations: the worst as `wk 82%`, `+n` for the others.
fn alloc_text(p: Paint, a: &AlertsData, id: Option<&NodeId>) -> (String, Color) {
    let Some(id) = id else {
        return (String::new(), p.muted);
    };
    let Some((s, others)) = a.limit_summary(id) else {
        return (String::new(), p.muted);
    };
    let mut t = format!(
        "{} {}",
        window_abbrev(s.allocation.window),
        s.fraction
            .map_or_else(|| "?".into(), |f| format!("{:.0}%", f * 100.0))
    );
    if others > 0 {
        t.push_str(&format!(" +{others}"));
    }
    (t, state_color(p, s.state))
}

fn tree(s: &State, c: Ctx) -> El {
    let p = c.p;
    let now = Utc::now();
    if s.tree.root.is_none() {
        return if s.is_pending(Slot::Tree) {
            widgets::loading(p)
        } else {
            note(p, "No usage in this range")
        };
    }
    let with_limits = s.alerts.as_ref().is_some_and(|a| !a.allocations.is_empty());
    let wide = c.wide();
    let mut hdr = vec![
        head("", 0.0, p, false),
        head("Plan", 84.0, p, true),
        head("Active", 52.0, p, true),
    ];
    if wide {
        hdr.push(head("Tokens", widgets::W_TOKENS, p, true));
    }
    hdr.push(head("Cost", widgets::W_COST, p, true));
    if with_limits {
        hdr.push(head("Limit", 80.0, p, true));
    }
    let mut table = col().key("tree").gap(1.0).child(header_row(hdr));
    for (i, r) in s.tree.rows.iter().enumerate() {
        let Some(n) = s.tree.node(&r.path) else {
            continue;
        };
        let selected = s.tree.selected == Some(i);
        let misc = n.kind == TreeNodeKind::Misc;
        // A misc node with nothing to estimate says nothing.
        if misc
            && !selected
            && n.id
                .as_ref()
                .is_none_or(|id| s.allocations_of(id).is_empty())
            && plan_text(n.kind, n.plan.as_ref()).0.is_empty()
            && n.plan.as_ref().and_then(|x| x.est_cost_usd).is_none()
        {
            continue;
        }
        let disclosure = if r.has_children {
            if r.expanded { "▾" } else { "▸" }
        } else {
            ""
        };
        let name_color = match n.kind {
            TreeNodeKind::Account => p.text,
            TreeNodeKind::Misc => p.muted,
            _ if n.label == "no project" => p.muted,
            _ => p.text,
        };
        let name_font = if n.kind == TreeNodeKind::Account {
            theme::STRONG
        } else {
            theme::BODY
        };
        let name = row()
            .grow(1.0)
            .min_w(0.0)
            .gap(4.0)
            .items_center()
            .pl(r.depth as f32 * 18.0)
            .child(
                text(disclosure)
                    .key(format!("disc-{i}"))
                    .font(theme::SMALL)
                    .color(p.faint)
                    .w(12.0)
                    .on_press(move |s: &mut State| s.tree.toggle(i)),
            )
            .child(
                text(n.label.clone())
                    .font(name_font)
                    .color(name_color)
                    .truncate()
                    .min_w(0.0),
            );
        let (plan, plan_muted) = plan_text(n.kind, n.plan.as_ref());
        let mut cells = vec![
            name,
            num(plan, 84.0, if plan_muted { p.muted } else { p.text }),
            num(fmt::ago_short(n.last_at, now), 52.0, p.faint),
        ];
        if wide {
            cells.push(num(
                if misc {
                    String::new()
                } else {
                    fmt::tokens(n.tokens.total())
                },
                widgets::W_TOKENS,
                p.muted,
            ));
        }
        cells.push(if misc {
            let est = n.plan.as_ref().and_then(|x| x.est_cost_usd);
            num(
                est.map(|v| format!("≈{}", fmt::usd(v))).unwrap_or_default(),
                widgets::W_COST,
                p.muted,
            )
        } else {
            num_strong(fmt::cost(&n.cost), widgets::W_COST, p.text)
        });
        if with_limits && let Some(a) = &s.alerts {
            let (t, color) = alloc_text(p, a, n.id.as_ref());
            cells.push(num(t, 80.0, color));
        }
        table = table.child(
            widgets::table_row(p, format!("tree-{}", r.key), selected, cells)
                .on_press(move |s: &mut State| {
                    if s.tree.selected == Some(i) {
                        s.tree.toggle(i);
                    } else {
                        s.tree.selected = Some(i);
                        s.alloc = None;
                    }
                })
                .on_double_press(move |s: &mut State| s.explore_tree_node(i)),
        );
    }
    let mut out = col().gap(26.0).child(table);
    if s.alloc.is_none()
        && let Some(panel) = alloc_panel(s, c)
    {
        out = out.child(panel);
    }
    out
}

/// The selected node's limits while the editor is closed.
fn alloc_panel(s: &State, c: Ctx) -> Option<El> {
    let p = c.p;
    let node = s.tree.selected_node()?;
    let id = node.id.clone()?;
    let statuses: Vec<&AllocationStatus> = s
        .alerts
        .as_ref()
        .map(|a| a.for_node(&id).collect())
        .unwrap_or_default();
    let mut out =
        col()
            .key("alloc-panel")
            .gap(9.0)
            .child(section(p, "Limits", Some(node.label.clone())));
    let allocs = s.allocations_of(&id);
    if allocs.is_empty() && s.alloc.is_none() {
        out = out.child(note(p, "None set"));
    }
    for a in allocs {
        let st = statuses.iter().find(|x| x.allocation.window == a.window);
        let color = st.map_or(p.muted, |x| match x.state {
            AllocState::Ok => p.accent,
            other => state_color(p, other),
        });
        let frac = st.and_then(|x| x.fraction);
        let used = st.map_or_else(
            || "–".into(),
            |x| match x.allocation.limit {
                Limit::Usd(_) => fmt::usd(x.used_usd),
                Limit::Percent(_) => x
                    .used_percent
                    .map_or_else(|| "?".into(), |v| format!("{v:.1}%")),
            },
        );
        let state = match st.map(|x| x.state) {
            Some(AllocState::Over) => "over",
            Some(AllocState::Warn) => "near",
            _ => "",
        };
        let (nid, w) = (id.clone(), a.window);
        out = out.child(
            row()
                .gap(12.0)
                .items_center()
                .child(
                    text(window_abbrev(a.window))
                        .font(theme::BODY)
                        .color(p.muted)
                        .w(60.0),
                )
                .child(share_bar(
                    p,
                    frac.unwrap_or(0.0),
                    (c.width - 440.0).clamp(28.0, 160.0),
                    color,
                    false,
                ))
                .child(num_strong(
                    frac.map_or_else(|| "?".into(), |x| format!("{:.0}%", x * 100.0)),
                    44.0,
                    p.text,
                ))
                .child(
                    text(format!("{used} of {}", limit_text(&a.limit)))
                        .font(theme::NUM)
                        .color(p.muted)
                        .w(150.0)
                        .nowrap(),
                )
                .child(text(state).font(theme::STRONG).color(color).w(40.0))
                .child(
                    text("Remove")
                        .key(format!("alloc-del-{}", a.window))
                        .role("button")
                        .font(theme::SMALL)
                        .color(p.accent)
                        .on_press(move |s: &mut State| s.begin_alloc(nid.clone(), w, true)),
                ),
        );
        let pools: Vec<_> = statuses
            .iter()
            .filter(|st| st.allocation.window == a.window)
            .filter_map(|st| {
                Some(format!(
                    "{} {}",
                    st.pool_label()?,
                    st.used_percent
                        .map_or_else(|| "unknown".to_owned(), |pct| format!("{pct:.1}%"))
                ))
            })
            .collect();
        if !pools.is_empty() {
            out = out.child(note(p, pools.join("  ·  ")));
        }
    }
    Some(
        out.child(
            row()
                .pt(4.0)
                .child(button(p, "alloc-open", "Set limit", |s| s.open_alloc())),
        ),
    )
}

/// This panel lives outside the tree's scroll area. It must still render
/// when a refresh removes the last row or selects a different project.
pub(super) fn alloc_editor(s: &State, c: Ctx) -> Option<El> {
    let f = s.alloc.as_ref()?;
    let p = c.p;
    if let Some(reason) = s.alloc_problem(f) {
        return Some(
            col()
                .key("alloc-stale")
                .gap(8.0)
                .child(section(
                    p,
                    "Limit draft",
                    Some(format!("{} · {}", f.node, window_abbrev(f.window))),
                ))
                .child(note(p, reason))
                .child(
                    row().child(button(p, "alloc-discard", "Discard draft", |s| {
                        s.alloc = None
                    })),
                ),
        );
    }
    let target = s.tree.selected_node()?.label.clone();
    let mut editor = col().key("alloc-panel").gap(8.0);
    if f.removing {
        editor = editor
            .child(section(p, "Remove limit", Some(target)))
            .child(note(
                p,
                format!(
                    "Remove the {} limit of {} from {}?",
                    f.window.label(),
                    f.limit.text,
                    f.node
                ),
            ))
            .child(
                row()
                    .gap(8.0)
                    .child(button(p, "alloc-cancel", "Cancel", |s| s.alloc = None))
                    .child(button(p, "alloc-confirm-remove", "Remove limit", |s| {
                        s.confirm_remove_alloc()
                    })),
            );
    } else {
        editor = editor
            .child(section(p, "Set limit", Some(target)))
            .child(alloc_form(p, f, c.width));
    }
    Some(editor)
}

fn alloc_form(p: Paint, f: &crate::state::AllocForm, width: f32) -> El {
    let mut windows = row()
        .gap(2.0)
        .items_center()
        .child(text("Window").font(theme::BODY).color(p.muted).w(60.0));
    for w in AllocWindow::ALL {
        windows = windows.child(chip(
            p,
            format!("alloc-w-{}", w.as_str()),
            window_abbrev(w),
            f.window == w,
            move |s| s.set_alloc_window(w),
        ));
    }
    let input = row()
        .key("alloc-limit-field")
        .w(160.0)
        .h(28.0)
        .px(8.0)
        .items_center()
        .radius(6.0)
        .fill(p.control_track)
        .child(
            text_input(&f.limit, theme::NUM)
                .key("alloc-limit")
                .label("Limit")
                .single_line()
                .autofocus()
                .color(p.text)
                .grow(1.0)
                .on_edit(|s: &mut State| &mut s.alloc.as_mut().expect("form open").limit)
                .on_submit(|s: &mut State, _| s.save_alloc()),
        );
    let amount = row()
        .gap(12.0)
        .items_center()
        .child(text("Limit").font(theme::BODY).color(p.muted).w(60.0))
        .child(input);
    let hint = match f.window {
        AllocWindow::Day | AllocWindow::Month => "Amount in USD, e.g. $50",
        _ => "USD or plan share, e.g. $50 or 20%",
    };
    let actions = row()
        .gap(8.0)
        .child(button(
            p,
            "alloc-save",
            if f.saving.is_some() {
                "Saving…"
            } else {
                "Save"
            },
            |s| s.save_alloc(),
        ))
        .child(button(p, "alloc-cancel", "Cancel", |s| s.alloc = None));
    let hint = text(hint).font(theme::SMALL).color(p.muted);
    let mut c = col().key("alloc-form").gap(8.0).child(windows);
    c = if width >= 640.0 {
        c.child(amount.child(actions).child(hint))
    } else {
        c.child(amount.child(actions)).child(hint.pl(72.0))
    };
    if let Some(e) = &f.error {
        c = c.child(text(e.clone()).font(theme::SMALL).color(p.danger).pl(72.0));
    }
    c
}

// ----------------------------------------------------------------- flat

pub fn session_title(s: &Session) -> String {
    match &s.title {
        Some(t) => fmt::one_line(t),
        None => format!("{} {}", s.provider, fmt::short_id(&s.session_id)),
    }
}

fn is_live(s: &Session, now: DateTime<Utc>) -> bool {
    s.last_at
        .is_some_and(|t| (now - t).num_minutes() < LIVE_MINUTES)
}

fn models_text(models: &[String]) -> String {
    match models {
        [] => String::new(),
        [one] => one.clone(),
        [first, rest @ ..] => format!("{first} +{}", rest.len()),
    }
}

fn flat(s: &State, c: Ctx) -> El {
    let p = c.p;
    let now = Utc::now();
    let Some(list) = &s.sessions else {
        return if s.is_pending(Slot::Sessions) {
            widgets::loading(p)
        } else {
            note(p, "No sessions in this range")
        };
    };
    if list.is_empty() {
        return note(p, "No sessions in this range");
    }
    let side = c.width >= 900.0;
    let list_w = if side { c.width * 0.58 } else { c.width };
    // Provider, project, machine, then the title: the order of every
    // session list. Provider and machine show when the list has more than
    // one; the machine only when wide (the detail pane names it too), so
    // the title is not squeezed first.
    let distinct = |f: &dyn Fn(&Session) -> String| {
        list.iter()
            .map(f)
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    };
    let show_provider = distinct(&|x| x.provider.to_string()) > 1;
    let many_machines = distinct(&|x| x.machine.clone()) > 1;
    let wide = list_w >= widgets::NARROW * 0.8;
    let machine_col = many_machines && list_w >= widgets::NARROW;
    let mut hdr = vec![el().w(8.0)];
    if show_provider {
        hdr.push(head("Provider", 56.0, p, false));
    }
    hdr.push(head("Project", 120.0, p, false).shrink().min_w(64.0));
    if machine_col {
        hdr.push(head("Machine", 96.0, p, false).shrink().min_w(56.0));
    }
    hdr.push(head("Session", 0.0, p, false).min_w(widgets::NAME_MIN_W));
    if wide {
        hdr.push(head("Tokens", widgets::W_TOKENS, p, true));
    }
    hdr.push(head("Cost", widgets::W_COST, p, true));
    let mut table = col().key("flat").gap(1.0).w(list_w).child(header_row(hdr));
    for sess in list.iter().take(400) {
        let selected = s.session_sel.as_ref() == Some(&(sess.provider, sess.session_id.clone()));
        let untitled = sess.title.is_none();
        let project = sess
            .project_id
            .as_deref()
            .map(|id| s.project_name(id))
            .unwrap_or_else(|| "no project".into());
        let quiet = sess.project_id.is_none() || fmt::is_path_name(&project);
        let mut cells = vec![widgets::dot(if is_live(sess, now) {
            p.accent
        } else {
            Color::TRANSPARENT
        })];
        if show_provider {
            cells.push(
                text(sess.provider.short())
                    .font(theme::BODY)
                    .color(p.provider(sess.provider))
                    .w(56.0),
            );
        }
        cells.push(
            text(fmt::trunc_project(&project, 12))
                .font(theme::BODY)
                .color(if quiet { p.muted } else { p.text })
                .w(120.0)
                .shrink()
                .min_w(64.0)
                .truncate(),
        );
        if machine_col {
            cells.push(
                text(fmt::short_machine(&sess.machine))
                    .font(theme::BODY)
                    .color(p.muted)
                    .w(96.0)
                    .shrink()
                    .min_w(56.0)
                    .truncate(),
            );
        }
        cells.push(
            widgets::cell(session_title(sess), if untitled { p.muted } else { p.text })
                .grow(1.0)
                .min_w(widgets::NAME_MIN_W),
        );
        if wide {
            cells.push(num(
                fmt::tokens(sess.tokens.total()),
                widgets::W_TOKENS,
                p.muted,
            ));
        }
        cells.push(num_strong(fmt::cost(&sess.cost), widgets::W_COST, p.text));
        let (provider, id) = (sess.provider, sess.session_id.clone());
        table = table.child(
            widgets::table_row(
                p,
                format!("sess-{}-{}", sess.provider, sess.session_id),
                selected,
                cells,
            )
            .on_press(move |s: &mut State| s.select_session(provider, id.clone())),
        );
    }
    let detail = detail(s, p, now);
    if side {
        row()
            .gap(32.0)
            .items_start()
            .child(table)
            .child(detail.grow(1.0).min_w(0.0))
    } else {
        col().gap(26.0).child(detail).child(table)
    }
}

fn detail(s: &State, p: Paint, now: DateTime<Utc>) -> El {
    let Some(d) = &s.detail else {
        return col().key("detail");
    };
    let sess = &d.session;
    let mut c = col().key("detail").gap(9.0).child(
        text(session_title(sess))
            .font(theme::TITLE)
            .color(p.text)
            .max_lines(3)
            .mb(4.0),
    );
    let project = sess
        .project_id
        .as_deref()
        .map(|id| s.project_name(id))
        .unwrap_or_else(|| "no project".into());
    let mut where_ = format!("{project} · {}", sess.machine);
    if let Some(b) = &sess.git_branch {
        where_.push_str(&format!(" · {b}"));
    }
    let kv = |k: &str, v: String| widgets::kv(p, k, text(v).font(theme::BODY).color(p.text));
    c = c.child(kv("Where", where_));
    c = c.child(kv(
        "Session",
        format!("{} · {}", sess.provider, fmt::short_id(&sess.session_id)),
    ));
    if let Some(a) = &sess.account_id {
        c = c.child(kv(
            "Account",
            s.account_name(&tracti_model::ids::account_key(a)),
        ));
    }
    if !sess.models.is_empty() {
        c = c.child(kv("Models", sess.models.join(", ")));
    }
    let active = match (sess.started_at, sess.last_at) {
        (Some(a), Some(b)) => format!(
            "{} → {}{}",
            fmt::local(a, true),
            fmt::ago(Some(b), now),
            if is_live(sess, now) { " · live" } else { "" }
        ),
        _ => "–".into(),
    };
    c = c.child(kv("Active", active));
    let t = &sess.tokens;
    c = c.child(widgets::kv(
        p,
        "Cost",
        text(fmt::cost_exact(&sess.cost))
            .font(theme::NUM_STRONG)
            .color(p.text),
    ));
    c = c.child(kv("Tokens", fmt::tokens(t.total())));
    let cacheable = t.input + t.cache_read;
    if cacheable > 0 {
        let hit = t.cache_read as f64 / cacheable as f64;
        c = c.child(widgets::kv(
            p,
            "Cache hit",
            row()
                .gap(10.0)
                .items_center()
                .child(share_bar(p, hit, 120.0, p.accent, false))
                .child(
                    text(format!("{:.0}%", hit * 100.0))
                        .font(theme::NUM)
                        .color(p.text),
                ),
        ));
    }
    let mut launched: Vec<String> = Vec::new();
    for l in &sess.launches {
        let mut parts = Vec::new();
        if let Some(src) = &l.source {
            parts.push(src.clone());
        }
        if !l.tags.is_empty() {
            parts.push(l.tags.join(" "));
        }
        if let Some(lbl) = l.rex_label.as_ref().or(l.rex_block.as_ref()) {
            parts.push(format!("pane {lbl}"));
        }
        let line = parts.join(" · ");
        if !line.is_empty() && !launched.contains(&line) {
            launched.push(line);
        }
    }
    if !launched.is_empty() {
        c = c.child(kv("Launched", launched.join(", ")));
    }
    if !d.children.is_empty() {
        c = c.child(section(p, "Subagents and continuations", None).mt(10.0));
        for ch in d.children.iter().take(12) {
            let kind = match ch.kind {
                SessionKind::Subagent => "subagent",
                SessionKind::Continuation => "continued",
                SessionKind::Main => "session",
            };
            c = c.child(
                row()
                    .gap(10.0)
                    .items_center()
                    .child(text(kind).font(theme::SMALL).color(p.faint).w(64.0))
                    .child(
                        widgets::cell(
                            ch.agent_name.clone().unwrap_or_else(|| session_title(ch)),
                            p.text,
                        )
                        .grow(1.0),
                    )
                    .child(
                        text(models_text(&ch.models))
                            .font(theme::SMALL)
                            .color(p.muted)
                            .w(120.0)
                            .truncate(),
                    )
                    .child(num_strong(fmt::cost(&ch.cost), widgets::W_COST, p.text)),
            );
        }
    }
    c
}
