//! `tracti hooks install / uninstall / status` on temporary home directories
//! with synthetic settings files.

use super::*;

const TRACTI: &str = "/opt/tools/bin/tracti";
const REX_HOOK: &str =
    "/bin/sh -c 'rex __internal session-start --agent claude 2>/dev/null || true'";

struct Home {
    _dir: tempfile::TempDir,
    t: Targets,
}

fn home(claude: bool, codex: bool) -> Home {
    let dir = tempfile::tempdir().unwrap();
    let roots = Roots::under(dir.path());
    if claude {
        std::fs::create_dir_all(&roots.claude).unwrap();
    }
    if codex {
        std::fs::create_dir_all(&roots.codex).unwrap();
    }
    let t = Targets::new(&roots, &dir.path().join("data/tracti.db"));
    Home { _dir: dir, t }
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap() + "\n"
}

/// Settings with keys in a non-alphabetical order, Rex's hook and a status
/// line with extra keys.
fn claude_settings() -> String {
    pretty(&json!({
        "model": "opus",
        "hooks": {
            "SessionStart": [
                { "hooks": [{ "type": "command", "command": REX_HOOK, "timeout": 5 }] }
            ],
            "Stop": [{ "hooks": [{ "type": "command", "command": "notify-send done" }] }]
        },
        "statusLine": {
            "type": "command",
            "command": "bash /home/me/.claude/statusline-command.sh",
            "padding": 0
        },
        "enabledPlugins": { "b@x": true, "a@x": false },
        "theme": "dark"
    }))
}

fn codex_hooks() -> String {
    pretty(&json!({
        "hooks": {
            "SessionStart": [{
                "hooks": [{
                    "type": "command",
                    "command": "/bin/sh -c 'rex __internal session-start --agent codex || true'",
                    "timeout": 5,
                    "statusMessage": "Loading Rex terminal context"
                }]
            }]
        }
    }))
}

fn read(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok()
}

fn doc(p: &Path) -> Value {
    serde_json::from_str(&read(p).unwrap()).unwrap()
}

fn install(h: &Home) -> Plan {
    let plan = plan_install(&h.t, TRACTI).unwrap();
    for c in &plan.changes {
        if !c.is_noop() {
            apply(c, "20261206-120000").unwrap();
        }
    }
    plan
}

fn uninstall(h: &Home) {
    for c in &plan_uninstall(&h.t).unwrap().changes {
        if !c.is_noop() {
            apply(c, "20261206-130000").unwrap();
        }
    }
}

#[test]
fn install_keeps_rex_and_everything_else_and_uninstall_restores_the_file() {
    let h = home(true, true);
    let (settings, hooks) = (h.t.claude_settings(), h.t.codex_hooks());
    std::fs::write(&settings, claude_settings()).unwrap();
    std::fs::write(&hooks, codex_hooks()).unwrap();

    install(&h);
    let d = doc(&settings);
    // Rex's group first and untouched; tracti's appended.
    let groups = d["hooks"]["SessionStart"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0]["hooks"][0]["command"], REX_HOOK);
    assert_eq!(
        groups[1]["hooks"][0],
        json!({
            "type": "command",
            "command": "/opt/tools/bin/tracti hook session-start --tool claude",
            "timeout": 5
        })
    );
    assert_eq!(
        d["hooks"]["Stop"][0]["hooks"][0]["command"],
        "notify-send done"
    );
    // The status line is left alone.
    assert_eq!(
        d["statusLine"],
        json!({
            "type": "command",
            "command": "bash /home/me/.claude/statusline-command.sh",
            "padding": 0
        })
    );
    // Key order is kept.
    let keys: Vec<&String> = d.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        ["model", "hooks", "statusLine", "enabledPlugins", "theme"]
    );
    let plugins: Vec<&String> = d["enabledPlugins"].as_object().unwrap().keys().collect();
    assert_eq!(plugins, ["b@x", "a@x"]);
    // Backups of both files.
    assert_eq!(
        read(&PathBuf::from(format!(
            "{}.tracti-backup-20261206-120000",
            settings.display()
        ))),
        Some(claude_settings())
    );
    let c = doc(&hooks);
    let groups = c["hooks"]["SessionStart"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(
        groups[0]["hooks"][0]["statusMessage"],
        "Loading Rex terminal context"
    );
    assert_eq!(
        groups[1]["hooks"][0]["command"],
        "/opt/tools/bin/tracti hook session-start --tool codex"
    );

    // Installing again changes nothing.
    let again = plan_install(&h.t, TRACTI).unwrap();
    assert!(again.changes.iter().all(Change::is_noop), "{again:?}");

    uninstall(&h);
    assert_eq!(read(&settings), Some(claude_settings()));
    assert_eq!(read(&hooks), Some(codex_hooks()));
    // Uninstalling again changes nothing.
    assert!(
        plan_uninstall(&h.t)
            .unwrap()
            .changes
            .iter()
            .all(Change::is_noop)
    );
}

