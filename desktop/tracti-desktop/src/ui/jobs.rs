//! Jobs: the orchestrator's nodes and queue, and the selected job's
//! detail with the tail of its log. Cancel (behind a confirmation) is the
//! only action. Every remote string is escaped by `tracti_view::jobs`
//! before it is drawn.

use super::Ctx;
use super::widgets::{self, button, head, header_row, link, note, num, section};
use crate::jobs::LOG_LINES;
use crate::state::{State, View};
use crate::theme::{self, Paint};
use chrono::{DateTime, Local, Utc};
use rune::{Color, El, ScrollSpec, col, el, row, text};
use tracti_model::jobs::{Attempt, JobDetail};
use tracti_view::jobs::{self as jv, Board, Condition, Problem, Row, clean};
use tracti_view::plan::Tone;

/// The table gives the detail room beside it from this body width.
const SIDE_MIN: f32 = 900.0;
/// The nodes have room for the age of their stored facts from this width.
const FACTS_MIN: f32 = 880.0;
const W_FACTS: f32 = 76.0;
const W_STATE: f32 = 84.0;
const W_ID: f32 = 32.0;
const W_PROJECT: f32 = 96.0;
const W_PRIORITY: f32 = 56.0;
const W_NODE: f32 = 80.0;
const W_RESOURCES: f32 = 116.0;
const W_TIME: f32 = 72.0;
const W_RESULT: f32 = 128.0;

fn tone(p: Paint, t: Tone) -> Color {
    match t {
        Tone::Normal => p.accent,
        Tone::Warn => p.warn,
        Tone::Danger => p.danger,
        Tone::Faint => p.muted,
    }
}

pub fn view(s: &State, c: Ctx) -> El {
    let p = c.p;
    let j = &s.jobs;
    let out = col().key("jobs").gap(24.0);
    let Some(url) = j.url.as_deref() else {
        return out.child(not_configured(p));
    };
    match (&j.board, &j.problem) {
        (_, Some(Problem::NotConfigured)) => out.child(not_configured(p)),
        (None, Some(Problem::NoCredential { url })) => out.child(no_credential(p, url)),
        (None, Some(Problem::Failed(m) | Problem::Unavailable(m))) => out
            .child(headline(p, url, None, true))
            .child(error_line(p, m, None)),
        (None, _) => out
            .child(headline(p, url, None, false))
            .child(widgets::loading(p)),
        (Some(b), problem) => {
            let now = Utc::now();
            let mut out = out.child(headline(p, url, Some(b), problem.is_some()));
            match problem {
                Some(Problem::Failed(m) | Problem::Unavailable(m)) => {
                    out = out.child(error_line(p, m, Some(b.at)))
                }
                Some(Problem::NoCredential { url }) => out = out.child(no_credential(p, url)),
                _ => {}
            }
            out.child(nodes(p, c.width, b, now))
                .child(queue(s, c, b, now))
        }
    }
}

/// Where to choose an orchestrator.
fn not_configured(p: Paint) -> El {
    col()
        .key("jobs-unconfigured")
        .gap(8.0)
        .child(section(p, "No orchestrator", None))
        .child(note(
            p,
            "Choose one in Settings › Jobs, the address of a tracti serve that runs \
             the queue, such as https://desk:7879 (docs/jobs.md, More than one machine).",
        ))
        .child(
            row()
                .mt(4.0)
                .child(button(p, "jobs-open-settings", "Open Settings", |s| {
                    s.set_view(View::Settings)
                })),
        )
}

/// How to save the credential, in two steps: print the registration line
/// on the orchestrator, then save it here, in Settings › Jobs or with the
/// command (which reads the line from a pipe or a file, never a terminal).
fn no_credential(p: Paint, url: &str) -> El {
    col()
        .key("jobs-credential")
        .gap(8.0)
        .child(section(p, "No credential for this orchestrator", None))
        .child(note(p, "On the orchestrator, print its registration line:"))
        .child(command(
            p,
            "jobs-credential-print",
            jv::REGISTRATION_COMMAND.into(),
        ))
        .child(
            row()
                .mt(8.0)
                .gap(12.0)
                .items_center()
                .child(note(
                    p,
                    "On this machine, paste the line in Settings › Jobs › Credential.",
                ))
                .child(button(
                    p,
                    "jobs-credential-settings",
                    "Open Settings",
                    |s| s.set_view(View::Settings),
                )),
        )
        .child(note(
            p,
            "Or run this with the line piped in or redirected from a private file:",
        ))
        .child(command(
            p,
            "jobs-credential-command",
            jv::register_command(url),
        ))
}

