//! Efficiency stats over synthetic Claude logs: scan, then query.

use crate::{Engine, EngineOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use tracti_collect::Roots;
use tracti_model::{
    ApiErrorKind, Dim, EfficiencyQuery, EfficiencyRow, NodeId, Provider, TractiApi, UsageQuery,
};

const REPO: &str = "github.com/me/repo";
const SIDE: &str = "github.com/me/side";

struct Fixture {
    _dir: tempfile::TempDir,
    home: PathBuf,
}

#[derive(Default, Clone, Copy)]
struct Req<'a> {
    model: &'a str,
    input: u64,
    cache_read: u64,
    cache_write: u64,
    output: u64,
}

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

fn line(session: &str, cwd: &Path, msg: &str, agent: Option<&str>, r: Req<'_>) -> String {
    let side = match agent {
        Some(a) => format!(r#""isSidechain":true,"agentId":"{a}","#),
        None => String::new(),
    };
    format!(
        r#"{{"type":"assistant",{side}"sessionId":"{session}","cwd":"{}","gitBranch":"main","timestamp":"2026-12-01T10:00:00Z","requestId":"r-{msg}","message":{{"id":"{msg}","model":"{}","usage":{{"input_tokens":{},"output_tokens":{},"cache_read_input_tokens":{},"cache_creation_input_tokens":{}}}}}}}"#,
        cwd.display(),
        r.model,
        r.input,
        r.output,
        r.cache_read,
        r.cache_write
    )
}

fn repo(home: &Path, name: &str) -> PathBuf {
    let dir = home.join("code").join(name);
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(
        dir.join(".git/config"),
        format!("[remote \"origin\"]\n\turl = git@github.com:me/{name}.git\n"),
    )
    .unwrap();
    dir
}

const OPUS: &str = "claude-opus-5-5"; // $4 in, $5 write (5m), $0.20 read, $20 out
const SONNET: &str = "claude-sonnet-5-5"; // $2 in
const HAIKU: &str = "claude-haiku-5-5"; // $0.10 in / $0.01 read; above 100K: $0.50 / $0.05

/// S1 (repo): cache-heavy opus, plus a subagent working in `side`.
/// S2 (side): cache-free opus, sonnet and an unpriced model.
/// S3 (side): write-heavy opus (cache writes, no reads).
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_path_buf();
    let repo_dir = repo(&home, "repo");
    let side_dir = repo(&home, "side");
    std::fs::write(
        home.join(".claude.json"),
        r#"{"oauthAccount":{"accountUuid":"CL-1","planDisplayName":"Max 5x"}}"#,
    )
    .unwrap();
    let proj = home.join(".claude/projects/-code-repo");
    append(
        &proj.join("S1.jsonl"),
        &[line(
            "S1",
            &repo_dir,
            "m1",
            None,
            Req {
                model: OPUS,
                input: 100_000,
                cache_read: 900_000,
                output: 100_000,
                ..Default::default()
            },
        )],
    );
    append(
        &proj.join("S1/subagents/agent-a1.jsonl"),
        &[line(
            "S1",
            &side_dir,
            "m2",
            Some("a1"),
            Req {
                model: OPUS,
                input: 1_000_000,
                ..Default::default()
            },
        )],
    );
    let side = home.join(".claude/projects/-code-side");
    append(
        &side.join("S2.jsonl"),
        &[
            line(
                "S2",
                &side_dir,
                "m3",
                None,
                Req {
                    model: OPUS,
                    input: 1_000_000,
                    ..Default::default()
                },
            ),
            line(
                "S2",
                &side_dir,
                "m4",
                None,
                Req {
                    model: SONNET,
                    input: 1_000_000,
                    ..Default::default()
                },
            ),
            line(
                "S2",
                &side_dir,
                "m5",
                None,
                Req {
                    model: "claude-unknown-9",
                    input: 1_000_000,
                    cache_read: 1_000_000,
                    ..Default::default()
                },
            ),
        ],
    );
    append(
        &side.join("S3.jsonl"),
        &[line(
            "S3",
            &side_dir,
            "m6",
            None,
            Req {
                model: OPUS,
                cache_write: 1_000_000,
                ..Default::default()
            },
        )],
    );
    Fixture { _dir: dir, home }
}

