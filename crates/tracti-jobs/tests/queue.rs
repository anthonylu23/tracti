mod common;
use common::*;
use tracti_jobs::FakeWorker as TestWorker;

include!("common/queue.rs");

fn gpu_worker() -> Arc<FakeWorker> {
    Arc::new(FakeWorker::new(
        WorkerPolicy {
            enabled: true,
            pool: ResourcePool {
                cpus: 4,
                memory: 16 << 30,
            },
            allowed_images: ["img".into()].into(),
            gpu_devices: ["GPU-A".into(), "GPU-B".into()].into(),
            ..Default::default()
        },
        gpu_evidence(24 << 30),
        clock(),
    ))
}

#[test]
fn freeing_a_held_device_after_inspection_does_not_move_the_reservation() {
    let dir = tempdir().unwrap();
    let w = gpu_worker();
    let gate = Arc::new(Snapshot {
        w: w.clone(),
        armed: false.into(),
        ready: Barrier::new(2),
        resume: Barrier::new(2),
    });
    let q = Arc::new(open(&dir, gate.clone(), settings()));
    q.add_node(&node("node")).unwrap();
    let a = q.submit(&gpu_request("a", 1)).unwrap().id;
    q.tick().unwrap();
    assert_eq!(q.get(a).unwrap().attempts[0].reservation.devices, ["GPU-A"]);
    let b = q.submit(&gpu_request("b", 1)).unwrap().id;
    gate.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let ticking = q.clone();
    let task = thread::spawn(move || ticking.tick().unwrap());
    gate.ready.wait();
    w.finish(attempt(a), 0);
    gate.resume.wait();
    task.join().unwrap();
    let detail = q.get(b).unwrap();
    assert_eq!(detail.attempts[0].reservation.devices, ["GPU-B"]);
    assert_eq!(detail.job.state, JobState::Running);
    assert_eq!(w.starts(), 2);
}

#[test]
fn capacity_beats_later_draining_or_offline_node() {
    let dir = tempdir().unwrap();
    let a = gpu_worker();
    let z = worker();
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        [
            ("a".into(), a.clone() as Arc<dyn Worker>),
            ("z".into(), z.clone() as Arc<dyn Worker>),
        ]
        .into(),
        clock(),
    )
    .unwrap();
    q.add_node(&node("a")).unwrap();
    q.add_node(&node("z")).unwrap();
    q.drain("z").unwrap();
    q.submit(&gpu_request("a", 2)).unwrap();
    q.tick().unwrap();
    let next = gpu_request("b", 1);
    assert_eq!(q.plan(&next).unwrap().pending, Some(PendingReason::GpuBusy));
    q.resume("z").unwrap();
    z.set_online(false);
    let id = q.submit(&next).unwrap().id;
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().job.pending, Some(PendingReason::GpuBusy));
}

#[test]
fn minimum_vram_is_recoverable_when_holders_finish() {
    let dir = tempdir().unwrap();
    let w = gpu_worker();
    let q = open(&dir, w.clone(), settings());
    q.add_node(&node("node")).unwrap();
    let holder = q.submit(&gpu_request("holder", 2)).unwrap().id;
    q.tick().unwrap();
    w.set_evidence(gpu_evidence(4 << 30));
    let mut big = gpu_request("large", 2);
    big.spec.resources.min_free_vram = 16 << 30;
    let waiting = q.submit(&big).unwrap().id;
    q.submit(&request("bypass")).unwrap();
    let small = q.submit(&request("small")).unwrap().id;
    q.tick().unwrap();
    assert_eq!(q.get(waiting).unwrap().job.bypasses, 1);
    assert_eq!(
        q.get(small).unwrap().job.pending,
        Some(PendingReason::BypassLimit)
    );
    w.finish(attempt(holder), 0);
    w.set_evidence(gpu_evidence(24 << 30));
    q.tick().unwrap();
    assert_eq!(q.get(waiting).unwrap().job.state, JobState::Running);
}

#[test]
fn worker_checks_each_reserved_uuid_and_enforces_exclusivity() {
    let w = gpu_worker();
    let call = |command| {
        w.call(AgentRequest {
            protocol: JOBS_AGENT_PROTOCOL,
            controller_id: "owner".into(),
            request_id: 1,
            worker_id: Some(w.worker_id()),
            command,
        })
        .unwrap()
        .reply
    };
    call(AgentCommand::Enroll);
    let launch = |id, devices: Vec<String>| {
        let req = gpu_request("gpu", devices.len() as u32);
        call(AgentCommand::Launch(Box::new(Launch {
            attempt: attempt(JobId(id)),
            resolved: resolve(&req).unwrap(),
            reservation: Reservation {
                cpus: 1,
                memory: 4 << 30,
                devices,
            },
        })))
    };
    let policy = AgentReply::Refused(PendingReason::Policy);
    assert_eq!(launch(1, vec!["GPU-X".into()]), policy);
    assert_eq!(launch(2, vec!["GPU-B".into(), "GPU-B".into()]), policy);
    let mut evidence = gpu_evidence(16 << 30);
    evidence.devices[1].outside_cuda = None;
    w.set_evidence(evidence);
    assert_eq!(
        launch(3, vec!["GPU-B".into()]),
        AgentReply::Refused(PendingReason::GpuEvidence)
    );
    w.set_evidence(gpu_evidence(16 << 30));
    assert!(matches!(
        launch(4, vec!["GPU-B".into(), "GPU-A".into()]),
        AgentReply::Launched { .. }
    ));
    assert_eq!(
        launch(5, vec!["GPU-A".into()]),
        AgentReply::Refused(PendingReason::GpuBusy)
    );
    assert_eq!(w.starts(), 1);
}

