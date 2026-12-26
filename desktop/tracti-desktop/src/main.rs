//! `tracti-desktop`: tracti's desktop app, built with Rune. The same views as
//! `tracti tui` (docs/dev/ui.md), in a window.
//!
//! Data comes through `TractiApi` only: this machine's database (scanned,
//! peers pulled and meters polled as `tracti tui` does) or `--remote HOST`.
//! A worker thread runs `tracti_view::worker` so the UI never blocks; the
//! Jobs view has a worker of its own (`tracti_view::jobs`), talking to a
//! jobs orchestrator over HTTP only.
//!
//! Headless (agents, tests): `tracti-desktop --snap out.png --scene overview`
//! renders a view with data loaded synchronously; see docs/dev/desktop.md.

#![forbid(unsafe_code)]

mod backend;
mod jobs;
mod restart;
mod settings;
mod state;
mod theme;
mod ui;
mod updates;

#[cfg(test)]
mod tests;

use backend::{Args, Backend};
use restart::Restart;
use rune::{App, AppSpec, Key, KeyEvent, MenuItem, Tx, Waker};
use settings::Settings;
use state::{State, View};
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::Duration;
use tracti_view::nav::Range;
use tracti_view::worker;

/// What `main` opened, handed to the state (`init` takes no arguments).
struct Boot {
    backend: Option<Backend>,
    headless: bool,
    no_poll: bool,
    /// `--jobs URL`.
    jobs: Option<String>,
    restart: Option<Restart>,
    settings: Settings,
    settings_path: Option<std::path::PathBuf>,
}

static BOOT: Mutex<Option<Boot>> = Mutex::new(None);

/// Taken once: the backend's hook and event stream move to the worker in
/// `setup`, the API stays with the state for synchronous scene loads.
type WorkerParts = (
    Option<tracti_view::RefreshHook>,
    Option<mpsc::Receiver<tracti_model::UpdateEvent>>,
);
static WORKER: Mutex<Option<WorkerParts>> = Mutex::new(None);

fn init() -> State {
    let boot = BOOT.lock().unwrap_or_else(|e| e.into_inner()).take();
    let Some(mut boot) = boot else {
        return State::new(None);
    };
    if let Some(b) = boot.backend.as_mut() {
        *WORKER.lock().unwrap_or_else(|e| e.into_inner()) = Some((b.hook.take(), b.events.take()));
    }
    let mut s = State::new(boot.backend);
    s.jobs.flag = boot.jobs;
    s.with_settings(boot.settings, boot.settings_path);
    if let Some(restart) = boot.restart {
        restart.restore(&mut s);
    }
    if boot.headless {
        // Scenes load what they show, synchronously.
        s.headless = true;
        s.can_rescan = false;
    } else if let Some(api) = s.api.clone()
        && tracti_view::updates::enabled(boot.no_poll)
    {
        s.updates.init(
            api,
            s.settings_path.is_some(),
            s.settings.include_cli(),
            s.settings.channel,
        );
    }
    s
}

/// Start the API worker and the threads that wake the UI when replies or
/// events arrive, and at least every few seconds for the refresh timer.
fn setup(s: &mut State, waker: Waker) {
    if s.headless {
        return;
    }
    // Jobs first: they need no usage backend.
    s.jobs.start(waker.clone());
    let Some(api) = s.api.clone() else { return };
    let Some((hook, events)) = WORKER.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };
    let (req_tx, req_rx) = mpsc::channel();
    let (rep_tx, rep_rx) = mpsc::channel();
    let (ui_tx, ui_rx) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name(worker::THREAD_NAME.into())
        .spawn(move || worker::serve(Box::new(api), hook, req_rx, rep_tx));
    if let Err(e) = spawned {
        s.error(format!("can't start the API worker: {e}"));
        return;
    }
    let w = waker.clone();
    let _ = std::thread::Builder::new()
        .name("tracti-replies".into())
        .spawn(move || {
            for r in rep_rx {
                if ui_tx.send(r).is_err() {
                    return;
                }
                w();
            }
        });
    if let Some(events) = events {
        let (ev_tx, ev_rx) = mpsc::channel();
        let w = waker.clone();
        let _ = std::thread::Builder::new()
            .name("tracti-events".into())
            .spawn(move || {
                for e in events {
                    if ev_tx.send(e).is_err() {
                        return;
                    }
                    w();
                }
            });
        s.events = Some(ev_rx);
        s.events_live = true;
    }
    let w = waker;
    let _ = std::thread::Builder::new()
        .name("tracti-tick".into())
        .spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(2));
                w();
            }
        });
    s.tx = Some(req_tx);
    s.replies = Some(ui_rx);
    // Stored data first (the first header reply then starts a scan).
    s.load();
}