/// A command to copy.
fn command(p: Paint, key: &'static str, line: String) -> El {
    row()
        .key(key)
        .px(12.0)
        .py(8.0)
        .radius(6.0)
        .fill(p.control_track)
        .child(
            text(line)
                .font(theme::BODY.mono())
                .color(p.text)
                .selectable(true)
                .wrap()
                .min_w(0.0),
        )
}

/// `https://desk:7879 · 2 running · 3 queued`, and how fresh it is.
fn headline(p: Paint, url: &str, b: Option<&Board>, stale: bool) -> El {
    let mut left = row().gap(10.0).items_center().min_w(0.0).child(
        text(clean(url))
            .key("jobs-orchestrator")
            .font(theme::STRONG)
            .color(p.text)
            .truncate()
            .min_w(0.0),
    );
    let mut right = row().gap(8.0).items_center();
    if let Some(b) = b {
        let (running, queued) = jv::counts(b);
        left = left.child(
            text(format!("{running} running · {queued} queued"))
                .key("jobs-counts")
                .font(theme::NUM)
                .color(p.muted)
                .nowrap(),
        );
        let at = b.at.with_timezone(&Local).format("%H:%M:%S");
        right = right.child(if stale {
            text(format!("stale · as of {at}"))
                .key("jobs-stale")
                .font(theme::SMALL)
                .color(p.warn)
                .nowrap()
        } else {
            text(format!("updated {at}"))
                .font(theme::SMALL)
                .color(p.faint)
                .nowrap()
        });
    }
    row()
        .key("jobs-headline")
        .items_center()
        .justify_between()
        .gap(16.0)
        .child(left)
        .child(right)
}

fn error_line(p: Paint, message: &str, since: Option<DateTime<Utc>>) -> El {
    let mut t = format!("Couldn’t refresh: {message}");
    if let Some(at) = since {
        t.push_str(&format!(
            " · showing data from {}",
            at.with_timezone(&Local).format("%H:%M:%S")
        ));
    }
    row()
        .key("jobs-error")
        .child(text(t).font(theme::BODY).color(p.danger).wrap().min_w(0.0))
}

/// One resource of a node: reserved against capacity as a meter and its
/// figure (`6/16`), or the plain reserved figure when the node reports no
/// capacity. The figures line up either way.
fn resource(
    p: Paint,
    (w, fig_w): (f32, f32),
    figure: String,
    share: Option<f64>,
    fill: Color,
    zero: bool,
) -> El {
    let figure = text(figure)
        .font(theme::NUM)
        .color(if zero { p.faint } else { p.text })
        .align(rune::Align::End)
        .w(fig_w)
        .nowrap();
    let cell = row().w(w).gap(8.0).items_center();
    match share {
        Some(pct) => cell.child(widgets::meter(p, pct, fill)).child(figure),
        None if fig_w < w => cell.child(el().grow(1.0)).child(figure),
        None => cell.child(figure),
    }
}

