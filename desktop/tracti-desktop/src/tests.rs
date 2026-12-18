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

fn runtime(mut s: State) -> Runtime<State> {
    s.refresh(false);
    let mut rt = Runtime::new(
        s,
        ui::view,
        (1240.0, 820.0),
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