fn poll(s: &mut State, t: f64, tx: &mut Tx) -> bool {
    let changed = s.poll(t);
    if !s.headless && s.updates.take_restart() {
        match Restart::relaunch(s) {
            Ok(()) => tx.quit(),
            Err(e) => s.error(format!("Couldn’t restart Tracti. {e}")),
        }
        return true;
    }
    changed
}

/// Keys the focused control left alone (a text field keeps its own).
fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    match &ev.key {
        Key::Command('w') => tx.close_window(),
        Key::Command('q') => tx.quit(),
        Key::Command('r') => s.sync_now(),
        Key::Command(',') => s.set_view(View::Settings),
        Key::Command(c @ '1'..='9') => {
            s.set_view(View::ALL[(*c as u8 - b'1') as usize]);
        }
        Key::Escape => {
            if s.explore.picker.is_some() {
                s.explore.picker = None;
            } else if s.explore.filter_menu {
                s.explore.filter_menu = false;
            } else if s.alloc.is_some() {
                s.alloc = None;
            } else if s.view == View::Jobs && s.jobs.confirm.is_some() {
                s.jobs.confirm = None;
            } else if s.view == View::Jobs && s.jobs.selected.is_some() {
                s.jobs.deselect();
            } else {
                return false;
            }
        }
        Key::Text(t) => match t.as_str() {
            d @ ("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9") => {
                s.set_view(View::ALL[(d.as_bytes()[0] - b'1') as usize]);
            }
            "r" => s.set_range(s.range.next()),
            "v" if s.view == View::Sessions => s.toggle_flat(),
            "a" if s.view == View::Sessions && !s.flat => s.open_alloc(),
            "t" if s.view == View::Explore => {
                s.explore.cycle_bucket();
                s.load();
            }
            "j" => {
                return on_key(
                    s,
                    &KeyEvent {
                        key: Key::Down,
                        mods: ev.mods,
                    },
                    tx,
                );
            }
            "k" => {
                return on_key(
                    s,
                    &KeyEvent {
                        key: Key::Up,
                        mods: ev.mods,
                    },
                    tx,
                );
            }
            _ => return false,
        },
        Key::Down | Key::Up => {
            let by = if ev.key == Key::Down { 1 } else { -1 };
            match s.view {
                View::Sessions if s.flat => s.move_session(by),
                View::Sessions => s.move_tree(by),
                View::Jobs => {
                    s.jobs.move_by(by);
                    s.take_jobs_messages();
                }
                View::Efficiency => {
                    let n = s.efficiency.as_ref().map_or(0, |e| e.table.rows.len());
                    if n > 0 {
                        let cur = s.efficiency_sel.unwrap_or(0) as isize;
                        s.efficiency_sel = Some((cur + by).clamp(0, n as isize - 1) as usize);
                    }
                }
                _ => return false,
            }
        }
        Key::Right if s.view == View::Sessions && !s.flat => s.tree.expand(),
        Key::Left if s.view == View::Sessions && !s.flat => s.tree.collapse(),
        Key::Left | Key::Right if s.view == View::Overview => {
            let n = s
                .overview
                .as_ref()
                .map_or(0, |o| o.by_day.rows.len().max(1)) as isize;
            let by = if ev.key == Key::Right { 1 } else { -1 };
            let cur = s
                .chart_hover
                .map_or(if by > 0 { -1 } else { n }, |c| c as isize);
            s.chart_hover = Some((cur + by).clamp(0, n.max(1) - 1) as usize);
        }
        Key::Enter if s.view == View::Sessions && !s.flat => {
            if let Some(i) = s.tree.selected {
                s.explore_tree_node(i);
            }
        }
        Key::Backspace if s.view == View::Explore => s.explore_pop(),
        _ => return false,
    }
    true
}

/// Scenes for headless snapshots: each opens a view and loads it.
fn scene(view: View, flat: bool, dark: Option<bool>) -> impl Fn(&mut State) {
    move |s| {
        s.dark = dark;
        s.view = view;
        s.flat = flat;
        s.refresh(false);
        if view == View::Jobs {
            s.jobs.refresh();
            s.take_jobs_messages();
        }
        if view == View::Sessions && !flat {
            // Show the allocation panel's content for the first account.
            s.tree.selected = Some(0);
        }
    }
}

