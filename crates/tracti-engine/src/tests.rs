//! End-to-end: fake agent logs in a temp home → scan → API answers.

mod catalog;

use super::*;
use std::io::Write;
use tracti_model::api::RangeQuery;
use tracti_model::{
    Dim, NodeId, Provider, SessionQuery, TractiApi, TreeNodeKind, TreeQuery, UsageQuery,
};

struct Fixture {
    _dir: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
}

fn append(path: &std::path::Path, lines: &[String]) {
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

fn claude_line(
    session: &str,
    cwd: &str,
    msg: &str,
    ts: &str,
    input: u64,
    agent: Option<&str>,
) -> String {
    let side = match agent {
        Some(a) => format!(r#""isSidechain":true,"agentId":"{a}","#),
        None => String::new(),
    };
    format!(
        r#"{{"type":"assistant",{side}"sessionId":"{session}","cwd":"{cwd}","gitBranch":"main","timestamp":"{ts}","requestId":"r-{msg}","message":{{"id":"{msg}","model":"claude-opus-5-5","usage":{{"input_tokens":{input},"output_tokens":1000000,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}}}}"#
    )
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_path_buf();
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
            claude_line("S1", cwd, "m1", "2026-12-01T10:00:00Z", 1_000_000, None),
            claude_line("S1", cwd, "m1", "2026-12-01T10:00:00Z", 1_000_000, None), // duplicate line
        ],
    );
    append(
        &proj.join("S1/subagents/agent-a1.jsonl"),
        &[claude_line(
            "S1",
            cwd,
            "m2",
            "2026-12-01T10:05:00Z",
            1_000_000,
            Some("a1"),
        )],
    );
    append(
        &home.join(".codex/sessions/2026/12/01/rollout-x.jsonl"),
        &[
            r#"{"timestamp":"2026-12-01T11:00:00Z","ordinal":0,"type":"session_meta","payload":{"id":"T1","creator_account_id":"OA-1","cwd":"/gone/worktree","git":{"repository_url":"https://github.com/me/other.git"}}}"#.into(),
            r#"{"timestamp":"2026-12-01T11:00:01Z","ordinal":1,"type":"turn_context","payload":{"turn_id":"U1","model":"gpt-6.2-sol"}}"#.into(),
            r#"{"timestamp":"2026-12-01T11:00:02Z","ordinal":2,"type":"token_usage_record","payload":{"thread_id":"T1","turn_id":"U1","response_id":"resp_1","usage":{"input_tokens":100000,"cached_input_tokens":0,"output_tokens":0}}}"#.into(),
            r#"{"timestamp":"2026-12-01T11:00:03Z","ordinal":3,"type":"event_msg","payload":{"type":"token_count","rate_limits":{"plan_type":"plus","primary":{"used_percent":40.0,"window_minutes":300,"resets_at":1796496387}}}}"#.into(),
        ],
    );
    Fixture {
        _dir: dir,
        home,
        repo,
    }
}

fn engine(f: &Fixture) -> Engine {
    Engine::open(EngineOptions {
        db: Some(f.home.join("tracti.db")),
        config: Some(f.home.join("config.toml")),
        roots: Some(Roots::under(&f.home)),
        machine: Some("testbox".into()),
    })
    .unwrap()
}

#[test]
fn disabled_titles_hide_existing_local_and_peer_sessions_on_read_and_export() {
    let f = fixture();
    let mut e = engine(&f);
    let path = f.home.join(".claude/projects/-code-repo/S1.jsonl");
    append(
        &path,
        &[
            r#"{"sessionId":"S1","type":"custom-title","customTitle":"Private local title"}"#
                .into(),
        ],
    );
    e.scan(false).unwrap();
    let batch = e.export(&Default::default(), 100).unwrap();
    assert!(
        batch
            .sessions
            .iter()
            .any(|s| s.title.as_deref() == Some("Private local title"))
    );
    let mut peer = e.hello_batch();
    peer.machine.name = "laptop".into();
    peer.sessions.push(tracti_model::SessionObservation {
        provider: Some(Provider::Claude),
        session_id: "remote".into(),
        title: Some("Private peer title".into()),
        ..Default::default()
    });
    e.ingest(&peer).unwrap();
    drop(e);

    let config = f.home.join("config.toml");
    std::fs::write(&config, "[privacy]\nsession_titles = false\n").unwrap();
    let mut e = engine(&f);
    let hidden = |e: &Engine| {
        for id in ["S1", "remote"] {
            assert_eq!(e.session(Provider::Claude, id).unwrap().title, None);
        }
        assert!(
            e.sessions(&SessionQuery::default())
                .unwrap()
                .iter()
                .all(|s| s.title.is_none())
        );
        let tree = e.tree(&TreeQuery::default()).unwrap();
        assert!(!serde_json::to_string(&tree).unwrap().contains("Private"));
        assert!(
            e.export(&Default::default(), 100)
                .unwrap()
                .sessions
                .iter()
                .all(|s| s.title.is_none())
        );
    };
    hidden(&e);
    append(
        &path,
        &[r#"{"sessionId":"S1","type":"custom-title","customTitle":"New local title"}"#.into()],
    );
    peer.sessions[0].title = Some("New peer title".into());
    e.ingest(&peer).unwrap();
    e.scan(true).unwrap();
    hidden(&e);
    let delta = e.export(&batch.upto, 100).unwrap();
    assert!(delta.sessions.iter().any(|s| s.session_id == "S1"));
    assert!(delta.sessions.iter().all(|s| s.title.is_none()));
    drop(e);

    // Opting out hides old data and prevents new collection. It doesn't erase history.
    std::fs::write(config, "").unwrap();
    let e = engine(&f);
    assert_eq!(
        e.session(Provider::Claude, "S1").unwrap().title.as_deref(),
        Some("Private local title")
    );
    assert_eq!(
        e.session(Provider::Claude, "remote")
            .unwrap()
            .title
            .as_deref(),
        Some("Private peer title")
    );
}

#[test]
fn scan_attributes_prices_and_groups() {
    let f = fixture();
    let mut e = engine(&f);
    let report = e.scan(false).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.files_scanned, 3);

    let t = e
        .usage(&UsageQuery {
            group_by: vec![Dim::Project, Dim::Provider],
            ..Default::default()
        })
        .unwrap();
    let rows: Vec<(String, String, u64, f64)> = t
        .rows
        .iter()
        .map(|r| {
            (
                r.key[&Dim::Project].clone(),
                r.key[&Dim::Provider].clone(),
                r.requests,
                (r.cost.total() * 100.0).round() / 100.0,
            )
        })
        .collect();
    // Claude: 2 requests × (1M input × $4 + 1M output × $20) = $48; Codex: 100K input × $2/M = $0.20 (under the 272K long-context threshold).
    assert_eq!(
        rows,
        vec![
            ("github.com/me/repo".into(), "claude".into(), 2, 48.0),
            ("github.com/me/other".into(), "codex".into(), 1, 0.2),
        ]
    );

    // The Claude events had no session-owner line: they fall back to the machine's only login.
    let by_acct = e
        .usage(&UsageQuery {
            group_by: vec![Dim::Account],
            ..Default::default()
        })
        .unwrap();
    let accts: Vec<&str> = by_acct
        .rows
        .iter()
        .map(|r| r.key[&Dim::Account].as_str())
        .collect();
    assert_eq!(accts, vec!["CL-1", "OA-1"]);

    let accounts = e.accounts().unwrap();
    assert_eq!(
        accounts.len(),
        1,
        "only Claude has a login file in the fixture"
    );
    assert_eq!(accounts[0].plan.as_deref(), Some("Max 5x"));

    let meters = e.meters().unwrap();
    assert_eq!(meters.len(), 1);
    assert_eq!(meters[0].used_percent, 40.0);
    assert_eq!(meters[0].plan.as_deref(), Some("plus"));
}