#[test]
fn impossible_vram_floor_never_blocks_cpu_work() {
    let dir = tempdir().unwrap();
    let w = gpu_worker();
    let q = open(&dir, w.clone(), settings());
    q.add_node(&node("node")).unwrap();
    q.submit(&gpu_request("holder", 2)).unwrap();
    q.tick().unwrap();
    let mut data = gpu_evidence(4 << 30);
    for device in &mut data.devices {
        device.total_vram = Some(8 << 30);
    }
    w.set_evidence(data);
    let mut impossible = gpu_request("large", 1);
    impossible.spec.resources.min_free_vram = 16 << 30;
    let id = q.submit(&impossible).unwrap().id;
    q.submit(&request("one")).unwrap();
    let other = q.submit(&request("two")).unwrap().id;
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().job.bypasses, 0);
    assert_eq!(
        q.get(id).unwrap().job.pending,
        Some(PendingReason::NoEligibleNode)
    );
    assert_eq!(q.get(other).unwrap().job.state, JobState::Running);
}

#[test]
fn cpu_only_pressure_does_not_hide_missing_gpu_evidence() {
    let dir = tempdir().unwrap();
    let cpu = worker();
    cpu.set_evidence(AdmissionEvidence {
        free_memory: 0,
        pressured: true,
        devices: vec![],
    });
    let gpu = gpu_worker();
    gpu.set_evidence(AdmissionEvidence {
        free_memory: 18 << 30,
        pressured: false,
        devices: vec![],
    });
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        [
            ("a".into(), cpu as Arc<dyn Worker>),
            ("b".into(), gpu as Arc<dyn Worker>),
        ]
        .into(),
        clock(),
    )
    .unwrap();
    for n in ["a", "b"] {
        q.add_node(&node(n)).unwrap();
    }
    let req = gpu_request("gpu", 1);
    assert_eq!(
        q.plan(&req).unwrap().pending,
        Some(PendingReason::GpuEvidence)
    );
    let id = q.submit(&req).unwrap().id;
    q.tick().unwrap();
    assert_eq!(
        q.get(id).unwrap().job.pending,
        Some(PendingReason::GpuEvidence)
    );
}

#[test]
fn oversized_device_in_hello_is_a_protocol_error() {
    let dir = tempdir().unwrap();
    let uuid = "a".repeat(MAX_FRAME_BYTES / 2 - 1024);
    let mut evidence = gpu_evidence(1 << 30);
    evidence.devices.truncate(1);
    evidence.devices[0].uuid = uuid.clone();
    let w = Arc::new(FakeWorker::new(
        WorkerPolicy {
            enabled: true,
            pool: ResourcePool {
                cpus: 1,
                memory: 8 << 30,
            },
            allowed_images: ["img".into()].into(),
            gpu_devices: [uuid].into(),
            ..Default::default()
        },
        evidence,
        clock(),
    ));
    let q = open(
        &dir,
        w.clone(),
        OrchestratorSettings {
            controller_id: "\u{1}".repeat(1024),
            ..settings()
        },
    );
    let error = q.add_node(&node("node")).unwrap_err();
    assert!(error.message.contains("protocol"));
    assert!(q.nodes().unwrap().is_empty());
    assert_eq!(w.starts(), 0);
}

#[test]
fn impossible_free_vram_never_grants_bypass_protection() {
    let dir = tempdir().unwrap();
    let w = gpu_worker();
    let q = open(&dir, w.clone(), settings());
    q.add_node(&node("node")).unwrap();
    q.submit(&gpu_request("holder", 2)).unwrap();
    q.tick().unwrap();
    let mut live = gpu_evidence(9 << 30);
    for d in &mut live.devices {
        d.total_vram = Some(8 << 30);
    }
    w.set_evidence(live);
    let mut gpu = gpu_request("waiting", 1);
    gpu.spec.resources.min_free_vram = 8 << 30;
    let waiting = q.submit(&gpu).unwrap().id;
    q.submit(&request("first")).unwrap();
    let cpu = q.submit(&request("second")).unwrap().id;
    q.tick().unwrap();
    let job = q.get(waiting).unwrap().job;
    assert_eq!(job.pending, Some(PendingReason::GpuEvidence));
    assert_eq!(job.bypasses, 0);
    assert_eq!(q.get(cpu).unwrap().job.state, JobState::Running);
}