fn engine(f: &Fixture) -> Engine {
    let mut e = Engine::open(EngineOptions {
        db: Some(f.home.join("tracti.db")),
        config: Some(f.home.join("config.toml")),
        roots: Some(Roots::under(&f.home)),
        machine: Some("testbox".into()),
    })
    .unwrap();
    let report = e.scan(false).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    e
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

fn by(e: &Engine, dims: &[Dim], filter: &[NodeId]) -> tracti_model::EfficiencyTable {
    e.efficiency(&EfficiencyQuery {
        group_by: dims.to_vec(),
        filter: filter.to_vec(),
        ..Default::default()
    })
    .unwrap()
}

fn row<'a>(t: &'a tracti_model::EfficiencyTable, d: Dim, v: &str) -> &'a EfficiencyRow {
    t.rows.iter().find(|r| r.key[&d] == v).unwrap()
}

#[test]
fn cache_savings_subagent_share_and_model_mix_by_project() {
    let f = fixture();
    let e = engine(&f);
    let t = by(&e, &[Dim::Project], &[]);

    // repo: S1 (0.4 + 0.18 + 2.0 = $2.58) and its subagent ($4), which ran in `side`.
    let repo = row(&t, Dim::Project, REPO);
    assert_eq!(repo.requests, 2);
    assert!(close(repo.cost.total(), 6.58));
    assert!(close(repo.cache_hit_ratio.unwrap(), 0.9 / 2.0));
    // 900K reads at $4 instead of $0.20.
    assert!(close(repo.cache_savings_usd, 0.9 * 3.8));
    assert!(close(repo.subagent_cost_share.unwrap(), 4.0 / 6.58));
    assert!(close(repo.output_ratio.unwrap(), 0.1 / 2.0));
    assert_eq!(repo.models.len(), 1);
    assert!(close(repo.models[0].share, 1.0));

    // side: opus $4 + $5 (writes), sonnet $2, an unpriced model.
    let side = row(&t, Dim::Project, SIDE);
    assert_eq!(side.requests, 4);
    assert_eq!(side.unpriced_requests, 1);
    assert!(close(side.cost.total(), 11.0));
    // Cache writes cost more than input: $5 vs $4 per 1M, so savings are negative;
    // the unpriced model's cache reads save nothing.
    assert!(close(side.cache_savings_usd, -1.0));
    assert_eq!(side.subagent_cost_share, Some(0.0));
    let mix: Vec<(&str, f64)> = side
        .models
        .iter()
        .map(|m| (m.model.as_str(), (m.share * 1000.0).round() / 1000.0))
        .collect();
    assert_eq!(
        mix,
        vec![
            (OPUS, (9.0f64 / 11.0 * 1000.0).round() / 1000.0),
            (SONNET, (2.0f64 / 11.0 * 1000.0).round() / 1000.0),
            ("claude-unknown-9", 0.0),
        ]
    );

    // Sorted by cost; the total covers everything.
    assert_eq!(t.rows[0].key[&Dim::Project], SIDE);
    assert!(close(t.total.cost.total(), 17.58));
    assert!(close(t.total.cache_savings_usd, 3.42 - 1.0));
    assert!(close(t.total.subagent_cost_share.unwrap(), 4.0 / 17.58));
    assert_eq!(t.total.requests, 6);
    assert_eq!(t.total.models[0].model, OPUS);

    // Same numbers as `usage`.
    let u = e
        .usage(&UsageQuery {
            group_by: vec![Dim::Project],
            ..Default::default()
        })
        .unwrap();
    for ur in &u.rows {
        let er = row(&t, Dim::Project, &ur.key[&Dim::Project]);
        assert!(close(er.cost.total(), ur.cost.total()));
        assert_eq!(er.requests, ur.requests);
        assert_eq!(er.tokens, ur.tokens);
    }
}