fn nodes(p: Paint, width: f32, b: &Board, now: DateTime<Utc>) -> El {
    let rows = jv::nodes(b);
    let mut out = col()
        .key("jobs-nodes")
        .gap(1.0)
        .child(section(p, "Nodes", None).mb(6.0));
    if rows.is_empty() {
        return out.child(note(p, "No nodes enrolled · tracti jobs nodes add"));
    }
    // GPUs and the job count give way first when narrow.
    let wide = width >= 760.0;
    let (w_cond, w_seen) = if wide { (130.0, 100.0) } else { (110.0, 90.0) };
    // The age of the stored facts has a column when the name keeps its
    // room, else a line under the node.
    let facts_col = width >= FACTS_MIN;
    // A meter beside each figure when any node reports capacity.
    let metered = rows.iter().any(|n| n.capacity.is_some());
    // Column and figure widths: the figures share a width so the meters
    // beside them line up.
    let (w_cpu, w_mem, w_gpu) = match (metered, wide) {
        (true, true) => ((128.0, 48.0), (168.0, 80.0), (112.0, 36.0)),
        (true, false) => ((112.0, 48.0), (150.0, 80.0), (0.0, 0.0)),
        (false, _) => ((56.0, 56.0), (76.0, 76.0), (56.0, 56.0)),
    };
    let mut hdr = vec![
        el().w(8.0),
        head("Node", 0.0, p, false).min_w(widgets::NAME_MIN_W),
        head("Condition", w_cond, p, false),
        head("Last contact", w_seen, p, false),
    ];
    if facts_col {
        hdr.push(head("Inventory", W_FACTS, p, false));
    }
    hdr.push(head("CPUs", w_cpu.0, p, true));
    hdr.push(head("Memory", w_mem.0, p, true));
    if wide {
        hdr.push(head("GPUs", w_gpu.0, p, true));
        hdr.push(head("Jobs", 44.0, p, true));
    }
    out = out.child(header_row(hdr));
    for (i, n) in rows.iter().enumerate() {
        let color = tone(p, n.condition.tone());
        let dot = match n.condition {
            Condition::Draining => p.faint,
            _ => color,
        };
        let r = &n.reserved;
        // The accent while the node takes work; quiet while it does not.
        let fill = if n.condition == Condition::Ready {
            p.accent
        } else {
            p.faint
        };
        let (cpus, memory, gpus, shares) = match &n.capacity {
            Some(c) => {
                let (a, m, g) = jv::reserved_of(r, c);
                let shares = (
                    Some(jv::pct(r.cpus as u64, c.cpus as u64)),
                    Some(jv::pct(r.memory, c.memory)),
                    Some(jv::pct(r.gpus as u64, c.gpus as u64)),
                );
                (a, m, g, shares)
            }
            None => {
                let (a, m, g) = jv::reserved_parts(r);
                (a, m, g, (None, None, None))
            }
        };
        let mut cells = vec![
            widgets::dot(dot),
            widgets::cell(n.name.clone(), p.text)
                .grow(1.0)
                .min_w(widgets::NAME_MIN_W),
            text(n.condition.text())
                .font(theme::BODY)
                .color(if n.condition == Condition::Ready {
                    p.text
                } else {
                    color
                })
                .w(w_cond)
                .truncate(),
            text(tracti_view::fmt::ago(n.last_contact, now))
                .font(theme::BODY)
                .color(p.muted)
                .w(w_seen)
                .truncate(),
        ];
        let facts_color = tone(p, n.facts.tone(now));
        if facts_col {
            cells.push(widgets::cell(n.facts.text(now), facts_color).w(W_FACTS));
        }
        cells.push(resource(p, w_cpu, cpus, shares.0, fill, r.cpus == 0));
        cells.push(resource(p, w_mem, memory, shares.1, fill, r.memory == 0));
        if wide {
            // No meter for a node with no GPUs in its pool: nothing to fill.
            let gpu_share = shares.2.filter(|_| n.capacity.is_some_and(|c| c.gpus > 0));
            let gpu_figure = match (&n.capacity, gpu_share) {
                (Some(_), None) => "–".to_string(),
                _ => gpus,
            };
            cells.push(resource(p, w_gpu, gpu_figure, gpu_share, fill, r.gpus == 0));
            cells.push(num(
                r.jobs.to_string(),
                44.0,
                if r.jobs == 0 { p.faint } else { p.text },
            ));
        }
        out = out.child(widgets::table_row(
            p,
            format!("jobs-node-{i}"),
            false,
            cells,
        ));
        let mut lines = Vec::new();
        if !facts_col && n.facts != jv::Facts::Unknown {
            let age = format!("Inventory: {}", n.facts.text(now));
            lines.push(("facts", age, facts_color));
        }
        if let Some(d) = &n.diagnostic {
            lines.push(("diagnostic", d.clone(), p.warn));
        }
        if let Some(t) = n.notice {
            lines.push(("notice", t.to_string(), p.muted));
        }
        if !lines.is_empty() {
            // Under the name: past the dot and its gap.
            let mut below = col().gap(2.0).pl(20.0).pb(6.0);
            for (what, line, color) in lines {
                below = below.child(
                    text(line)
                        .key(format!("jobs-node-{i}-{what}"))
                        .font(theme::SMALL)
                        .color(color)
                        .wrap()
                        .min_w(0.0),
                );
            }
            out = out.child(below);
        }
    }
    out
}