#[test]
fn oversized_advertisements_cannot_charge_a_batch_or_hide_another_node() {
    struct Oversized(Arc<FakeWorker>, u8);
    impl Worker for Oversized {
        fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
            let mut response = self.0.call(req)?;
            if let AgentReply::Inventory(inv) = &mut response.reply {
                let uuid = "D".repeat(129);
                if self.1 == 2 {
                    inv.evidence.devices[0].name = Some(uuid);
                } else if self.1 == 1 {
                    inv.capabilities.gpu_devices.insert(uuid);
                } else {
                    inv.evidence.devices[0].uuid = uuid;
                }
            }
            Ok(response)
        }
    }
    for in_caps in 0..3 {
        let dir = tempdir().unwrap();
        let bad = gpu_worker();
        let good = gpu_worker();
        let q = Orchestrator::open(
            dir.path(),
            settings(),
            [
                (
                    "a".into(),
                    Arc::new(Oversized(bad.clone(), in_caps)) as Arc<dyn Worker>,
                ),
                ("z".into(), good.clone() as Arc<dyn Worker>),
            ]
            .into(),
            clock(),
        )
        .unwrap();
        q.add_node(&node("a")).unwrap();
        q.add_node(&node("z")).unwrap();
        let mut req = gpu_request("large", 1);
        req.spec
            .command
            .push("x".repeat(MAX_FRAME_BYTES / 2 - 1024));
        assert_eq!(q.plan(&req).unwrap().candidates, ["z"]);
        let gpu = q.submit(&req).unwrap().id;
        let cpu = q.submit(&request("small")).unwrap().id;
        q.tick().unwrap();
        assert_eq!(
            q.nodes().unwrap()[0].blocked,
            Some(PendingReason::ProtocolMismatch)
        );
        for id in [gpu, cpu] {
            let detail = q.get(id).unwrap();
            assert_eq!(detail.attempts.len(), 1);
            assert_eq!(detail.attempts[0].node, "z");
            assert_eq!(detail.job.state, JobState::Running);
            assert_eq!(detail.job.bypasses, 0);
        }
        assert_eq!((bad.starts(), good.starts()), (0, 2));
    }
}
#[test]
fn bounded_device_list_and_large_spec_fit_the_launch_frame() {
    let dir = tempdir().unwrap();
    let mut live = gpu_evidence(1 << 30);
    let mut device = live.devices[0].clone();
    live.devices = (0..MAX_GPU_DEVICES)
        .map(|n| {
            device.uuid = format!("{}{n:03}", "\u{1}".repeat(MAX_IDENTIFIER_BYTES - 3));
            device.clone()
        })
        .collect();
    let w = Arc::new(FakeWorker::new(
        WorkerPolicy {
            enabled: true,
            pool: ResourcePool {
                cpus: 1,
                memory: 8 << 30,
            },
            allowed_images: ["img".into()].into(),
            gpu_devices: live.devices.iter().map(|d| d.uuid.clone()).collect(),
            ..Default::default()
        },
        live,
        clock(),
    ));
    let q = open(
        &dir,
        w.clone(),
        OrchestratorSettings {
            controller_id: "\u{1}".repeat(1024),
            ..settings()
        },
    );
    q.add_node(&node("node")).unwrap();
    let mut req = gpu_request("large", MAX_GPU_DEVICES as u32);
    req.spec
        .command
        .push("x".repeat(MAX_FRAME_BYTES / 2 - 1024));
    let id = q.submit(&req).unwrap().id;
    q.tick().unwrap();
    assert_eq!(q.get(id).unwrap().job.state, JobState::Running);
    assert_eq!(w.starts(), 1);
}

#[test]
fn serving_intents_survive_reopen_and_keep_reservations() {
    let (dir, w, q) = setup();
    let q = q.serving();
    let a = q.submit(&request("a")).unwrap().id;
    q.tick().unwrap();
    assert_eq!(q.cancel(a).unwrap().state, JobState::CancelRequested);
    let original = q.get(a).unwrap();
    q.cancel(a).unwrap();
    assert_eq!(q.get(a).unwrap(), original);
    drop(q);
    let q = open(&dir, w.clone(), settings()).with_retention(3600);
    q.tick().unwrap();
    assert_eq!(q.get(a).unwrap().job.state, JobState::Cancelled);
    w.next_launch(LaunchFault::LoseAfter);
    let b = q.submit(&request("b")).unwrap().id;
    q.tick().unwrap();
    drop(q);
    let client = open(&dir, w.clone(), settings()).serving();
    client.remove(a).unwrap();
    assert!(client.get(a).unwrap().removal_requested);
    assert_eq!(
        client.resolve_lost(attempt(b)).unwrap().state,
        JobState::Uncertain
    );
    assert_eq!(
        client.get(b).unwrap().resolution_requested,
        Some(attempt(b))
    );
    assert!(client.remove_node("node").is_err());
    drop(client);
    let q = open(&dir, w, settings()).with_retention(3600);
    q.tick().unwrap();
    assert_eq!(q.get(a).unwrap_err().kind, ApiErrorKind::NotFound);
    assert_eq!(q.get(b).unwrap().job.state, JobState::ManuallyLost);
    assert_eq!(q.get(b).unwrap().resolution_requested, None);
}

