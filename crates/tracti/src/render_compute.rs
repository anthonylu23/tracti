//! Rendering of machines' resources (`tracti compute`).

use crate::render::{right, table};
use chrono::Utc;
use tracti_model::{GpuStats, MachineSystem};
use tracti_view::compute::{self as cv, Freshness};

fn vram(g: &GpuStats) -> String {
    match (g.mem_used, g.mem_total) {
        (Some(u), Some(t)) => cv::used_of(u, t),
        (Some(u), None) => cv::bytes(u),
        _ => "–".into(),
    }
}

/// One row per machine (and per extra GPU), then each machine's history
/// as sparklines when it was asked for.
pub fn compute(machines: &[MachineSystem], history: bool) {
    let now = Utc::now();
    let mut tab = table(&[
        "machine", "seen", "cpu", "temp", "load", "memory", "swap", "gpu", "gpu use", "vram",
        "gpu temp", "disk", "up",
    ]);
    let mut notes = Vec::new();
    for m in machines {
        let Some(s) = &m.latest else {
            notes.push(format!(
                "{}: {}",
                m.machine,
                cv::freshness_note(Freshness::Missing).unwrap_or_default()
            ));
            continue;
        };
        let g = s.primary_gpu();
        let gpu = |f: &dyn Fn(&GpuStats) -> String| g.map_or_else(|| "–".into(), f);
        tab.add_row(vec![
            m.machine.clone(),
            tracti_view::fmt::ago_short(Some(s.at), now),
            cv::pct(s.cpu.usage_pct),
            cv::temp(s.cpu.temp_c),
            cv::load(s.cpu.load),
            cv::used_of(s.memory.used, s.memory.total),
            if s.memory.swap_total > 0 {
                cv::used_of(s.memory.swap_used, s.memory.swap_total)
            } else {
                "–".into()
            },
            gpu(&|g| cv::short_hw(&g.name)),
            gpu(&|g| cv::pct(g.usage_pct)),
            gpu(&vram),
            gpu(&|g| cv::temp(g.temp_c)),
            cv::pct(s.disk.as_ref().and_then(|d| d.pct())),
            cv::uptime(s.uptime_secs),
        ]);
        for g in s.other_gpus() {
            let mut row = vec![String::new(); 13];
            row[7] = cv::short_hw(&g.name);
            row[8] = cv::pct(g.usage_pct);
            row[9] = vram(g);
            row[10] = cv::temp(g.temp_c);
            tab.add_row(row);
        }
        if let Freshness::Stale(_) = cv::freshness(m, now) {
            notes.push(format!(
                "{}: {}",
                m.machine,
                cv::freshness_note(cv::freshness(m, now)).unwrap_or_default()
            ));
        }
    }
    right(&mut tab, 1);
    if let Some(c) = tab.column_mut(7) {
        c.set_cell_alignment(comfy_table::CellAlignment::Left);
    }
    println!("{tab}");
    for n in notes {
        println!("{n}");
    }
    if !history {
        return;
    }
    const WIDTH: usize = 60;
    for m in machines.iter().filter(|m| !m.history.is_empty()) {
        println!();
        println!(
            "{}  last hour, {} points",
            m.machine,
            m.history
                .iter()
                .filter(|p| p.at >= now - chrono::Duration::seconds(cv::HISTORY_SECS))
                .count()
        );
        let line = |label: &str, f: fn(&tracti_model::SystemPoint) -> Option<f32>| {
            let s = cv::series(&m.history, f, now, WIDTH);
            if s.iter().any(Option::is_some) {
                println!("  {label:<6} {}", cv::spark(&s));
            }
        };
        line("cpu", |p| p.cpu_pct);
        line("memory", |p| p.mem_pct);
        line("gpu", |p| p.gpu_pct);
    }
}
