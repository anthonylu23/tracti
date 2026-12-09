//! Projects: each project's share of cost, machines, last activity and
//! usage; working directories matching no project on a warn line.

use super::Ctx;
use super::widgets::{self, head, header_row, note, num, share_bar};
use crate::state::{State, View};
use crate::theme;
use chrono::Utc;
use rune::{El, col, text};
use tracti_model::NodeId;
use tracti_view::fmt;
use tracti_view::usage::share_pct;
use tracti_view::worker::Slot;

/// Characters a directory project's path keeps in the name column.
const PATH_CHARS: usize = 40;

pub fn view(s: &State, c: Ctx) -> El {
    let p = c.p;
    let now = Utc::now();
    let Some(d) = &s.projects else {
        return if s.is_pending(Slot::Projects) {
            widgets::loading(p)
        } else {
            note(p, "No projects")
        };
    };
    let mut out = col().key("projects").gap(18.0);
    if d.projects.is_empty() {
        return out.child(note(p, "No usage in this range"));
    }
    let wide = c.wide();
    let total: f64 = d.projects.iter().map(|x| x.cost.total()).sum();
    let mut hdr = vec![
        head("Project", 0.0, p, false),
        head("Share", 140.0, p, false),
        head("", 44.0, p, true),
    ];
    if wide {
        hdr.push(head("Machines", 160.0, p, false));
    }
    hdr.push(head("Active", 52.0, p, true));
    hdr.extend(widgets::usage_header(p, wide, true));
    let mut table = col().gap(1.0).child(header_row(hdr));
    for (i, x) in d.projects.iter().enumerate() {
        let frac = if total > 0.0 {
            x.cost.total() / total
        } else {
            0.0
        };
        // No project, or a directory outside any repository: muted, so
        // repositories stand out. A long path keeps its end.
        let quiet = x.project.id == "unassigned" || tracti_model::is_dir_project(&x.project.id);
        let name = if x.project.id == "unassigned" {
            "no project".to_string()
        } else {
            fmt::trunc_project(&x.project.name, PATH_CHARS)
        };
        let mut cells = vec![
            widgets::cell(name, if quiet { p.muted } else { p.text }).grow(1.0),
            share_bar(p, frac, 140.0, p.accent, false),
            num(share_pct(frac), 44.0, p.faint),
        ];
        if wide {
            cells.push(
                text(x.machines.join(", "))
                    .font(theme::BODY)
                    .color(p.muted)
                    .w(160.0)
                    .truncate(),
            );
        }
        cells.push(num(fmt::ago_short(x.last_active, now), 52.0, p.faint));
        cells.extend(widgets::usage_block(
            p,
            wide,
            Some(x.sessions),
            &x.tokens,
            &x.cost,
            0,
        ));
        let id = x.project.id.clone();
        table = table.child(
            widgets::table_row(p, format!("project-{i}"), false, cells).on_press(
                move |s: &mut State| {
                    s.explore.filters = vec![NodeId::Project(id.clone())];
                    s.explore.group_by = vec![tracti_model::Dim::Session];
                    s.explore.bucket = None;
                    s.explore.data = None;
                    s.set_view(View::Explore);
                },
            ),
        );
    }
    out = out.child(table);
    if !d.unresolved.is_empty() {
        let sessions: u64 = d.unresolved.iter().map(|u| u.sessions).sum();
        let mut warn = col().gap(6.0).child(widgets::section(
            p,
            "Outside any repository",
            Some(format!(
                "{} directories, {sessions} sessions: each is its own project; \
                 [[rules]] in config.toml map one into a repository's",
                d.unresolved.len()
            )),
        ));
        for u in d.unresolved.iter().take(5) {
            warn = warn.child(
                text(format!(
                    "{} · {} · {}",
                    u.cwd,
                    u.machine,
                    fmt::cost(&u.cost)
                ))
                .font(theme::BODY)
                .color(p.muted)
                .truncate(),
            );
        }
        out = out.child(warn);
    }
    out
}
