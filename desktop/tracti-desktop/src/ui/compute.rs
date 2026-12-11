//! The compute section of Machines & compute: a card per machine with
//! meters for CPU, memory, swap, GPUs and disk, temperatures, load and
//! uptime, and an hour of CPU and GPU use.

use super::Ctx;
use super::widgets::{self, dot, note, section};
use crate::state::State;
use crate::theme::{self, Paint};
use chrono::{DateTime, Utc};
use rune::{Align, Color, El, col, el, row, text};
use tracti_model::{GpuStats, MachineSystem, SystemSample};
use tracti_view::compute::{self as cv, Freshness, Level};
use tracti_view::worker::Slot;

const CARD_MIN_W: f32 = 340.0;
/// Slots in a sparkline (a minute each over the hour).
const SPARK_SLOTS: usize = 60;
const SPARK_H: f32 = 26.0;

fn tone(p: Paint, l: Level) -> Color {
    match l {
        Level::Ok => p.accent,
        Level::Warn => p.warn,
        Level::Alert => p.danger,
    }
}

fn text_tone(p: Paint, l: Level) -> Color {
    match l {
        Level::Ok => p.text,
        Level::Warn => p.warn,
        Level::Alert => p.danger,
    }
}

pub fn view(s: &State, c: Ctx) -> El {
    let p = c.p;
    let mut out = col().key("compute").gap(12.0);
    let Some(data) = &s.compute else {
        return out
            .child(section(p, "Compute", None))
            .child(if s.is_pending(Slot::Compute) {
                widgets::loading(p)
            } else {
                note(p, "No resource samples")
            });
    };
    let aside = if data.unsupported {
        "the server's tracti is too old to report resources"
    } else {
        "sampled every few seconds; peers as of their last pull"
    };
    out = out.child(section(p, "Compute", Some(aside.to_string())));
    if data.machines.is_empty() {
        return out.child(note(p, "No machines"));
    }
    let gap = 16.0;
    let (n, _) = widgets::columns(c.width, CARD_MIN_W, 3, gap);
    let n = n.min(data.machines.len());
    let card_w = (c.width - gap * (n as f32 - 1.0)) / n as f32;
    // Machines that report first; the others' cards are one line.
    let mut machines: Vec<&MachineSystem> = data.machines.iter().collect();
    machines.sort_by_key(|m| m.latest.is_none());
    let blocks = machines
        .into_iter()
        .enumerate()
        .map(|(i, m)| {
            let weight = match &m.latest {
                Some(s) => 4.0 + s.gpus.len() as f32 * 1.6,
                None => 1.5,
            };
            (card(p, m, data.at, i), weight)
        })
        .collect();
    out.child(widgets::masonry("compute-cards", n, card_w, gap, blocks))
}