#[test]
fn historical_principals_conflicting_keys_and_tombstones_share_owner_limits() {
    let (dir, w, q) = setup();
    let submit = |key: &str, user: &str| {
        let mut r = request(key);
        r.context.submitter = user.into();
        q.submit(&r).unwrap().id
    };
    let running = submit("running", "former-login");
    q.tick().unwrap();
    let gone = submit("gone", "former-login");
    q.cancel(gone).unwrap();
    q.remove(gone).unwrap();
    let clash = submit("clash", "former-login");
    q.cancel(clash).unwrap();
    q.remove(clash).unwrap();
    let next = submit("clash", "another-login");
    drop(q);
    let q = open(
        &dir,
        w,
        OrchestratorSettings {
            max_running_per_submitter: 1,
            max_queued_per_submitter: 1,
            ..settings()
        },
    )
    .serving();
    assert_eq!(q.submit(&request("running")).unwrap().id, running);
    for (key, reason) in [
        ("gone", "removed"),
        ("clash", "ambiguous"),
        ("other", "queue limit"),
    ] {
        assert!(
            q.preflight(&request(key))
                .unwrap_err()
                .message
                .contains(reason)
        );
    }
    q.tick().unwrap();
    assert_eq!(
        q.get(next).unwrap().job.pending,
        Some(PendingReason::SubmitterLimit)
    );
}