#[test]
fn install_creates_missing_files_and_uninstall_removes_them() {
    let h = home(true, true);
    install(&h);
    let d = doc(&h.t.claude_settings());
    assert!(d.get("statusLine").is_none(), "no status line is added");
    assert_eq!(
        d["hooks"]["SessionStart"][0]["hooks"][0]["command"],
        "/opt/tools/bin/tracti hook session-start --tool claude"
    );
    assert!(h.t.codex_hooks().exists());
    // No backups of files that did not exist.
    let backups = std::fs::read_dir(&h.t.claude_dir)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("tracti-backup")
        })
        .count();
    assert_eq!(backups, 0);

    uninstall(&h);
    assert!(!h.t.claude_settings().exists());
    assert!(!h.t.codex_hooks().exists());
}

#[test]
fn tools_that_are_not_installed_are_skipped() {
    let h = home(false, false);
    let plan = plan_install(&h.t, TRACTI).unwrap();
    assert!(plan.changes.is_empty());
    assert_eq!(plan.notes.len(), 2);
    assert!(plan_uninstall(&h.t).unwrap().changes.is_empty());
}

#[test]
fn a_status_line_an_earlier_tracti_wrapped_is_restored() {
    // Earlier versions wrapped the status line as `tracti statusline --wrap
    // '<original>'`; that command no longer exists.
    let original = r#"bash -c 'printf "%s" "$(cat ~/x)"' # it's \ odd"#;
    let wrapped = format!(
        "/opt/tools/bin/tracti statusline --wrap {}",
        sh_quote(original)
    );
    let settings = |cmd: &str| {
        pretty(&json!({ "statusLine": { "type": "command", "command": cmd, "padding": 0 } }))
    };
    for restore in [install as fn(&Home) -> Plan, |h: &Home| {
        uninstall(h);
        Plan::default()
    }] {
        let h = home(true, false);
        std::fs::write(h.t.claude_settings(), settings(&wrapped)).unwrap();
        let st = status(&h.t);
        assert_eq!(st.files[0].status_line, Some("wrapped"));
        assert_eq!(st.files[0].status_line_wraps.as_deref(), Some(original));
        restore(&h);
        let d = doc(&h.t.claude_settings());
        assert_eq!(d["statusLine"]["command"], original);
        assert_eq!(d["statusLine"]["padding"], 0);
        assert_eq!(status(&h.t).files[0].status_line, Some("other"));
    }
    // A bare `tracti statusline` is removed.
    let h = home(true, false);
    std::fs::write(
        h.t.claude_settings(),
        settings("/opt/tools/bin/tracti statusline"),
    )
    .unwrap();
    install(&h);
    assert!(doc(&h.t.claude_settings()).get("statusLine").is_none());
}