fn card(p: Paint, m: &MachineSystem, now: DateTime<Utc>, i: usize) -> El {
    let fresh = cv::freshness(m, now);
    let dot_color = match (fresh, m.latest.as_ref().map(cv::worst)) {
        (Freshness::Live, Some(Level::Ok)) => p.accent,
        (Freshness::Live, Some(l)) => tone(p, l),
        (Freshness::Stale(_), _) => p.warn,
        _ => p.faint,
    };
    let mut title = row().gap(8.0).items_center().child(dot(dot_color)).child(
        text(m.machine.clone())
            .font(theme::HEADING)
            .color(p.text)
            .nowrap(),
    );
    if let Some(s) = &m.latest {
        title = title.child(
            text(hardware(s))
                .font(theme::BODY)
                .color(p.muted)
                .truncate()
                .min_w(0.0)
                .grow(1.0),
        );
    } else {
        title = title.child(el().grow(1.0));
    }
    let tail = match (fresh, &m.latest) {
        (Freshness::Live, Some(s)) => s
            .uptime_secs
            .map(|u| (format!("up {}", cv::uptime(Some(u))), p.faint)),
        // (A machine without samples says so in the card's body.)
        (f @ Freshness::Stale(_), _) => cv::freshness_note(f).map(|n| (n, p.warn)),
        _ => None,
    };
    if let Some((t, color)) = tail {
        title = title.child(text(t).font(theme::SMALL).color(color).nowrap());
    }
    let mut body = widgets::card(p)
        .key(format!("compute-{i}"))
        .gap(12.0)
        .child(title.mb(2.0));
    let Some(s) = &m.latest else {
        return body.child(note(
            p,
            "No resources reported: update tracti on this machine",
        ));
    };
    let muted = fresh != Freshness::Live;
    let meter = |label: String, value: String, pct: Option<f32>, level: Level| -> El {
        let (fill, val_color) = if muted {
            (p.faint, p.muted)
        } else {
            (tone(p, level), text_tone(p, level))
        };
        col()
            .gap(4.0)
            .child(
                row()
                    .gap(10.0)
                    .items_center()
                    .child(
                        text(label)
                            .font(theme::BODY)
                            .color(p.muted)
                            .truncate()
                            .min_w(0.0)
                            .grow(1.0),
                    )
                    .child(
                        text(value)
                            .font(theme::NUM)
                            .color(val_color)
                            .align(Align::End)
                            .nowrap(),
                    ),
            )
            .child(widgets::meter(p, pct.unwrap_or(0.0) as f64, fill))
    };
    let join = |parts: Vec<String>| parts.join("  ·  ");

    // CPU: use, temperature, load.
    let mut cpu = vec![cv::pct(s.cpu.usage_pct)];
    if s.cpu.temp_c.is_some() {
        cpu.push(cv::temp(s.cpu.temp_c));
    }
    if let Some(l) = s.cpu.load {
        cpu.push(format!("load {:.2}", l.one));
    }
    let cpu_level = cv::pct_level(s.cpu.usage_pct).max(cv::temp_level(s.cpu.temp_c));
    body = body.child(meter(
        format!("CPU · {} cores", s.cpu.cores),
        join(cpu),
        s.cpu.usage_pct,
        cpu_level,
    ));
    body = body.child(meter(
        "Memory".into(),
        cv::used_of(s.memory.used, s.memory.total),
        s.memory.pct(),
        cv::pct_level(s.memory.pct()),
    ));
    if s.memory.swap_total > 0 {
        body = body.child(meter(
            "Swap".into(),
            cv::used_of(s.memory.swap_used, s.memory.swap_total),
            s.memory.swap_pct(),
            cv::pct_level(s.memory.swap_pct()),
        ));
    }
    let primary = s.primary_gpu();
    for g in primary.into_iter().chain(s.other_gpus()) {
        body = body.child(gpu_meter(g, &meter));
    }
    if let Some(d) = &s.disk {
        body = body.child(meter(
            format!("Disk {}", d.mount),
            cv::used_of(d.used, d.total),
            d.pct(),
            cv::pct_level(d.pct()),
        ));
    }
    // An hour of CPU (and the main GPU's) use.
    let spark_color = if muted { p.faint } else { p.accent };
    let mut charts = row().gap(16.0).child(spark(
        p,
        "CPU, last hour",
        cv::series(&m.history, |x| x.cpu_pct, now, SPARK_SLOTS),
        spark_color,
    ));
    if primary.is_some() {
        charts = charts.child(spark(
            p,
            "GPU, last hour",
            cv::series(&m.history, |x| x.gpu_pct, now, SPARK_SLOTS),
            spark_color,
        ));
    }
    body.child(charts.mt(2.0))
}

fn gpu_meter(g: &GpuStats, meter: &dyn Fn(String, String, Option<f32>, Level) -> El) -> El {
    let mut parts = vec![cv::pct(g.usage_pct)];
    match (g.mem_used, g.mem_total) {
        (Some(u), Some(t)) => parts.push(cv::used_of(u, t)),
        (Some(u), None) => parts.push(format!("{} in use", cv::bytes(u))),
        _ => {}
    }
    if g.temp_c.is_some() {
        parts.push(cv::temp(g.temp_c));
    }
    if let Some(w) = g.power_w.filter(|w| *w >= 0.5) {
        parts.push(format!("{w:.0} W"));
    }
    let level = cv::pct_level(g.mem_pct()).max(cv::temp_level(g.temp_c));
    meter(
        format!("GPU · {}", cv::short_hw(&g.name)),
        parts.join("  ·  "),
        g.usage_pct,
        level,
    )
}

/// `Ryzen 9 9950X3D · RTX 5080`.
fn hardware(s: &SystemSample) -> String {
    let mut parts: Vec<String> = s.cpu.model.iter().map(|c| cv::short_hw(c)).collect();
    if let Some(g) = s.primary_gpu() {
        let name = cv::short_hw(&g.name);
        if !parts.iter().any(|p| name.starts_with(p.as_str())) {
            parts.push(name);
        }
    }
    parts.join(" · ")
}

/// A small column chart of percentages: one bar per slot, gaps empty.
fn spark(p: Paint, label: &str, values: Vec<Option<f32>>, color: Color) -> El {
    let mut bars = row()
        .h(SPARK_H)
        .gap(1.0)
        .items_end()
        .fill(p.track)
        .radius(2.0);
    for v in values {
        let h = v.map_or(0.0, |v| (v.clamp(0.0, 100.0) / 100.0 * SPARK_H).max(1.0));
        bars = bars.child(el().grow(1.0).min_w(0.0).h(h).fill(color));
    }
    col()
        .grow(1.0)
        .min_w(0.0)
        .gap(4.0)
        .child(text(label.to_string()).font(theme::SMALL).color(p.faint))
        .child(bars)
}