#[test]
fn board_inventory_tail_and_filters_are_queue_reads() {
    let dir = tempdir().unwrap();
    let w = gpu_worker();
    let q = open(&dir, w.clone(), settings()).serving();
    q.add_node(&node("node")).unwrap();
    assert!(q.nodes().unwrap()[0].capacity.is_none());
    let first = q.submit(&gpu_request("one", 1)).unwrap().id;
    let second = q.submit(&request("two")).unwrap().id;
    q.tick().unwrap();
    w.set_logs(attempt(first), b"0123456789".to_vec());
    let part = q
        .logs(
            first,
            &LogQuery {
                attempt: 1,
                offset: 2,
                limit: 2,
            },
        )
        .unwrap();
    assert_eq!(part.total, Some(10));
    assert_eq!(part.bytes, b"23");
    let tail = q
        .logs(
            first,
            &LogQuery {
                attempt: 1,
                offset: part.total.unwrap() - 3,
                limit: 3,
            },
        )
        .unwrap();
    assert_eq!(tail.bytes, b"789");
    w.set_online(false);
    let node = &q.nodes().unwrap()[0];
    let cached = node.probe.as_ref().unwrap();
    assert_eq!(
        cached.observed_at.unwrap().timestamp_millis(),
        node.last_contact.unwrap().timestamp_millis()
    );
    assert!(cached.reachable && cached.enabled == Some(true));
    assert_eq!(
        open(&dir, w.clone(), settings()).nodes().unwrap()[0]
            .probe
            .as_ref(),
        Some(cached)
    );
    let cap = node.capacity.as_ref().unwrap();
    assert_eq!((cap.cpus, cap.memory, cap.gpus.len()), (4, 16 << 30, 2));
    assert!(cap.gpus.iter().all(|gpu| gpu.in_pool));
    assert_eq!(cap.gpus[0].name.as_deref(), Some("Synthetic GPU"));
    let held = node.reserved.as_ref().unwrap();
    assert_eq!(
        (held.cpus, held.memory, held.devices.len()),
        (2, 8 << 30, 1)
    );
    assert!(!node.fence_pending);
    q.cancel(second).unwrap();
    let jobs = q
        .list_filtered(&JobListQuery {
            newest_first: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(jobs[0].id, second);
    assert!(jobs[0].summary.as_ref().unwrap().cancel_requested);
    assert_eq!(
        jobs[1].summary.as_ref().unwrap().last_attempt,
        q.get(first).unwrap().attempts.pop()
    );
    w.set_online(true);
    w.finish(attempt(first), 17);
    q.tick().unwrap();
    let failed = q
        .list_filtered(&JobListQuery {
            states: vec![JobState::Failed],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(failed.len(), 1);
    let end = failed[0].summary.as_ref().unwrap();
    assert_eq!(
        end.last_attempt
            .as_ref()
            .unwrap()
            .exit
            .as_ref()
            .unwrap()
            .code,
        17
    );
    assert!(end.finished_at.is_some());
    q.remove(first).unwrap();
    assert!(
        q.list().unwrap()[0]
            .summary
            .as_ref()
            .unwrap()
            .removal_requested
    );
    let latest = q
        .list_filtered(&JobListQuery {
            finished_limit: Some(1),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].id, second);
    assert!(
        q.list_filtered(&JobListQuery {
            finished_limit: Some(0),
            ..Default::default()
        })
        .unwrap()
        .is_empty()
    );
    drop(q);
    assert_eq!(
        open(&dir, w, settings()).nodes().unwrap()[0]
            .capacity
            .as_ref(),
        Some(cap)
    );
}
#[test]
fn stats_split_confirmed_intervals_and_survive_cleanup_and_restart() {
    use std::sync::atomic::{AtomicI64, Ordering};
    let ms = Arc::new(AtomicI64::new(0));
    let at = |n| chrono::DateTime::from_timestamp_millis(1_800_000_000_000 + n).unwrap();
    let time: Clock = {
        let ms = ms.clone();
        Arc::new(move || at(ms.load(Ordering::SeqCst)))
    };
    let dir = tempdir().unwrap();
    let w = Arc::new(FakeWorker::new(
        WorkerPolicy {
            enabled: true,
            pool: ResourcePool {
                cpus: 4,
                memory: 16 << 30,
            },
            allowed_images: ["img".into()].into(),
            gpu_devices: ["GPU-A".into(), "GPU-B".into()].into(),
            ..Default::default()
        },
        gpu_evidence(24 << 30),
        time.clone(),
    ));
    let reopen = || {
        Orchestrator::open(
            dir.path(),
            settings(),
            [("node".into(), w.clone() as Arc<dyn Worker>)].into(),
            time.clone(),
        )
        .unwrap()
        .with_retention(0)
    };
    let q = reopen();
    q.add_node(&node("node")).unwrap();
    let mut r = gpu_request("session-key-private", 1);
    r.spec.project = Some("real-project".into());
    r.spec.name = "name-private".into();
    r.spec.command = vec!["command-private".into()];
    r.spec.resources.cpus = 2;
    let a = q.submit(&r).unwrap().id;
    ms.store(10_000, Ordering::SeqCst);
    q.tick().unwrap();
    ms.store(3_610_000, Ordering::SeqCst);
    let stats = q.stats(&JobStatsQuery::default()).unwrap();
    let totals = &stats.projects["real-project"];
    assert_eq!(totals.jobs[&JobState::Running], 1);
    assert_eq!(totals.attempts[&AttemptState::Running], 1);
    assert_eq!(totals.queue_wait_ms, 10000);
    assert_eq!(
        (totals.core_hours, totals.memory_gib_hours, totals.gpu_hours),
        (2., 4., 1.)
    );
    assert_eq!(totals, &stats.nodes["node"]);
    let left = q
        .stats(&JobStatsQuery {
            since: None,
            until: Some(at(910_000)),
        })
        .unwrap();
    let right = q
        .stats(&JobStatsQuery {
            since: Some(at(910_000)),
            until: None,
        })
        .unwrap();
    assert_eq!(
        left.nodes["node"].core_ms + right.nodes["node"].core_ms,
        totals.core_ms
    );
    w.finish(attempt(a), 0);
    q.tick().unwrap();
    let range = JobStatsQuery {
        since: Some(at(910_000)),
        until: Some(at(2_710_000)),
    };
    let slice = q.stats(&range).unwrap();
    let part = &slice.nodes["node"];
    assert_eq!(
        (part.core_hours, part.memory_gib_hours, part.gpu_hours),
        (1., 2., 0.5)
    );
    assert_eq!(part.queue_wait_ms, 0);
    assert_eq!(part.attempts[&AttemptState::Succeeded], 1);
    assert_eq!(part.memory_byte_ms, (4u128 << 30) * 1_800_000);
    let full = q.stats(&JobStatsQuery::default()).unwrap();
    q.tick().unwrap();
    q.tick().unwrap();
    assert_eq!(q.stats(&JobStatsQuery::default()).unwrap(), full);
    assert_eq!(q.get(a).unwrap().collection, Collection::Collected);
    q.remove(a).unwrap();
    drop(q);
    let q = reopen();
    assert_eq!(q.stats(&range).unwrap(), slice);
    assert_eq!(q.stats(&JobStatsQuery::default()).unwrap(), full);
    assert!(q.list().unwrap().is_empty());
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    let mut stmt = db.prepare("SELECT * FROM job_accounting").unwrap();
    let mut rows = stmt.query([]).unwrap();
    let mut events = 0;
    while let Some(row) = rows.next().unwrap() {
        events += 1;
        for i in 0..row.as_ref().column_count() {
            if let Ok(text) = row.get::<_, String>(i) {
                assert!(!text.contains("-private"));
            }
        }
    }
    assert!(events >= 3);
}

#[test]
fn stats_count_uncertain_and_lost_without_estimated_compute() {
    let (_dir, w, q) = setup();
    let q = q.serving();
    w.next_launch(LaunchFault::LoseAfter);
    let id = q.submit(&request("a")).unwrap().id;
    q.tick().unwrap();
    let stats = || {
        q.stats(&JobStatsQuery::default())
            .unwrap()
            .projects
            .remove("alpha")
            .unwrap()
    };
    assert_eq!(stats().attempts[&AttemptState::Uncertain], 1);
    q.resolve_lost(attempt(id)).unwrap();
    assert_eq!(
        q.list().unwrap()[0]
            .summary
            .as_ref()
            .unwrap()
            .resolution_requested,
        Some(attempt(id))
    );
    w.set_online(false);
    q.force_resolve_lost(attempt(id)).unwrap();
    assert!(q.nodes().unwrap()[0].fence_pending);
    assert_eq!(stats().jobs[&JobState::ForcedLost], 1);
    assert_eq!(stats().attempts[&AttemptState::ForcedLost], 1);
    assert_eq!(stats().core_ms, 0);
}

#[test]
fn stats_count_each_retry_once_across_reopen() {
    let dir = tempdir().unwrap();
    let w = worker();
    let q = open(&dir, Arc::new(Pressure(w.clone())), settings());
    q.add_node(&node("node")).unwrap();
    let a = q.submit(&request("again")).unwrap().id;
    q.tick().unwrap();
    assert_eq!(q.get(a).unwrap().job.state, JobState::Queued);
    drop(q);
    w.set_evidence(gpu_evidence(0));
    let q = open(&dir, w.clone(), settings());
    q.tick().unwrap();
    w.finish(AttemptId { job: a, number: 2 }, 1);
    q.tick().unwrap();
    let stats = q.stats(&JobStatsQuery::default()).unwrap();
    let row = &stats.projects["alpha"];
    assert_eq!(row, &stats.nodes["node"]);
    assert_eq!(row.jobs, [(JobState::Failed, 1)].into());
    assert_eq!(row.attempts, [(AttemptState::Failed, 2)].into());
    drop(q);
    let q = open(&dir, w, settings());
    assert_eq!(q.stats(&JobStatsQuery::default()).unwrap(), stats);
}

#[test]
fn stats_exclude_disappeared_running_attempt_and_split_cancelled_queue_wait() {
    use std::sync::atomic::{AtomicI64, Ordering};
    let ms = Arc::new(AtomicI64::new(0));
    let at = |n| chrono::DateTime::from_timestamp_millis(1_800_000_000_000 + n).unwrap();
    let time: Clock = {
        let ms = ms.clone();
        Arc::new(move || at(ms.load(Ordering::SeqCst)))
    };
    let dir = tempdir().unwrap();
    let w = Arc::new(FakeWorker::new(
        WorkerPolicy {
            enabled: true,
            pool: ResourcePool {
                cpus: 4,
                memory: 16 << 30,
            },
            allowed_images: ["img".into()].into(),
            ..Default::default()
        },
        gpu_evidence(0),
        time.clone(),
    ));
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        [("node".into(), w.clone() as Arc<dyn Worker>)].into(),
        time,
    )
    .unwrap();
    q.add_node(&node("node")).unwrap();
    let a = q.submit(&request("running")).unwrap().id;
    q.tick().unwrap();
    let b = q.submit(&request("cancelled")).unwrap().id;
    ms.store(100_000, Ordering::SeqCst);
    let window = JobStatsQuery {
        since: Some(at(20_000)),
        until: Some(at(70_000)),
    };
    let stats = || q.stats(&window).unwrap();
    assert!(stats().nodes["node"].core_ms > 0);
    q.cancel(b).unwrap();
    w.vanish(attempt(a));
    q.tick().unwrap();
    assert_eq!(stats().nodes["node"].core_ms, 0);
    assert_eq!(stats().nodes["node"].attempts[&AttemptState::Uncertain], 1);
    q.resolve_lost(attempt(a)).unwrap();
    let row = &stats().projects["alpha"];
    assert_eq!(row.attempts, [(AttemptState::ManuallyLost, 1)].into());
    assert_eq!(row.core_ms, 0);
    assert_eq!(row.queue_wait_ms, 50_000);
    assert_eq!(row.jobs[&JobState::Cancelled], 1);
    assert_eq!(stats().nodes["node"].queue_wait_ms, 0);
}

#[test]
fn observed_devices_are_visible_even_on_a_cpu_only_worker() {
    let (_dir, w, q) = setup();
    w.set_evidence(gpu_evidence(24 << 30));
    q.tick().unwrap();
    let nodes = q.nodes().unwrap();
    let gpus = &nodes[0].capacity.as_ref().unwrap().gpus;
    assert_eq!(gpus.len(), 2);
    assert!(gpus.iter().all(|gpu| !gpu.in_pool));
    assert_eq!(gpus[1].name.as_deref(), Some("Synthetic GPU"));
}

#[test]
fn log_total_can_shrink_but_cannot_contradict_a_nonempty_chunk() {
    struct Contradiction(Arc<FakeWorker>);
    impl Worker for Contradiction {
        fn call(&self, r: AgentRequest) -> Result<AgentResponse, TransportError> {
            let mut response = self.0.call(r)?;
            if let AgentReply::Logs(c) = &mut response.reply
                && c.bytes == b"bad"
            {
                c.total = Some(2);
            }
            Ok(response)
        }
    }
    let dir = tempdir().unwrap();
    let w = worker();
    let q = open(&dir, Arc::new(Contradiction(w.clone())), settings());
    q.add_node(&node("node")).unwrap();
    let id = q.submit(&request("logs")).unwrap().id;
    q.tick().unwrap();
    let read = |offset| {
        q.logs(
            id,
            &LogQuery {
                attempt: 1,
                offset,
                limit: 10,
            },
        )
    };
    w.set_logs(attempt(id), b"long".to_vec());
    let first = read(0).unwrap();
    assert_eq!(first.total, Some(4));
    w.set_logs(attempt(id), b"bad".to_vec());
    let end = read(first.next_offset).unwrap();
    assert!(end.eof && end.bytes.is_empty() && end.next_offset == 4 && end.total == Some(3));
    assert!(read(0).is_err());
}

#[path = "common/accounting.rs"]
mod accounting;

#[test]
fn length_query_returns_no_bytes_and_hides_legacy_secret_totals() {
    struct OldWorker(Arc<TestWorker>);
    impl Worker for OldWorker {
        fn call(&self, r: AgentRequest) -> Result<AgentResponse, TransportError> {
            let mut response = self.0.call(r)?;
            if let AgentReply::Logs(chunk) = &mut response.reply {
                chunk.total = Some(123);
            }
            Ok(response)
        }
    }
    let dir = tempdir().unwrap();
    let w = worker();
    let q = open(&dir, Arc::new(OldWorker(w.clone())), settings());
    q.add_node(&node("node")).unwrap();
    for secret in [false, true] {
        let mut req = request(if secret { "private" } else { "public" });
        if secret {
            req.spec
                .secrets
                .push(SecretName::try_from("CUSTOM".to_owned()).unwrap());
        }
        let id = q.submit(&req).unwrap().id;
        q.tick().unwrap();
        w.set_logs(attempt(id), vec![b'x'; 123]);
        let length = LogQuery::length(1);
        let chunk = q.logs(id, &length).unwrap();
        assert!(chunk.valid_for(&length) && chunk.bytes.is_empty());
        assert_eq!(chunk.total, (!secret).then_some(123));
    }
}

#[test]
fn retained_logs_follow_worker_id_after_rename() {
    let dir = tempdir().unwrap();
    let w = worker();
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        ["a", "b"]
            .map(|n| (n.into(), w.clone() as Arc<dyn Worker>))
            .into(),
        clock(),
    )
    .unwrap();
    q.add_node(&node("a")).unwrap();
    w.next_launch(LaunchFault::FastExit(0));
    let id = q.submit(&request("logs")).unwrap().id;
    q.tick().unwrap();
    w.set_logs(attempt(id), b"retained".to_vec());
    q.remove_node("a").unwrap();
    let query = LogQuery {
        attempt: 1,
        offset: 0,
        limit: 64,
    };
    assert!(q.logs(id, &query).is_err());
    q.add_node(&node("b")).unwrap();
    assert_eq!(q.logs(id, &query).unwrap().bytes, b"retained");
    drop(q);

    struct Replacement(Arc<FakeWorker>);
    impl Worker for Replacement {
        fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
            assert!(
                !matches!(req.command, AgentCommand::Logs { .. }),
                "logs sent to replacement"
            );
            self.0.call(req)
        }
    }
    let replacement = Arc::new(Replacement(worker()));
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        [
            ("a".into(), replacement as Arc<dyn Worker>),
            ("b".into(), w.clone() as Arc<dyn Worker>),
        ]
        .into(),
        clock(),
    )
    .unwrap();
    assert_ne!(q.add_node(&node("a")).unwrap().worker_id, w.worker_id());
    assert_eq!(q.logs(id, &query).unwrap().bytes, b"retained");
    q.remove_node("b").unwrap();
    assert!(q.logs(id, &query).is_err());
}