#[test]
fn grouping_by_session_uses_the_root_session() {
    let f = fixture();
    let e = engine(&f);
    let t = by(&e, &[Dim::Session], &[]);
    assert_eq!(t.rows.len(), 3);
    let s1 = row(&t, Dim::Session, "S1");
    assert_eq!(s1.requests, 2);
    assert!(close(s1.subagent_cost_share.unwrap(), 4.0 / 6.58));
    // The session filter (a session and its descendants) agrees.
    let only = by(
        &e,
        &[Dim::Session],
        &[NodeId::Session {
            provider: Provider::Claude,
            session_id: "S1".into(),
        }],
    );
    assert_eq!(only.rows.len(), 1);
    assert!(close(only.total.cost.total(), 6.58));
}

#[test]
fn filters_limit_and_validation() {
    let f = fixture();
    let e = engine(&f);
    // Filters: the subagent ran in `side` but belongs to `repo`.
    let t = by(&e, &[Dim::Machine], &[NodeId::Project(REPO.into())]);
    assert_eq!(t.rows.len(), 1);
    assert!(close(t.total.cost.total(), 6.58));
    // OR within a kind, AND across kinds.
    let t = by(
        &e,
        &[],
        &[
            NodeId::Project(REPO.into()),
            NodeId::Project(SIDE.into()),
            NodeId::Model(SONNET.into()),
        ],
    );
    assert!(close(t.total.cost.total(), 2.0));
    assert_eq!(t.rows.len(), 1, "no dimensions: one row");

    let t = e
        .efficiency(&EfficiencyQuery {
            group_by: vec![Dim::Project],
            limit: Some(1),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(t.rows.len(), 1);
    assert!(
        close(t.total.cost.total(), 17.58),
        "total ignores the limit"
    );

    let err = e
        .efficiency(&EfficiencyQuery {
            group_by: vec![Dim::Model],
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err.kind, ApiErrorKind::InvalidArgument);
    let err = e
        .efficiency(&EfficiencyQuery {
            group_by: vec![Dim::Tag],
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err.kind, ApiErrorKind::InvalidArgument);
    let err = e
        .efficiency(&EfficiencyQuery {
            filter: vec![NodeId::Misc {
                scope: String::new(),
                provider: tracti_model::Provider::Claude,
                account_id: "x".into(),
            }],
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err.kind, ApiErrorKind::InvalidArgument);

    // An empty range: no rows, zero total.
    let t = e
        .efficiency(&EfficiencyQuery {
            from: Some("2030-01-01T00:00:00Z".parse().unwrap()),
            ..Default::default()
        })
        .unwrap();
    assert!(t.rows.is_empty());
    assert_eq!(t.total.requests, 0);
    assert_eq!(t.total.cache_hit_ratio, None);
    assert_eq!(t.total.subagent_cost_share, None);
}

#[test]
fn savings_use_each_requests_long_context_tier() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_path_buf();
    let repo_dir = repo(&home, "repo");
    let proj = home.join(".claude/projects/-code-repo");
    let small = Req {
        model: HAIKU,
        input: 10_000,
        cache_read: 50_000,
        ..Default::default()
    };
    let big = Req {
        cache_read: 190_000,
        ..small
    };
    append(
        &proj.join("S9.jsonl"),
        &[
            line("S9", &repo_dir, "h1", None, small),
            line("S9", &repo_dir, "h2", None, big),
        ],
    );
    let f = Fixture { _dir: dir, home };
    let e = engine(&f);
    let t = by(&e, &[], &[]);
    // 60K prompt at the base tier: 50K × ($0.10 − $0.01); 200K above 100K: 190K × ($0.50 − $0.05).
    let want = 50_000.0 * 0.09 / 1e6 + 190_000.0 * 0.45 / 1e6;
    assert!(
        close(t.total.cache_savings_usd, want),
        "{} != {want}",
        t.total.cache_savings_usd
    );
}