#[test]
fn sessions_roll_up_subagents_and_tree_nests_them() {
    let f = fixture();
    let mut e = engine(&f);
    e.scan(false).unwrap();

    let top = e.sessions(&SessionQuery::default()).unwrap();
    let s1 = top.iter().find(|s| s.session_id == "S1").unwrap();
    assert_eq!(
        s1.tokens.input, 2_000_000,
        "subagent usage rolls up into its parent"
    );
    assert_eq!(top.len(), 2);

    let all = e
        .sessions(&SessionQuery {
            include_children: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(all.len(), 3);

    let one = e.session(Provider::Claude, "S1").unwrap();
    assert_eq!(one.tokens.input, 2_000_000);

    let tree = e.tree(&TreeQuery::default()).unwrap();
    assert_eq!(tree.kind, TreeNodeKind::Root);
    assert!((tree.cost.total() - 48.2).abs() < 1e-6);
    let claude = tree
        .children
        .iter()
        .find(|a| a.label.starts_with("claude"))
        .unwrap();
    assert!(claude.label.contains("Max 5x"));
    let project = &claude.children[0];
    assert_eq!(project.label, "repo");
    let session = &project.children[0];
    assert_eq!(
        session.children.len(),
        1,
        "subagent nests under its parent session"
    );
    assert_eq!(session.children[0].label, "agent-a1");

    let scoped = e
        .tree(&TreeQuery {
            root: Some(NodeId::Project("github.com/me/other".into())),
            ..Default::default()
        })
        .unwrap();
    assert!((scoped.cost.total() - 0.2).abs() < 1e-6);

    let projects = e.projects(&RangeQuery::default()).unwrap();
    assert_eq!(projects[0].project.name, "repo");
    assert_eq!(projects[0].sessions, 1);
}

#[test]
fn rescans_are_incremental_and_idempotent() {
    let f = fixture();
    let mut e = engine(&f);
    e.scan(false).unwrap();
    let again = e.scan(false).unwrap();
    assert_eq!(again.files_scanned, 0, "unchanged files are skipped");

    let cwd = f.repo.to_str().unwrap();
    append(
        &f.home.join(".claude/projects/-code-repo/S1.jsonl"),
        &[claude_line(
            "S1",
            cwd,
            "m3",
            "2026-12-01T12:00:00Z",
            10,
            None,
        )],
    );
    let third = e.scan(false).unwrap();
    assert_eq!(third.files_scanned, 1);
    assert_eq!(third.events, 1, "only the appended line is read");

    let full = e.scan(true).unwrap();
    assert_eq!(full.files_scanned, 3);
    let t = e.usage(&UsageQuery::default()).unwrap();
    assert_eq!(t.total.requests, 4, "a full rescan does not double count");
}

#[test]
fn compressed_codex_rollouts_are_read_once_without_double_counting() {
    let f = fixture();
    let mut e = engine(&f);
    e.scan(false).unwrap();
    let before = e.usage(&UsageQuery::default()).unwrap().total.requests;

    let zst = |p: &std::path::Path, text: &str| {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, zstd::stream::encode_all(text.as_bytes(), 0).unwrap()).unwrap();
    };
    // Codex compresses a finished rollout: the plain file (already read) is
    // replaced by `.jsonl.zst`, written without a final newline.
    let plain = f.home.join(".codex/sessions/2026/12/01/rollout-x.jsonl");
    let text = std::fs::read_to_string(&plain).unwrap();
    std::fs::remove_file(&plain).unwrap();
    zst(&plain.with_extension("jsonl.zst"), text.trim_end());
    // An older finished rollout, never seen uncompressed.
    zst(
        &f.home.join(".codex/archived_sessions/rollout-old.jsonl.zst"),
        &[
            r#"{"timestamp":"2026-11-20T09:00:00Z","ordinal":0,"type":"session_meta","payload":{"id":"T0","creator_account_id":"OA-1","cwd":"/w"}}"#,
            r#"{"timestamp":"2026-11-20T09:00:01Z","ordinal":1,"type":"turn_context","payload":{"turn_id":"U0","model":"gpt-6.2-sol"}}"#,
            r#"{"timestamp":"2026-11-20T09:00:02Z","ordinal":2,"type":"token_usage_record","payload":{"thread_id":"T0","turn_id":"U0","response_id":"resp_0","usage":{"input_tokens":10,"output_tokens":1}}}"#,
        ]
        .join("\n"),
    );

    let r = e.scan(false).unwrap();
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.files_scanned, 2);
    let t = e.usage(&UsageQuery::default()).unwrap();
    assert_eq!(
        t.total.requests,
        before + 1,
        "the compressed copy of a rollout already read is not counted again"
    );
    assert_eq!(
        e.scan(false).unwrap().files_scanned,
        0,
        "unchanged compressed files are skipped"
    );
}

#[test]
fn a_parser_version_change_rereads_that_providers_files_once() {
    let f = fixture();
    let mut e = engine(&f);
    e.scan(false).unwrap();
    let before = e.usage(&UsageQuery::default()).unwrap().total.requests;
    // Cursors made by an older Codex parser.
    e.store_mut().meta_set("parser_version:codex", "0").unwrap();
    drop(e);

    let mut e = engine(&f);
    let r = e.scan(false).unwrap();
    assert_eq!(
        (r.files_scanned, r.events),
        (1, 1),
        "only Codex's file is read again"
    );
    let t = e.usage(&UsageQuery::default()).unwrap();
    assert_eq!(t.total.requests, before, "re-reading does not double count");
    drop(e);
    let mut e = engine(&f);
    assert_eq!(e.scan(false).unwrap().files_scanned, 0, "and only once");
}

