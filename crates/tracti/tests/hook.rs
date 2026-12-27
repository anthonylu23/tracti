//! `tracti hook session-start` run as the agents run it: a child process with
//! JSON on stdin and the agent's environment.

use chrono::{Duration, Utc};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tracti_engine::{Engine, EngineOptions};
use tracti_model::{
    AllocWindow, AllocationInput, DirMapping, Limit, MachineInfo, NodeId, Project, Provider,
    ResolveMethod, SessionKind, SessionLaunch, SessionObservation, SyncBatch, TokenCounts,
    TractiApi, UsageEvent,
};

const PROJ: &str = "github.com/me/app";
const SECRET: &str = "SECRET PROMPT TEXT do not store";

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Env {
        let dir = tempfile::tempdir().unwrap();
        for d in ["home/.claude", "home/.codex", "bin", "data"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        std::fs::write(
            dir.path().join("config.toml"),
            format!("[[rules]]\npath = \"/w/app\"\nproject = \"{PROJ}\"\nname = \"app\"\n"),
        )
        .unwrap();
        // The Claude login of this "machine".
        std::fs::write(
            dir.path().join("home/.claude.json"),
            r#"{"oauthAccount":{"accountUuid":"acct-A"}}"#,
        )
        .unwrap();
        Env { dir }
    }
    fn p(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }
    fn db(&self) -> PathBuf {
        self.p("data/tracti.db")
    }
    fn spool(&self) -> PathBuf {
        self.p("data/launches.jsonl")
    }

    /// A fake `rex` on PATH running `body`.
    fn rex(&self, body: &str) {
        let path = self.p("bin/rex");
        std::fs::write(
            &path,
            format!("#!/bin/sh\n[ \"$1\" = warm-up ] && exit 0\n{body}\n"),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        // macOS checks a new executable on its first run, which can take
        // longer than the hook waits for rex: run it once first.
        // On Linux a test running in parallel can fork while the script is
        // open for writing and hold it until its own exec (ETXTBSY): retry.
        let mut tries = 0;
        let warm = loop {
            match Command::new(&path).arg("warm-up").status() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 100 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                done => break done.unwrap(),
            }
        };
        assert!(warm.success());
    }

    /// Run the hook; (exit code, stdout, stderr).
    fn hook(&self, args: &[&str], stdin: &str, env: &[(&str, &str)]) -> (i32, String, String) {
        self.hook_under(None, args, stdin, env)
    }

    /// Run the hook, from a parent that has retitled itself `title` if given.
    fn hook_under(
        &self,
        title: Option<&str>,
        args: &[&str],
        stdin: &str,
        env: &[(&str, &str)],
    ) -> (i32, String, String) {
        let tracti = env!("CARGO_BIN_EXE_tracti");
        let mut cmd = match title {
            None => Command::new(tracti),
            Some(t) => {
                let mut c = Command::new("perl");
                c.args(["-e", "$0 = shift; exit(system(@ARGV) >> 8)", t, tracti]);
                c
            }
        };
        cmd.args(["hook", "session-start"])
            .args(args)
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", self.p("bin").display()))
            .env("HOME", self.p("home"))
            .env("TRACTI_DB", self.db())
            .env("TRACTI_CONFIG", self.p("config.toml"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    }

    fn launches(&self) -> Vec<SessionLaunch> {
        std::fs::read_to_string(self.spool())
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// A database with $60 of Claude usage in /w/app today under acct-A.
    fn engine(&self) -> Engine {
        let mut e = Engine::open(EngineOptions {
            db: Some(self.db()),
            config: Some(self.p("config.toml")),
            roots: Some(tracti_collect_roots(&self.p("home"))),
            machine: Some("box".into()),
        })
        .unwrap();
        let event = UsageEvent {
            key: "claude:s1:r1".into(),
            provider: Provider::Claude,
            session_id: "s1".into(),
            account_id: Some("acct-A".into()),
            ts: Utc::now() - Duration::minutes(5),
            model: "claude-opus-5-5".into(),
            tokens: TokenCounts {
                input: 15_000_000,
                ..Default::default()
            },
        };
        let session = SessionObservation {
            provider: Some(Provider::Claude),
            session_id: "s1".into(),
            kind: Some(SessionKind::Main),
            account_id: Some("acct-A".into()),
            cwd: Some("/w/app".into()),
            ..Default::default()
        };
        e.ingest(&SyncBatch {
            protocol: tracti_model::SYNC_PROTOCOL,
            machine: MachineInfo {
                name: "laptop".into(),
                ..Default::default()
            },
            db_id: "laptop-db".into(),
            events: vec![event],
            sessions: vec![session],
            mappings: vec![DirMapping {
                cwd: "/w/app".into(),
                project: Some(Project {
                    id: PROJ.into(),
                    name: "app".into(),
                    root: Some("/w/app".into()),
                    remote: None,
                }),
                method: ResolveMethod::Git,
            }],
            ..Default::default()
        })
        .unwrap();
        e
    }
}

fn tracti_collect_roots(home: &Path) -> tracti_collect::Roots {
    tracti_collect::Roots::under(home)
}

fn stdin_json(session: &str, cwd: &str) -> String {
    serde_json::json!({
        "session_id": session,
        "transcript_path": format!("/home/me/.claude/projects/x/{session}.jsonl"),
        "cwd": cwd,
        "hook_event_name": "SessionStart",
        "source": "startup",
        "model": "claude-opus-5-5",
        "permission_mode": "default",
        "prompt": SECRET,
    })
    .to_string()
}

fn put(e: &Engine, node: NodeId, window: AllocWindow, usd: f64) {
    e.put_allocation(&AllocationInput {
        node,
        window,
        limit: Limit::Usd(usd),
        note: None,
    })
    .unwrap();
}

#[test]
fn records_the_launch_in_the_spool() {
    let env = Env::new();
    env.rex(r#"echo '{"session_id":"session:R1","block":{"label":"cc:review","block_id":"x"},"api":1}'"#);
    let (code, out, _) = env.hook(
        &["--tool", "claude"],
        &stdin_json("S1", "/nowhere/w"),
        &[
            ("TRACTI_TAG", "team/lane-3, exp1 bad$tag"),
            ("REX_BLOCK", "block:abc"),
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(out, "", "no database: no warning, no stdout");
    let l = env.launches();
    assert_eq!(l.len(), 1);
    let l = &l[0];
    assert_eq!(l.provider, Provider::Claude);
    assert_eq!(l.session_id, "S1");
    assert_eq!(l.source.as_deref(), Some("startup"));
    assert_eq!(l.tags, vec!["team/lane-3", "exp1"]);
    assert_eq!(l.rex_block.as_deref(), Some("block:abc"));
    assert_eq!(l.rex_label.as_deref(), Some("cc:review"));
    assert_eq!(l.rex_session.as_deref(), Some("session:R1"));
    assert!((Utc::now() - l.started_at).num_seconds() < 60);
    // Program names only: the test harness's arguments never appear.
    assert!(!l.ancestry.is_empty() && l.ancestry.len() <= 8);
    for name in &l.ancestry {
        assert!(!name.contains('/') && !name.contains(' '), "{name}");
        assert!(!name.contains("records_the_launch"), "{name}");
    }

    // Codex, no Rex, no tags; a second line appended.
    let (code, out, _) = env.hook(&["--tool", "codex"], &stdin_json("S2", "/nowhere"), &[]);
    assert_eq!((code, out.as_str()), (0, ""));
    let l = env.launches();
    assert_eq!(l.len(), 2);
    assert_eq!(l[1].provider, Provider::Codex);
    assert!(l[1].tags.is_empty() && l[1].rex_block.is_none());
}

/// Some processes retitle themselves: sshd's title holds the user's name and
/// terminal. Ancestry keeps the program's name.
#[cfg(all(unix, not(target_os = "linux")))]
#[test]
fn ancestry_names_programs_not_their_titles() {
    let env = Env::new();
    let title = Some("sshd-session: someone@ttys009");
    let (code, _, _) = env.hook_under(title, &[], &stdin_json("S1", "/x"), &[]);
    assert_eq!(code, 0);
    let ancestry = &env.launches()[0].ancestry;
    assert!(ancestry[0].starts_with("perl"), "{ancestry:?}");
    assert!(
        ancestry.iter().all(|n| !n.contains("someone")),
        "{ancestry:?}"
    );
}

#[test]
fn the_spool_never_holds_prompt_text_or_paths() {
    let env = Env::new();
    env.hook(&[], &stdin_json("S1", "/secret/dir/of/user"), &[]);
    let text = std::fs::read_to_string(env.spool()).unwrap();
    assert!(!text.contains("SECRET"), "{text}");
    assert!(!text.contains("/secret/dir"), "{text}");
    assert!(!text.contains("transcript") && !text.contains("permission_mode"));
    assert!(!text.contains("claude-opus"), "model is not stored: {text}");
}

#[test]
fn bad_or_missing_stdin_exits_0_silently() {
    let env = Env::new();
    for stdin in [
        "",
        "not json",
        "[1,2]",
        r#"{"cwd":"/x"}"#,
        r#"{"session_id":"S","hook_event_name":"Stop"}"#,
    ] {
        let (code, out, err) = env.hook(&["--tool", "claude"], stdin, &[]);
        assert_eq!((code, out.as_str(), err.as_str()), (0, "", ""), "{stdin}");
    }
    assert!(!env.spool().exists());
    // An unknown --tool is not an error either.
    let (code, out, _) = env.hook(&["--tool", "vim"], &stdin_json("S", "/x"), &[]);
    assert_eq!((code, out.as_str()), (0, ""));
    // With TRACTI_DEBUG, one line on stderr.
    let (code, out, err) = env.hook(&[], "not json", &[("TRACTI_DEBUG", "1")]);
    assert_eq!((code, out.as_str()), (0, ""));
    assert_eq!(err.lines().count(), 1, "{err}");
}

#[test]
fn a_slow_rex_is_skipped() {
    let env = Env::new();
    env.rex("sleep 5");
    let started = std::time::Instant::now();
    let (code, _, _) = env.hook(&[], &stdin_json("S1", "/x"), &[("REX_BLOCK", "block:abc")]);
    assert_eq!(code, 0);
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    let l = env.launches();
    assert_eq!(l[0].rex_block.as_deref(), Some("block:abc"));
    assert_eq!(l[0].rex_label, None);
}

#[test]
fn warns_the_user_only_when_over_or_close() {
    let env = Env::new();
    let e = env.engine();
    // Nothing allocated: silence.
    let (code, out, _) = env.hook(&[], &stdin_json("S1", "/w/app"), &[]);
    assert_eq!((code, out.as_str()), (0, ""));

    // Comfortable allocations: silence.
    put(&e, NodeId::Project(PROJ.into()), AllocWindow::Weekly, 500.0);
    let acct = NodeId::Account {
        provider: Provider::Claude,
        account_id: "acct-A".into(),
    };
    put(&e, acct.clone(), AllocWindow::Day, 1000.0);
    let (_, out, _) = env.hook(&[], &stdin_json("S1", "/w/app"), &[]);
    assert_eq!(out, "");

    // The project is over: one JSON object with only `systemMessage`.
    put(&e, NodeId::Project(PROJ.into()), AllocWindow::Weekly, 50.0);
    let (code, out, _) = env.hook(&["--tool", "claude"], &stdin_json("S2", "/w/app"), &[]);
    assert_eq!(code, 0);
    assert_eq!(out.lines().count(), 1, "{out}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let obj = v.as_object().unwrap();
    assert_eq!(obj.keys().collect::<Vec<_>>(), ["systemMessage"]);
    let msg = obj["systemMessage"].as_str().unwrap();
    assert!(
        msg.starts_with("tracti: project app is over its weekly limit"),
        "{msg}"
    );
    assert!(msg.contains("$50.00"), "{msg}");

    // Another directory: the project's allocation does not apply, the
    // account's does once it is close.
    put(&e, NodeId::Project(PROJ.into()), AllocWindow::Weekly, 500.0);
    let (_, out, _) = env.hook(&[], &stdin_json("S3", "/w/other"), &[]);
    assert_eq!(out, "");
    put(&e, acct, AllocWindow::Day, 70.0);
    let (_, out, _) = env.hook(&[], &stdin_json("S4", "/w/other"), &[]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let msg = v["systemMessage"].as_str().unwrap();
    assert!(
        msg.starts_with("tracti: claude account acct-A is close to its day limit"),
        "{msg}"
    );

    // Each run still recorded its launch.
    assert_eq!(env.launches().len(), 5);
    // The hook did not write to the database: the launches arrive by scan.
    assert!(
        e.store()
            .launches_of(Provider::Claude, "S1")
            .unwrap()
            .is_empty()
    );
}