#[test]
fn pinned_plan_does_not_inspect_unselected_workers() {
    struct Count(Arc<FakeWorker>, std::sync::atomic::AtomicUsize);
    impl Worker for Count {
        fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
            if matches!(req.command, AgentCommand::Inspect) {
                self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            self.0.call(req)
        }
    }
    let dir = tempdir().unwrap();
    let other = Arc::new(Count(worker(), 0.into()));
    let q = Orchestrator::open(
        dir.path(),
        settings(),
        [
            ("a".into(), other.clone() as Arc<dyn Worker>),
            ("b".into(), worker() as Arc<dyn Worker>),
        ]
        .into(),
        clock(),
    )
    .unwrap();
    q.add_node(&node("a")).unwrap();
    q.add_node(&node("b")).unwrap();
    other.0.set_online(false);
    let inspections = || other.1.load(std::sync::atomic::Ordering::SeqCst);
    let before = inspections();
    let mut req = request("plan");
    req.spec.placement.nodes.push("b".into());
    assert_eq!(q.plan(&req).unwrap().candidates, ["b"]);
    assert_eq!(inspections(), before);
    req.spec.placement.nodes.clear();
    let plan = q.plan(&req).unwrap();
    assert_eq!(inspections(), before + 1);
    assert_eq!(plan.candidates, ["b"]);
    assert_eq!(plan.excluded["a"], PendingReason::Unreachable);
}