/// Which optional columns fit a table `w` wide.
struct Cols {
    project: bool,
    priority: bool,
    resources: bool,
    node: bool,
}

impl Cols {
    fn fit(w: f32) -> Cols {
        Cols {
            project: w >= 720.0,
            priority: w >= 860.0,
            resources: w >= 800.0,
            node: w >= 600.0,
        }
    }
}

fn queue(s: &State, c: Ctx, b: &Board, now: DateTime<Utc>) -> El {
    let p = c.p;
    let j = &s.jobs;
    let lists = jv::lists(b);
    let out = col()
        .key("jobs-queue")
        .gap(1.0)
        .child(section(p, "Queue", None).mb(6.0));
    if lists.is_empty() {
        return out.child(note(p, "No jobs · tracti jobs submit -f job.yaml"));
    }
    let side = j.selected.is_some() && c.width >= SIDE_MIN;
    let table_w = if side { c.width * 0.56 } else { c.width };
    let cols = Cols::fit(table_w);
    let mut hdr = vec![
        head("State", W_STATE, p, false),
        head("#", W_ID, p, true),
        head("Job", 0.0, p, false).min_w(widgets::NAME_MIN_W),
    ];
    if cols.project {
        hdr.push(head("Project", W_PROJECT, p, false));
    }
    if cols.priority {
        hdr.push(head("Priority", W_PRIORITY, p, false));
    }
    if cols.node {
        hdr.push(head("Node", W_NODE, p, false));
    }
    if cols.resources {
        hdr.push(head("Requested", W_RESOURCES, p, false));
    }
    hdr.push(head("Time", W_TIME, p, true));
    hdr.push(head("Result", W_RESULT, p, false));
    let mut table = col()
        .key("jobs-table")
        .gap(1.0)
        .w(table_w)
        .child(header_row(hdr));
    for (label, rows) in [
        ("Running", &lists.running),
        ("Queued", &lists.queued),
        ("Finished", &lists.finished),
    ] {
        if rows.is_empty() {
            continue;
        }
        table = table.child(
            row()
                .key(format!("jobs-group-{}", label.to_lowercase()))
                .h(26.0)
                .items_end()
                .pb(3.0)
                .child(
                    text(format!("{label} · {}", rows.len()))
                        .font(theme::LABEL)
                        .color(p.muted),
                ),
        );
        for r in rows.iter() {
            table = table.child(job_row(p, &cols, r, j.selected == Some(r.job.id), now));
        }
    }
    let Some(detail) = detail(s, c, now) else {
        return out.child(table);
    };
    if side {
        out.child(
            row()
                .gap(32.0)
                .items_start()
                .child(table)
                .child(detail.grow(1.0).min_w(0.0)),
        )
    } else {
        out.child(col().gap(26.0).child(table).child(detail))
    }
}

