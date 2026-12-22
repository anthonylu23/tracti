//! The CLI must be usable offline and never refresh a remote database.
use std::process::Command;
use tracti_model::{PriceSource, PricingTable};

#[test]
fn pricing_without_polls_is_the_typed_local_api_response() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tracti"));
    cmd.arg("--db")
        .arg(dir.path().join("test.db"))
        .arg("--config")
        .arg(&config)
        .args(["--machine", "box", "pricing", "--json"]);
    std::fs::write(&config, "[pricing]\nauto_refresh = false").unwrap();
    let disabled = cmd.output().unwrap();
    assert!(disabled.status.success(), "{:?}", disabled.stderr);
    let parse = |s: &[u8]| serde_json::from_slice::<Vec<PricingTable>>(s).unwrap();
    let mut expected = parse(&disabled.stdout);
    assert_eq!(expected.len(), 4);
    for t in &mut expected {
        let feed = t.feed.as_mut().unwrap();
        assert!(!feed.auto_refresh);
        assert!(feed.last_attempt.is_none());
        assert!(t.models.iter().all(|m| m.source == PriceSource::Bundled));
        feed.auto_refresh = true;
    }
    std::fs::write(config, "").unwrap();
    let offline = cmd.arg("--no-poll").output().unwrap();
    assert!(offline.status.success());
    assert_eq!(parse(&offline.stdout), expected);
}

#[test]
fn explicit_local_refresh_conflicts_with_remote_and_no_poll_in_either_order() {
    let dir = tempfile::tempdir().unwrap();
    for option in ["--no-poll", "--remote=http://127.0.0.1:1"] {
        for args in [
            [option, "pricing", "--refresh"],
            ["pricing", "--refresh", option],
        ] {
            let out = Command::new(env!("CARGO_BIN_EXE_tracti"))
                .arg("--db")
                .arg(dir.path().join("unused.db"))
                .args(args)
                .output()
                .unwrap();
            assert!(!out.status.success());
            assert!(String::from_utf8_lossy(&out.stderr).contains("pricing --refresh"));
        }
    }
    assert!(!dir.path().join("unused.db").exists());
}

#[test]
fn unpriced_models_are_named_below_the_table() {
    let home = tempfile::tempdir().unwrap();
    let logs = home.path().join(".claude/projects/p");
    std::fs::create_dir_all(&logs).unwrap();
    let line = |id: &str, model: &str| {
        format!(
            r#"{{"type":"assistant","sessionId":"s","timestamp":"2026-12-01T00:00:00Z","requestId":"{id}","message":{{"id":"{id}","model":"{model}","usage":{{"input_tokens":10,"output_tokens":1}}}}}}"#
        )
    };
    let lines = [
        line("1", "claude-next-1"),
        line("2", "claude-next-2"),
        line("3", "claude-next-2"),
        line("4", "claude-opus-5-5"),
    ];
    std::fs::write(logs.join("s.jsonl"), lines.join("\n") + "\n").unwrap();
    for command in ["usage", "efficiency"] {
        let out = Command::new(env!("CARGO_BIN_EXE_tracti"))
            .env_clear()
            .env("HOME", home.path())
            .arg("--db")
            .arg(home.path().join("test.db"))
            .arg("--config")
            .arg(home.path().join("config.toml"))
            .args(["--machine", "box", "--no-poll", command, "--since", "all"])
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(
            text.contains(
                "3 request(s) use models with no known price (claude-next-2, claude-next-1);"
            ),
            "{command}: {text} {:?}",
            out.stderr
        );
    }
}
