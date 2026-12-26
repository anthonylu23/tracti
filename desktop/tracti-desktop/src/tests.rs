//! Headless tests: the real views and layout on Rune's test runtime, over
//! an engine fed synthetic agent logs (never real transcripts).

use crate::backend::Backend;
use crate::state::{State, View};
use crate::ui;
use chrono::{Duration, SecondsFormat, Utc};
use rune::{Env, Runtime};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use tracti_collect::Roots;
use tracti_engine::{Engine, EngineOptions, SharedEngine};
use tracti_model::{Dim, NodeId, TractiApi};

fn append(path: &Path, lines: &[String]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    for l in lines {
        writeln!(f, "{l}").unwrap();
    }
}

fn claude_line(session: &str, cwd: &str, msg: &str, ago_h: i64, input: u64) -> String {
    let ts = (Utc::now() - Duration::hours(ago_h)).to_rfc3339_opts(SecondsFormat::Secs, true);
    format!(
        r#"{{"type":"assistant","sessionId":"{session}","cwd":"{cwd}","gitBranch":"main","timestamp":"{ts}","requestId":"r-{msg}","message":{{"id":"{msg}","model":"claude-opus-5-5","usage":{{"input_tokens":{input},"output_tokens":20000,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}}}}"#
    )
}

/// A temp home with two Claude sessions in one git repo and one outside
/// any project, scanned into a fresh database.
fn state() -> (tempfile::TempDir, State) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let repo = home.join("code/repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(
        repo.join(".git/config"),
        "[remote \"origin\"]\n\turl = git@github.com:me/repo.git\n",
    )
    .unwrap();
    std::fs::write(
        home.join(".claude.json"),
        r#"{"oauthAccount":{"accountUuid":"CL-1","planDisplayName":"Max 5x"}}"#,
    )
    .unwrap();
    let cwd = repo.to_str().unwrap();
    let proj = home.join(".claude/projects/-code-repo");
    append(
        &proj.join("S1.jsonl"),
        &[
            claude_line("S1", cwd, "m1", 30, 400_000),
            claude_line("S1", cwd, "m2", 2, 100_000),
        ],
    );
    append(
        &proj.join("S2.jsonl"),
        &[claude_line("S2", "/nowhere/scratch", "m3", 5, 5_000)],
    );
    let mut engine = Engine::open(EngineOptions {
        db: Some(home.join("tracti.db")),
        config: Some(home.join("config.toml")),
        roots: Some(Roots::under(home)),
        machine: Some("testbox".into()),
    })
    .unwrap();
    engine.scan(false).unwrap();
    // A resource sample of this machine (synthetic, like the logs).
    engine
        .record_system(&tracti_model::SystemSample {
            at: Utc::now(),
            cpu: tracti_model::CpuStats {
                model: Some("Test CPU".into()),
                cores: 8,
                usage_pct: Some(42.0),
                load: None,
                temp_c: Some(60.0),
            },
            memory: tracti_model::MemStats {
                used: 2 << 30,
                total: 8 << 30,
                swap_used: 0,
                swap_total: 0,
            },
            disk: None,
            gpus: vec![tracti_model::GpuStats {
                name: "Test GPU".into(),
                vendor: tracti_model::GpuVendor::Nvidia,
                usage_pct: Some(90.0),
                mem_used: Some(1 << 30),
                mem_total: Some(4 << 30),
                temp_c: Some(70.0),
                power_w: None,
            }],
            uptime_secs: Some(3600),
        })
        .unwrap();
    let api: Arc<dyn TractiApi + Send + Sync> = Arc::new(SharedEngine::new(engine));
    let mut s = State::new(Some(Backend {
        api,
        hook: None,
        events: None,
        sync: None,
        source: home.join("tracti.db").display().to_string(),
    }));
    s.headless = true;
    s.dark = Some(true);
    (dir, s)
}

fn runtime(s: State) -> Runtime<State> {
    runtime_at(s, 1240.0)
}

fn runtime_at(mut s: State, width: f32) -> Runtime<State> {
    s.refresh(false);
    let mut rt = Runtime::new(
        s,
        ui::view,
        (width, 820.0),
        Env {
            system_dark: true,
            scale: 1.0,
        },
    );
    rt.frame(0.0);
    rt
}

fn click(rt: &mut Runtime<State>, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no element {key}"));
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(1.0 / 60.0);
}

#[test]
fn the_overview_shows_usage_by_provider_and_project() {
    let (_d, s) = state();
    let rt = runtime(s);
    let o = rt.state.overview.as_ref().expect("overview loaded");
    assert_eq!(o.by_provider.total.sessions, 2);
    assert!(rt.find("legend-claude").is_some());
    assert!(rt.find("share-projects").is_some());
    assert!(rt.state.idle(), "headless loads answer every job");
}

#[test]
fn the_sidebar_switches_views_and_loads_them() {
    let (_d, s) = state();
    let mut rt = runtime(s);
    click(&mut rt, "nav-projects");
    assert_eq!(rt.state.view, View::Projects);
    let p = rt.state.projects.as_ref().expect("projects loaded");
    assert!(p.projects.iter().any(|x| x.project.name.contains("repo")));
    click(&mut rt, "nav-sessions");
    assert_eq!(rt.state.view, View::Sessions);
    assert!(!rt.state.tree.rows.is_empty());
}

#[test]
fn a_range_chip_reloads_the_header_for_its_range() {
    let (_d, s) = state();
    let mut rt = runtime(s);
    let week = rt.state.header.as_ref().unwrap().total.total.requests;
    click(&mut rt, "range-0");
    assert_eq!(rt.state.range, tracti_view::nav::Range::Day);
    let day = rt.state.header.as_ref().unwrap().total.total.requests;
    assert!(
        day < week,
        "the 30h-old request drops out of 24h ({day} < {week})"
    );
}

#[test]
fn long_trees_keep_the_editor_and_confirmation_on_screen() {
    let (_dir, mut s) = state();
    s.view = View::Sessions;
    s.refresh(false);
    let root = s.tree.root.as_mut().unwrap();
    let row = root.children[0].children[0].clone();
    root.children[0].children.extend(vec![row; 40]);
    s.tree.rebuild();
    s.tree.selected = Some(0);
    s.open_alloc();
    let mut rt = Runtime::new(
        s,
        ui::view,
        (720.0, 480.0),
        Env {
            system_dark: true,
            scale: 1.0,
        },
    );
    rt.frame(0.0);
    let visible = |rt: &Runtime<State>, key| {
        let (x, y) = rt.find(key).expect("editor action");
        assert!(
            (0.0..720.0).contains(&x) && (0.0..480.0).contains(&y),
            "{key} at {x}, {y}"
        );
    };
    visible(&rt, "alloc-save");
    visible(&rt, "alloc-cancel");
    rt.update(|s, _| s.alloc.as_mut().unwrap().limit = rune::TextEdit::new("$20"));
    click(&mut rt, "alloc-save");
    rt.update(|s, _| {
        let id = s.tree.selected_node().unwrap().id.clone().unwrap();
        s.begin_alloc(id, tracti_model::AllocWindow::Weekly, true);
    });
    rt.frame(1. / 60.);
    visible(&rt, "alloc-confirm-remove");
    visible(&rt, "alloc-cancel");
}