fn job_row(p: Paint, cols: &Cols, r: &Row, selected: bool, now: DateTime<Utc>) -> El {
    let job = r.job;
    let spec = &job.resolved.spec;
    let mut cells = vec![
        text(jv::state_text(job.state))
            .font(theme::BODY)
            .color(tone(p, jv::state_tone(job.state)))
            .w(W_STATE)
            .nowrap(),
        num(job.id.0.to_string(), W_ID, p.faint),
        widgets::cell(clean(&spec.name), p.text)
            .grow(1.0)
            .min_w(widgets::NAME_MIN_W),
    ];
    if cols.project {
        cells.push(widgets::cell(jv::project(job), p.muted).w(W_PROJECT));
    }
    if cols.priority {
        cells.push(
            text(jv::priority_text(spec.priority))
                .font(theme::BODY)
                .color(p.muted)
                .w(W_PRIORITY)
                .nowrap(),
        );
    }
    if cols.node {
        let node = r
            .attempt
            .map(|a| clean(&a.node))
            .unwrap_or_else(|| "–".into());
        cells.push(widgets::cell(node, p.muted).w(W_NODE));
    }
    if cols.resources {
        cells.push(widgets::cell(jv::resources(&spec.resources), p.muted).w(W_RESOURCES));
    }
    cells.push(num(jv::time_text(r, now), W_TIME, p.muted));
    let (result, color) = match (r.group(), job.pending) {
        (jv::Group::Queued, Some(reason)) => (format!("waits: {}", jv::reason(reason)), p.warn),
        (jv::Group::Queued, None) => ("–".into(), p.faint),
        _ => match jv::result_text(r) {
            Some(t) => {
                let bad = r
                    .attempt
                    .and_then(|a| a.exit.as_ref())
                    .is_some_and(|e| e.code != 0 || e.oom);
                (t, if bad { p.danger } else { p.muted })
            }
            None => ("–".into(), p.faint),
        },
    };
    cells.push(widgets::cell(result, color).w(W_RESULT));
    let id = job.id;
    widgets::table_row(p, format!("job-{}", id.0), selected, cells)
        .role("button")
        .on_press(move |s: &mut State| s.select_job(id))
}

fn kv_text(p: Paint, k: &str, v: String, color: Color) -> El {
    widgets::kv(
        p,
        k,
        text(v).font(theme::BODY).color(color).wrap().min_w(0.0),
    )
}

fn time(t: DateTime<Utc>) -> String {
    t.with_timezone(&Local).format("%H:%M:%S").to_string()
}

fn when(t: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let l = t.with_timezone(&Local);
    if (now - t).num_hours() < 20 {
        l.format("%H:%M:%S").to_string()
    } else {
        l.format("%Y-%m-%d %H:%M").to_string()
    }
}

