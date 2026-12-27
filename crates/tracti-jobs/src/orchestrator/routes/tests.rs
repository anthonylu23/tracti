//! Drive real scheduler ticks and SSH pipes with an isolated, scripted peer.
use super::*;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::Command,
    time::{Duration, Instant},
};

struct Fixture {
    scheduler: Orchestrator,
    client: Orchestrator,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.scheduler.shutdown.stop();
    }
}

fn run(test: impl FnOnce(&Fixture)) {
    run_with(|q| q, test)
}

fn run_with(configure: impl FnOnce(Orchestrator) -> Orchestrator, test: impl FnOnce(&Fixture)) {
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = std::env::var_os("TRACTI_SCHEDULER_FIXTURE") else {
        let script = dir.path().join("peer");
        fs::write(
            &script,
            include_str!("../../../tests/common/scheduler_ssh.py"),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            Command::new(std::env::current_exe().unwrap())
                .env("TRACTI_SSH", &script)
                .env("TRACTI_SCHEDULER_FIXTURE", &script)
                .args(["--exact", std::thread::current().name().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        return;
    };
    assert_eq!(std::env::var_os("TRACTI_SSH").unwrap(), path);
    let root = Path::new(&path).parent().unwrap();
    let key = root.join(ssh::KEY);
    fs::write(&key, b"fixture").unwrap();
    fs::set_permissions(key, fs::Permissions::from_mode(0o600)).unwrap();
    let open = || {
        Orchestrator::open(
            root,
            OrchestratorSettings {
                controller_id: "owner".into(),
                max_queued_per_submitter: 16,
                max_running_per_submitter: 8,
                bypass_limit: 1,
                max_launch_refusals: 1,
            },
            BTreeMap::new(),
            Arc::new(chrono::Utc::now),
        )
        .unwrap()
    };
    let mut scheduler = configure(open());
    scheduler.set_local("/bin/false".into(), Arc::default());
    // Seed the enrollment directly. No DNS, key generation or diagnostics.
    scheduler
        .store
        .tx(|db| {
            db.put_node(&JobNode {
                name: "box".into(),
                worker_id: "box".into(),
                ssh: "user@box".into(),
                generation: 1,
                capacity: None,
                reserved: None,
                fence_pending: false,
                command: None,
                probe: None,
                draining: false,
                last_contact: None,
                blocked: None,
            })
        })
        .unwrap();
    test(&Fixture {
        scheduler,
        client: open().serving(),
    });
}

impl Fixture {
    fn submit(&self, key: &str, snapshot: bool) -> JobId {
        self.submit_cpus(key, snapshot, 1)
    }

    fn submit_cpus(&self, key: &str, snapshot: bool, cpus: u32) -> JobId {
        let mut spec = crate::parse_yaml("name: job\nimage: img\nsource: {mode: none}\ncommand: [test]\nresources: {cpus: 1, memory: 1GiB}").unwrap();
        spec.resources.cpus = cpus;
        let artifact = snapshot.then(|| {
            spec.source.mode = SourceMode::Worktree;
            let sha256 = crate::input::sha256(key.as_bytes());
            self.scheduler
                .put_artifact(&ArtifactChunk {
                    bytes: key.as_bytes().to_vec(),
                    sha256: sha256.clone(),
                    offset: 0,
                    last: true,
                })
                .unwrap();
            SourceArtifact {
                sha256,
                git_commit: "test".into(),
                dirty: true,
            }
        });
        self.scheduler
            .submit(&SubmitJob {
                spec,
                artifact,
                idempotency_key: key.into(),
                context: SubmissionContext {
                    transport: None,
                    submitter: "owner".into(),
                    machine: "here".into(),
                    project: "p".into(),
                    tags: vec![],
                    session: None,
                    rex_pane: None,
                },
            })
            .unwrap()
            .id
    }

    fn mark(&self, name: &str) {
        fs::write(self.scheduler.directory.join(name), []).unwrap();
    }

    fn count(&self, name: &str) -> usize {
        fs::read_to_string(self.scheduler.directory.join(name))
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn assert_three_windows(&self, name: &str, prior: usize) {
        let times: Vec<f64> = fs::read_to_string(self.scheduler.directory.join(name))
            .unwrap()
            .lines()
            .map(|t| t.parse().unwrap())
            .collect();
        assert_eq!(times.len(), prior + 3);
        let times = &times[prior..];
        assert!(
            times[1] - times[0] >= 1.0 && times[2] - times[1] >= 2.0,
            "{times:?}"
        );
    }

    fn until(&self, done: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(6);
        while !done() {
            assert!(
                Instant::now() < end,
                "scheduler stalled, {} failed stops, {} uploads, {} offline connections",
                self.count("failed"),
                self.count("uploads"),
                self.count("connections")
            );
            self.scheduler.tick().unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn state(&self, id: JobId) -> JobState {
        self.scheduler.get(id).unwrap().job.state
    }

    fn running(&self) -> [JobId; 4] {
        let jobs = ["one", "two", "three", "four"].map(|key| self.submit(key, false));
        self.until(|| jobs.iter().all(|&job| self.state(job) == JobState::Running));
        jobs
    }

    fn hold_launch(&self) -> JobId {
        let id = self.submit("held", false);
        self.mark(&format!("hold-launch-{}", id.0));
        self.until(|| self.count("held-launches") == 1);
        assert_eq!(self.state(id), JobState::Dispatching);
        id
    }

    fn force_loss(&self, lost: JobId) {
        fs::remove_file(
            self.scheduler
                .directory
                .join(format!("{}.container", lost.0)),
        )
        .unwrap();
        self.until(|| self.state(lost) == JobState::Uncertain);
        // Seed the committed loss directly. There is no network probe here.
        let attempt = self.scheduler.get(lost).unwrap().attempts[0].id;
        self.scheduler
            .finish_resolution(
                attempt,
                &self.scheduler.nodes().unwrap()[0],
                Some(LossEvidence::TransportUnreachable),
                None,
            )
            .unwrap();
    }
}

#[test]
fn a_staged_job_keeps_its_turn_across_refreshes_and_takes_the_freed_capacity() {
    run(|f| {
        let holder = f.submit("holder", false);
        f.until(|| f.state(holder) == JobState::Running);
        let waiting = f.submit_cpus("snapshot", true, 8);
        f.until(|| f.scheduler.get(waiting).unwrap().job.pending == Some(PendingReason::CpuPool));

        // On the very next inventory, count a bypass even during a refresh.
        let first = f.submit("first", false);
        f.until(|| f.state(first) == JobState::Running);
        assert_eq!(f.scheduler.get(waiting).unwrap().job.bypasses, 1);
        let later = f.submit("later", false);
        let before = f.count("inspections");
        f.until(|| f.count("inspections") >= before + 5);
        let blocked = f.scheduler.get(later).unwrap();
        assert_eq!(blocked.job.pending, Some(PendingReason::BypassLimit));
        assert!(blocked.attempts.is_empty());

        for id in [holder, first] {
            f.client.cancel(id).unwrap();
        }
        f.until(|| f.state(waiting) == JobState::Running);
        assert_eq!(
            f.scheduler.nodes().unwrap()[0]
                .reserved
                .as_ref()
                .unwrap()
                .cpus,
            8
        );
        assert!(f.scheduler.get(later).unwrap().attempts.is_empty());
    });
}

#[test]
fn a_failed_refresh_releases_bypass_protection_and_unchanged_success_does_not_wake() {
    use std::os::unix::{io::AsRawFd, net::UnixDatagram};
    run(|f| {
        let holder = f.submit("holder", false);
        f.until(|| {
            f.state(holder) == JobState::Running
                && f.scheduler.remote.deliveries.lock().unwrap().is_empty()
        });
        let waiting = f.submit_cpus("snapshot", true, 8);
        let dir = File::open(&f.scheduler.directory).unwrap();
        let socket =
            UnixDatagram::bind(format!("/proc/self/fd/{}/wake.sock", dir.as_raw_fd())).unwrap();
        socket.set_nonblocking(true).unwrap();
        f.until(|| f.count("refreshes") >= 3);
        assert_eq!(socket.recv(&mut [0]).unwrap(), 0);
        assert_eq!(
            socket.recv(&mut [0]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        f.mark("deny-refresh");
        f.until(|| {
            f.scheduler.get(waiting).unwrap().job.pending == Some(PendingReason::ArtifactMissing)
        });
        let other = f.submit("other", false);
        f.until(|| f.state(other) == JobState::Running);
        assert_eq!(f.scheduler.get(waiting).unwrap().job.bypasses, 0);
    });
}

#[test]
fn a_missing_snapshot_at_launch_invalidates_even_an_overlapping_refresh() {
    run(|f| {
        f.mark("deny-launch");
        let job = f.submit("snapshot", true);
        f.until(|| {
            f.count("refreshes") == 1
                && f.scheduler.get(job).unwrap().job.pending == Some(PendingReason::ArtifactMissing)
        });
        f.mark("release-stale");
        let before = f.count("inspections");
        f.until(|| f.count("inspections") >= before + 5 && f.count("refreshes") >= 2);
        assert_eq!(f.state(job), JobState::Queued);
        assert_eq!(f.scheduler.get(job).unwrap().attempts.len(), 1);
        fs::remove_file(f.scheduler.directory.join("deny-launch")).unwrap();
        fs::remove_file(f.scheduler.directory.join("deny-refresh")).unwrap();
        f.until(|| f.state(job) == JobState::Running);
    });
}

#[test]
fn collect_not_found_backs_off_and_leaves_cleanup_unconfirmed() {
    run(|f| {
        let job = f.submit("cleanup", false);
        f.until(|| f.state(job) == JobState::Running);
        f.client.cancel(job).unwrap();
        f.until(|| f.state(job) == JobState::Cancelled);
        f.mark("collect-not-found");
        // Advance just the retry clock. The peer still answers via real pipes.
        let link = f.scheduler.ssh_link(&f.scheduler.nodes().unwrap()[0]);
        let now = Instant::now();
        for (seconds, expected) in [(0, 1), (1, 2), (2, 2), (3, 3)] {
            *link.retry_time.lock().unwrap() = Some(now + Duration::from_secs(seconds));
            for _ in 0..2 {
                assert!(f.scheduler.remove(job).is_err());
                assert_eq!(f.count("collects"), expected);
            }
        }
        assert_eq!(f.state(job), JobState::Cancelled);
    });
}

#[test]
fn other_stops_complete_across_repeated_stop_failures() {
    run(|f| {
        let [bad, peers @ ..] = f.running();
        f.mark(&format!("refuse-{}", bad.0));
        f.client.cancel(bad).unwrap();
        for (window, peer) in peers.into_iter().enumerate() {
            f.client.cancel(peer).unwrap();
            f.until(|| f.count("failed") > window && f.state(peer) == JobState::Cancelled);
            assert_eq!(f.state(bad), JobState::CancelRequested);
        }
        f.assert_three_windows("failed", 0);
        assert_eq!(
            f.scheduler.nodes().unwrap()[0]
                .reserved
                .as_ref()
                .unwrap()
                .cpus,
            1
        );
    });
}

#[test]
fn image_only_jobs_launch_across_repeated_upload_failures() {
    run(|f| {
        let snapshot = f.submit("broken", true);
        for window in 1..=3 {
            let job = f.submit(&format!("image-{window}"), false);
            f.until(|| f.count("uploads") >= window * 2 && f.state(job) == JobState::Running);
            assert_eq!(f.scheduler.get(job).unwrap().attempts.len(), 1);
            assert!(f.scheduler.get(snapshot).unwrap().attempts.is_empty());
        }
    });
}

#[test]
fn a_fence_waits_only_for_a_stop_on_the_same_attempt() {
    run(|f| {
        let mut work = Maintenance::default();
        let node = &f.scheduler.nodes().unwrap()[0];
        let a = AttemptId {
            job: JobId(1),
            number: 1,
        };
        let b = AttemptId {
            job: JobId(2),
            number: 1,
        };
        let (release, held) = std::sync::mpsc::channel();
        work.pending.add(Action::Stop(a), move |_, _| {
            let _ = held.recv();
            Ok(())
        });
        work.start(&f.scheduler, node).unwrap();
        for id in [a, b] {
            work.pending.add(Action::Fence(id), |_, _| Ok(()));
        }
        work.start(&f.scheduler, node).unwrap();
        assert!(work.active.contains_key(&Action::Fence(b)));
        assert!(!work.active.contains_key(&Action::Fence(a)));
        release.send(()).unwrap();
    });
}

#[test]
fn four_stalled_stops_do_not_hold_up_a_fifth() {
    run(|f| {
        let jobs = ["a", "b", "c", "d", "e", "f"].map(|key| f.submit(key, false));
        f.until(|| jobs.iter().all(|&id| f.state(id) == JobState::Running));
        let [a, b, c, d, good, live] = jobs;
        for id in [a, b, c, d] {
            f.mark(&format!("hold-stop-{}", id.0));
            f.client.cancel(id).unwrap();
        }
        f.until(|| f.count("held-stops") >= 4);
        f.client.cancel(good).unwrap();
        f.until(|| f.state(good) == JobState::Cancelled);
        assert_eq!(f.count("held-stops"), 4);
        assert_eq!(f.state(live), JobState::Running);
        f.mark("release-stops");
        f.until(|| {
            [a, b, c, d]
                .iter()
                .all(|&id| f.state(id) == JobState::Cancelled)
        });
    });
}

#[test]
fn two_held_uploads_leave_cancellation_free_and_the_rest_wait() {
    run(|f| {
        let job = f.submit("running", false);
        f.until(|| f.state(job) == JobState::Running);
        f.mark("hold-uploads");
        let archives = ["a", "b", "c", "d"].map(|key| f.submit(key, true));
        f.until(|| f.count("held-uploads") >= 2);
        f.client.cancel(job).unwrap();
        f.until(|| f.state(job) == JobState::Cancelled || f.count("held-uploads") > 2);
        assert_eq!(f.count("held-uploads"), 2);
        assert_eq!(f.state(job), JobState::Cancelled);
        f.mark("release-uploads");
        f.until(|| archives.iter().all(|&id| f.state(id) == JobState::Running));
    });
}

#[test]
fn two_held_collections_leave_staging_and_cancellation_free() {
    run_with(
        |q| q.with_retention(0),
        |f| {
            let [a, b, c, live] = f.running();
            f.mark("hold-collects");
            for id in [a, b, c] {
                f.client.cancel(id).unwrap();
            }
            f.until(|| {
                f.count("held-collects") >= 2
                    && [a, b, c]
                        .iter()
                        .all(|&id| f.state(id) == JobState::Cancelled)
            });
            let snapshot = f.submit("snapshot", true);
            f.until(|| f.state(snapshot) == JobState::Running);
            f.client.cancel(live).unwrap();
            f.until(|| f.state(live) == JobState::Cancelled);
            assert_eq!(f.count("collects"), 2);
            f.mark("release-collects");
            f.until(|| {
                [a, b, c, live]
                    .iter()
                    .all(|&id| f.scheduler.get(id).unwrap().collection == Collection::Collected)
            });
        },
    );
}

#[test]
fn a_stalled_upload_does_not_hold_up_inventory_or_other_transfers() {
    run(|f| {
        f.mark("stall");
        f.submit("broken", true);
        f.until(|| f.count("uploads") == 1);
        let image = f.submit("image", false);
        let other = f.submit("other", true);
        f.until(|| f.state(image) == JobState::Running && f.state(other) == JobState::Running);
        assert_eq!(f.count("uploads"), 1);
    });
}

#[test]
fn a_healthy_link_costs_one_connection_per_inspection_after_the_first_check() {
    run(|f| {
        let node = &f.scheduler.nodes().unwrap()[0];
        let inspect = || {
            let sample = f.scheduler.sample_node(node, false).unwrap().unwrap();
            assert!(sample.inventory.is_ok());
        };
        for pass in 1..=5 {
            inspect();
            assert_eq!(f.count("inspections"), pass);
            assert_eq!(f.count("opened"), pass + 1);
        }

        // A refusal still proves the agent replied. A lost exchange needs a
        // fresh check, even if it concerned a different operation.
        let check = |name: &[u8]| {
            f.scheduler
                .call(
                    node,
                    AgentCommand::HasArtifact {
                        sha256: crate::input::sha256(name),
                    },
                )
                .unwrap_err()
        };
        f.mark("deny-refresh");
        assert_eq!(check(b"refused"), PendingReason::ArtifactMissing);
        let before = f.count("opened");
        inspect();
        assert_eq!(f.count("opened") - before, 1);
        f.mark("down");
        assert_eq!(check(b"lost"), PendingReason::Unreachable);
        fs::remove_file(f.scheduler.directory.join("down")).unwrap();
        let before = f.count("opened");
        inspect();
        assert_eq!(f.count("opened") - before, 2);
        inspect();
        assert_eq!(f.count("opened") - before, 3);
    });
}

#[test]
fn an_offline_worker_costs_one_connection_per_retry_window() {
    run(|f| {
        let jobs = f.running();
        f.mark("down");
        let before = f.count("opened");
        f.until(|| f.state(jobs[0]) == JobState::Uncertain);
        for id in jobs {
            f.client.cancel(id).unwrap();
        }
        f.until(|| f.count("connections") >= 4);
        // The first route check can start before we observe Uncertain.
        // Skip the lost exchange when checking the three retry windows.
        f.assert_three_windows("connections", 1);
        assert_eq!(f.count("opened") - before, 4);
        assert!(
            jobs.iter()
                .all(|&job| f.state(job) == JobState::CancelRequested)
        );
    });
}

#[test]
fn removing_queued_jobs_during_ssh_inspection_does_not_delay_exits() {
    run(|f| {
        let [job, ..] = f.running();
        let path = f.scheduler.directory.join("1.container");
        let mut row: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        row["exit"] = serde_json::json!({
            "code": 0, "oom": false, "finished_at": "2026-12-20T00:00:01Z"
        });
        fs::write(path, serde_json::to_vec(&row).unwrap()).unwrap();
        f.mark("pause-replies");
        f.until(|| f.count("sampled") == 1);
        for key in ["cancel-a", "cancel-b"] {
            let other = f.submit(key, false);
            f.client.cancel(other).unwrap();
            f.client.remove(other).unwrap();
            f.scheduler.tick().unwrap();
        }
        f.mark("reply-1");
        // No subsequent sample can supply the exit.
        f.until(|| f.count("sampled") == 2);
        assert_eq!(f.state(job), JobState::Succeeded);
        assert_eq!(
            f.scheduler.nodes().unwrap()[0]
                .reserved
                .as_ref()
                .unwrap()
                .cpus,
            3
        );
    });
}

#[test]
fn a_held_launch_pauses_inspection_but_allows_other_stops_and_collection() {
    run_with(
        |q| q.with_retention(0),
        |f| {
            let other = f.submit("other", false);
            f.until(|| f.state(other) == JobState::Running);
            let held = f.hold_launch();
            let before = f.count("inspections");
            f.client.cancel(other).unwrap();
            f.until(|| f.scheduler.get(other).unwrap().collection == Collection::Collected);
            assert_eq!(f.state(other), JobState::Cancelled);
            assert_eq!(f.state(held), JobState::Dispatching);
            assert_eq!(f.count("inspections"), before);
            f.mark("release-launches");
            f.until(|| f.state(held) == JobState::Running);
            assert_eq!(f.scheduler.get(held).unwrap().attempts.len(), 1);
        },
    );
}

#[test]
fn cancellation_fences_its_own_held_launch_and_frees_capacity() {
    run(|f| {
        let held = f.hold_launch();
        assert_eq!(
            f.client.cancel(held).unwrap().state,
            JobState::CancelRequested
        );
        f.until(|| f.state(held) == JobState::Cancelled);
        assert_eq!(f.count("late-refusals"), 0);
        f.mark("release-launches");
        f.until(|| {
            f.count("late-refusals") == 1
                && f.scheduler.remote.deliveries.lock().unwrap().is_empty()
        });
        let row = f.scheduler.get(held).unwrap();
        assert_eq!(row.job.state, JobState::Cancelled);
        assert_eq!(row.attempts.len(), 1);
        assert_eq!(row.attempts[0].state, AttemptState::Cancelled);
        assert!(
            !f.scheduler
                .directory
                .join(format!("{}.container", held.0))
                .exists()
        );
        let node = f.scheduler.nodes().unwrap().pop().unwrap();
        assert_eq!(node.reserved.unwrap().cpus, 0);
        let next = f.submit_cpus("next", false, 8);
        f.until(|| f.state(next) == JobState::Running);
        assert_eq!(
            f.scheduler.get(next).unwrap().attempts[0].worker_id,
            node.worker_id
        );
    });
}

#[test]
fn cancelling_the_first_launch_still_lets_the_second_job_in_the_batch_run() {
    run(|f| {
        let reserved = || f.scheduler.nodes().unwrap()[0].reserved.clone().unwrap();
        let first = f.submit("first", false);
        let second = f.submit("second", false);
        f.mark(&format!("hold-launch-{}", first.0));
        f.until(|| f.count("held-launches") == 1);
        let batch = f.scheduler.remote.deliveries.lock().unwrap()["box"]
            .ids
            .clone();
        assert_eq!(
            batch.iter().map(|id| id.job).collect::<Vec<_>>(),
            [first, second]
        );
        assert_eq!(f.state(second), JobState::Dispatching);

        f.client.cancel(first).unwrap();
        f.until(|| f.state(first) == JobState::Cancelled);
        assert_eq!(f.state(second), JobState::Dispatching);
        f.mark("release-launches");
        f.until(|| f.state(second) == JobState::Running);
        assert_eq!(f.count("late-refusals"), 1);
        assert_eq!(reserved().cpus, 1);

        f.client.cancel(second).unwrap();
        f.until(|| f.state(second) == JobState::Cancelled);
        for id in [first, second] {
            let attempts = f.scheduler.get(id).unwrap().attempts;
            assert_eq!(f.state(id), JobState::Cancelled);
            assert_eq!(attempts.last().unwrap().state, AttemptState::Cancelled);
            assert!(attempts.iter().all(|a| a.state != AttemptState::Uncertain));
        }
        assert_eq!(
            reserved(),
            Reservation {
                cpus: 0,
                memory: 0,
                devices: vec![]
            }
        );
    });
}

#[test]
fn a_lost_route_during_delivery_retries_stops_without_reconciling_the_launch() {
    run(|f| {
        let other = f.submit("other", false);
        f.until(|| f.state(other) == JobState::Running);
        let held = f.hold_launch();
        f.mark("down");
        let node = &f.scheduler.nodes().unwrap()[0];
        let probe = AgentCommand::HasArtifact {
            sha256: crate::input::sha256(b"lost"),
        };
        assert_eq!(
            f.scheduler.call(node, probe),
            Err(PendingReason::Unreachable)
        );
        f.client.cancel(other).unwrap();
        f.until(|| {
            f.scheduler.get(other).unwrap().attempts[0].state == AttemptState::Uncertain
                && f.scheduler.remote.inspections.lock().unwrap().is_empty()
        });
        assert_eq!(f.state(held), JobState::Dispatching);
    });
}

#[test]
fn pending_cancellation_does_not_wait_for_a_stalled_inspection() {
    run(|f| {
        let [_, good, ..] = f.running();
        f.mark("hold-inventory");
        f.until(|| f.count("inspecting") == 1);
        f.client.cancel(good).unwrap();
        f.until(|| f.state(good) == JobState::Cancelled);
        assert_eq!(f.count("inspecting"), 1);
    });
}

#[test]
fn a_pending_forced_fence_blocks_placement_but_not_other_observations() {
    run(|f| {
        let [lost, live, cancel, ..] = f.running();
        f.force_loss(lost);
        let waiting = f.submit("waiting", false);
        f.until(|| f.count("fencing") == 1);
        f.client.cancel(cancel).unwrap();
        f.until(|| f.state(cancel) == JobState::Cancelled);
        assert_eq!(f.state(live), JobState::Running);
        assert_eq!(f.state(waiting), JobState::Queued);
        assert_eq!(f.count("fencing"), 1);
    });
}

#[test]
fn a_live_forced_loss_blocks_placement_without_disrupting_running_jobs() {
    run(|f| {
        let [lost, live, ..] = f.running();
        let path = f.scheduler.directory.join("1.container");
        let row = fs::read(&path).unwrap();
        f.force_loss(lost);
        fs::write(&path, row).unwrap();

        let waiting = f.submit("waiting", false);
        f.until(|| {
            f.count("fencing") == 1
                && f.scheduler.get(waiting).unwrap().job.pending
                    == Some(PendingReason::InventoryConflict)
        });
        assert_eq!(f.state(live), JobState::Running);
        assert!(f.scheduler.get(waiting).unwrap().attempts.is_empty());

        // A duplicate of the pending attempt still invalidates the sample.
        let duplicate = f.scheduler.directory.join("duplicate.container");
        fs::hard_link(&path, &duplicate).unwrap();
        f.until(|| f.state(live) == JobState::Uncertain);
        fs::remove_file(duplicate).unwrap();
        fs::remove_file(path).unwrap();
        f.mark("confirm-fence");
        f.until(|| f.state(waiting) == JobState::Running);
        assert_eq!(f.state(live), JobState::Running);
    });
}

#[test]
fn placement_waits_for_an_inspection_started_after_fence_confirmation() {
    inspect_across_fence(false);
}

#[test]
fn a_live_row_observed_before_confirmation_does_not_rearm_the_fence() {
    inspect_across_fence(true);
}

fn inspect_across_fence(live: bool) {
    run(|f| {
        let [lost, ..] = f.running();
        let path = f.scheduler.directory.join("1.container");
        let row = fs::read(&path).unwrap();
        f.force_loss(lost);
        f.until(|| f.count("fencing") == 1);
        if live {
            fs::write(&path, row).unwrap();
        }
        f.mark("pause-replies");
        f.until(|| f.count("sampled") == 1);
        let waiting = f.submit("waiting", false);
        if live {
            fs::remove_file(path).unwrap();
        }
        f.mark("confirm-fence");
        f.until(|| !f.scheduler.get(lost).unwrap().attempts[0].fence_pending);
        f.mark("reply-1");
        f.until(|| f.count("sampled") == 2);
        assert_eq!(f.state(waiting), JobState::Queued);
        assert!(f.scheduler.get(waiting).unwrap().attempts.is_empty());
        f.mark("reply-2");
        f.until(|| f.state(waiting) == JobState::Running);
        assert_eq!(f.count("fencing"), 1);
    });
}