fn scene_overview(s: &mut State) {
    scene(View::Overview, false, None)(s)
}
fn scene_overview_light(s: &mut State) {
    scene(View::Overview, false, Some(false))(s)
}
fn scene_sessions(s: &mut State) {
    scene(View::Sessions, false, None)(s)
}
fn scene_flat(s: &mut State) {
    scene(View::Sessions, true, None)(s)
}
fn scene_projects(s: &mut State) {
    scene(View::Projects, false, None)(s)
}
fn scene_models(s: &mut State) {
    scene(View::Models, false, None)(s)
}
fn scene_machines(s: &mut State) {
    scene(View::Machines, false, None)(s)
}
fn scene_explore(s: &mut State) {
    scene(View::Explore, false, None)(s)
}
fn scene_efficiency(s: &mut State) {
    scene(View::Efficiency, false, None)(s)
}
fn scene_compute(s: &mut State) {
    scene(View::Compute, false, None)(s)
}
/// The Jobs view over the synthetic orchestrator (`SampleJobs`).
fn scene_jobs_with(s: &mut State, sample: tracti_view::jobs::sample::SampleJobs) {
    s.jobs.configure(Some("https://desk:7879".into()), "");
    s.jobs
        .use_link(tracti_view::jobs::Link::new(sample.access()));
    scene(View::Jobs, false, None)(s);
}
/// Access to an orchestrator with no credential saved for it.
fn no_credential() -> tracti_view::jobs::Access {
    let missing = || tracti_view::jobs::Problem::NoCredential {
        url: "https://desk:7879".into(),
    };
    tracti_view::jobs::Access::new(move || Err(missing()), move || Err(missing()))
}
fn scene_jobs(s: &mut State) {
    scene_jobs_with(
        s,
        tracti_view::jobs::sample::SampleJobs::new(chrono::Utc::now()),
    );
}
fn scene_jobs_detail(s: &mut State) {
    let sample = tracti_view::jobs::sample::SampleJobs::new(chrono::Utc::now());
    // Longer than the app keeps: it opens at its tail.
    sample.lengthen_log(sample.running_job(), 12_000);
    let running = sample.running_job();
    scene_jobs_with(s, sample);
    s.select_job(running);
}
fn scene_jobs_rotated(s: &mut State) {
    let sample = tracti_view::jobs::sample::SampleJobs::new(chrono::Utc::now());
    let running = sample.running_job();
    scene_jobs_with(s, sample.clone());
    s.select_job(running);
    sample.set_log(running, b"epoch 25/60\n".to_vec());
    s.jobs.poll(3.0, true);
}
fn scene_jobs_cancel(s: &mut State) {
    scene_jobs_detail(s);
    s.jobs.ask_cancel();
}
/// A running job whose log the worker withholds.
fn scene_jobs_withheld(s: &mut State) {
    let sample = tracti_view::jobs::sample::SampleJobs::new(chrono::Utc::now());
    sample.fail_logs(Some(tracti_model::ApiError::forbidden(
        "worker withheld logs containing a literal secret",
    )));
    let running = sample.running_job();
    scene_jobs_with(s, sample);
    s.select_job(running);
}
/// An orchestrator from before summaries and node capacity: one `get` per
/// active or recent row, plain reserved figures.
fn scene_jobs_legacy(s: &mut State) {
    scene_jobs_with(
        s,
        tracti_view::jobs::sample::SampleJobs::new(chrono::Utc::now()).legacy(),
    );
}
fn scene_jobs_empty(s: &mut State) {
    scene_jobs_with(s, tracti_view::jobs::sample::SampleJobs::empty());
}
/// The orchestrator stopped answering after a first load: the last data
/// stays, marked stale, under the error.
fn scene_jobs_error(s: &mut State) {
    let sample = tracti_view::jobs::sample::SampleJobs::new(chrono::Utc::now());
    scene_jobs_with(s, sample.clone());
    sample.fail(Some(tracti_model::ApiError::unavailable(
        "connection refused (desk:7879)",
    )));
    s.jobs.refresh();
}
fn scene_jobs_unconfigured(s: &mut State) {
    s.jobs.configure(None, "");
    s.jobs
        .use_link(tracti_view::jobs::Link::new(backend::jobs_access(None)));
    scene(View::Jobs, false, None)(s);
}
fn scene_jobs_credential(s: &mut State) {
    s.jobs.configure(Some("https://desk:7879".into()), "");
    s.jobs
        .use_link(tracti_view::jobs::Link::new(no_credential()));
    scene(View::Jobs, false, None)(s);
}
fn scene_settings(s: &mut State) {
    scene(View::Settings, false, None)(s)
}
/// Settings › Jobs: the orchestrator from jobs.toml (synthetic here), and
/// no credential saved for it yet.
fn scene_settings_jobs(s: &mut State) {
    s.jobs.configure(None, "");
    s.jobs.set_shared(Some("https://desk:7879".into()));
    s.jobs
        .use_link(tracti_view::jobs::Link::new(no_credential()));
    scene(View::Settings, false, None)(s);
    s.jobs.check_credential();
}
fn scene_update(s: &mut State) {
    scene_overview(s);
    s.updates.available = Some(tracti_model::Release {
        tag: "v0.2.0".into(),
    });
}
fn scene_syncing(s: &mut State) {
    scene(View::Overview, false, None)(s);
    s.scanning = true;
}
fn scene_day(s: &mut State) {
    s.range = Range::Day;
    scene(View::Overview, false, None)(s)
}
fn scene_alloc(s: &mut State) {
    scene(View::Sessions, false, None)(s);
    s.open_alloc();
}