fn detail(s: &State, c: Ctx, now: DateTime<Utc>) -> Option<El> {
    let p = c.p;
    let j = &s.jobs;
    let id = j.selected?;
    let mut out = col().key("job-detail").gap(9.0);
    let Some(d) = j.detail.as_ref().filter(|d| d.job.id == id) else {
        out = out.child(
            row()
                .justify_between()
                .child(section(p, &format!("Job {}", id.0), None))
                .child(link(p, "job-close", "Close", |s| s.jobs.deselect())),
        );
        return Some(match &j.detail_problem {
            Some(m) => out.child(text(m.clone()).font(theme::BODY).color(p.danger).wrap()),
            None => out.child(widgets::loading(p)),
        });
    };
    let job = &d.job;
    let spec = &job.resolved.spec;
    out = out.child(
        row()
            .gap(12.0)
            .items_start()
            .justify_between()
            .child(
                text(clean(&spec.name))
                    .key("job-title")
                    .font(theme::TITLE)
                    .color(p.text)
                    .max_lines(2)
                    .min_w(0.0),
            )
            .child(link(p, "job-close", "Close", |s| s.jobs.deselect()).mt(3.0)),
    );
    let row_view = Row {
        job,
        attempt: d.attempts.last(),
    };
    let mut state = jv::state_text(job.state).to_string();
    if !jv::is_terminal(job.state) || row_view.attempt.and_then(|a| a.exit.as_ref()).is_some() {
        let t = jv::time_text(&row_view, now);
        if t != "–" {
            state.push_str(&format!(" · {t}"));
        }
    }
    if let Some(r) = jv::result_text(&row_view) {
        state.push_str(&format!(" · {r}"));
    }
    out = out.child(kv_text(
        p,
        "State",
        state,
        tone(p, jv::state_tone(job.state)),
    ));
    if let Some(r) = job.pending {
        out = out.child(kv_text(p, "Waiting", jv::reason(r).into(), p.warn));
    }
    out = out.child(kv_text(
        p,
        "Job",
        format!(
            "#{} · {} priority · submitted {} from {}",
            job.id.0,
            jv::priority_text(spec.priority),
            when(job.submitted_at, now),
            clean(&job.context.machine)
        ),
        p.text,
    ));
    out = out.child(kv_text(p, "Image", clean(&spec.image), p.text));
    out = out.child(kv_text(
        p,
        "Resources",
        jv::resources_long(&spec.resources),
        p.text,
    ));
    let mut project = jv::project(job);
    if !spec.tags.is_empty() {
        let tags: Vec<String> = spec.tags.iter().map(|t| clean(t)).collect();
        project.push_str(&format!(" · {}", tags.join(", ")));
    }
    out = out.child(kv_text(p, "Project", project, p.text));
    out = out.child(kv_text(
        p,
        "Output",
        jv::collection_text(d.collection),
        if matches!(
            d.collection,
            tracti_model::jobs::Collection::OutputCleanupFailed { .. }
        ) {
            p.warn
        } else {
            p.text
        },
    ));
    if let Some(actions) = cancel_controls(
        s,
        p,
        job.id,
        &clean(&spec.name),
        spec.grace_period,
        job.state,
    ) {
        out = out.child(actions);
    }
    // The log first: it is what moves while a job runs.
    out = out.child(log(s, p, d));
    if !d.attempts.is_empty() {
        out = out.child(section(p, "Attempts", None).mt(10.0));
        for a in &d.attempts {
            out = out.child(attempt(p, a, now));
        }
    }
    if !d.events.is_empty() {
        out = out.child(section(p, "Events", None).mt(10.0));
        let from = d.events.len().saturating_sub(8);
        for e in &d.events[from..] {
            let mut what = jv::state_text(e.state).to_string();
            if let Some(a) = e.attempt {
                what.push_str(&format!(" · attempt {}", a.number));
            }
            if let Some(r) = e.reason {
                what.push_str(&format!(" · {}", jv::reason(r)));
            }
            out = out.child(
                row()
                    .gap(12.0)
                    .child(
                        text(time(e.at))
                            .font(theme::SMALL_NUM)
                            .color(p.faint)
                            .w(64.0)
                            .nowrap(),
                    )
                    .child(
                        text(what)
                            .font(theme::BODY)
                            .color(p.muted)
                            .truncate()
                            .min_w(0.0),
                    ),
            );
        }
    }
    Some(out)
}

/// Cancel, then its confirmation; or what a cancellation in flight says.
fn cancel_controls(
    s: &State,
    p: Paint,
    id: tracti_model::jobs::JobId,
    name: &str,
    grace: u32,
    state: tracti_model::jobs::JobState,
) -> Option<El> {
    let j = &s.jobs;
    if j.cancelling == Some(id) {
        return Some(
            row()
                .key("job-cancelling")
                .mt(4.0)
                .child(note(p, "Cancelling…")),
        );
    }
    if !jv::can_cancel(state) {
        return None;
    }
    if j.confirm == Some(id) {
        let what = if state == tracti_model::jobs::JobState::Queued {
            "It leaves the queue.".to_string()
        } else {
            format!("Its container gets {grace} s to stop; outputs so far stay.")
        };
        return Some(
            widgets::card(p)
                .key("job-cancel-confirm")
                .gap(10.0)
                .mt(4.0)
                .child(
                    text(format!("Cancel job {} ({name})? {what}", id.0))
                        .font(theme::BODY)
                        .color(p.text)
                        .wrap()
                        .min_w(0.0),
                )
                .child(
                    row()
                        .gap(8.0)
                        .child(button(p, "job-cancel-keep", "Keep it", |s| {
                            s.jobs.confirm = None
                        }))
                        .child(button(p, "job-cancel-confirm-button", "Cancel job", |s| {
                            s.confirm_cancel_job()
                        })),
                ),
        );
    }
    Some(
        row()
            .mt(4.0)
            .child(button(p, "job-cancel", "Cancel job…", |s| {
                s.jobs.ask_cancel()
            })),
    )
}