#[test]
fn rules_and_reresolution() {
    let f = fixture();
    {
        let mut e = engine(&f);
        e.scan(false).unwrap();
    }
    std::fs::write(
        f.home.join("config.toml"),
        "[[rules]]\npath = \"/gone/**\"\nproject = \"github.com/me/special\"\nname = \"special\"\n",
    )
    .unwrap();
    let e = engine(&f); // rules changed → re-resolved on open
    let t = e
        .usage(&UsageQuery {
            group_by: vec![Dim::Project],
            filter: vec!["provider:codex".parse().unwrap()],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(t.rows[0].key[&Dim::Project], "github.com/me/special");
    assert!(e.unresolved(&RangeQuery::default()).unwrap().is_empty());
}

#[test]
fn unknown_models_are_counted_but_unpriced() {
    let f = fixture();
    append(
        &f.home.join(".claude/projects/-code-repo/S9.jsonl"),
        &[claude_line(
            "S9",
            f.repo.to_str().unwrap(),
            "m9",
            "2026-12-02T00:00:00Z",
            5,
            None,
        )
        .replace("claude-opus-5-5", "claude-future-9")],
    );
    let mut e = engine(&f);
    e.scan(false).unwrap();
    let t = e
        .usage(&UsageQuery {
            filter: vec!["model:claude-future-9".parse().unwrap()],
            ..Default::default()
        })
        .unwrap();
    assert_eq!((t.total.requests, t.total.unpriced_requests), (1, 1));
    assert_eq!(t.total.cost.total(), 0.0);
}

#[test]
fn deleted_worktree_keeps_its_project() {
    let f = fixture();
    // A linked worktree of the fixture repo, used by a Claude session.
    let wt = f.home.join("code/repo-wt-feature");
    let admin = f.repo.join(".git/worktrees/feature");
    std::fs::create_dir_all(&admin).unwrap();
    std::fs::write(admin.join("commondir"), "../..\n").unwrap();
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    append(
        &f.home
            .join(".claude/projects/-code-repo-wt-feature/S5.jsonl"),
        &[claude_line(
            "S5",
            wt.to_str().unwrap(),
            "m5",
            "2026-12-03T00:00:00Z",
            10,
            None,
        )],
    );
    let mut e = engine(&f);
    e.scan(false).unwrap();
    let in_repo = |e: &Engine| {
        e.usage(&UsageQuery {
            filter: vec!["sess:claude:S5".parse().unwrap()],
            group_by: vec![Dim::Project],
            ..Default::default()
        })
        .unwrap()
        .rows[0]
            .key[&Dim::Project]
            .clone()
    };
    assert_eq!(in_repo(&e), "github.com/me/repo");

    // `git worktree remove`: the directory and its admin entry are gone.
    std::fs::remove_dir_all(&wt).unwrap();
    std::fs::remove_dir_all(&admin).unwrap();
    e.scan(false).unwrap();
    e.reresolve().unwrap();
    assert_eq!(
        in_repo(&e),
        "github.com/me/repo",
        "git evidence outlives the directory"
    );
}

#[test]
fn worktree_deleted_before_any_scan_maps_through_the_launch_spool() {
    let f = fixture();
    let wt = f.home.join("code/repo-wt-quick");
    let admin = f.repo.join(".git/worktrees/quick");
    std::fs::create_dir_all(&admin).unwrap();
    std::fs::write(admin.join("commondir"), "../..\n").unwrap();
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    // The SessionStart hook ran in the worktree: it spooled the directory
    // and the repository's root (the main checkout).
    let root = tracti_collect::project::repo_root(&wt).unwrap();
    // The main checkout is canonicalized through the worktree gitdir.
    // macOS temporary paths can start with the /var symlink.
    assert_eq!(root, f.repo.canonicalize().unwrap());
    let line = crate::spool::SpoolLine {
        launch: tracti_model::SessionLaunch {
            provider: Provider::Claude,
            session_id: "S6".into(),
            started_at: "2026-12-03T00:00:00Z".parse().unwrap(),
            source: None,
            tags: vec![],
            rex_block: None,
            rex_label: None,
            rex_session: None,
            ancestry: vec![],
        },
        cwd: Some(wt.display().to_string()),
        repo_root: Some(root.display().to_string()),
    };
    std::fs::write(
        f.home.join(crate::config::LAUNCH_SPOOL),
        serde_json::to_string(&line).unwrap() + "\n",
    )
    .unwrap();
    append(
        &f.home.join(".claude/projects/-code-repo-wt-quick/S6.jsonl"),
        &[claude_line(
            "S6",
            wt.to_str().unwrap(),
            "m6",
            "2026-12-03T00:00:00Z",
            10,
            None,
        )],
    );
    // Removed before tracti ever scanned it.
    std::fs::remove_dir_all(&wt).unwrap();
    std::fs::remove_dir_all(&admin).unwrap();

    let mut e = engine(&f);
    e.scan(false).unwrap();
    let project = |e: &Engine| {
        e.usage(&UsageQuery {
            filter: vec!["sess:claude:S6".parse().unwrap()],
            group_by: vec![Dim::Project],
            ..Default::default()
        })
        .unwrap()
        .rows[0]
            .key[&Dim::Project]
            .clone()
    };
    assert_eq!(project(&e), "github.com/me/repo");
    e.reresolve().unwrap();
    assert_eq!(project(&e), "github.com/me/repo", "and stays there");
}

#[test]
fn directory_outside_any_repository_is_its_own_project_but_exported_unresolved() {
    let f = fixture();
    let notes = f.home.join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    append(
        &f.home.join(".claude/projects/-notes/S7.jsonl"),
        &[claude_line(
            "S7",
            notes.to_str().unwrap(),
            "m7",
            "2026-12-03T00:00:00Z",
            10,
            None,
        )],
    );
    let mut agent = engine(&f);
    agent.scan(false).unwrap();
    let id = format!("dir:testbox:{}", notes.display());
    let summary = agent
        .projects(&RangeQuery::default())
        .unwrap()
        .into_iter()
        .find(|p| p.project.id == id)
        .expect("a directory project");
    assert_eq!(summary.project.name, "~/notes");
    // `--unresolved` lists directories outside any repository.
    let unresolved = agent.unresolved(&RangeQuery::default()).unwrap();
    assert!(unresolved.iter().any(|d| d.cwd == notes.to_str().unwrap()));

    // Exported as unresolved: the directory project is derived, not evidence…
    let batch = agent.export(&Default::default(), 10_000).unwrap();
    let m = batch
        .mappings
        .iter()
        .find(|m| m.cwd == notes.to_str().unwrap())
        .unwrap();
    assert_eq!(
        (m.project.as_ref(), m.method),
        (None, ResolveMethod::Unresolved)
    );
    // …and the puller derives the same project.
    let hub_dir = tempfile::tempdir().unwrap();
    let mut hub = other_engine(hub_dir.path(), "");
    pull(&agent, &mut hub, Default::default(), 10_000);
    assert!(
        hub.projects(&RangeQuery::default())
            .unwrap()
            .iter()
            .any(|p| p.project.id == id)
    );
}

#[test]
fn kept_evidence_the_disk_refutes_is_dropped() {
    let f = fixture();
    // A deleted scratch directory under a directory with an empty `.git`,
    // once (wrongly) mapped to a repository rooted there.
    let tmp = f.home.join("tmp");
    std::fs::create_dir_all(tmp.join(".git")).unwrap();
    let gone = tmp.join("scratch/gone");
    append(
        &f.home.join(".claude/projects/-tmp-scratch-gone/S8.jsonl"),
        &[claude_line(
            "S8",
            gone.to_str().unwrap(),
            "m8",
            "2026-12-03T00:00:00Z",
            10,
            None,
        )],
    );
    let mut e = engine(&f);
    e.scan(false).unwrap();
    let wrong = tracti_model::Project {
        id: format!("local:{}", tmp.display()),
        name: "tmp".into(),
        root: Some(tmp.display().to_string()),
        remote: None,
    };
    e.store_mut()
        .tx(|tx| {
            tx.set_project_map(
                "testbox",
                gone.to_str().unwrap(),
                Some(&wrong),
                ResolveMethod::Heuristic,
            )
        })
        .unwrap();
    e.reresolve().unwrap();
    let mapped = e.store().project_mappings("testbox").unwrap();
    assert_eq!(
        mapped[gone.to_str().unwrap()],
        (
            Some(format!("dir:testbox:{}", gone.display())),
            ResolveMethod::Directory
        )
    );
}

#[test]
fn a_late_owner_repairs_earlier_usage_and_survives_resume_and_peer_replay() {
    let f = fixture();
    let mut source = engine(&f);
    source.scan(false).unwrap();
    let original = source.export(&Default::default(), 100).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut hub = other_engine(dir.path(), "");
    hub.ingest(&original).unwrap();
    // A protocol 4 batch from before owner provenance was recorded.
    let mut legacy = serde_json::to_value(&original).unwrap();
    let obj = legacy.as_object_mut().unwrap();
    obj.remove("event_sources");
    obj.remove("session_sources");
    let legacy = serde_json::from_value(legacy).unwrap();
    let mut upgrading = other_engine(&dir.path().join("upgrading"), "");
    upgrading.ingest(&legacy).unwrap();
    let path = f.home.join(".claude/projects/-code-repo/S1.jsonl");
    let owner =
        |id: &str| format!(r#"{{"type":"session-owner","sessionId":"S1","accountUuid":"{id}"}}"#);
    append(&path, &[owner("B")]); // No new usage and a subagent in a different file.
    source.scan(false).unwrap();
    let correction = source.export(&original.upto, 100).unwrap();
    assert_eq!(correction.events.len(), 2);
    assert_eq!(correction.sessions.len(), 2);
    let cursor = pull(&source, &mut hub, original.upto, 1);
    pull(&source, &mut upgrading, original.upto, 1);
    upgrading.ingest(&legacy).unwrap();
    let count = |e: &Engine, id: &str| {
        e.usage(&UsageQuery {
            filter: vec![NodeId::Account {
                provider: Provider::Claude,
                account_id: id.into(),
            }],
            ..Default::default()
        })
        .unwrap()
        .total
        .requests
    };
    for e in [&source, &hub, &upgrading] {
        assert_eq!(count(e, "CL-1"), 0);
        assert_eq!(count(e, "B"), 2);
        for id in ["S1", "S1/agent-a1"] {
            assert_eq!(
                e.session(Provider::Claude, id)
                    .unwrap()
                    .account_id
                    .as_deref(),
                Some("B")
            );
        }
    }
    let msg = |id| {
        claude_line(
            "S1",
            f.repo.to_str().unwrap(),
            id,
            "2026-12-01T11:00:00Z",
            10,
            None,
        )
    };
    std::fs::write(
        f.home.join(".claude.json"),
        r#"{"oauthAccount":{"accountUuid":"C"}}"#,
    )
    .unwrap();
    append(&path, &[msg("b"), owner("C"), msg("c")]);
    source.scan(false).unwrap();
    pull(&source, &mut hub, cursor, 1);
    pull(&source, &mut upgrading, cursor, 1);
    upgrading.ingest(&legacy).unwrap();
    hub.ingest(&original).unwrap();
    let fresh = f.home.join("new");
    std::fs::create_dir_all(&fresh).unwrap();
    let mut rebuilt = Engine::open(EngineOptions {
        db: Some(fresh.join("new.db")),
        config: Some(f.home.join("config.toml")),
        roots: Some(Roots::under(&f.home)),
        machine: Some("rebuilt".into()),
    })
    .unwrap();
    rebuilt.scan(false).unwrap();
    let check = |e: &Engine| {
        assert_eq!(count(e, "CL-1"), 0);
        assert_eq!(count(e, "B"), 3);
        assert_eq!(count(e, "C"), 1);
        let q = tracti_model::CheckQuery::new("sess:claude:S1".parse().unwrap());
        let chain = e
            .check_at(&q, "2026-12-01T12:00:00Z".parse().unwrap())
            .unwrap()
            .chain;
        assert!(!chain.contains(&"acct:claude:CL-1".parse().unwrap()));
        let tree = e.tree(&TreeQuery::default()).unwrap();
        for (account, n) in [("B", 3), ("C", 1)] {
            let id = NodeId::Account {
                provider: Provider::Claude,
                account_id: account.into(),
            };
            assert!(chain.contains(&id));
            let filtered = e
                .tree(&TreeQuery {
                    root: Some(id.clone()),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(filtered.requests, n);
            assert_eq!(
                tree.children
                    .iter()
                    .find(|a| a.id.as_ref() == Some(&id))
                    .map(|a| a.requests),
                Some(n)
            );
        }
    };
    check(&source);
    check(&rebuilt);
    check(&hub);
    check(&upgrading);
    source.scan(true).unwrap();
    check(&source);
}

#[test]
fn partial_account_sources_do_not_import_a_misaligned_batch() {
    let f = fixture();
    let mut source = engine(&f);
    source.scan(false).unwrap();
    let batch = source.export(&Default::default(), 100).unwrap();
    let mut hub = other_engine(&f.home.join("other"), "");
    for events in [true, false] {
        let mut broken = batch.clone();
        if events {
            broken.event_sources.pop();
        } else {
            broken.session_sources.pop();
        }
        assert!(hub.ingest(&broken).is_err());
        assert_eq!(hub.usage(&UsageQuery::default()).unwrap().total.requests, 0);
    }
}

#[test]
fn a_subagents_own_recorded_owner_supersedes_an_inherited_login() {
    let f = fixture();
    let mut e = engine(&f);
    let proj = f.home.join(".claude/projects/-code-repo");
    append(
        &proj.join("S1.jsonl"),
        &[r#"{"type":"session-owner","sessionId":"S1","accountUuid":"parent"}"#.into()],
    );
    e.scan(false).unwrap();
    let before = e.export(&Default::default(), 100).unwrap();
    let child = "S1/agent-a1";
    let owner = |e: &Engine| e.session(Provider::Claude, child).unwrap().account_id;
    assert_eq!(owner(&e).as_deref(), Some("parent"));
    append(&proj.join("S1/subagents/agent-a1.jsonl"), &[r#"{"type":"session-owner","sessionId":"S1","isSidechain":true,"agentId":"a1","accountUuid":"child"}"#.into()]);
    e.scan(false).unwrap();
    let mut hub = other_engine(&f.home.join("other"), "");
    hub.ingest(&before).unwrap();
    pull(&e, &mut hub, before.upto, 1);
    hub.ingest(&before).unwrap();
    for engine in [&e, &hub] {
        assert_eq!(owner(engine).as_deref(), Some("child"));
        let t = engine
            .usage(&UsageQuery {
                filter: vec!["acct:claude:child".parse().unwrap()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(t.total.requests, 1);
    }
}

#[test]
fn split_requests_are_priced_after_merging_in_any_order() {
    use tracti_model::TokenCounts;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".claude/projects/test/s.jsonl");
    let mut source = other_engine(dir.path(), "");
    let mut revisions = Vec::new();
    let mut cursor = Default::default();
    for (input, cache) in [(60_000, 0), (0, 60_000)] {
        append(
            &path,
            &[serde_json::json!({
                "type": "assistant", "sessionId": "s", "timestamp": "2026-12-01T00:00:00Z",
                "requestId": "r", "message": {"id": "m", "model": "claude-haiku-5-5",
                    "usage": {"input_tokens": input, "cache_read_input_tokens": cache}}
            })
            .to_string()],
        );
        source.scan(false).unwrap();
        let mut b = source.export(&cursor, 100).unwrap();
        assert_eq!(b.events.len(), 1);
        cursor = b.upto;
        b.machine.name = "sender".into();
        revisions.push(b);
    }
    let tokens = TokenCounts {
        input: 60_000,
        cache_read: 60_000,
        ..Default::default()
    };
    let expected = source
        .pricing
        .cost(Provider::Claude, "claude-haiku-5-5", &tokens)
        .unwrap();
    let check = |e: &Engine| {
        let t = usage_by(e, &[]).total;
        assert_eq!(t.requests, 1);
        assert_eq!(t.unpriced_requests, 0);
        assert_eq!(t.tokens, tokens);
        assert_eq!(t.cost, expected);
    };
    check(&source);
    source.scan(true).unwrap();
    check(&source);
    assert!(
        source.export(&cursor, 100).unwrap().events.is_empty(),
        "the merged request is unchanged and should not be sent again"
    );
    assert_eq!(source.reprice().unwrap(), 1);
    check(&source);
    for order in [[0, 1], [1, 0], [1, 1]] {
        let dest = tempfile::tempdir().unwrap();
        let mut peer = other_engine(dest.path(), "");
        for i in order {
            peer.ingest(&revisions[i]).unwrap();
        }
        check(&peer);
        peer.reprice().unwrap();
        check(&peer);
    }
}

#[test]
fn replay_converges_at_every_builtin_long_context_boundary() {
    use tracti_model::TokenCounts;
    for file in PriceBook::builtin().files() {
        for price in &file.models {
            let Some(tier) = &price.long_context else {
                continue;
            };
            let model = price.patterns[0].trim_end_matches('*');
            for above in [0, 1] {
                let dir = tempfile::tempdir().unwrap();
                let mut peer = other_engine(dir.path(), "");
                let mut first = remote_batch("other", "s", "/w", None);
                let e = &mut first.events[0];
                e.model = model.to_owned();
                e.provider = file.meta.provider;
                e.tokens = TokenCounts {
                    input: tier.above_prompt_tokens / 2,
                    output: 650,
                    ..Default::default()
                };
                first.sessions[0].provider = Some(file.meta.provider);
                let mut second = first.clone();
                second.events[0].tokens = TokenCounts {
                    cache_read: tier.above_prompt_tokens - first.events[0].tokens.input + above,
                    ..Default::default()
                };
                let tokens = first.events[0].tokens.max(second.events[0].tokens);
                let expected = peer
                    .pricing
                    .cost(file.meta.provider, model, &tokens)
                    .unwrap();
                for fragment in [&second, &first, &second] {
                    peer.ingest(fragment).unwrap();
                }
                let t = usage_by(&peer, &[]).total;
                assert_eq!(t.requests, 1);
                assert_eq!(t.tokens, tokens);
                assert_eq!(t.cost, expected, "{model} at +{above}");
                assert_eq!(t.estimated_requests, u64::from(expected.estimated));
                assert_eq!(peer.reprice().unwrap(), 1);
                assert_eq!(usage_by(&peer, &[]).total, t);
            }
        }
    }
}

#[test]
fn a_final_model_replaces_the_placeholder_and_all_cost_fields() {
    let mut early = remote_batch("other", "s", "/w", None);
    let ev = &mut early.events[0];
    ev.provider = Provider::Antigravity;
    // Repricing uses the provider column, even for opaque keys.
    ev.key = "opaque".into();
    ev.model = "antigravity-model-1427".into();
    ev.tokens.input = 100_000;
    ev.tokens.output = 10_000;
    early.sessions[0].provider = Some(Provider::Antigravity);
    let mut complete = early.clone();
    complete.events[0].model = "gemini-4-neon".into();
    for order in [
        [&early, &complete],
        [&complete, &early],
        [&complete, &complete],
    ] {
        let dest = tempfile::tempdir().unwrap();
        let mut peer = other_engine(dest.path(), "");
        for b in order {
            peer.ingest(b).unwrap();
        }
        let expected = peer
            .pricing
            .cost(
                Provider::Antigravity,
                "gemini-4-neon",
                &early.events[0].tokens,
            )
            .unwrap();
        for reprice in [false, true] {
            if reprice {
                peer.reprice().unwrap();
            }
            let t = usage_by(&peer, &[Dim::Model]);
            assert_eq!(t.rows[0].key[&Dim::Model], "gemini-4-neon");
            assert_eq!(t.total.requests, 1);
            assert_eq!(t.total.unpriced_requests, 0);
            assert_eq!(t.total.cost, expected);
        }
    }
}

// ---- machine-to-machine sync ----

fn other_engine(dir: &std::path::Path, config: &str) -> Engine {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("config.toml"), config).unwrap();
    Engine::open(EngineOptions {
        db: Some(dir.join("other.db")),
        config: Some(dir.join("config.toml")),
        roots: Some(Roots::under(dir)), // no agent logs of its own
        machine: Some("hub".into()),
    })
    .unwrap()
}

/// Pull everything after `cursor` in pages of `page`; returns the new cursor.
fn pull(
    agent: &Engine,
    hub: &mut Engine,
    mut cursor: tracti_model::SyncCursor,
    page: usize,
) -> tracti_model::SyncCursor {
    for _ in 0..10_000 {
        let batch = agent.export(&cursor, page).unwrap();
        assert_eq!(batch.db_id, agent.db_id());
        assert_eq!(hub.ingest(&batch).unwrap(), batch.rows());
        cursor = batch.upto;
        if !batch.more {
            return cursor;
        }
    }
    panic!("export never finished");
}

fn usage_by(e: &Engine, dims: &[Dim]) -> tracti_model::UsageTable {
    e.usage(&UsageQuery {
        group_by: dims.to_vec(),
        ..Default::default()
    })
    .unwrap()
}

#[test]
fn sync_round_trip_matches_the_peer() {
    let f = fixture();
    let mut agent = engine(&f);
    agent.scan(false).unwrap();
    let hub_dir = tempfile::tempdir().unwrap();
    let mut hub = other_engine(hub_dir.path(), "");
    let cursor = pull(&agent, &mut hub, Default::default(), 1); // tiny pages exercise paging

    for d in Dim::ALL {
        let (a, h) = (usage_by(&agent, &[d]), usage_by(&hub, &[d]));
        assert_eq!(a.rows, h.rows, "usage by {d}");
        assert_eq!(a.total, h.total, "total by {d}");
    }
    let all = SessionQuery {
        include_children: true,
        ..Default::default()
    };
    assert_eq!(agent.sessions(&all).unwrap(), hub.sessions(&all).unwrap());
    assert_eq!(
        agent.tree(&TreeQuery::default()).unwrap(),
        hub.tree(&TreeQuery::default()).unwrap()
    );
    assert_eq!(agent.meters().unwrap(), hub.meters().unwrap());
    let accts = |e: &Engine| {
        e.accounts()
            .unwrap()
            .into_iter()
            .map(|a| (a.provider, a.account_id, a.plan, a.machines))
            .collect::<Vec<_>>()
    };
    assert_eq!(accts(&agent), accts(&hub));
    let st = hub.status().unwrap();
    let m = st.machines.iter().find(|m| m.name == "testbox").unwrap();
    assert!(m.last_sync.is_some());
    assert_eq!(m.os.as_deref(), Some(std::env::consts::OS));

    // Nothing changed: a rescan writes nothing, so there is nothing to export.
    agent.scan(false).unwrap();
    let next = agent.export(&cursor, 100).unwrap();
    assert_eq!(next.rows(), 0, "{next:?}");
}

#[test]
fn sync_is_idempotent_and_incremental() {
    let f = fixture();
    let mut agent = engine(&f);
    agent.scan(false).unwrap();
    let hub_dir = tempfile::tempdir().unwrap();
    let mut hub = other_engine(hub_dir.path(), "");
    let cursor = pull(&agent, &mut hub, Default::default(), 2);
    // A puller that lost its cursor gets everything again.
    pull(&agent, &mut hub, Default::default(), 3);
    assert_eq!(usage_by(&hub, &[]).total.requests, 3);

    append(
        &f.home.join(".claude/projects/-code-repo/S1.jsonl"),
        &[claude_line(
            "S1",
            f.repo.to_str().unwrap(),
            "m3",
            "2026-12-01T12:00:00Z",
            10,
            None,
        )],
    );
    agent.scan(false).unwrap();
    let batch = agent.export(&cursor, 100).unwrap();
    assert_eq!(batch.events.len(), 1, "only the new event is exported");
    pull(&agent, &mut hub, cursor, 100);
    assert_eq!(usage_by(&hub, &[]).total, usage_by(&agent, &[]).total);
    assert_eq!(usage_by(&hub, &[]).total.requests, 4);
}

fn remote_batch(
    machine: &str,
    session: &str,
    cwd: &str,
    project: Option<&str>,
) -> tracti_model::SyncBatch {
    use tracti_model::{DirMapping, Project, ResolveMethod, SessionObservation, TokenCounts};
    let ts = "2026-12-02T10:00:00Z".parse().unwrap();
    tracti_model::SyncBatch {
        protocol: tracti_model::SYNC_PROTOCOL,
        machine: tracti_model::MachineInfo {
            name: machine.into(),
            ..Default::default()
        },
        events: vec![tracti_model::UsageEvent {
            key: format!("claude:{session}:r"),
            provider: Provider::Claude,
            session_id: session.into(),
            account_id: Some("CL-1".into()),
            ts,
            model: "claude-opus-5-5".into(),
            tokens: TokenCounts {
                input: 1_000_000,
                ..Default::default()
            },
        }],
        sessions: vec![SessionObservation {
            provider: Some(Provider::Claude),
            session_id: session.into(),
            cwd: Some(cwd.into()),
            first_ts: Some(ts),
            last_ts: Some(ts),
            ..Default::default()
        }],
        mappings: vec![DirMapping {
            cwd: cwd.into(),
            project: project.map(|id| Project {
                id: id.into(),
                name: id.rsplit('/').next().unwrap().into(),
                root: Some(cwd.into()),
                remote: None,
            }),
            method: if project.is_some() {
                ResolveMethod::Git
            } else {
                ResolveMethod::Unresolved
            },
        }],
        ..Default::default()
    }
}

#[test]
fn same_path_on_two_machines_maps_separately_and_hub_rules_override() {
    let dir = tempfile::tempdir().unwrap();
    let mut hub = other_engine(dir.path(), "");
    hub.ingest(&remote_batch(
        "laptop",
        "A",
        "/w/app",
        Some("github.com/me/app"),
    ))
    .unwrap();
    hub.ingest(&remote_batch(
        "desktop",
        "B",
        "/w/app",
        Some("github.com/me/fork"),
    ))
    .unwrap();
    hub.ingest(&remote_batch("desktop", "C", "/w/scratch", None))
        .unwrap();
    let projects = |e: &Engine| {
        usage_by(e, &[Dim::Machine, Dim::Project])
            .rows
            .iter()
            .map(|r| format!("{}={}", r.key[&Dim::Machine], r.key[&Dim::Project]))
            .collect::<std::collections::BTreeSet<_>>()
    };
    let reported: std::collections::BTreeSet<String> = [
        "desktop=github.com/me/fork",
        // In no repository there: the directory itself, scoped by machine.
        "desktop=dir:desktop:/w/scratch",
        "laptop=github.com/me/app",
    ]
    .map(String::from)
    .into();
    assert_eq!(projects(&hub), reported);
    let unresolved = hub.unresolved(&RangeQuery::default()).unwrap();
    assert_eq!(
        (unresolved.len(), unresolved[0].machine.as_str()),
        (1, "desktop")
    );

    // The puller's rules apply to every machine's paths, without disk access…
    drop(hub);
    let hub = other_engine(
        dir.path(),
        "[[rules]]\npath = \"/w/**\"\nproject = \"local:sandbox\"\nname = \"sandbox\"\n",
    );
    let ruled: std::collections::BTreeSet<String> =
        ["desktop=local:sandbox", "laptop=local:sandbox"]
            .map(String::from)
            .into();
    assert_eq!(projects(&hub), ruled);

    // …and removing it restores what each machine reported.
    drop(hub);
    let hub = other_engine(dir.path(), "");
    assert_eq!(projects(&hub), reported);
}

#[test]
fn ingest_rejects_other_protocols_and_db_ids_are_stable() {
    let dir = tempfile::tempdir().unwrap();
    let mut hub = other_engine(dir.path(), "");
    let mut b = remote_batch("laptop", "A", "/w/app", None);
    b.protocol = 999;
    assert!(hub.ingest(&b).is_err());
    // Its own rows come from its own logs, never from a peer.
    let b = remote_batch("hub", "A", "/w/app", None);
    let err = hub.ingest(&b).unwrap_err().to_string();
    assert!(err.contains("this machine's name"), "{err}");
    assert_eq!(usage_by(&hub, &[]).total.requests, 0);

    let id = hub.db_id().to_string();
    drop(hub);
    assert_eq!(other_engine(dir.path(), "").db_id(), id);
    let other = tempfile::tempdir().unwrap();
    assert_ne!(other_engine(other.path(), "").db_id(), id);
}

#[test]
fn upgraded_database_keeps_its_machine_name() {
    let f = fixture();
    {
        let mut e = Engine::open(EngineOptions {
            db: Some(f.home.join("tracti.db")),
            config: Some(f.home.join("config.toml")),
            roots: Some(Roots::under(&f.home)),
            machine: Some("Old-Host.local".into()),
        })
        .unwrap();
        e.scan(false).unwrap();
        // A phase-1 database never remembered its machine name.
        e.store()
            .conn()
            .execute("DELETE FROM meta WHERE key = 'machine_name'", [])
            .unwrap();
    }
    let e = Engine::open(EngineOptions {
        db: Some(f.home.join("tracti.db")),
        config: Some(f.home.join("config.toml")),
        roots: Some(Roots::under(&f.home)),
        machine: None,
    })
    .unwrap();
    assert_eq!(e.machine(), "Old-Host.local");
    // So its mappings and accounts are still exported with its rows.
    let b = e.export(&Default::default(), 1000).unwrap();
    assert!(!b.mappings.is_empty() && !b.accounts.is_empty());
}

#[test]
fn meter_readings_without_account_are_not_duplicated() {
    let dir = tempfile::tempdir().unwrap();
    let mut hub = other_engine(dir.path(), "");
    let mut b = remote_batch("laptop", "A", "/w/app", None);
    b.meters = vec![tracti_model::MeterReading {
        provider: Provider::Codex,
        account_id: None,
        window_minutes: 300,
        scope: String::new(),
        used_percent: 12.0,
        resets_at: None,
        observed_at: "2026-12-02T10:00:00Z".parse().unwrap(),
        plan: None,
        source: "codex log".into(),
    }];
    hub.ingest(&b).unwrap();
    hub.ingest(&b).unwrap();
    let n: i64 = hub
        .store()
        .conn()
        .query_row("SELECT COUNT(*) FROM meter_readings", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1);
}

#[test]
fn subagents_count_toward_their_parent_sessions_project() {
    let f = fixture();
    // A subagent of S1 working in another repository.
    let side = f.home.join("code/side");
    std::fs::create_dir_all(side.join(".git")).unwrap();
    std::fs::write(side.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(
        side.join(".git/config"),
        "[remote \"origin\"]\n\turl = git@github.com:me/side.git\n",
    )
    .unwrap();
    append(
        &f.home
            .join(".claude/projects/-code-repo/S1/subagents/agent-a2.jsonl"),
        &[claude_line(
            "S1",
            side.to_str().unwrap(),
            "m7",
            "2026-12-01T10:07:00Z",
            1_000_000,
            Some("a2"),
        )],
    );
    let mut e = engine(&f);
    e.scan(false).unwrap();

    let by_project = usage_by(&e, &[Dim::Project, Dim::Provider]);
    let claude: Vec<(&str, u64)> = by_project
        .rows
        .iter()
        .filter(|r| r.key[&Dim::Provider] == "claude")
        .map(|r| (r.key[&Dim::Project].as_str(), r.requests))
        .collect();
    assert_eq!(claude, vec![("github.com/me/repo", 3)]);

    // Usage, projects and the tree agree.
    let projects = e.projects(&RangeQuery::default()).unwrap();
    let repo = projects
        .iter()
        .find(|p| p.project.id == "github.com/me/repo")
        .unwrap();
    let tree = e.tree(&TreeQuery::default()).unwrap();
    let claude_acct = tree
        .children
        .iter()
        .find(|a| a.label.starts_with("claude"))
        .unwrap();
    assert_eq!(claude_acct.children.len(), 1);
    assert!((repo.cost.total() - claude_acct.children[0].cost.total()).abs() < 1e-9);

    // The subagent session reports its parent's project.
    let all = e
        .sessions(&SessionQuery {
            include_children: true,
            ..Default::default()
        })
        .unwrap();
    let a2 = all.iter().find(|s| s.session_id.ends_with("a2")).unwrap();
    assert_eq!(a2.project_id.as_deref(), Some("github.com/me/repo"));

    // Grouping usage by session folds the subagent into its root session.
    let by_session = usage_by(&e, &[Dim::Session]);
    assert!(
        by_session
            .rows
            .iter()
            .all(|r| !r.key[&Dim::Session].ends_with("a2"))
    );
    assert!(by_session.rows.iter().any(|r| r.key[&Dim::Session] == "S1"));
}

#[test]
fn machines_export_only_their_own_rows() {
    let f = fixture();
    let mut me = engine(&f);
    me.scan(false).unwrap();
    // `me` has pulled a laptop's usage too.
    me.ingest(&remote_batch(
        "laptop",
        "L1",
        "/w/app",
        Some("github.com/me/app"),
    ))
    .unwrap();
    assert_eq!(usage_by(&me, &[]).total.requests, 4);

    // A third machine pulling from `me` gets `me`'s rows only: the laptop's
    // come from the laptop itself.
    let dir = tempfile::tempdir().unwrap();
    let mut other = other_engine(dir.path(), "");
    pull(&me, &mut other, Default::default(), 2);
    let machines: Vec<String> = usage_by(&other, &[Dim::Machine])
        .rows
        .iter()
        .map(|r| r.key[&Dim::Machine].clone())
        .collect();
    assert_eq!(machines, vec!["testbox".to_string()]);
    assert_eq!(usage_by(&other, &[]).total.requests, 3);
}

#[test]
fn allocations_sync_latest_edit_wins_and_deletions_propagate() {
    use tracti_model::{AllocWindow, AllocationInput, AllocationKey, Limit, NodeId, TractiApi};
    let dir = tempfile::tempdir().unwrap();
    let named = |name: &str| {
        let d = dir.path().join(name);
        std::fs::create_dir_all(&d).unwrap();
        Engine::open(EngineOptions {
            db: Some(d.join("tracti.db")),
            config: Some(d.join("config.toml")),
            roots: Some(Roots::under(&d)),
            machine: Some(name.into()),
        })
        .unwrap()
    };
    let laptop = named("laptop");
    let mut desk = named("desk");
    let node: NodeId = "proj:github.com/me/app".parse().unwrap();
    let set = |e: &Engine, v: f64| {
        e.put_allocation(&AllocationInput {
            node: node.clone(),
            window: AllocWindow::Weekly,
            limit: Limit::Usd(v),
            note: None,
        })
        .unwrap()
    };
    // Validation: percent limits are 0–100; model nodes cannot carry one.
    assert!(
        laptop
            .put_allocation(&AllocationInput {
                node: node.clone(),
                window: AllocWindow::Weekly,
                limit: Limit::Percent(120.0),
                note: None,
            })
            .is_err()
    );
    assert!(
        laptop
            .put_allocation(&AllocationInput {
                node: "model:x".parse().unwrap(),
                window: AllocWindow::Day,
                limit: Limit::Usd(1.0),
                note: None,
            })
            .is_err()
    );

    set(&desk, 10.0);
    let a = set(&laptop, 50.0); // the later edit
    assert_eq!(a.updated_on, "laptop");
    let batch = laptop.export(&Default::default(), 1000).unwrap();
    assert_eq!(batch.allocations.len(), 1);
    desk.ingest(&batch).unwrap();
    desk.ingest(&batch).unwrap(); // idempotent
    let got = desk.allocations().unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].limit, Limit::Usd(50.0));
    assert_eq!(got[0].updated_on, "laptop");

    // An older copy arriving later does not win.
    let mut stale = batch.clone();
    stale.allocations[0].limit = Some(Limit::Usd(1.0));
    stale.allocations[0].updated_at -= chrono::Duration::hours(1);
    desk.ingest(&stale).unwrap();
    assert_eq!(desk.allocations().unwrap()[0].limit, Limit::Usd(50.0));

    // A deletion propagates, and survives re-pulling the older edit.
    laptop
        .delete_allocation(&AllocationKey {
            node: node.clone(),
            window: AllocWindow::Weekly,
        })
        .unwrap();
    let del = laptop.export(&batch.upto, 1000).unwrap();
    assert_eq!(del.allocations.len(), 1);
    assert!(del.allocations[0].limit.is_none());
    desk.ingest(&del).unwrap();
    desk.ingest(&batch).unwrap();
    assert!(desk.allocations().unwrap().is_empty());
    // Deleting what is not there is not found.
    let e = laptop
        .delete_allocation(&AllocationKey {
            node,
            window: AllocWindow::Weekly,
        })
        .unwrap_err();
    assert_eq!(e.kind, tracti_model::ApiErrorKind::NotFound);
}

#[test]
fn meter_scopes_are_kept_apart() {
    use tracti_model::TractiApi;
    let dir = tempfile::tempdir().unwrap();
    let mut hub = other_engine(dir.path(), "");
    let mut b = remote_batch("laptop", "A", "/w/app", None);
    let reading = |scope: &str, used: f64| tracti_model::MeterReading {
        provider: Provider::Claude,
        account_id: Some("A".into()),
        window_minutes: 10080,
        scope: scope.into(),
        used_percent: used,
        resets_at: None,
        observed_at: "2026-12-02T10:00:00Z".parse().unwrap(),
        plan: None,
        source: "claude_oauth_usage".into(),
    };
    b.meters = vec![
        reading("", 40.0),
        reading("model:Fable", 61.0),
        reading("surface:chat", 0.0),
    ];
    hub.ingest(&b).unwrap();
    hub.ingest(&b).unwrap();
    let m = hub.meters().unwrap();
    assert_eq!(m.len(), 3);
    let fable = m.iter().find(|w| w.scope == "model:Fable").unwrap();
    assert_eq!(fable.used_percent, 61.0);
}

#[test]
fn session_launches_sync_from_their_own_machine_only() {
    use tracti_model::{Provider, SessionLaunch};
    let dir = tempfile::tempdir().unwrap();
    let named = |name: &str| {
        let d = dir.path().join(name);
        std::fs::create_dir_all(&d).unwrap();
        Engine::open(EngineOptions {
            db: Some(d.join("tracti.db")),
            config: Some(d.join("config.toml")),
            roots: Some(Roots::under(&d)),
            machine: Some(name.into()),
        })
        .unwrap()
    };
    let mut laptop = named("laptop");
    let mut desk = named("desk");
    let mut third = named("third");
    let launch = SessionLaunch {
        provider: Provider::Claude,
        session_id: "S1".into(),
        started_at: "2026-12-06T12:00:00Z".parse().unwrap(),
        source: Some("startup".into()),
        tags: vec!["team/lane-3".into()],
        rex_block: Some("block:abc".into()),
        rex_label: Some("cc:review".into()),
        rex_session: Some("session:s".into()),
        ancestry: vec!["bash".into(), "rex".into()],
    };
    laptop
        .store_mut()
        .tx(|tx| tx.insert_launch(&launch, "laptop"))
        .unwrap();
    pull(&laptop, &mut desk, Default::default(), 10);
    pull(&laptop, &mut desk, Default::default(), 10); // twice: idempotent
    assert_eq!(
        desk.store().launches_of(Provider::Claude, "S1").unwrap(),
        vec![launch.clone()]
    );
    // The desk does not re-export the laptop's launch.
    pull(&desk, &mut third, Default::default(), 10);
    assert!(
        third
            .store()
            .launches_of(Provider::Claude, "S1")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn current_subscription_survives_peer_replays_and_a_return_to_plus() {
    use chrono::{DateTime, Duration, Utc};
    use tracti_model::{DetectedAccount, MeterReading, PlanObservation, SyncAccount};
    let f = fixture();
    let mut e = engine(&f);
    let t: DateTime<Utc> = "2026-12-11T21:56:42Z".parse().unwrap();
    let reading = |plan: &str, minutes, delta, used, reset| MeterReading {
        provider: Provider::Codex,
        account_id: Some("A".into()),
        window_minutes: minutes,
        scope: String::new(),
        used_percent: used,
        resets_at: Some(t + Duration::seconds(reset)),
        observed_at: t + Duration::seconds(delta),
        plan: Some(plan.into()),
        source: "codex_api".into(),
    };
    let mut old = e.hello_batch();
    old.machine.name = "sleeping".into();
    old.accounts.push(SyncAccount {
        provider: Provider::Codex,
        account_id: "A".into(),
        detected: true,
        plan: Some("Plus".into()),
        tier: Some("plus".into()),
        source: Some("login".into()),
    });
    old.plans.push(PlanObservation {
        account: DetectedAccount {
            provider: Provider::Codex,
            account_id: "A".into(),
            plan: Some("Plus".into()),
            tier: Some("plus".into()),
            source: "login".into(),
        },
        observed_at: t + Duration::hours(1),
    });
    old.meters = vec![
        reading("plus", 300, -92, 98., 7959),
        reading("plus", 10080, -92, 49., 467290),
        reading("plus", 10080, -7, 0., 604789),
    ];
    let mut fresh = e.hello_batch();
    fresh.machine.name = "desktop".into();
    fresh.meters = vec![
        reading("prolite", 10080, 0, 0., 604789),
        reading("prolite", 10080, 600, 1., 604789),
    ];
    for b in [&fresh, &old, &old, &fresh] {
        e.ingest(b).unwrap();
    }
    let current = e.accounts().unwrap().remove(0);
    assert_eq!(current.plan.as_deref(), Some("Pro Lite"));
    assert_eq!(current.tier.as_deref(), Some("prolite"));
    assert_eq!(current.plan_history.len(), 2);
    assert_eq!(current.plan_history[1].since, t);
    let meters = e.meters().unwrap();
    assert_eq!(meters.len(), 1);
    assert_eq!(meters[0].used_percent, 1.);
    assert_eq!(meters[0].window_minutes, 10080);
    assert_eq!(e.forecast(&Default::default()).unwrap().len(), 1);
    let resets = e.resets(&Default::default()).unwrap();
    assert_eq!(resets.upcoming.len(), 1);
    assert!(resets.unscheduled.is_empty());
    let history = e.meter_history(&Default::default()).unwrap();
    assert_eq!(history[0].periods[0].superseded_at, Some(t));
    assert_eq!(history[1].points.len(), 4);
    assert_eq!(history[1].points[0].plan.as_deref(), Some("Plus"));
    assert_eq!(history[1].points[3].plan.as_deref(), Some("Pro Lite"));
    // No relay of either the account observation or its readings.
    let export = e.export(&Default::default(), 10).unwrap();
    assert!(export.plans.is_empty() && export.meters.is_empty() && export.accounts.is_empty());
    let mut reverse = other_engine(&f.home.join("other"), "");
    for b in [&old, &fresh] {
        reverse.ingest(b).unwrap();
    }
    assert_eq!(reverse.accounts().unwrap(), e.accounts().unwrap());
    assert_eq!(reverse.meters().unwrap(), meters);

    // Same percentage, same reset, same account, but a new subscription.
    fresh.meters = vec![reading("plus", 10080, 660, 1., 604789)];
    e.ingest(&fresh).unwrap();
    assert_eq!(e.accounts().unwrap()[0].plan_history.len(), 3);
    assert_eq!(e.meters().unwrap().len(), 1);
    assert_eq!(e.forecast(&Default::default()).unwrap()[0].readings, 1);
    assert!(
        e.resets(&Default::default())
            .unwrap()
            .unscheduled
            .is_empty()
    );
    fresh.meters = vec![reading("plus", 300, 720, 2., 18000)];
    e.ingest(&fresh).unwrap();
    assert_eq!(e.meters().unwrap()[0].used_percent, 2.);
    assert_eq!(e.meters().unwrap().len(), 2);
}

#[test]
fn login_history_pages_keep_original_time_and_do_not_relay() {
    let f = fixture();
    let mut agent = engine(&f);
    agent.scan(true).unwrap();
    let mut hub = other_engine(&f.home.join("hub"), "");
    let cursor = pull(&agent, &mut hub, Default::default(), 1);
    let initial = hub.accounts().unwrap();
    assert_eq!(initial, agent.accounts().unwrap());
    assert_eq!(initial[0].plan_history.len(), 1);
    assert_eq!(initial[0].plan_history[0].machine, "testbox");
    agent.scan(true).unwrap();
    assert!(agent.export(&cursor, 1).unwrap().plans.is_empty());
    pull(&agent, &mut hub, Default::default(), 1);
    assert_eq!(hub.accounts().unwrap(), initial);
    assert!(hub.export(&Default::default(), 1).unwrap().plans.is_empty());
}

#[test]
fn late_codex_model_corrects_a_synced_request_once_across_scans_and_replay() {
    let f = fixture();
    let file = f.home.join(".codex/sessions/2026/12/01/rollout-x.jsonl");
    let mut hub = other_engine(&f.home.join("peer"), "");
    let mut agent = engine(&f);
    // U1 already has a model, but its price must never be applied to U2.
    append(&file, &[r#"{"timestamp":"2026-12-01T11:05:00Z","type":"token_usage_record","payload":{"thread_id":"T1","turn_id":"U2","response_id":"late","usage":{"input_tokens":100000,"cached_input_tokens":50000,"output_tokens":10}}}"#.into()]);
    agent.scan(false).unwrap();
    let cursor = pull(&agent, &mut hub, Default::default(), 1);
    let before = usage_by(&hub, &[]).total;
    assert_eq!(before.unpriced_requests, 1);
    drop(agent);

    let mut agent = engine(&f);
    append(
        &file,
        &[r#"{"type":"turn_context","payload":{"turn_id":"U3","model":"gpt-5"}}"#.into()],
    );
    assert_eq!(agent.scan(false).unwrap().events, 0);
    append(
        &file,
        &[r#"{"type":"turn_context","payload":{"turn_id":"U2","model":"gpt-6.1-sol"}}"#.into()],
    );
    assert_eq!(agent.scan(false).unwrap().events, 1);
    let cursor = pull(&agent, &mut hub, cursor, 1);
    let after = usage_by(&hub, &[]).total;
    assert_eq!(after.unpriced_requests, 0);
    assert_eq!(after.requests, before.requests);
    assert_eq!(after.tokens, before.tokens);
    assert!((after.cost.cache_read - before.cost.cache_read - 0.005).abs() < 1e-10);
    agent.scan(true).unwrap();
    assert!(agent.export(&cursor, 100).unwrap().events.is_empty());
    assert_eq!(usage_by(&agent, &[]).total, after);
}

#[test]
fn historical_codex_logs_without_a_login_do_not_create_a_second_plan() {
    use chrono::{Duration, Utc};
    let temp = tempfile::tempdir().unwrap();
    let mut hub = other_engine(temp.path(), "");
    let mut old = hub.hello_batch();
    old.machine.name = "mac".into();
    let t = Utc::now() - Duration::days(60);
    let reading = |minutes, plan: &str| tracti_model::MeterReading {
        provider: Provider::Codex,
        account_id: None,
        window_minutes: minutes,
        scope: String::new(),
        used_percent: 0.,
        resets_at: Some(t + Duration::minutes(minutes as i64)),
        observed_at: t,
        plan: Some(plan.into()),
        source: "codex_log".into(),
    };
    old.meters = vec![
        reading(0, "plus"),
        reading(300, "plus"),
        reading(10080, "prolite"),
    ];
    old.meters[2].used_percent = 1.;
    let mut current = old.clone();
    let mut weekly = reading(10080, "prolite");
    weekly.account_id = Some("A".into());
    weekly.observed_at = Utc::now() - Duration::hours(2);
    weekly.resets_at = Some(Utc::now() + Duration::days(6));
    weekly.used_percent = 74.;
    current.meters = vec![weekly];
    for batch in [&old, &current, &old] {
        hub.ingest(batch).unwrap();
    }
    let meters = hub.meters().unwrap();
    assert_eq!(meters.len(), 1);
    assert_eq!(meters[0].account_id.as_deref(), Some("A"));
    assert_eq!(meters[0].used_percent, 74.);
    assert_eq!(hub.forecast(&Default::default()).unwrap().len(), 1);
    assert_eq!(hub.resets(&Default::default()).unwrap().upcoming.len(), 1);
    let history = hub.meter_history(&Default::default()).unwrap();
    assert_eq!(history.iter().filter(|s| s.account_id.is_none()).count(), 3);
}