#[test]
fn retained_exits_do_not_hide_live_missing_or_dispatchable_jobs() {
    let (dir, w, q) = setup();
    let first = q.submit(&request("short")).unwrap().id;
    w.next_launch(LaunchFault::FastExit(0));
    q.tick().unwrap();
    let d = q.get(first).unwrap();
    // Duplicate the durable completion rather than driving thousands of
    // scheduling passes. Populate the worker via ordinary fast launches.
    const FINISHED: u64 = 4096;
    let db = rusqlite::Connection::open(dir.path().join("jobs.db")).unwrap();
    db.execute_batch(&format!(r#"
        WITH RECURSIVE ids(n) AS (VALUES(2) UNION ALL SELECT n+1 FROM ids WHERE n<{FINISHED})
        INSERT INTO jobs(id,submitter,idem,resolved,context,submitted,state,pending,bypasses)
        SELECT n,submitter,'done-'||n,resolved,context,submitted,state,pending,bypasses FROM ids,jobs WHERE id=1;
        INSERT INTO attempts SELECT j.id,a.number,a.node,a.worker_id,a.reservation,a.state,a.dispatched,
            a.started,a.code,a.oom,a.finished,a.refusal,a.fence_pending,a.oom_evidence
            FROM jobs j,attempts a WHERE j.id>1 AND a.job=1;
    "#)).unwrap();
    for n in 2..=FINISHED {
        w.next_launch(LaunchFault::FastExit(0));
        let reply = w
            .call(AgentRequest {
                protocol: JOBS_AGENT_PROTOCOL,
                controller_id: "owner".into(),
                worker_id: Some(w.worker_id()),
                request_id: n,
                command: AgentCommand::Launch(Box::new(Launch {
                    attempt: attempt(JobId(n)),
                    resolved: d.job.resolved.clone(),
                    reservation: d.attempts[0].reservation.clone(),
                })),
            })
            .unwrap();
        assert!(matches!(reply.reply, AgentReply::Launched { .. }));
    }
    let next = q.submit(&request("live")).unwrap().id;
    q.tick().unwrap();
    assert_eq!(q.get(next).unwrap().job.state, JobState::Running);
    let other = q.submit(&request("another")).unwrap().id;
    q.tick().unwrap();
    assert_eq!(q.get(next).unwrap().job.state, JobState::Running);
    assert_eq!(q.get(other).unwrap().job.state, JobState::Running);
    w.vanish(attempt(next));
    w.finish(attempt(other), 3);
    q.tick().unwrap();
    assert_eq!(q.get(next).unwrap().job.state, JobState::Uncertain);
    assert_eq!(q.get(other).unwrap().job.state, JobState::Failed);
}

#[test]
fn paged_inventory_requires_exact_offsets_size_digest_and_worker() {
    struct Paged {
        inner: Arc<FakeWorker>,
        bytes: Vec<u8>,
        digest: String,
        fault: &'static str,
    }
    impl Worker for Paged {
        fn call(&self, req: AgentRequest) -> Result<AgentResponse, TransportError> {
            let offset = match &req.command {
                AgentCommand::Inspect => 0,
                AgentCommand::InventoryPage { snapshot, offset } => {
                    assert_eq!(snapshot, &self.digest);
                    *offset
                }
                _ => return self.inner.call(req),
            };
            let total = self.bytes.len() as u64;
            let mut bytes = self.bytes[offset as usize..]
                .iter()
                .copied()
                .take(INVENTORY_PAGE_BYTES)
                .collect::<Vec<_>>();
            if offset != 0 && self.fault == "digest" {
                bytes[0] = b'y';
            }
            let reply = AgentReply::InventoryPage {
                snapshot: self.digest.clone(),
                total: total + u64::from(self.fault == "limit"),
                offset: if self.fault == "offset" { 0 } else { offset },
                bytes,
            };
            // Exercise the decoder at the full page limit too.
            let frame = serde_json::to_vec(&AgentResponse {
                protocol: JOBS_AGENT_PROTOCOL,
                request_id: req.request_id,
                worker_now: None,
                reply,
            })
            .unwrap();
            assert!(frame.len() <= MAX_FRAME_BYTES);
            Ok(serde_json::from_slice(&frame).unwrap())
        }
    }
    for fault in ["", "limit", "offset", "digest", "identity"] {
        let dir = tempdir().unwrap();
        let w = worker();
        let AgentReply::Hello(caps) = w
            .call(AgentRequest {
                protocol: JOBS_AGENT_PROTOCOL,
                request_id: 1,
                worker_id: None,
                controller_id: "owner".into(),
                command: AgentCommand::Hello,
            })
            .unwrap()
            .reply
        else {
            panic!()
        };
        let mut inv = Inventory {
            capabilities: caps,
            evidence: AdmissionEvidence {
                free_memory: 18 << 30,
                pressured: false,
                devices: vec![],
            },
            containers: vec![],
        };
        if fault == "identity" {
            inv.capabilities.worker_id = "other".into();
        }
        // No attempts yet. The exact aggregate limit is two frames.
        let spare = 2 * MAX_FRAME_BYTES - serde_json::to_vec(&inv).unwrap().len();
        inv.capabilities
            .allowed_images
            .insert("x".repeat(spare - 3));
        let bytes = serde_json::to_vec(&inv).unwrap();
        assert_eq!(bytes.len(), 2 * MAX_FRAME_BYTES);
        let digest = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&bytes));
        let q = open(
            &dir,
            Arc::new(Paged {
                inner: w,
                bytes,
                digest,
                fault,
            }),
            settings(),
        );
        q.add_node(&node("node")).unwrap();
        let plan = q.plan(&request("next")).unwrap();
        if fault.is_empty() {
            assert_eq!(plan.candidates, ["node"]);
        } else {
            assert_eq!(
                plan.pending,
                Some(PendingReason::ProtocolMismatch),
                "{fault}"
            );
        }
    }
}
