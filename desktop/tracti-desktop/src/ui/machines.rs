//! Machines & compute: each machine's resources (see [`super::compute`]),
//! status, version, freshness and usage in range; failed pulls; the
//! detected logins with their usage.

use super::Ctx;
use super::overview::title_case;
use super::widgets::{self, dot, head, header_row, note, num, section};
use crate::state::State;
use crate::theme;
use chrono::{Duration, Utc};
use rune::{El, col, row, text};
use tracti_model::{Dim, Provider, UsageRow};
use tracti_view::fmt;
use tracti_view::worker::{MachinesData, Slot};

fn machine_usage<'a>(m: &'a MachinesData, name: &str) -> Option<&'a UsageRow> {
    m.by_machine
        .rows
        .iter()
        .find(|r| r.key.get(&Dim::Machine).map(String::as_str) == Some(name))
}

fn account_usage<'a>(m: &'a MachinesData, p: Provider, id: &str) -> Option<&'a UsageRow> {
    m.by_account.rows.iter().find(|r| {
        r.key.get(&Dim::Provider).map(String::as_str) == Some(p.as_str())
            && r.key.get(&Dim::Account).map(String::as_str) == Some(id)
    })
}

/// Compute on top, then machines and accounts.
pub fn view(s: &State, c: Ctx) -> El {
    col()
        .gap(26.0)
        .child(super::compute::view(s, c))
        .child(machines(s, c))
}

