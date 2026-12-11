//! The compute section of Machines & compute: one row per machine with
//! its CPU, memory, GPU, temperatures, disk, load and uptime, and an hour
//! of CPU and GPU use as sparklines. Extra GPUs get a row of their own.

use super::theme::{self, glyph};
use super::widgets::{self, Col, left_styled, right_styled, section};
use crate::app::App;
use crate::fmt;
use crate::worker::Slot;
use chrono::{DateTime, Utc};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row};
use tracti_model::{GpuStats, MachineSystem};
use tracti_view::compute::{self as cv, Freshness, Level};

/// Lines the section takes for `app`'s data (label, header, rows).
pub fn height(app: &App) -> u16 {
    let rows = match &app.compute {
        Some(c) if !c.machines.is_empty() => c
            .machines
            .iter()
            .map(|m| 1 + m.latest.as_ref().map_or(0, |s| s.other_gpus().count()))
            .sum::<usize>(),
        _ => 1,
    };
    2 + rows as u16 + u16::from(missing_note(app).is_some())
}

/// Machines that never reported resources (an older tracti there).
fn missing_note(app: &App) -> Option<String> {
    let c = app.compute.as_ref()?;
    let names: Vec<&str> = c
        .machines
        .iter()
        .filter(|m| m.latest.is_none())
        .map(|m| m.machine.as_str())
        .collect();
    (!names.is_empty()).then(|| {
        format!(
            "no resources from {}: update tracti there",
            names.join(", ")
        )
    })
}