/// Settings › Machines after a search, with synthetic candidates (no
/// tailnet or SSH needed).
fn scene_peers(s: &mut State) {
    use tracti_model::{CandidateSource, PeerCandidate, Probe, ProbeState, TailnetNode};
    scene(View::Settings, false, None)(s);
    let probe = |state, version: Option<&str>, detail: Option<&str>| Probe {
        state,
        machine: None,
        version: version.map(String::from),
        protocol: Some(tracti_model::SYNC_PROTOCOL),
        detail: detail.map(String::from),
        at: chrono::Utc::now(),
    };
    let node = |dns: &str, ssh: bool| TailnetNode {
        dns_name: dns.into(),
        host_name: dns.split('.').next().unwrap_or(dns).into(),
        os: "linux".into(),
        online: true,
        owned: true,
        tags: Vec::new(),
        tailscale_ssh: ssh,
    };
    let cand =
        |target: &str, label: &str, sources: Vec<CandidateSource>, probe, tailnet| PeerCandidate {
            target: target.into(),
            label: label.into(),
            sources,
            configured: false,
            command: None,
            tailnet,
            probe: Some(probe),
        };
    s.peers.candidates = Some(vec![
        cand(
            "gpu.tail0.ts.net",
            "gpu",
            vec![CandidateSource::Tailscale],
            probe(ProbeState::Ready, Some(env!("CARGO_PKG_VERSION")), None),
            Some(node("gpu.tail0.ts.net", true)),
        ),
        cand(
            "laptop.tail0.ts.net",
            "laptop",
            vec![CandidateSource::Tailscale],
            probe(
                ProbeState::NeedsKey,
                None,
                Some("me@laptop.tail0.ts.net: Permission denied (publickey)."),
            ),
            Some(node("laptop.tail0.ts.net", false)),
        ),
        cand(
            "build",
            "build",
            vec![CandidateSource::SshConfig],
            probe(ProbeState::NotInstalled, None, Some("tracti: not found")),
            None,
        ),
    ]);
    s.edit_address("me@desk.local");
    s.peers.checked = Some((
        tracti_model::PeerInput {
            ssh: "me@desk.local".into(),
            command: None,
        },
        probe(ProbeState::UnknownHostKey, None, None),
    ));
}

