#![cfg(target_os = "linux")]
//! A separate process owns every test environment. Only loopback TLS,
//! fake ssh and (unless explicitly requested) synthetic Docker.
use std::process::Command;
#[path = "remote/tls.rs"]
mod tls;

fn run(scenario: &str) {
    let dir = tempfile::tempdir().unwrap();
    let result = Command::new("/usr/bin/python3")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir.path())
        .env("TMPDIR", dir.path())
        .env("FIXTURE_TLS", std::env::current_exe().unwrap())
        .args([
            "-B",
            "tests/remote/fleet.py",
            env!("CARGO_BIN_EXE_tracti"),
            scenario,
        ])
        .arg(dir.path())
        .status()
        .unwrap();
    assert!(result.success());
}

#[test]
fn remote_jobs_and_resumable_transfers() {
    run("fake");
}

#[test]
fn remote_ssh_faults_and_independent_nodes() {
    run("faults");
}

#[test]
fn real_docker_remote_cli() {
    if std::env::var("TRACTI_TEST_DOCKER").as_deref() == Ok("1") {
        run("real");
    }
}

#[test]
fn prewrite_failure_queues_a_fresh_attempt_without_a_duplicate() {
    run("prewrite");
}

#[test]
fn stalled_stops_collections_and_staging_leave_other_nodes_live() {
    run("stalls");
}
#[test]
fn replacing_a_route_discards_stale_inventory_and_staging() {
    run("replace");
}
#[test]
fn ssh_launch_expires_and_fresh_force_probe_preserves_fence() {
    run("deadline");
}

#[test]
fn archive_reuse_secret_logs_and_restart_with_pending_operations() {
    run("restart");
}

#[test]
fn enrollment_and_probe_report_only_classified_diagnostics() {
    run("diagnostics");
}

#[test]
fn tailscale_ssh_advice_follows_the_resolved_destination() {
    run("advice");
}

#[test]
fn remote_table_distinguishes_last_inventory_from_a_live_probe() {
    run("table");
}

#[test]
fn enrollment_publishes_first_inventory_before_periodic_tick() {
    run("first");
}

#[test]
fn incomplete_inspections_keep_last_pending_reason() {
    run("pending");
}