fn level_style(l: Level) -> Style {
    match l {
        Level::Ok => theme::text(),
        Level::Warn => theme::warn(),
        Level::Alert => theme::danger(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum C {
    Name,
    Age,
    Cpu,
    CpuSpark,
    CpuTemp,
    Load,
    Mem,
    Swap,
    Gpu,
    GpuSpark,
    Vram,
    GpuTemp,
    Disk,
    Up,
    Hw,
}

impl C {
    fn header(self) -> (&'static str, bool) {
        match self {
            C::Name => ("", false),
            C::Age => ("seen", true),
            C::Cpu => ("cpu", true),
            C::CpuSpark => ("last hour", false),
            C::CpuTemp => ("temp", true),
            C::Load => ("load", true),
            C::Mem => ("memory", true),
            C::Swap => ("swap", true),
            C::Gpu => ("gpu", true),
            C::GpuSpark => ("last hour", false),
            C::Vram => ("vram", true),
            C::GpuTemp => ("temp", true),
            C::Disk => ("disk", true),
            C::Up => ("up", true),
            C::Hw => ("hardware", false),
        }
    }

    /// Dropped first when the table does not fit (higher drops sooner).
    fn drop_rank(self) -> u8 {
        match self {
            C::Name | C::Cpu | C::Mem | C::Gpu => 0,
            C::CpuTemp | C::GpuTemp => 1,
            C::Vram => 2,
            C::Age => 3,
            C::CpuSpark => 4,
            C::GpuSpark => 5,
            C::Disk => 6,
            C::Load => 7,
            C::Swap => 8,
            C::Up => 9,
            C::Hw => 10,
        }
    }
}

pub fn draw(f: &mut Frame, area: Rect, app: &App) {
    let [head, body] = ratatui::layout::Layout::vertical([
        ratatui::layout::Constraint::Length(1),
        ratatui::layout::Constraint::Fill(1),
    ])
    .areas(area);
    let Some(data) = &app.compute else {
        f.render_widget(Paragraph::new(section("compute", None)), head);
        return widgets::loading(f, body, app, Slot::Compute);
    };
    let aside = if data.unsupported {
        Some("the server's tracti is too old to report resources".to_string())
    } else {
        Some(format!(
            "sampled every few seconds {} last hour",
            glyph::SEP
        ))
    };
    f.render_widget(Paragraph::new(section("compute", aside)), head);
    if data.machines.is_empty() {
        return widgets::note(f, body, "no machines");
    }
    let now = data.at;
    let ms = &data.machines;

    let name_want = ms
        .iter()
        .map(|m| widgets::cells(&m.machine) + 2)
        .chain(ms.iter().flat_map(|m| {
            m.latest.iter().flat_map(|s| {
                s.other_gpus()
                    .map(|g| widgets::cells(&cv::short_hw(&g.name)) + 2)
            })
        }))
        .max()
        .unwrap_or(8)
        .max(8);
    let mem_want = ms
        .iter()
        .filter_map(|m| m.latest.as_ref())
        .map(|s| widgets::cells(&cv::used_of(s.memory.used, s.memory.total)))
        .max()
        .unwrap_or(6)
        .max(6);
    let hw_want = ms
        .iter()
        .map(|m| widgets::cells(&hardware(m)))
        .max()
        .unwrap_or(8)
        .max(8);
    let col = |c: C| -> Col {
        match c {
            C::Name => Col::text(name_want, 8),
            C::Age => Col::fixed(4),
            C::Cpu | C::Gpu | C::Disk => Col::fixed(4),
            C::CpuSpark | C::GpuSpark => Col::bar(12, 8, 30),
            C::CpuTemp | C::GpuTemp => Col::fixed(4),
            C::Load => Col::fixed(5),
            C::Mem => Col::fixed(mem_want),
            C::Swap | C::Vram => Col::fixed(mem_want.min(11)),
            C::Up => Col::fixed(6),
            C::Hw => Col::fill(hw_want, 10),
        }
    };
    let mut shown = vec![
        C::Name,
        C::Age,
        C::Cpu,
        C::CpuSpark,
        C::CpuTemp,
        C::Load,
        C::Mem,
        C::Swap,
        C::Gpu,
        C::GpuSpark,
        C::Vram,
        C::GpuTemp,
        C::Disk,
        C::Up,
        C::Hw,
    ];
    // Drop columns, least useful first, until the rest fit (only the
    // essential ones are ever truncated).
    while !widgets::fits(
        area.width,
        &shown.iter().map(|c| col(*c)).collect::<Vec<_>>(),
    ) {
        let Some(i) = (0..shown.len())
            .filter(|i| shown[*i].drop_rank() > 0)
            .max_by_key(|i| shown[*i].drop_rank())
        else {
            break;
        };
        shown.remove(i);
    }
    let cols: Vec<Col> = shown.iter().map(|c| col(*c)).collect();
    let ws = widgets::fit_cols(area.width, &cols);
    let width_of = |c: C| shown.iter().position(|x| *x == c).map(|i| ws[i] as usize);

    let mut rows = Vec::new();
    for m in ms {
        let fresh = cv::freshness(m, now);
        rows.push(Row::new(
            shown
                .iter()
                .map(|c| machine_cell(*c, m, fresh, now, width_of(*c).unwrap_or(0)))
                .collect::<Vec<_>>(),
        ));
        let Some(s) = &m.latest else { continue };
        let muted = fresh != Freshness::Live;
        for g in s.other_gpus() {
            rows.push(Row::new(
                shown
                    .iter()
                    .map(|c| gpu_cell(*c, g, muted, width_of(*c).unwrap_or(0)))
                    .collect::<Vec<_>>(),
            ));
        }
    }
    let n_rows = rows.len() as u16;
    let hdr: Vec<(&str, bool)> = shown.iter().map(|c| c.header()).collect();
    f.render_widget(widgets::table(rows, widgets::lengths(&ws), &hdr), body);
    if let Some(note) = missing_note(app) {
        let y = body.y + 1 + n_rows;
        if y < body.bottom() {
            let line = Rect {
                y,
                height: 1,
                ..body
            };
            widgets::note(f, line, &note);
        }
    }
}

/// `Ryzen 9 9950X3D · RTX 5080`.
fn hardware(m: &MachineSystem) -> String {
    let Some(s) = &m.latest else {
        return String::new();
    };
    let mut parts: Vec<String> = s.cpu.model.iter().map(|c| cv::short_hw(c)).collect();
    if let Some(g) = s.primary_gpu() {
        let name = cv::short_hw(&g.name);
        if !parts.iter().any(|p| name.starts_with(p.as_str())) {
            parts.push(name);
        }
    }
    parts.join(&format!(" {} ", glyph::SEP))
}

fn spark_cell(values: Vec<Option<f32>>, muted: bool) -> Cell<'static> {
    let style = if muted {
        theme::muted()
    } else {
        theme::accent()
    };
    Cell::from(Line::from(Span::styled(cv::spark(&values), style)))
}

fn machine_cell(
    c: C,
    m: &MachineSystem,
    fresh: Freshness,
    now: DateTime<Utc>,
    width: usize,
) -> Cell<'static> {
    let muted = fresh != Freshness::Live;
    let dash = || right_styled("–", theme::muted());
    let val = |text: String, l: Level| {
        right_styled(
            text,
            if muted {
                theme::muted()
            } else {
                level_style(l)
            },
        )
    };
    let Some(s) = &m.latest else {
        return match c {
            C::Name => Cell::from(Line::from(vec![
                Span::styled(format!("{} ", glyph::LIVE), theme::muted()),
                Span::styled(
                    fmt::trunc(&m.machine, width.saturating_sub(2)),
                    theme::strong(),
                ),
            ])),
            C::Hw => left_styled(fmt::trunc(&hardware(m), width), theme::muted()),
            C::CpuSpark | C::GpuSpark => Cell::from(""),
            _ => dash(),
        };
    };
    let gpu = s.primary_gpu();
    match c {
        C::Name => {
            // Accent when all is well, else the worst reading's level;
            // a stale sample warns.
            let dot = match (fresh, cv::worst(s)) {
                (Freshness::Live, Level::Ok) => theme::accent(),
                (Freshness::Live, l) => level_style(l),
                _ => theme::warn(),
            };
            Cell::from(Line::from(vec![
                Span::styled(format!("{} ", glyph::LIVE), dot),
                Span::styled(
                    fmt::trunc(&m.machine, width.saturating_sub(2)),
                    theme::strong(),
                ),
            ]))
        }
        C::Age => right_styled(
            fmt::ago_short(Some(s.at), now),
            if muted { theme::warn() } else { theme::muted() },
        ),
        C::Cpu => val(cv::pct(s.cpu.usage_pct), cv::pct_level(s.cpu.usage_pct)),
        C::CpuSpark => spark_cell(cv::series(&m.history, |p| p.cpu_pct, now, width), muted),
        C::CpuTemp => val(cv::temp(s.cpu.temp_c), cv::temp_level(s.cpu.temp_c)),
        C::Load => val(cv::load(s.cpu.load), Level::Ok),
        C::Mem => val(
            cv::used_of(s.memory.used, s.memory.total),
            cv::pct_level(s.memory.pct()),
        ),
        C::Swap if s.memory.swap_total == 0 => dash(),
        C::Swap => val(
            cv::used_of(s.memory.swap_used, s.memory.swap_total),
            cv::pct_level(s.memory.swap_pct()),
        ),
        C::Gpu => match gpu {
            Some(g) => val(cv::pct(g.usage_pct), Level::Ok),
            None => dash(),
        },
        C::GpuSpark if gpu.is_some() => {
            spark_cell(cv::series(&m.history, |p| p.gpu_pct, now, width), muted)
        }
        C::GpuSpark => Cell::from(""),
        C::Vram => match gpu {
            Some(g) => vram_cell(g, muted),
            None => dash(),
        },
        C::GpuTemp => match gpu {
            Some(g) => val(cv::temp(g.temp_c), cv::temp_level(g.temp_c)),
            None => dash(),
        },
        C::Disk => {
            let p = s.disk.as_ref().and_then(|d| d.pct());
            val(cv::pct(p), cv::pct_level(p))
        }
        C::Up => val(cv::uptime(s.uptime_secs), Level::Ok),
        C::Hw => left_styled(fmt::trunc(&hardware(m), width), theme::muted()),
    }
}

fn vram_cell(g: &GpuStats, muted: bool) -> Cell<'static> {
    let text = match (g.mem_used, g.mem_total) {
        (Some(u), Some(t)) => cv::used_of(u, t),
        (Some(u), None) => cv::bytes(u),
        _ => "–".into(),
    };
    right_styled(
        text,
        if muted {
            theme::muted()
        } else {
            level_style(cv::pct_level(g.mem_pct()))
        },
    )
}

/// A row for a machine's other GPU: its name under the machine's, and its
/// GPU columns.
fn gpu_cell(c: C, g: &GpuStats, muted: bool, width: usize) -> Cell<'static> {
    let style = |l: Level| {
        if muted {
            theme::muted()
        } else {
            level_style(l)
        }
    };
    match c {
        C::Name => left_styled(
            format!(
                "  {}",
                fmt::trunc(&cv::short_hw(&g.name), width.saturating_sub(2))
            ),
            theme::muted(),
        ),
        C::Gpu => right_styled(cv::pct(g.usage_pct), style(Level::Ok)),
        C::Vram => vram_cell(g, muted),
        C::GpuTemp => right_styled(cv::temp(g.temp_c), style(cv::temp_level(g.temp_c))),
        _ => Cell::from(""),
    }
}
