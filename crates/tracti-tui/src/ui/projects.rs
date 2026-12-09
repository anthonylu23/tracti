//! Projects: cost share, sessions and activity per project; a note about
//! directories outside any repository (each its own project, muted).

use super::theme::{self, glyph};
use super::widgets::{self, Col, hbar, left_styled, right_styled};
use crate::app::App;
use crate::fmt;
use crate::worker::Slot;
use chrono::Utc;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row};

/// The share bar: its width with room to spare, least and most.
const SHARE: (u16, u16, u16) = (14, 8, 32);
const LAST_W: u16 = 5;
/// The name column wants no more than this (a long path keeps its end).
const NAME_MAX: u16 = 40;

pub fn draw(f: &mut Frame, area: Rect, app: &mut App) {
    let Some(data) = &app.projects.data else {
        return widgets::loading(f, area, app, Slot::Projects);
    };
    let now = Utc::now();
    // The note follows the table (header and rows) directly.
    let note_h = u16::from(!data.unresolved.is_empty()) * 2;
    let table_h = (data.projects.len() as u16 + 1).max(2);
    let [table_a, note_a, _] = Layout::vertical([
        Constraint::Max(table_h),
        Constraint::Length(note_h),
        Constraint::Fill(1),
    ])
    .areas(area);
    let total: f64 = data.projects.iter().map(|p| p.cost.total()).sum();
    // name, share, [machines], last, then sessions, tokens, cost.
    // Machines show while they fit (truncated) beside the rest at full
    // width.
    let usage = widgets::UsageCols::new(area.width, true);
    let name_want = data
        .projects
        .iter()
        .map(|p| widgets::cells(&p.project.name))
        .max()
        .unwrap_or(0)
        .clamp(7, NAME_MAX);
    let name = Col::fill(name_want, name_want.min(20));
    let share = Col::bar(SHARE.0, SHARE.1, SHARE.2);
    let machines = Col::text(
        data.projects
            .iter()
            .map(|p| widgets::cells(&p.machines.join(", ")))
            .max()
            .unwrap_or(0)
            .max(8),
        10,
    );
    let layout = |with_machines: bool, at_min: bool| {
        let mut c = vec![name, share];
        if with_machines {
            c.push(if at_min { machines.at_min() } else { machines });
        }
        c.push(Col::fixed(LAST_W));
        c.extend(usage.cols());
        c
    };
    let show_machines = widgets::fits(area.width, &layout(true, true));
    let ws = widgets::fit_cols(area.width, &layout(show_machines, false));
    let (name_w, share_w) = (ws[0] as usize, ws[1] as usize);
    let machines_w = if show_machines { ws[2] as usize } else { 0 };
    let rows: Vec<Row> = data
        .projects
        .iter()
        .map(|p| {
            let share = if total > 0.0 {
                p.cost.total() / total
            } else {
                0.0
            };
            // No project, or a directory outside any repository: muted, so
            // repositories stand out.
            let name =
                if p.project.id == "unassigned" || tracti_model::is_dir_project(&p.project.id) {
                    left_styled(fmt::trunc_project(&p.project.name, name_w), theme::muted())
                } else {
                    Cell::from(fmt::trunc(&p.project.name, name_w))
                };
            let mut cells = vec![
                name,
                Cell::from(Line::from(hbar(share, share_w, theme::accent()))),
            ];
            if show_machines {
                cells.push(left_styled(
                    fmt::trunc(&p.machines.join(", "), machines_w),
                    theme::muted(),
                ));
            }
            cells.push(right_styled(
                fmt::ago_short(p.last_active, now),
                theme::muted(),
            ));
            cells.extend(usage.cells(
                Some(p.sessions),
                Some(p.tokens.total()),
                widgets::cost_cell(&p.cost, 0),
            ));
            Row::new(cells)
        })
        .collect();
    let mut hdr = vec![("project", false), ("share", false)];
    if show_machines {
        hdr.push(("machines", false));
    }
    hdr.push(("last", true));
    hdr.extend(usage.header());
    let widths = widgets::lengths(&ws);
    let empty = rows.is_empty();
    f.render_stateful_widget(
        widgets::table(rows, widths, &hdr),
        table_a,
        &mut app.projects.state,
    );
    if empty {
        widgets::note(
            f,
            widgets::below_header(table_a),
            "no projects with usage in range",
        );
    }
    let Some(data) = &app.projects.data else {
        return;
    };
    if !data.unresolved.is_empty() {
        // (Their rows are the muted ones; a `[[rules]]` entry moves one
        // into a repository's project.)
        let n = data.unresolved.len();
        let line = Line::from(vec![
            Span::styled(format!("{} ", glyph::SEP), theme::muted()),
            Span::raw(format!(
                "{n} director{} outside any repository",
                if n == 1 { "y" } else { "ies" },
            )),
            Span::styled("   tracti projects --unresolved", theme::muted()),
        ]);
        f.render_widget(
            Paragraph::new(line),
            Rect {
                y: note_a.y + 1,
                height: 1,
                ..note_a
            },
        );
    }
}