#[test]
fn a_reordered_tree_keeps_the_draft_bound_and_collapse_blocks_submit() {
    let (_dir, mut s) = state();
    s.view = View::Sessions;
    let mut rt = runtime(s);
    let api = rt.state.api.clone().unwrap();
    let project = rt.state.tree.node(&[0, 0]).unwrap().id.clone().unwrap();
    rt.update(|s, _| {
        s.tree.selected = Some(1);
        s.open_alloc();
        s.alloc.as_mut().unwrap().limit = rune::TextEdit::new("$36");
        let mut root = s.tree.root.clone().unwrap();
        root.children[0].children.reverse();
        s.tree.set_root(root);
    });
    rt.frame(1. / 60.);
    assert_eq!(rt.state.tree.selected, Some(2));
    assert!(rt.find("alloc-save").is_some());
    // Submit through Rune's focused input, including its on_submit handler.
    click(&mut rt, "alloc-limit");
    let enter = || rune::KeyEvent {
        key: rune::Key::Enter,
        mods: Default::default(),
    };
    rt.key(enter());
    rt.frame(1. / 60.);
    let saved = api.allocations().unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].node, project);
    assert_eq!(saved[0].limit, tracti_model::Limit::Usd(36.));
    rt.update(|s, _| {
        s.open_alloc();
        s.alloc.as_mut().unwrap().limit = rune::TextEdit::new("$50");
    });
    rt.frame(1. / 60.);
    rt.update(|s, _| s.tree.toggle(0));
    rt.frame(1. / 60.);
    assert!(rt.find("alloc-save").is_none());
    assert!(rt.find("alloc-discard").is_some());
    rt.key(enter());
    rt.frame(1. / 60.);
    assert_eq!(api.allocations().unwrap(), saved);
}