type Scene = (&'static str, fn(&mut State));
const SCENES: &[Scene] = &[
    ("overview", scene_overview),
    ("overview-light", scene_overview_light),
    ("day", scene_day),
    ("sessions", scene_sessions),
    ("alloc", scene_alloc),
    ("flat", scene_flat),
    ("projects", scene_projects),
    ("models", scene_models),
    ("machines", scene_machines),
    ("explore", scene_explore),
    ("efficiency", scene_efficiency),
    ("compute", scene_compute),
    ("jobs", scene_jobs),
    ("jobs-detail", scene_jobs_detail),
    ("jobs-rotated", scene_jobs_rotated),
    ("jobs-cancel", scene_jobs_cancel),
    ("jobs-withheld", scene_jobs_withheld),
    ("jobs-empty", scene_jobs_empty),
    ("jobs-error", scene_jobs_error),
    ("jobs-unconfigured", scene_jobs_unconfigured),
    ("jobs-credential", scene_jobs_credential),
    ("jobs-legacy", scene_jobs_legacy),
    ("settings", scene_settings),
    ("settings-jobs", scene_settings_jobs),
    ("peers", scene_peers),
    ("update", scene_update),
    ("syncing", scene_syncing),
];

fn main() {
    use tracti_release::install::{APP_ID, development_build, install_desktop};
    let first = std::env::args_os().nth(1);
    // Never a jobs command, and never a worker agent.
    if backend::refuses(first.as_deref()) {
        eprintln!("tracti-desktop: `jobs` is a tracti command; run `tracti jobs …`");
        std::process::exit(2);
    }
    if first.as_deref() == Some(std::ffi::OsStr::new("--version")) {
        println!("tracti-desktop {}", tracti_release::VERSION);
        return;
    }
    if first.as_deref() == Some(std::ffi::OsStr::new("--install")) {
        if std::env::args_os().len() != 2 {
            eprintln!("usage: tracti-desktop --install");
            std::process::exit(2);
        }
        match install_desktop() {
            Ok(path) => println!(
                "Installed {}. Open this copy to run Tracti.",
                path.display()
            ),
            Err(e) => {
                eprintln!("tracti-desktop: {e:#}");
                std::process::exit(1);
            }
        }
        return;
    }
    let args = Args::parse(std::env::args());
    let development = std::env::current_exe().is_ok_and(|exe| development_build(&exe));
    let id = if development {
        "io.github.anthonylu23.tracti.dev"
    } else {
        APP_ID
    };
    rune::set_app_id(id);
    // A second launch brings the running app forward instead.
    if !args.headless && !rune::single_instance(id) {
        return;
    }
    // Settings live beside tracti's config; a run with its own database
    // (`--db`, as for a copy) keeps the defaults and saves nothing.
    let settings_path = if args.headless || args.db.is_some() {
        None
    } else {
        Settings::default_path().map(|p| {
            if development {
                p.with_file_name("desktop-dev.toml")
            } else {
                p
            }
        })
    };
    let settings = settings_path
        .as_deref()
        .map(Settings::load)
        .unwrap_or_default();
    let restart = settings_path.as_deref().and_then(Restart::take);
    let placement = restart.as_ref().and_then(Restart::placement);
    let backend = match Backend::open(&args) {
        Ok(b) => Some(b),
        Err(e) => {
            eprintln!("tracti-desktop: {e:#}");
            None
        }
    };
    *BOOT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Boot {
        backend,
        headless: args.headless,
        no_poll: args.no_poll,
        jobs: args.jobs.clone(),
        restart,
        settings: settings.clone(),
        settings_path,
    });

    let mut app = App::new(AppSpec::<State> {
        min_size: Some((720.0, 480.0)),
        scenes: SCENES,
        setup: Some(setup),
        poll: Some(poll),
        on_key: Some(on_key),
        ..AppSpec::new("tracti", (1240.0, 820.0), init, ui::view)
    });

    app = app
        .on_placement(|s, p, _| {
            s.placement = Some(p);
            false
        })
        .on_quit(|s, _| {
            if let Err(e) = Restart::save(s) {
                eprintln!("tracti-desktop: could not save update state: {e}");
            }
        });
    if let Some(p) = placement {
        app = app.window_placement(p);
    }
    // The header is the titlebar: traffic lights over the sidebar's top.
    #[cfg(target_os = "macos")]
    {
        app = app.titlebar(rune::Titlebar::new(ui::TITLEBAR_H));
    }
    app = app
        .menu_item(
            MenuItem::new("Settings…", |s: &mut State, _| s.set_view(View::Settings))
                .id("settings")
                .key_equivalent("cmd+,".parse().expect("a valid shortcut")),
        )
        .menu_item(
            MenuItem::new("Refresh", |s: &mut State, _| s.sync_now())
                .id("refresh")
                .menu("View")
                .key_equivalent("cmd+r".parse().expect("a valid shortcut")),
        );
    app.handle().set_color_scheme(settings.appearance.scheme());

    app.run();
}