#[test]
fn a_moved_binary_updates_the_command_in_place() {
    let h = home(true, false);
    std::fs::write(h.t.claude_settings(), claude_settings()).unwrap();
    install(&h);
    let plan = plan_install(&h.t, "'/new place/tracti'").unwrap();
    for c in &plan.changes {
        apply(c, "20261206-140000").unwrap();
    }
    let d = doc(&h.t.claude_settings());
    let groups = d["hooks"]["SessionStart"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(
        groups[1]["hooks"][0]["command"],
        "'/new place/tracti' hook session-start --tool claude"
    );
    assert_eq!(
        d["statusLine"]["command"],
        "bash /home/me/.claude/statusline-command.sh"
    );
    uninstall(&h);
    assert_eq!(read(&h.t.claude_settings()), Some(claude_settings()));
}

#[test]
fn invalid_json_is_left_alone() {
    let h = home(true, false);
    std::fs::write(h.t.claude_settings(), "{ not json").unwrap();
    assert!(plan_install(&h.t, TRACTI).is_err());
    assert_eq!(read(&h.t.claude_settings()).as_deref(), Some("{ not json"));
}

#[test]
fn dry_run_shows_a_diff_and_writes_nothing() {
    let h = home(true, false);
    std::fs::write(h.t.claude_settings(), claude_settings()).unwrap();
    let plan = plan_install(&h.t, TRACTI).unwrap();
    let c = &plan.changes[0];
    let d = diff(c.before.as_deref().unwrap(), c.after.as_deref().unwrap());
    assert!(
        d.contains("+ ") && d.contains("hook session-start --tool claude"),
        "{d}"
    );
    assert!(!d.contains("statusline"), "{d}");
    finish(&plan, true).unwrap();
    assert_eq!(read(&h.t.claude_settings()), Some(claude_settings()));
}

#[test]
fn a_symlinked_settings_file_stays_a_symlink() {
    let h = home(true, false);
    let real = h.t.claude_dir.join("dotfiles-settings.json");
    std::fs::write(&real, claude_settings()).unwrap();
    std::os::unix::fs::symlink(&real, h.t.claude_settings()).unwrap();
    install(&h);
    assert!(
        std::fs::symlink_metadata(h.t.claude_settings())
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(read(&real).unwrap().contains("hook session-start"));
}

#[test]
fn status_reports_each_file_and_codex_trust() {
    let h = home(true, true);
    std::fs::write(h.t.claude_settings(), claude_settings()).unwrap();
    std::fs::write(h.t.codex_hooks(), codex_hooks()).unwrap();
    let st = status(&h.t);
    assert!(st.files.iter().all(|f| f.hook.is_none()));
    assert_eq!(st.files[0].status_line, Some("other"));

    install(&h);
    let key = format!("{}:session_start:1:0", h.t.codex_hooks().display());
    std::fs::write(
        h.t.codex_dir.join("config.toml"),
        format!("[hooks.state]\n\n[hooks.state.\"{key}\"]\ntrusted_hash = \"sha256:00\"\n"),
    )
    .unwrap();
    std::fs::create_dir_all(h.t.spool.parent().unwrap()).unwrap();
    std::fs::write(
        &h.t.spool,
        "{\"provider\":\"claude\",\"session_id\":\"s\",\"started_at\":\"2026-12-06T12:00:00Z\"}\n",
    )
    .unwrap();
    let st = status(&h.t);
    let (claude, codex) = (&st.files[0], &st.files[1]);
    assert_eq!(claude.other_session_start_hooks, 1);
    assert!(claude.hook.as_deref().unwrap().ends_with("--tool claude"));
    assert_eq!(claude.status_line, Some("other"), "left alone");
    assert_eq!(codex.codex_trust_recorded, Some(true));
    assert_eq!(st.spool.launches, 1);
    assert_eq!(
        st.spool.last_launch,
        Some("2026-12-06T12:00:00Z".parse().unwrap())
    );
}

#[test]
fn quoting_round_trips() {
    for s in ["plain", "/a b/c", "it's", "", "a\"b\\c $x `y`", "tab\there"] {
        assert_eq!(shell_words(&sh_quote(s)).unwrap(), vec![s.to_string()]);
    }
    assert!(is_tracti_hook(
        "'/x y/tracti' hook session-start --tool codex"
    ));
    assert!(!is_tracti_hook(REX_HOOK));
    assert!(!is_tracti_hook("/bin/tractix hook session-start"));
}