#[test]
fn changing_the_range_cannot_save_a_limit_for_a_hidden_project() {
    let (dir, mut s) = state();
    let home = dir.path();
    append(
        &home.join(".claude/projects/-code-repo/S3.jsonl"),
        &[claude_line("S3", "/old/work", "m4", 48, 80_000)],
    );
    let mut writer = Engine::open(EngineOptions {
        db: Some(home.join("tracti.db")),
        config: Some(home.join("config.toml")),
        roots: Some(Roots::under(home)),
        machine: Some("testbox".into()),
    })
    .unwrap();
    writer.scan(false).unwrap();
    s.view = View::Sessions;
    let mut rt = runtime(s);
    rt.update(|s, _| {
        s.tree.selected = s
            .tree
            .rows
            .iter()
            .position(|r| s.tree.node(&r.path).unwrap().label == "/old/work");
        s.open_alloc();
        s.alloc.as_mut().unwrap().limit = rune::TextEdit::new("$35");
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.find("alloc-save").is_some());
    click(&mut rt, "range-0");
    assert!(rt.find("alloc-save").is_none());
    rt.update(|s, _| s.save_alloc());
    assert!(writer.allocations().unwrap().is_empty());
    click(&mut rt, "alloc-discard");
    assert!(rt.state.alloc.is_none());
}

#[test]
fn a_limit_tracks_its_window_and_removal_requires_confirmation() {
    use tracti_model::{AllocWindow, AllocationInput, Limit};
    let (_dir, mut s) = state();
    s.view = View::Sessions;
    let mut rt = runtime(s);
    let api = rt.state.api.clone().unwrap();
    rt.update(|s, _| s.tree.selected = Some(0));
    let node = rt.state.tree.selected_node().unwrap().id.clone().unwrap();
    let a = api
        .put_allocation(&AllocationInput {
            node: node.clone(),
            window: AllocWindow::Weekly,
            limit: Limit::Usd(50.0),
            note: Some("Keep this".into()),
        })
        .unwrap();
    rt.update(|s, _| {
        s.invalidate();
        s.open_alloc();
        s.set_alloc_window(AllocWindow::Day);
        assert!(s.alloc.as_ref().unwrap().limit.text.is_empty());
        s.set_alloc_window(AllocWindow::Weekly);
        s.alloc.as_mut().unwrap().limit = rune::TextEdit::new("$35");
    });
    rt.frame(1.0 / 60.0);
    click(&mut rt, "alloc-save");
    let saved = api.allocations().unwrap().pop().unwrap();
    assert_eq!(saved.note, a.note);
    assert_eq!(saved.node, node);
    assert_eq!(saved.limit, Limit::Usd(35.0));
    click(&mut rt, "alloc-del-weekly");
    // A queued keyboard submit from the amount field cannot confirm removal.
    rt.update(|s, _| s.save_alloc());
    assert_eq!(api.allocations().unwrap(), vec![saved.clone()]);
    click(&mut rt, "alloc-cancel");
    assert_eq!(api.allocations().unwrap(), vec![saved]);
    click(&mut rt, "alloc-del-weekly");
    click(&mut rt, "alloc-confirm-remove");
    assert!(api.allocations().unwrap().is_empty());
}

#[test]
fn a_refreshed_limit_cannot_be_overwritten_or_removed_by_a_stale_form() {
    use tracti_model::{AllocWindow, AllocationInput, Limit};
    let (_dir, mut s) = state();
    s.view = View::Sessions;
    let mut rt = runtime(s);
    let api = rt.state.api.clone().unwrap();
    rt.update(|s, _| s.tree.selected = Some(0));
    let node = rt.state.tree.selected_node().unwrap().id.clone().unwrap();
    for removing in [false, true] {
        rt.update(|s, _| s.begin_alloc(node.clone(), AllocWindow::Weekly, removing));
        let newer = api
            .put_allocation(&AllocationInput {
                node: node.clone(),
                window: AllocWindow::Weekly,
                limit: Limit::Usd(if removing { 77. } else { 66. }),
                note: Some("Other edit".into()),
            })
            .unwrap();
        rt.update(|s, _| {
            s.invalidate();
            if removing {
                s.confirm_remove_alloc();
            } else {
                s.save_alloc();
            }
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("alloc-stale").is_some());
        assert!(rt.find("alloc-confirm-remove").is_none());
        assert_eq!(api.allocations().unwrap(), vec![newer]);
        click(&mut rt, "alloc-discard");
    }
}

#[test]
fn an_allocation_saved_from_the_tree_is_stored_and_shown() {
    let (_d, mut s) = state();
    s.view = View::Sessions;
    let mut rt = runtime(s);
    rt.update(|s, _| {
        s.tree.selected = Some(0);
        s.open_alloc();
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.find("alloc-form").is_some());
    rt.update(|s, _| {
        s.alloc.as_mut().unwrap().limit = rune::TextEdit::new("$50");
        s.save_alloc();
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.state.alloc.is_none(), "a saved form closes");
    let allocs = &rt.state.alerts.as_ref().unwrap().allocations;
    assert_eq!(allocs.len(), 1);
    assert_eq!(allocs[0].limit, tracti_model::Limit::Usd(50.0));
}

#[test]
fn a_percent_limit_on_a_day_window_is_refused_before_sending() {
    let (_d, mut s) = state();
    s.view = View::Sessions;
    let mut rt = runtime(s);
    rt.update(|s, _| {
        s.tree.selected = Some(0);
        s.open_alloc();
        s.set_alloc_window(tracti_model::AllocWindow::Day);
        s.alloc.as_mut().unwrap().limit = rune::TextEdit::new("20%");
        s.save_alloc();
    });
    assert!(rt.state.alloc.as_ref().unwrap().error.is_some());
    assert!(rt.state.alerts.as_ref().unwrap().allocations.is_empty());
}

#[test]
fn explore_groups_by_a_dimension_and_drills_into_a_row() {
    let (_d, mut s) = state();
    s.view = View::Explore;
    let mut rt = runtime(s);
    click(&mut rt, "dim-model");
    click(&mut rt, "dim-provider");
    click(&mut rt, "dim-project");
    assert_eq!(rt.state.explore.group_by, vec![Dim::Project]);
    let rows = rt.state.explore.data.as_ref().unwrap().table.rows.len();
    assert_eq!(rows, 2, "the repo and no project");
    click(&mut rt, "x-0");
    assert!(matches!(
        rt.state.explore.filters.as_slice(),
        [NodeId::Project(_)]
    ));
    assert_eq!(rt.state.explore.group_by, vec![Dim::Session]);
    click(&mut rt, "path-all");
    assert!(rt.state.explore.filters.is_empty());
}

#[test]
fn every_view_renders_light_and_dark() {
    for dark in [true, false] {
        let (_d, mut s) = state();
        s.dark = Some(dark);
        let mut rt = runtime(s);
        for v in View::ALL {
            rt.update(move |s, _| s.set_view(v));
            rt.frame(1.0 / 60.0);
            assert!(
                rt.find(&format!("body-{}", v.key())).is_some(),
                "{v:?} renders"
            );
        }
        rt.update(|s, _| s.toggle_flat());
        rt.frame(1.0 / 60.0);
    }
}

#[test]
fn switching_views_after_a_load_asks_for_nothing_until_new_data() {
    let (_d, s) = state();
    let mut rt = runtime(s);
    // The first load preloaded every view.
    assert!(rt.state.projects.is_some() && rt.state.efficiency.is_some());
    let sent = rt.state.jobs_sent();
    for key in [
        "nav-projects",
        "nav-models",
        "nav-machines",
        "nav-compute",
        "nav-sessions",
        "nav-overview",
    ] {
        click(&mut rt, key);
    }
    assert_eq!(rt.state.jobs_sent(), sent, "fresh views load nothing");
    // New data (a scan, a pull): everything loads again.
    rt.update(|s, _| s.invalidate());
    assert!(rt.state.jobs_sent() > sent);
    // Another range is another question.
    let sent = rt.state.jobs_sent();
    click(&mut rt, "range-2");
    assert!(rt.state.jobs_sent() > sent);
}

#[test]
fn machines_are_added_and_removed_from_settings() {
    let (d, mut s) = state();
    let config = d.path().join("config.toml");
    std::fs::write(&config, "# mine\n[machine]\nname = \"testbox\"\n").unwrap();
    s.view = View::Settings;
    let mut rt = runtime(s);
    assert!(rt.find("group-machines").is_some());
    assert!(rt.find("peers-find").is_some());

    // Typed in and added (headless: answered at once).
    rt.update(|s, _| s.edit_address("me@box"));
    click(&mut rt, "peers-add-address");
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.starts_with("# mine\n"), "{text}");
    assert!(text.contains("[[peers]]\nssh = \"me@box\""), "{text}");
    assert!(rt.state.peers.address.text.is_empty());
    assert!(rt.state.peers.edits.is_empty());
    assert_eq!(rt.state.peers.error, None);

    // Adding it twice says why not.
    rt.update(|s, _| s.add_peer("me@box".into()));
    assert!(
        rt.state
            .peers
            .error
            .as_deref()
            .unwrap()
            .contains("already a peer")
    );

    // A found machine, and its Remove once configured.
    rt.update(|s, _| {
        s.peers.candidates = Some(vec![tracti_model::PeerCandidate {
            target: "me@box".into(),
            label: "box".into(),
            sources: vec![tracti_model::CandidateSource::Configured],
            configured: true,
            command: None,
            tailnet: None,
            probe: None,
        }]);
    });
    rt.frame(1.0 / 60.0);
    click(&mut rt, "peer-rm-0");
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(!text.contains("peers"), "{text}");
    assert!(text.starts_with("# mine\n"));
    assert!(!rt.state.peers.candidates.as_ref().unwrap()[0].configured);
}

#[test]
fn settings_apply_at_once_and_are_saved() {
    let (d, mut s) = state();
    let path = d.path().join("tracti").join("desktop.toml");
    s.settings_path = Some(path.clone());
    s.view = View::Settings;
    let mut rt = runtime(s);
    assert!(rt.find("group-general").is_some());
    click(&mut rt, "set-appearance-1");
    assert_eq!(rt.state.dark, Some(false), "Light");
    click(&mut rt, "set-refresh-0");
    assert_eq!(rt.state.settings.refresh_secs, 0, "Off");
    click(&mut rt, "set-range-2");
    let saved = crate::settings::Settings::load(&path);
    assert_eq!(saved.appearance, crate::settings::Appearance::Light);
    assert_eq!(saved.refresh_secs, 0);
    assert_eq!(saved.range(), tracti_view::nav::Range::Month);
}

#[test]
fn explore_filters_through_the_add_filter_button() {
    let (_d, mut s) = state();
    s.view = View::Explore;
    let mut rt = runtime(s);
    assert!(rt.find("pick-model").is_none(), "dimensions stay folded");
    click(&mut rt, "filter-add");
    click(&mut rt, "pick-project");
    assert!(rt.state.explore.picker.is_some());
    assert!(!rt.state.picker_matches().is_empty());
    rt.frame(1.0);
    click(&mut rt, "pick-0");
    assert!(matches!(
        rt.state.explore.filters.as_slice(),
        [NodeId::Project(_)]
    ));
}

#[test]
fn refresh_reads_syncing_and_turns_its_icon_while_a_sync_runs() {
    let (_d, s) = state();
    let mut rt = runtime(s);
    assert!(rt.find("refresh-icon").is_some());
    assert!(!rt.state.spinning());
    rt.update(|s, _| s.scanning = true);
    rt.frame(1.0 / 60.0);
    assert!(rt.state.spinning());
    assert!(rt.find("refresh-icon").is_some());
    rt.update(|s, _| s.scanning = false);
    rt.frame(1.0 / 60.0);
    assert!(
        !rt.state.spinning(),
        "no turn was started, so none to finish"
    );
}

#[test]
fn compute_usage_is_separate_from_machines_and_reloads_only_while_visible() {
    let (_d, mut s) = state();
    s.view = View::Machines;
    let mut rt = runtime(s);
    assert!(rt.find("accounts").is_some());
    assert!(rt.find("range-2").is_some());
    assert!(rt.find("compute-cards").is_none());
    click(&mut rt, "nav-compute");
    assert_eq!(rt.state.view, View::Compute);
    assert!(rt.find("accounts").is_none());
    assert!(rt.find("range-2").is_none());
    let c = rt.state.compute.as_ref().expect("compute loaded");
    let me = c.machines.iter().find(|m| m.machine == "testbox").unwrap();
    assert_eq!(me.latest.as_ref().unwrap().cpu.usage_pct, Some(42.0));
    assert!(rt.find("compute-cards").is_some());
    assert!(rt.find("compute-0").is_some());
    // Samples send no events: the section reloads every few seconds while
    // it is shown.
    rt.update(|s, _| {
        s.poll(0.0);
    });
    let sent = rt.state.jobs_sent();
    rt.update(|s, _| {
        s.poll(5.0);
    });
    assert_eq!(rt.state.jobs_sent(), sent, "not yet");
    rt.update(|s, _| {
        s.poll(11.0);
    });
    assert!(rt.state.jobs_sent() > sent, "reloaded");
    click(&mut rt, "nav-machines");
    let sent = rt.state.jobs_sent();
    rt.update(|s, _| {
        s.poll(60.0);
    });
    assert_eq!(rt.state.jobs_sent(), sent, "not while hidden");
}

#[test]
fn columns_fit_the_width_and_never_drop_below_one() {
    use crate::ui::widgets::columns;
    assert_eq!(columns(300.0, 340.0, 3, 16.0).0, 1);
    let (n, w) = columns(756.0, 340.0, 3, 16.0);
    assert_eq!(n, 2);
    assert!((w * 2.0 + 16.0 - 756.0).abs() < 0.01);
    assert_eq!(columns(5000.0, 340.0, 3, 16.0).0, 3, "capped");
}

#[test]
fn overview_panels_reflow_with_the_window() {
    let sized = |w: f32| {
        let (_d, mut s) = state();
        s.refresh(false);
        let mut rt = Runtime::new(
            s,
            ui::view,
            (w, 900.0),
            Env {
                system_dark: true,
                scale: 1.0,
            },
        );
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        rt
    };
    // Narrow: one column of share panels; wider: two; widest: three.
    let rt = sized(760.0);
    assert!(rt.find("shares-col-0").is_some() && rt.find("shares-col-1").is_none());
    let rt = sized(1240.0);
    assert!(rt.find("shares-col-1").is_some() && rt.find("shares-col-2").is_none());
    let rt = sized(1700.0);
    assert!(rt.find("shares-col-2").is_some());
}

#[test]
fn update_appears_after_manual_check_and_stays_visible_across_views() {
    let (_dir, s) = state();
    let mut rt = runtime(s);
    assert!(rt.find("update-available").is_none());
    click(&mut rt, "nav-settings");
    assert!(rt.find("check-updates").is_none(), "headless by default");
    let first = std::sync::atomic::AtomicBool::new(true);
    rt.state.updates.checks = Some(tracti_view::updates::Checks::start(move || {
        if first.swap(false, std::sync::atomic::Ordering::Relaxed) {
            Ok((None, None))
        } else {
            Ok((
                Some(tracti_model::Release {
                    tag: "v0.2.0".into(),
                }),
                None,
            ))
        }
    }));
    finish_check(&mut rt);
    assert_eq!(rt.state.updates.status(), "Up to date");
    click(&mut rt, "check-updates");
    finish_check(&mut rt);
    assert!(rt.find("update-available").is_some());
    // All eight tabs, the update and Settings fit below the macOS titlebar.
    rt.set_viewport((720.0, 480.0), 1.0);
    let mut insets = rt.chrome_insets();
    insets.height = ui::TITLEBAR_H;
    rt.set_chrome_insets(insets);
    rt.frame(0.1);
    rt.settle_all();
    rt.frame(0.0);
    click(&mut rt, "nav-compute");
    assert_eq!(rt.state.view, View::Compute);
    let (_, y) = rt.find("nav-settings").unwrap();
    assert!(y + 15.0 <= 480.0, "Settings centered at {y}");
    click(&mut rt, "nav-settings");
    assert_eq!(rt.state.view, View::Settings);
    assert!(rt.take_url_requests().is_empty());
    click(&mut rt, "update-available");
    assert_eq!(
        rt.take_url_requests(),
        ["https://github.com/anthonylu23/tracti/releases/tag/v0.2.0"]
    );
}

fn finish_check(rt: &mut Runtime<State>) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    rt.update(|s, _| {
        while s.updates.busy() {
            s.poll(0.0);
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
    });
    rt.frame(0.1);
}

#[test]
fn automatic_updates_require_consent_and_can_be_turned_off() {
    let (dir, mut s) = state();
    let path = dir.path().join("desktop.toml");
    s.settings_path = Some(path.clone());
    s.view = View::Settings;
    s.updates = crate::updates::Updates::fixture(dir.path());
    let mut rt = runtime(s);
    finish_check(&mut rt);
    assert!(!rt.state.settings.auto_update);
    click(&mut rt, "set-include-cli");
    finish_check(&mut rt);
    assert!(!crate::settings::Settings::load(&path).include_cli());
    click(&mut rt, "set-auto-update");
    finish_check(&mut rt);
    assert!(crate::settings::Settings::load(&path).auto_update);
    assert!(!crate::settings::Settings::load(&path).include_cli());
    click(&mut rt, "set-auto-update");
    assert!(!crate::settings::Settings::load(&path).auto_update);
}

#[test]
fn manual_update_from_settings_or_sidebar_installs_then_requests_one_restart() {
    for key in ["install-update", "update-available"] {
        let (dir, mut s) = state();
        s.view = View::Settings;
        s.updates = crate::updates::Updates::fixture(dir.path());
        let mut rt = runtime(s);
        finish_check(&mut rt);
        rt.update(|s, _| {
            s.updates.available = Some(tracti_model::Release {
                tag: "v2.0.0".into(),
            })
        });
        rt.frame(0.1);
        click(&mut rt, "release-notes");
        assert_eq!(
            rt.take_url_requests(),
            ["https://github.com/anthonylu23/tracti/releases/tag/v2.0.0"]
        );
        click(&mut rt, key);
        finish_check(&mut rt);
        assert!(rt.take_url_requests().is_empty());
        assert!(rt.state.updates.take_restart());
        assert!(!rt.state.updates.take_restart());
        for file in ["tracti", "tracti-desktop"] {
            assert_eq!(std::fs::read(dir.path().join(file)).unwrap(), b"new");
        }
    }
}

#[test]
fn switching_channels_requires_fresh_auto_update_consent() {
    use tracti_model::UpdateChannel;
    let (dir, mut s) = state();
    let path = dir.path().join("desktop.toml");
    s.settings_path = Some(path.clone());
    s.settings.auto_update = true;
    s.settings.include_cli = None;
    s.view = View::Settings;
    s.updates = crate::updates::Updates::fixture(dir.path());
    let mut rt = runtime(s);
    finish_check(&mut rt);
    assert_eq!(rt.state.settings.channel, UpdateChannel::Stable);
    click(&mut rt, "set-channel-1");
    finish_check(&mut rt);
    let saved = crate::settings::Settings::load(&path);
    assert_eq!(saved.channel, UpdateChannel::Development);
    assert!(!saved.auto_update);
    assert!(!saved.include_cli());
    click(&mut rt, "set-channel-0");
    finish_check(&mut rt);
    assert_eq!(
        crate::settings::Settings::load(&path).channel,
        UpdateChannel::Stable
    );
}

// ------------------------------------------------------------------ jobs
//
// Over a synthetic `JobsApi` (`tracti_view::jobs::sample`): no
// orchestrator, no network, no real job.

use tracti_model::jobs::{JobId, JobsApi};
use tracti_view::jobs::sample::SampleJobs;
use tracti_view::jobs::{Access, Link, Problem, Slot};

/// A state on the Jobs view, answered synchronously by `sample`.
fn jobs_runtime(sample: &SampleJobs) -> (tempfile::TempDir, Runtime<State>) {
    jobs_runtime_at(sample, 1240.0)
}

fn jobs_runtime_at(sample: &SampleJobs, width: f32) -> (tempfile::TempDir, Runtime<State>) {
    let (d, mut s) = state();
    s.jobs.configure(Some("https://desk:7879".into()), "");
    s.jobs.use_link(Link::new(sample.access()));
    let mut rt = runtime_at(s, width);
    rt.update(|s, _| s.set_view(View::Jobs));
    rt.frame(1.0 / 60.0);
    (d, rt)
}

/// Every text on screen.
fn texts(rt: &Runtime<State>) -> Vec<String> {
    rt.elements().into_iter().filter_map(|e| e.text).collect()
}

fn y(rt: &Runtime<State>, key: &str) -> f32 {
    rt.find(key).unwrap_or_else(|| panic!("no element {key}")).1
}

#[test]
fn the_queue_lists_running_then_queued_in_api_order_then_finished() {
    let sample = SampleJobs::new(Utc::now());
    let (_d, rt) = jobs_runtime(&sample);
    let ids: Vec<u64> = rt.state.jobs.order().iter().map(|j| j.0).collect();
    // Running (4, 5), queued in the API's order (6, 7, 8), then finished,
    // newest first (2 failed last, 3 cancelled, 1 succeeded first).
    assert_eq!(ids, [4, 5, 6, 7, 8, 2, 3, 1]);
    let order = [
        "jobs-group-running",
        "job-4",
        "job-5",
        "jobs-group-queued",
        "job-6",
        "job-7",
        "job-8",
        "jobs-group-finished",
        "job-2",
        "job-3",
        "job-1",
    ];
    for w in order.windows(2) {
        assert!(y(&rt, w[0]) < y(&rt, w[1]), "{} above {}", w[0], w[1]);
    }
    let t = texts(&rt);
    for want in [
        "2 running · 3 queued",
        "desk",
        "build",
        "gpu-box",
        "unreachable",
    ] {
        assert!(t.iter().any(|x| x == want), "shows {want}");
    }
    assert!(rt.find("jobs-nodes").is_some() && rt.find("jobs-node-2").is_some());
}

#[test]
fn a_queued_job_shows_why_it_waits() {
    let sample = SampleJobs::new(Utc::now());
    let (_d, mut rt) = jobs_runtime(&sample);
    let t = texts(&rt);
    assert!(t.iter().any(|x| x == "waits: cpu pool"));
    assert!(t.iter().any(|x| x == "waits: memory pool"));
    // And in its detail.
    click(&mut rt, "job-6");
    assert_eq!(rt.state.jobs.selected, Some(JobId(6)));
    assert!(rt.find("job-detail").is_some());
    assert!(texts(&rt).iter().any(|x| x.contains("cpu pool")));
}

#[test]
fn hostile_log_bytes_are_shown_as_visible_escapes() {
    let sample = SampleJobs::new(Utc::now());
    let running = sample.running_job();
    let (_d, mut rt) = jobs_runtime(&sample);
    click(&mut rt, &format!("job-{}", running.0));
    assert!(rt.find("job-log").is_some());
    let t = texts(&rt);
    let raw = |c: char| t.iter().any(|x| x.contains(c));
    for c in [
        '\u{1b}', '\u{202e}', '\u{7}', '\u{200b}', '\u{feff}', '\u{fffd}',
    ] {
        assert!(!raw(c), "no raw {:?} on screen", c);
    }
    assert!(
        t.iter()
            .any(|x| x.contains(r"\u{1b}[31mwarning") && x.contains(r"\u{202e}elif.txt")),
        "the hostile line, escaped"
    );
    assert!(
        t.iter()
            .any(|x| x.contains(r"\u{7}\u{200b}\u{feff}\xff done"))
    );
    // More output arrives: the tail follows from its offset.
    sample.append_log(running, b"epoch 25/60 \x1b[2Kdone\n");
    rt.update(|s, _| {
        s.poll(10.0);
    });
    rt.frame(1.0 / 60.0);
    let t = texts(&rt);
    assert!(t.iter().any(|x| x.contains(r"epoch 25/60 \u{1b}[2Kdone")));
    assert!(!t.iter().any(|x| x.contains('\u{1b}')));
}

#[test]
fn cancel_is_sent_only_after_confirming() {
    let sample = SampleJobs::new(Utc::now());
    let queued = sample.queued_job();
    let (_d, mut rt) = jobs_runtime(&sample);
    click(&mut rt, &format!("job-{}", queued.0));
    click(&mut rt, "job-cancel");
    assert!(rt.find("job-cancel-confirm").is_some(), "asks first");
    assert!(sample.cancels().is_empty(), "nothing sent yet");
    // Keep it: nothing is sent, and the question goes.
    click(&mut rt, "job-cancel-keep");
    assert!(rt.find("job-cancel-confirm").is_none());
    assert!(sample.cancels().is_empty());
    // Closed another way (Escape clears it): still nothing sent.
    click(&mut rt, "job-cancel");
    rt.update(|s, _| s.jobs.confirm = None);
    rt.frame(1.0 / 60.0);
    assert!(sample.cancels().is_empty());
    // A confirmation for another job never cancels this one.
    rt.update(|s, _| s.jobs.confirm = Some(JobId(4)));
    rt.update(|s, _| s.confirm_cancel_job());
    assert!(sample.cancels().is_empty(), "the confirmation named job 4");
    // Confirmed: exactly one cancellation, for the job shown.
    click(&mut rt, "job-cancel");
    click(&mut rt, "job-cancel-confirm-button");
    assert_eq!(sample.cancels(), [queued]);
    rt.frame(1.0 / 60.0);
    // The board reloaded: it is cancelled and can't be cancelled again.
    assert!(rt.find("job-cancel").is_none());
    let j = rt.state.jobs.selected_job().unwrap();
    assert_eq!(j.state, tracti_model::jobs::JobState::Cancelled);
}

#[test]
fn a_failed_refresh_keeps_the_last_board_marked_stale() {
    let sample = SampleJobs::new(Utc::now());
    let (_d, mut rt) = jobs_runtime(&sample);
    assert!(rt.find("jobs-stale").is_none() && rt.find("jobs-error").is_none());
    sample.fail(Some(tracti_model::ApiError::unavailable(
        "connection refused \u{1b}[2J\u{200b}\u{feff}(desk:7879)",
    )));
    click(&mut rt, "refresh");
    assert!(rt.find("jobs-error").is_some(), "the error line");
    assert!(rt.find("jobs-stale").is_some(), "marked stale");
    assert!(rt.find("job-4").is_some(), "the old rows stay");
    let t = texts(&rt);
    assert!(
        t.iter()
            .any(|x| x.contains(r"refused \u{1b}[2J\u{200b}\u{feff}(desk:7879)"))
    );
    for c in ['\u{1b}', '\u{200b}', '\u{feff}'] {
        assert!(!t.iter().any(|x| x.contains(c)), "remote text escaped");
    }
    // It answers again: fresh, and the error goes.
    sample.fail(None);
    click(&mut rt, "refresh");
    assert!(rt.find("jobs-error").is_none() && rt.find("jobs-stale").is_none());
}

#[test]
fn no_orchestrator_points_to_settings() {
    let (_d, mut s) = state();
    s.jobs.configure(None, "");
    s.jobs
        .use_link(Link::new(crate::backend::jobs_access(None)));
    let mut rt = runtime(s);
    rt.update(|s, _| s.set_view(View::Jobs));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("jobs-unconfigured").is_some());
    assert!(rt.find("jobs-table").is_none());
    click(&mut rt, "jobs-open-settings");
    assert_eq!(rt.state.view, View::Settings);
    assert!(rt.find("jobs-orchestrator-input").is_some());
}

#[test]
fn a_missing_credential_points_to_settings_and_the_two_commands() {
    let (_d, mut s) = state();
    s.jobs.configure(Some("https://[::1]:7879".into()), "");
    let missing = || Problem::NoCredential {
        url: "https://[::1]:7879".into(),
    };
    s.jobs.use_link(Link::new(Access::new(
        move || Err(missing()),
        move || Err(missing()),
    )));
    let mut rt = runtime(s);
    rt.update(|s, _| s.set_view(View::Jobs));
    rt.frame(1.0 / 60.0);
    // Printed on the orchestrator, then saved here: never one pipe.
    assert!(y(&rt, "jobs-credential-print") < y(&rt, "jobs-credential-command"));
    let t = texts(&rt);
    for want in [
        "tracti jobs token",
        "tracti jobs remote add 'https://[::1]:7879'",
    ] {
        assert!(t.iter().any(|x| x == want), "shows {want}");
    }
    assert!(t.iter().any(|x| x.contains("registration line")));
    assert!(rt.find("jobs-table").is_none() && rt.find("jobs-error").is_none());
    assert_eq!(
        rt.state.jobs.credential_state,
        crate::jobs::Credential::Missing
    );
    click(&mut rt, "jobs-credential-settings");
    assert_eq!(rt.state.view, View::Settings);
    assert!(
        rt.find("jobs-credential-input").is_some(),
        "the control it names"
    );
}

#[test]
fn settings_choose_the_orchestrator_unless_the_flag_does() {
    let (_d, mut s) = state();
    s.jobs.configure(None, "");
    let mut rt = runtime(s);
    rt.update(|s, _| s.set_view(View::Settings));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("group-jobs").is_some());
    rt.update(|s, _| {
        s.jobs.field = rune::TextEdit::new(" https://antpc:7879 ".to_string());
        s.save_jobs_orchestrator();
    });
    assert_eq!(rt.state.settings.jobs_orchestrator, "https://antpc:7879");
    assert_eq!(rt.state.jobs.url.as_deref(), Some("https://antpc:7879"));
    // `--jobs` wins for the run; the setting is still saved.
    rt.update(|s, _| {
        s.jobs
            .configure(Some("https://desk:7879".into()), "https://antpc:7879");
        s.jobs.field = rune::TextEdit::new("https://other:7879".to_string());
        s.save_jobs_orchestrator();
    });
    assert_eq!(rt.state.settings.jobs_orchestrator, "https://other:7879");
    assert_eq!(rt.state.jobs.url.as_deref(), Some("https://desk:7879"));
}

#[test]
fn the_board_reloads_only_while_visible_but_an_open_log_follows() {
    let sample = SampleJobs::new(Utc::now());
    let running = sample.running_job();
    let (_d, mut rt) = jobs_runtime(&sample);
    click(&mut rt, &format!("job-{}", running.0));
    rt.update(|s, _| {
        s.poll(100.0);
    });
    let gets = sample.gets();
    rt.update(|s, _| {
        s.poll(102.0);
    });
    assert_eq!(sample.gets(), gets, "not yet");
    rt.update(|s, _| {
        s.poll(106.0);
    });
    assert!(sample.gets() > gets, "the board and detail reloaded");
    // Another view: the board waits, the open job's log still follows.
    click(&mut rt, "nav-overview");
    let lists = sample.lists();
    let gets = sample.gets();
    sample.append_log(running, b"epoch 25/60\n");
    rt.update(|s, _| {
        s.poll(200.0);
    });
    assert_eq!(sample.lists(), lists, "no board while hidden");
    assert_eq!(sample.gets(), gets + 1, "only the open job");
    assert!(
        rt.state
            .jobs
            .log
            .as_ref()
            .unwrap()
            .text
            .contains("epoch 25/60")
    );
}

/// A jobs orchestrator that never answers holds up no usage view: the two
/// workers are separate threads.
#[test]
fn a_blocked_jobs_backend_does_not_hold_up_usage() {
    use std::sync::mpsc;
    use std::time::{Duration as StdDuration, Instant};
    let (_d, mut s) = state();
    let api = s.api.clone().unwrap();
    let (req_tx, req_rx) = mpsc::channel();
    let (rep_tx, rep_rx) = mpsc::channel();
    std::thread::spawn(move || tracti_view::worker::serve(Box::new(api), None, req_rx, rep_tx));
    s.tx = Some(req_tx);
    s.replies = Some(rep_rx);
    // The jobs worker blocks opening its client until released.
    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    let sample = SampleJobs::new(Utc::now());
    let api = sample.clone();
    s.jobs.configure(Some("https://desk:7879".into()), "");
    s.jobs.start_with(
        Access::new(
            move || {
                let _ = gate_rx.recv();
                Ok(Box::new(api.clone()) as Box<dyn JobsApi>)
            },
            || Ok(()),
        ),
        Arc::new(|| {}),
    );
    s.set_view(View::Jobs);
    assert!(s.jobs.is_pending(Slot::Board));
    // Now a usage view.
    s.set_view(View::Projects);
    s.refresh(false);
    let start = Instant::now();
    let mut t = 0.0;
    while s.projects.is_none() {
        assert!(
            start.elapsed() < StdDuration::from_secs(20),
            "usage waited on jobs"
        );
        std::thread::sleep(StdDuration::from_millis(10));
        t += 0.01;
        s.poll(t);
    }
    assert!(s.jobs.is_pending(Slot::Board), "jobs still blocked");
    assert!(s.jobs.board.is_none());
    // Released: the board arrives.
    gate_tx.send(()).unwrap();
    s.set_view(View::Jobs);
    let start = Instant::now();
    while s.jobs.board.is_none() {
        assert!(
            start.elapsed() < StdDuration::from_secs(20),
            "board never came"
        );
        std::thread::sleep(StdDuration::from_millis(10));
        t += 0.01;
        s.poll(t);
    }
}

#[test]
fn a_board_is_one_listing_and_an_older_orchestrator_a_bounded_get_per_row() {
    let sample = SampleJobs::new(Utc::now());
    let (_d, mut rt) = jobs_runtime(&sample);
    assert_eq!((sample.lists(), sample.gets()), (1, 0));
    assert!(
        texts(&rt).iter().any(|x| x == "exit 137 · OOM"),
        "from summaries"
    );
    click(&mut rt, "refresh");
    assert_eq!(
        (sample.lists(), sample.gets()),
        (2, 0),
        "one listing per board"
    );
    // The open detail is the one `get`.
    click(&mut rt, "job-4");
    assert_eq!(sample.gets(), 1);

    // No summaries: the rows a board shows are read one by one, but the
    // finished ones only once.
    let old = SampleJobs::new(Utc::now()).legacy();
    let (_d, mut rt) = jobs_runtime(&old);
    // Running 4 and 5, finished 1, 2 and 3.
    assert_eq!((old.lists(), old.gets()), (1, 5));
    assert!(texts(&rt).iter().any(|x| x == "exit 137 · OOM"));
    let ids: Vec<u64> = rt.state.jobs.order().iter().map(|j| j.0).collect();
    assert_eq!(ids, [4, 5, 6, 7, 8, 2, 3, 1], "the same queue");
    click(&mut rt, "refresh");
    assert_eq!((old.lists(), old.gets()), (2, 7), "finished ones cached");
}

#[test]
fn nodes_show_reserved_against_capacity_or_plain_figures() {
    let sample = SampleJobs::new(Utc::now());
    let (_d, rt) = jobs_runtime(&sample);
    let t = texts(&rt);
    for want in [
        "6/16",
        "16/64 GiB",
        "0/1",
        "2/8",
        "4/32 GiB",
        "fence pending",
    ] {
        assert!(t.iter().any(|x| x == want), "shows {want}");
    }
    // gpu-box (no reported capacity) and the fence keep their rows.
    assert!(rt.find("jobs-node-2").is_some() && rt.find("jobs-node-3").is_some());

    let old = SampleJobs::new(Utc::now()).legacy();
    let (_d, rt) = jobs_runtime(&old);
    let t = texts(&rt);
    assert!(!t.iter().any(|x| x == "6/16" || x == "16/64 GiB"));
    assert!(t.iter().any(|x| x == "16 GiB"), "plain reserved figures");
}

#[test]
fn nodes_show_the_age_of_their_facts_a_diagnostic_and_one_tailscale_notice() {
    use tracti_model::jobs::NodeProbe;
    let sample = SampleJobs::new(Utc::now());
    let (_d, rt) = jobs_runtime(&sample);
    let t = texts(&rt);
    let count = |t: &[String], want: &str| t.iter().filter(|x| *x == want).count();
    assert_eq!(count(&t, "Inventory"), 1, "a column at the default size");
    assert!(count(&t, "3h ago") >= 1);
    assert_eq!(count(&t, "clock skew"), 1);
    assert_eq!(count(&t, NodeProbe::AGENT_ERROR), 1);
    assert_eq!(count(&t, NodeProbe::TAILSCALE_NOTICE), 1, "once per node");
    // Under gpu-box, above the next node.
    assert!(y(&rt, "jobs-node-2") < y(&rt, "jobs-node-2-diagnostic"));
    assert!(y(&rt, "jobs-node-2-diagnostic") < y(&rt, "jobs-node-2-notice"));
    assert!(y(&rt, "jobs-node-2-notice") < y(&rt, "jobs-node-3"));
    assert!(rt.find("jobs-node-0-notice").is_none());

    // Too narrow for the column: a line under each node instead.
    let (_d, rt) = jobs_runtime_at(&sample, 900.0);
    let t = texts(&rt);
    assert_eq!(count(&t, "Inventory"), 0);
    assert!(rt.find("jobs-node-0-facts").is_some());
    assert_eq!(count(&t, "Inventory: clock skew"), 1);

    // An older orchestrator sends no facts.
    let old = SampleJobs::new(Utc::now()).legacy();
    let (_d, rt) = jobs_runtime(&old);
    assert!(rt.find("jobs-node-2-diagnostic").is_none());
    assert!(rt.find("jobs-node-2-notice").is_none());
}

#[test]
fn final_log_error_stays_visible_until_refresh_even_when_the_board_reloads() {
    let sample = SampleJobs::new(Utc::now());
    sample.fail_logs(Some(tracti_model::ApiError::unavailable("worker removed")));
    let (_d, mut rt) = jobs_runtime(&sample);
    click(&mut rt, "job-1");
    assert!(texts(&rt).iter().any(|s| s.contains("retrying")));
    rt.update(|s, _| {
        for t in [10.0, 12.0, 14.0] {
            s.poll(t);
        }
    });
    sample.fail_logs(None);
    let lists = sample.lists();
    rt.update(|s, _| {
        s.poll(60.0);
    });
    assert!(sample.lists() > lists);
    assert_eq!(sample.log_bytes(), 0, "the board timer restarted the log");
    rt.frame(1.0 / 60.0);
    let t = texts(&rt);
    assert!(t.iter().any(|s| s.contains("worker removed")));
    assert!(!t.iter().any(|s| s.contains("retrying")));
    assert!(t.iter().any(|s| s.contains("Refresh to retry")));
    rt.update(|s, _| {
        s.set_view(View::Overview);
        s.set_view(View::Jobs);
    });
    assert_eq!(
        sample.log_bytes(),
        0,
        "reopening the view restarted the log"
    );
    rt.update(|s, _| s.sync_now());
    rt.frame(1.0 / 60.0);
    assert!(rt.find("job-log-problem").is_none());
    assert!(rt.find("job-log").is_some());
}

#[test]
fn a_withheld_log_shows_the_workers_reason_and_nothing_about_the_credential() {
    let sample = SampleJobs::new(Utc::now());
    let running = sample.running_job();
    sample.fail_logs(Some(tracti_model::ApiError::forbidden(
        "worker withheld logs containing a literal secret\u{202e}",
    )));
    let (_d, mut rt) = jobs_runtime(&sample);
    click(&mut rt, &format!("job-{}", running.0));
    let t = texts(&rt);
    let reason = r"Couldn’t read the log: worker withheld logs containing a literal secret\u{202e}";
    assert!(t.iter().any(|x| x == reason), "{t:?}");
    assert!(
        !t.iter()
            .any(|x| x == "Loading…" || x.contains("following") || x.contains("credential")),
        "it is not still loading, and the credential is fine"
    );
    assert!(rt.find("jobs-error").is_none() && rt.find("jobs-stale").is_none());
    assert_eq!(
        rt.state.jobs.credential_state,
        crate::jobs::Credential::Saved
    );
}

#[test]
fn a_long_log_opens_at_its_tail() {
    let sample = SampleJobs::new(Utc::now());
    let running = sample.running_job();
    sample.lengthen_log(running, 20_000);
    let (_d, mut rt) = jobs_runtime(&sample);
    click(&mut rt, &format!("job-{}", running.0));
    let log = rt.state.jobs.log.as_ref().unwrap();
    assert!(log.trimmed && log.eof);
    assert!(
        sample.log_bytes() <= tracti_view::jobs::LOG_KEEP + (64 << 10),
        "read the tail, not the whole log: {}",
        sample.log_bytes()
    );
    let t = texts(&rt);
    assert!(t.iter().any(|x| x.contains("last 256 KiB")));
    assert!(t.iter().any(|x| x.contains(r"\xff done")), "its last line");
}

#[test]
fn settings_show_where_the_orchestrator_comes_from() {
    use crate::jobs::Source;
    let (_d, mut s) = state();
    s.jobs.configure(None, "");
    s.jobs.set_shared(Some("https://desk:7879".into()));
    let mut rt = runtime(s);
    rt.update(|s, _| s.set_view(View::Settings));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.jobs.source(), Source::Shared);
    assert_eq!(rt.state.jobs.field.text, "https://desk:7879");
    assert!(
        texts(&rt)
            .iter()
            .any(|x| x == "From jobs.toml, as the CLI uses.")
    );
    // Saving it unchanged keeps following jobs.toml.
    rt.update(|s, _| s.save_jobs_orchestrator());
    assert_eq!(rt.state.settings.jobs_orchestrator, "");
    assert_eq!(rt.state.jobs.source(), Source::Shared);
    // Another address is the app's own.
    rt.update(|s, _| {
        s.jobs.field = rune::TextEdit::new("https://antpc:7879".to_string());
        s.save_jobs_orchestrator();
    });
    assert_eq!(rt.state.settings.jobs_orchestrator, "https://antpc:7879");
    assert_eq!(rt.state.jobs.source(), Source::Setting);
    assert_eq!(rt.state.jobs.url.as_deref(), Some("https://antpc:7879"));
    // Cleared: jobs.toml's again.
    rt.update(|s, _| {
        s.jobs.field = rune::TextEdit::new(String::new());
        s.save_jobs_orchestrator();
    });
    assert_eq!(rt.state.jobs.url.as_deref(), Some("https://desk:7879"));
    assert_eq!(rt.state.jobs.field.text, "https://desk:7879");
}