fn attempt(p: Paint, a: &Attempt, now: DateTime<Utc>) -> El {
    let mut facts = vec![format!("dispatched {}", when(a.dispatched_at, now))];
    if let Some(t) = a.started_at {
        facts.push(format!("started {}", time(t)));
    }
    let mut tail = Vec::new();
    let mut danger = false;
    if let Some(e) = &a.exit {
        facts.push(format!("finished {}", time(e.finished_at)));
        tail.push(format!("exit {}", e.code));
        tail.push(jv::oom_text(e).to_string());
        danger = e.code != 0 || e.oom;
    }
    if let Some(r) = a.refusal {
        tail.push(format!("refused: {}", jv::reason(r)));
    }
    if a.fence_pending {
        tail.push("worker fence pending".into());
        danger = true;
    }
    let mut c = col().gap(2.0).child(
        row()
            .gap(10.0)
            .child(
                text(format!("{}.{}", a.id.job.0, a.id.number))
                    .font(theme::NUM)
                    .color(p.faint)
                    .w(40.0)
                    .nowrap(),
            )
            .child(
                text(clean(&a.node))
                    .font(theme::STRONG)
                    .color(p.text)
                    .nowrap(),
            )
            .child(
                text(jv::attempt_text(a.state))
                    .font(theme::BODY)
                    .color(p.muted)
                    .nowrap(),
            ),
    );
    c = c.child(
        text(facts.join(" · "))
            .font(theme::SMALL)
            .color(p.muted)
            .wrap()
            .min_w(0.0)
            .pl(50.0),
    );
    if !tail.is_empty() {
        c = c.child(
            text(tail.join(" · "))
                .font(theme::SMALL)
                .color(if danger { p.danger } else { p.muted })
                .wrap()
                .min_w(0.0)
                .pl(50.0),
        );
    }
    c
}

fn log(s: &State, p: Paint, d: &JobDetail) -> El {
    let j = &s.jobs;
    let mut out = col().key("job-log-section").gap(8.0).mt(10.0);
    let Some(tail) = j.log.as_ref().filter(|l| l.job == Some(d.job.id)) else {
        return out
            .child(section(p, "Log", None))
            .child(note(p, "No log until the job starts"));
    };
    let mut aside = vec![format!("attempt {}", tail.attempt)];
    if j.retrying_log() {
        aside.push("retrying".into());
    } else if matches!(j.log_problem, Some(Problem::Unavailable(_))) {
        aside.push("use Refresh to retry".into());
    } else if !jv::is_terminal(d.job.state) && j.log_problem.is_none() {
        aside.push("following".into());
    }
    if tail.trimmed {
        aside.push(format!("last {}", jv::size(jv::LOG_KEEP as u64)));
    }
    out = out.child(section(p, "Log", Some(aside.join(" · "))));
    if tail.rotated {
        out = out.child(note(p, "Log rotated. Some output may be missing."));
    }
    if let Some(m) = &j.log_problem {
        out = out.child(
            text(format!(
                "Couldn’t read the log: {}",
                crate::jobs::problem_text(m)
            ))
            .key("job-log-problem")
            .font(theme::BODY)
            .color(p.danger)
            .wrap()
            .min_w(0.0),
        );
    }
    let lines = tail.last_lines(LOG_LINES);
    if lines.is_empty() {
        if j.log_problem.is_some() {
            return out;
        }
        return out.child(note(
            p,
            if tail.read {
                "Empty so far"
            } else {
                "Loading…"
            },
        ));
    }
    let mut body = col().gap(1.0).px(12.0).py(10.0);
    for (i, l) in lines.iter().enumerate() {
        body = body.child(
            text(l.to_string())
                .key(format!("log-line-{i}"))
                .font(theme::SMALL.mono())
                .color(p.text)
                .wrap()
                .min_w(0.0),
        );
    }
    out.child(
        col()
            .key("job-log")
            .max_h(300.0)
            .radius(8.0)
            .fill(p.card)
            .border(1.0, p.card_border)
            .scroll(ScrollSpec::stick_bottom())
            .child(body),
    )
}