fn machines(s: &State, c: Ctx) -> El {
    let p = c.p;
    let now = Utc::now();
    let Some(m) = &s.machines else {
        return if s.is_pending(Slot::Machines) {
            widgets::loading(p)
        } else {
            note(p, "No machines")
        };
    };
    let wide = c.wide();
    let st = &m.status;
    let usage = |r: Option<&UsageRow>| -> Vec<El> {
        match r {
            Some(r) => widgets::usage_block(
                p,
                wide,
                Some(r.sessions),
                &r.tokens,
                &r.cost,
                r.unpriced_requests,
            ),
            None => widgets::usage_block(
                p,
                wide,
                Some(0),
                &Default::default(),
                &Default::default(),
                0,
            ),
        }
    };
    // Narrow (the window's least width): the version gives way, so the
    // name keeps room to be read.
    let mut hdr = vec![
        head("Machine", 0.0, p, false).min_w(widgets::NAME_MIN_W),
        head("OS", 90.0, p, false),
    ];
    if wide {
        hdr.push(head("Version", 70.0, p, false));
    }
    hdr.push(head("Synced", 64.0, p, true));
    hdr.extend(widgets::usage_header(p, wide, true));
    let mut table = col()
        .key("machines")
        .gap(1.0)
        .child(section(p, "Machines", None).mb(6.0))
        .child(header_row(hdr));
    for (i, mm) in st.machines.iter().enumerate() {
        let synced = mm.last_sync.unwrap_or(mm.last_seen);
        let err = st
            .peers
            .iter()
            .find(|x| x.machine.as_deref() == Some(mm.name.as_str()))
            .and_then(|x| x.last_error.as_deref());
        let lag = now - synced;
        let color = if err.is_some() || lag > Duration::hours(1) {
            p.warn
        } else {
            p.accent
        };
        let mut cells = vec![
            row()
                .grow(1.0)
                .min_w(widgets::NAME_MIN_W)
                .gap(8.0)
                .items_center()
                .child(dot(color))
                .child(
                    text(mm.name.clone())
                        .font(theme::STRONG)
                        .color(p.text)
                        .truncate(),
                ),
            text(mm.os.clone().unwrap_or_else(|| "–".into()))
                .font(theme::BODY)
                .color(p.muted)
                .w(90.0),
        ];
        if wide {
            cells.push(
                text(mm.version.clone().unwrap_or_else(|| "–".into()))
                    .font(theme::BODY)
                    .color(p.muted)
                    .w(70.0),
            );
        }
        // This machine is always current; a peer as of its last pull.
        cells.push(num(
            if mm.name == st.machine {
                "–".to_string()
            } else {
                fmt::ago_short(Some(synced), now)
            },
            64.0,
            if lag > Duration::hours(1) && mm.name != st.machine {
                p.warn
            } else {
                p.muted
            },
        ));
        cells.extend(usage(machine_usage(m, &mm.name)));
        table = table.child(widgets::table_row(p, format!("machine-{i}"), false, cells));
    }
    let mut out = col().gap(26.0).child(table);
    // No peers yet: the other machines are a search away.
    if st.peers.is_empty() && !s.is_remote() {
        out = out.child(
            row()
                .key("machines-add")
                .gap(12.0)
                .items_center()
                .child(note(p, "See your other machines here too:"))
                .child(widgets::button(p, "machines-find", "Find machines", |s| {
                    s.set_view(crate::state::View::Settings);
                    s.find_peers();
                })),
        );
    }
    let errors: Vec<_> = st
        .peers
        .iter()
        .filter_map(|x| Some((x, x.last_error.as_deref()?)))
        .collect();
    if !errors.is_empty() {
        let mut e = col().gap(4.0);
        for (peer, msg) in errors {
            e = e.child(
                text(format!(
                    "{}: {} (last pulled {})",
                    peer.peer,
                    fmt::one_line(msg),
                    fmt::ago(peer.last_pull, now)
                ))
                .font(theme::BODY)
                .color(p.warn)
                .truncate(),
            );
        }
        out = out.child(e);
    }
    // Narrow: the account id gives way (the provider and plan name it
    // well enough), and the machines list may get narrower.
    let machines_min = if wide { widgets::NAME_MIN_W } else { 80.0 };
    let mut hdr = vec![
        head("Provider", 100.0, p, false),
        head("Plan", 80.0, p, false),
    ];
    if wide {
        hdr.push(head("Account", 140.0, p, false).shrink().min_w(72.0));
    }
    hdr.push(head("Machines", 0.0, p, false).min_w(machines_min));
    hdr.extend(widgets::usage_header(p, wide, true));
    let mut accts = col()
        .key("accounts")
        .gap(1.0)
        .child(section(p, "Accounts", None).mb(6.0))
        .child(header_row(hdr));
    if m.accounts.is_empty() && m.unaccounted.is_empty() {
        accts = accts.child(note(p, "No logins found"));
    }
    for (i, a) in m.accounts.iter().enumerate() {
        let mut cells = vec![
            row()
                .w(100.0)
                .gap(6.0)
                .items_center()
                .child(dot(p.provider(a.provider)))
                .child(
                    text(title_case(a.provider.as_str()))
                        .font(theme::STRONG)
                        .color(p.text),
                ),
            text(a.plan.clone().unwrap_or_else(|| "–".into()))
                .font(theme::BODY)
                .color(p.text)
                .w(80.0),
        ];
        if wide {
            cells.push(
                text(
                    a.label
                        .clone()
                        .unwrap_or_else(|| a.account_id.chars().take(8).collect()),
                )
                .font(theme::BODY)
                .color(p.muted)
                .w(140.0)
                .shrink()
                .min_w(72.0)
                .truncate(),
            );
        }
        cells.push(
            widgets::cell(a.machines.join(", "), p.muted)
                .grow(1.0)
                .min_w(machines_min),
        );
        cells.extend(usage(account_usage(m, a.provider, &a.account_id)));
        accts = accts.child(widgets::table_row(p, format!("account-{i}"), false, cells));
        if a.plan_history.len() > 1 {
            for line in tracti_view::plan::history_lines(a) {
                accts = accts.child(note(p, line).ml(18.0));
            }
        }
    }
    for (i, (pr, machines)) in m.unaccounted.iter().enumerate() {
        let mut cells = vec![
            row()
                .w(100.0)
                .gap(6.0)
                .items_center()
                .child(dot(p.provider(*pr)))
                .child(
                    text(title_case(pr.as_str()))
                        .font(theme::STRONG)
                        .color(p.text),
                ),
            text("–").font(theme::BODY).color(p.muted).w(80.0),
        ];
        if wide {
            cells.push(
                text("–")
                    .font(theme::BODY)
                    .color(p.muted)
                    .w(140.0)
                    .shrink()
                    .min_w(72.0),
            );
        }
        cells.push(
            widgets::cell(machines.join(", "), p.muted)
                .grow(1.0)
                .min_w(machines_min),
        );
        cells.extend(usage(account_usage(m, *pr, "unknown")));
        accts = accts.child(widgets::table_row(
            p,
            format!("unaccounted-{i}"),
            false,
            cells,
        ));
    }
    out.child(accts)
}