/// Opening the client for this address asks Tailscale who it is, and is
/// refused. Settings needs only the saved file.
#[test]
fn opening_settings_shows_a_saved_credential_without_any_lookup() {
    use crate::jobs::Credential;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("jobs.toml");
    let url = "https://queue.invalid:7879";
    let line = format!("tj1.{}.{}", "fedcba9876543210".repeat(4), "a".repeat(64));
    crate::backend::save_credential_at(&config, url, &line).unwrap();
    let opens = Arc::new(AtomicUsize::new(0));
    let (n, open_config) = (opens.clone(), config.clone());
    let (_d, mut s) = state();
    s.jobs.configure(Some(url.into()), "");
    s.jobs.use_link(Link::new(Access::new(
        move || {
            n.fetch_add(1, SeqCst);
            crate::backend::open_jobs_at(url, &open_config)
        },
        move || crate::backend::credential_saved_at(url, &config),
    )));
    let mut rt = runtime(s);
    rt.update(|s, _| s.set_view(View::Settings));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.jobs.credential_state, Credential::Saved);
    assert_eq!(opens.load(SeqCst), 0, "the client was opened");
    assert!(texts(&rt).iter().any(|x| x == &format!("Saved for {url}.")));
}

#[test]
fn a_credential_is_saved_privately_and_never_kept_or_shown() {
    use crate::jobs::Credential;
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("jobs.toml");
    let save = |u: &str, t: &str| crate::backend::save_credential_at(&config, u, t);
    let url = "https://127.0.0.1:7879";
    let token = format!("tj1.{}.{}", "fedcba9876543210".repeat(4), "a".repeat(64));

    let (_d, mut s) = state();
    s.jobs.configure(Some(url.into()), "");
    // The real check and client, on this test's config.
    let (open_config, saved_config) = (config.clone(), config.clone());
    s.jobs.use_link(Link::new(Access::new(
        move || crate::backend::open_jobs_at(url, &open_config),
        move || crate::backend::credential_saved_at(url, &saved_config),
    )));
    let mut rt = runtime(s);
    rt.update(|s, _| s.set_view(View::Settings));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.jobs.credential_state, Credential::Missing);
    assert!(rt.find("jobs-credential-input").is_some());

    // A bad paste: the library refuses it, the error is escaped, the field
    // is wiped, and nothing is written.
    rt.update(|s, _| {
        s.jobs.credential.0.replace_text("\u{202e}not-a-token");
        s.jobs.save_credential(&save);
        s.take_jobs_messages();
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.state.jobs.credential.0.text.is_empty());
    assert!(rt.find("jobs-credential-error").is_some());
    let t = texts(&rt);
    assert!(
        !t.iter()
            .any(|x| x.contains('\u{202e}') || x.contains("not-a-token"))
    );
    assert!(!dir.path().read_dir().unwrap().any(|_| true));

    // Typed, then Settings closed: the field is wiped.
    rt.update(|s, _| {
        s.jobs.credential.0.replace_text(token.clone());
        s.set_view(View::Overview);
    });
    assert!(rt.state.jobs.credential.0.text.is_empty());

    // Saved: a private file, the field wiped, and the state says only
    // that one is saved.
    rt.update(|s, _| {
        s.set_view(View::Settings);
        s.jobs.credential.0.replace_text(token.clone());
    });
    rt.frame(1.0 / 60.0);
    assert!(
        !texts(&rt).iter().any(|x| x.contains(&token)),
        "masked while typed"
    );
    rt.update(|s, _| {
        s.jobs.save_credential(&save);
        s.take_jobs_messages();
    });
    rt.frame(1.0 / 60.0);
    let path = tracti_client::JobsClient::token_path(url, &config).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let st = &rt.state;
    assert!(st.jobs.credential.0.text.is_empty());
    assert_eq!(st.jobs.credential_state, Credential::Saved);
    assert!(st.jobs.credential_error.is_none());
    let message = st.message.as_ref().map(|m| m.text.clone()).unwrap();
    assert_eq!(message, format!("Credential saved for {url}"));
    let t = texts(&rt);
    assert!(t.iter().any(|x| x == &format!("Saved for {url}.")));
    // No trace of it anywhere the app keeps or shows things.
    let settings = toml::to_string(&st.settings).unwrap();
    let debug = format!("{:?}", st.jobs.credential.0);
    for place in [settings.as_str(), debug.as_str(), message.as_str()] {
        assert!(!place.contains(&token), "{place}");
    }
    assert!(!t.iter().any(|x| x.contains(&token)));
    assert!(
        !rt.state
            .jobs
            .messages
            .iter()
            .any(|(m, _)| m.contains(&token))
    );
}

#[test]
fn shorter_retained_log_replaces_the_old_tail_and_warns_about_missing_output() {
    let sample = SampleJobs::new(Utc::now());
    let running = sample.running_job();
    sample.set_log(running, b"before rotation\n\xe2".to_vec());
    let (_d, mut rt) = jobs_runtime(&sample);
    click(&mut rt, &format!("job-{}", running.0));
    sample.set_log(running, b"new\n".to_vec());
    rt.update(|s, _| {
        s.poll(100.0);
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.jobs.log.as_ref().unwrap().text, "new\n");
    assert!(
        texts(&rt)
            .iter()
            .any(|s| s.contains("output may be missing"))
    );
}
