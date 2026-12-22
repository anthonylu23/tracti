use tracti_jobs::*;
use tracti_model::jobs::*;

fn exchange(worker: &TestWorker, command: AgentCommand) -> AgentReply {
    let request = AgentRequest {
        protocol: JOBS_AGENT_PROTOCOL,
        request_id: 33,
        worker_id: (!matches!(command, AgentCommand::Hello)).then(|| worker.worker_id()),
        controller_id: "owner".into(),
        command,
    };
    let wire = serde_json::to_vec(&request).unwrap();
    let response = worker.call(serde_json::from_slice(&wire).unwrap()).unwrap();
    assert_eq!(response.request_id, 33);
    let wire = serde_json::to_vec(&response).unwrap();
    serde_json::from_slice::<AgentResponse>(&wire)
        .unwrap()
        .reply
}

#[test]
fn enrollment_limits_and_verified_chunks() {
    use AgentCommand::*;
    let w = worker();
    let call = |cmd| exchange(&w, cmd);
    assert!(matches!(call(Hello), AgentReply::Hello(_)));
    assert_eq!(
        call(Inspect),
        AgentReply::Refused(PendingReason::ControllerMismatch)
    );
    assert_eq!(call(Enroll), AgentReply::Enrolled);
    let sha256 = "5f70bf18a086007016e948b04aed3b82103a36bea41755b6cddfaf10ace3c6ef".to_string();
    let put = |data: &[u8], offset, last| {
        call(PutArtifact {
            sha256: sha256.clone(),
            offset,
            bytes: data.to_vec(),
            last,
        })
    };
    let oversized = PutArtifact {
        sha256: sha256.clone(),
        offset: 0,
        bytes: vec![0; MAX_CHUNK_BYTES as usize + 1],
        last: false,
    };
    assert!(
        serde_json::from_value::<AgentCommand>(serde_json::to_value(&oversized).unwrap()).is_err()
    );
    assert_eq!(
        w.call(AgentRequest {
            protocol: JOBS_AGENT_PROTOCOL,
            controller_id: "owner".into(),
            request_id: 34,
            worker_id: Some(w.worker_id()),
            command: oversized
        })
        .unwrap()
        .reply,
        AgentReply::Invalid
    );
    assert_eq!(put(b"bad", 0, true), AgentReply::Invalid);
    assert_eq!(
        call(HasArtifact {
            sha256: sha256.clone()
        }),
        AgentReply::Artifact { present: false }
    );
    assert_eq!(
        put(&[0; 512], 0, false),
        AgentReply::Artifact { present: false }
    );
    assert_eq!(
        put(&[0; 512], 512, true),
        AgentReply::Artifact { present: true }
    );
    assert_eq!(
        call(HasArtifact { sha256 }),
        AgentReply::Artifact { present: true }
    );
}

#[test]
fn replay_does_not_restart_an_exited_or_collected_container() {
    let w = worker();
    let call = |cmd| exchange(&w, cmd);
    call(AgentCommand::Enroll);
    let attempt = AttemptId {
        job: JobId(9),
        number: 1,
    };
    let resolved = resolve(&request("one")).unwrap();
    let digest = resolved.digest.clone();
    let launch = AgentCommand::Launch(Box::new(Launch {
        attempt,
        resolved,
        reservation: Reservation {
            cpus: 1,
            memory: 4 << 30,
            devices: vec![],
        },
    }));
    assert!(matches!(call(launch.clone()), AgentReply::Launched { .. }));
    w.finish(attempt, 17);
    assert!(matches!(
        call(launch.clone()),
        AgentReply::Launched {
            container: Container { exit: Some(_), .. },
            ..
        }
    ));
    assert_eq!(
        call(AgentCommand::Wait {
            attempt,
            timeout_ms: MAX_WAIT_MS + 1
        }),
        AgentReply::Invalid
    );
    assert!(matches!(
        call(AgentCommand::Wait {
            attempt,
            timeout_ms: 1
        }),
        AgentReply::Observed(_)
    ));
    assert_eq!(
        call(AgentCommand::Collect { attempt, digest }),
        AgentReply::Collected
    );
    assert!(matches!(call(launch), AgentReply::Refused(_)));
    assert_eq!(w.starts(), 1);
}

#[test]
fn hello_hides_host_paths_even_when_disabled() {
    for enabled in [true, false] {
        let w = TestWorker::new(
            WorkerPolicy {
                enabled,
                volumes: [(
                    "data".into(),
                    WorkerVolume {
                        path: "/host/private".into(),
                        read_only: true,
                    },
                )]
                .into(),
                ..Default::default()
            },
            AdmissionEvidence {
                free_memory: 1,
                pressured: false,
                devices: vec![],
            },
            clock(),
        );
        let AgentReply::Hello(caps) = exchange(&w, AgentCommand::Hello) else {
            panic!("missing capabilities")
        };
        assert_eq!(caps.enabled, enabled);
        assert!(caps.volumes["data"]);
        assert!(
            !serde_json::to_string(&caps)
                .unwrap()
                .contains("/host/private")
        );
        if !enabled {
            assert_eq!(
                exchange(&w, AgentCommand::Enroll),
                AgentReply::Refused(PendingReason::Disabled)
            );
        }
    }
}

#[test]
fn wire_bytes_are_base64_and_reject_invalid_encodings() {
    let chunk = LogChunk {
            total:None,
        bytes: vec![0, 255, 128, 42],
        next_offset: 4,
        eof: true,
    };
    let mut wire = serde_json::to_value(&chunk).unwrap();
    assert_eq!(wire["bytes"], "AP+AKg==");
    assert_eq!(
        serde_json::from_value::<LogChunk>(wire.clone()).unwrap(),
        chunk
    );
    wire["bytes"] = "%%%".into();
    assert!(serde_json::from_value::<LogChunk>(wire).is_err());
    let put = AgentCommand::PutArtifact {
        sha256: "a".repeat(64),
        offset: 0,
        bytes: chunk.bytes,
        last: true,
    };
    assert_eq!(
        serde_json::to_value(&put).unwrap()["put_artifact"]["bytes"],
        "AP+AKg=="
    );
}

#[test]
fn missing_lifecycle_operations_return_not_found() {
    let w = worker();
    exchange(&w, AgentCommand::Enroll);
    let attempt = AttemptId {
        job: JobId(1),
        number: 1,
    };
    for cmd in [
        AgentCommand::Wait {
            attempt,
            timeout_ms: 1,
        },
        AgentCommand::Collect {
            attempt,
            digest: "a".repeat(64),
        },
        AgentCommand::Logs {
            attempt,
            offset: 0,
            limit: 1,
        },
    ] {
        assert_eq!(
            serde_json::to_value(exchange(&w, cmd)).unwrap(),
            "not_found"
        );
    }
}

#[test]
fn output_protocol_is_typed() {
    let manifest = serde_json::json!({"output_manifest":{"attempt":{"job":1,"number":1}}});
    let read = serde_json::json!({"read_output":{"attempt":{"job":1,"number":1},"path":"run/data","offset":0,"limit":32}});
    for message in [manifest, read] {
        let cmd: AgentCommand = serde_json::from_value(message.clone()).unwrap();
        assert_eq!(serde_json::to_value(cmd).unwrap(), message);
    }
}

#[test]
fn disabled_worker_retains_control_and_reads_until_collection() {
    let w = worker();
    let call = |cmd| exchange(&w, cmd);
    assert_eq!(call(AgentCommand::Enroll), AgentReply::Enrolled);
    let attempt = AttemptId {
        job: JobId(7),
        number: 1,
    };
    let resolved = resolve(&request("control")).unwrap();
    let launch = |attempt| {
        AgentCommand::Launch(Box::new(Launch {
            attempt,
            resolved: resolved.clone(),
            reservation: Reservation {
                cpus: 1,
                memory: 4 << 30,
                devices: vec![],
            },
        }))
    };
    assert!(matches!(call(launch(attempt)), AgentReply::Launched { .. }));
    w.set_logs(attempt, vec![255]);
    w.set_output(attempt, "run/data", b"abc".to_vec());
    w.set_enabled(false);
    assert!(matches!(
        call(AgentCommand::Hello),
        AgentReply::Hello(Capabilities { enabled: false, .. })
    ));
    assert_eq!(
        call(AgentCommand::Enroll),
        AgentReply::Refused(PendingReason::Disabled)
    );
    let next = AttemptId {
        job: JobId(8),
        number: 1,
    };
    assert_eq!(
        call(launch(next)),
        AgentReply::Refused(PendingReason::Disabled)
    );
    assert!(
        matches!(call(AgentCommand::Inspect), AgentReply::Inventory(i)
            if i.containers.len() == 1 && !i.capabilities.enabled)
    );
    let wait = AgentCommand::Wait {
        attempt,
        timeout_ms: 0,
    };
    let logs = AgentCommand::Logs {
        attempt,
        offset: 0,
        limit: 1,
    };
    let collect = AgentCommand::Collect {
        attempt,
        digest: resolved.digest.clone(),
    };
    assert!(matches!(call(wait.clone()), AgentReply::Observed(c) if c.exit.is_none()));
    let stop = |grace_period| AgentCommand::Stop {
        attempt,
        digest: resolved.digest.clone(),
        grace_period,
    };
    assert_eq!(call(stop(MAX_GRACE_SECONDS + 1)), AgentReply::Invalid);
    assert!(matches!(
        call(stop(MAX_GRACE_SECONDS)),
        AgentReply::Stopped { exit: Some(_), .. }
    ));
    assert!(matches!(call(logs.clone()), AgentReply::Logs(c) if c.bytes == [255]));
    let manifest = AgentCommand::OutputManifest { attempt };
    assert_eq!(
        call(manifest.clone()),
        AgentReply::OutputManifest(OutputManifest {
            attempt,
            truncated: false,
            files: vec![OutputFile {
                path: OutputPath::try_from("run/data".to_owned()).unwrap(),
                size: 3,
                sha256: Some(
                    "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into()
                )
            }]
        })
    );
    let read = |path: &str, offset, limit| AgentCommand::ReadOutput {
        attempt,
        path: OutputPath::try_from(path.to_owned()).unwrap(),
        offset,
        limit,
    };
    let part = call(read("run/data", 1, 1));
    assert_eq!(
        serde_json::to_value(&part).unwrap()["output_chunk"]["bytes"],
        "Yg=="
    );
    assert_eq!(
        part,
        AgentReply::OutputChunk(OutputChunk {
            bytes: vec![b'b'],
            next_offset: 2,
            eof: false
        })
    );
    assert!(
        matches!(call(read("run/data", 2, MAX_CHUNK_BYTES)), AgentReply::OutputChunk(c) if c.eof && c.bytes == b"c")
    );
    for bad in [
        read("run/data", 0, 0),
        read("run/data", 0, MAX_CHUNK_BYTES + 1),
        read("run/data", u64::MAX, 1),
    ] {
        assert_eq!(call(bad), AgentReply::Invalid);
    }
    assert_eq!(call(collect.clone()), AgentReply::Collected);
    assert_eq!(call(collect), AgentReply::Collected);
    for cmd in [wait, logs, manifest, read("run/data", 0, 1)] {
        assert_eq!(call(cmd), AgentReply::NotFound);
    }
    w.set_enabled(true);
    assert!(matches!(
        call(launch(next)),
        AgentReply::Refused(PendingReason::InventoryConflict)
    ));
    assert_eq!(w.starts(), 1);
}

#[test]
fn frame_limit_is_encoded_and_chunk_limit_is_decoded() {
    let w = worker();
    let mut hello = AgentRequest {
        protocol: JOBS_AGENT_PROTOCOL,
        request_id: 1,
        worker_id: None,
        controller_id: String::new(),
        command: AgentCommand::Hello,
    };
    let overhead = serde_json::to_vec(&hello).unwrap().len();
    hello.controller_id = "a".repeat(MAX_FRAME_BYTES - overhead);
    assert!(matches!(
        w.call(hello.clone()).unwrap().reply,
        AgentReply::Hello(_)
    ));
    hello.controller_id.push('a');
    assert_eq!(w.call(hello), Err(TransportError::InvalidFrame));
    let part = LogChunk {
            total:None,
        bytes: vec![255; MAX_CHUNK_BYTES as usize],
        next_offset: MAX_CHUNK_BYTES.into(),
        eof: true,
    };
    let wire = serde_json::to_vec(&part).unwrap();
    assert_eq!(serde_json::from_slice::<LogChunk>(&wire).unwrap(), part);
    assert_eq!(exchange(&w, AgentCommand::Enroll), AgentReply::Enrolled);
    assert_eq!(
        w.call(AgentRequest {
            protocol: JOBS_AGENT_PROTOCOL + 1,
            request_id: 2,
            worker_id: Some(w.worker_id()),
            controller_id: "owner".into(),
            command: AgentCommand::Inspect,
        })
        .unwrap()
        .reply,
        AgentReply::Refused(PendingReason::ProtocolMismatch)
    );
}

#[test]
fn both_output_decoders_require_relative_paths() {
    for path in [
        "",
        "/etc/data",
        "..",
        "run/../file",
        "./file",
        "a//b",
        "a/",
        "a\\b",
        "a\0b",
    ] {
        let manifest = serde_json::json!({"attempt":{"job":1,"number":1},"files":[{"path":path,"size":0,"sha256":"a".repeat(64)}]});
        let read = serde_json::json!({"read_output":{"attempt":{"job":1,"number":1},"path":path,"offset":0,"limit":1}});
        assert!(
            serde_json::from_value::<OutputManifest>(manifest).is_err(),
            "{path:?}"
        );
        assert!(
            serde_json::from_value::<AgentCommand>(read).is_err(),
            "{path:?}"
        );
    }
}

#[test]
fn hello_reports_a_stable_distinct_worker_identity() {
    let w = worker();
    let id = |w: &TestWorker| {
        let AgentReply::Hello(caps) = exchange(w, AgentCommand::Hello) else {
            panic!("hello failed")
        };
        serde_json::to_value(caps).unwrap()["worker_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let first = id(&w);
    assert!(!first.is_empty());
    exchange(&w, AgentCommand::Enroll);
    w.set_enabled(false);
    assert_eq!(id(&w), first);
    assert_ne!(id(&worker()), first);
}

#[test]
fn shared_outputs_require_identical_non_overlapping_attempts() {
    use AgentCommand::*;
    let w = worker();
    let call = |c| exchange(&w, c);
    assert_eq!(call(Enroll), AgentReply::Enrolled);
    let first = AttemptId {
        job: JobId(22),
        number: 1,
    };
    let resolved = resolve(&request("outputs")).unwrap();
    let run = |number, resolved| {
        call(Launch(Box::new(tracti_model::jobs::Launch {
            attempt: AttemptId { number, ..first },
            resolved,
            reservation: Reservation {
                cpus: 1,
                memory: 4 << 30,
                devices: vec![],
            },
        })))
    };
    assert!(matches!(
        run(1, resolved.clone()),
        AgentReply::Launched { .. }
    ));
    assert_eq!(
        run(2, resolved.clone()),
        AgentReply::Refused(PendingReason::InventoryConflict)
    );
    w.set_output(first, "saved", b"abc".to_vec());
    w.finish(first, 0);
    let mut changed = request("other");
    changed.spec.command.push("changed".into());
    assert_eq!(
        run(3, resolve(&changed).unwrap()),
        AgentReply::Refused(PendingReason::InventoryConflict)
    );
    assert!(matches!(
        run(4, resolved.clone()),
        AgentReply::Launched { .. }
    ));
    assert_eq!(
        call(Collect {
            attempt: first,
            digest: resolved.digest.clone()
        }),
        AgentReply::Collected
    );
    let fourth = AttemptId { number: 4, ..first };
    let read = ReadOutput {
        attempt: fourth,
        path: OutputPath::try_from("saved".to_string()).unwrap(),
        offset: 0,
        limit: 3,
    };
    assert!(matches!(call(read),AgentReply::OutputChunk(c) if c.bytes==b"abc"));
    w.vanish(fourth);
    assert_eq!(
        run(5, resolved.clone()),
        AgentReply::Refused(PendingReason::InventoryConflict)
    );
    assert!(matches!(
        call(Fence {
            attempt: fourth,
            digest: resolved.digest.clone(),
            grace_period: 1
        }),
        AgentReply::Fenced { .. }
    ));
    assert!(matches!(run(6, resolved), AgentReply::Launched { .. }));
}

#[test]
fn missing_unconfirmed_create_still_excludes_another_writer() {
    let w = worker();
    assert_eq!(exchange(&w, AgentCommand::Enroll), AgentReply::Enrolled);
    let attempt = AttemptId {
        job: JobId(77),
        number: 1,
    };
    let launch = |number| {
        AgentCommand::Launch(Box::new(Launch {
            attempt: AttemptId { number, ..attempt },
            resolved: resolve(&request("exclusive")).unwrap(),
            reservation: Reservation {
                cpus: 1,
                memory: 4 << 30,
                devices: vec![],
            },
        }))
    };
    w.next_launch(LaunchFault::LoseAfterCreate);
    let result = w.call(AgentRequest {
        protocol: JOBS_AGENT_PROTOCOL,
        request_id: 1,
        worker_id: Some(w.worker_id()),
        controller_id: "owner".into(),
        command: launch(1),
    });
    assert_eq!(result, Err(TransportError::Lost));
    w.vanish(attempt);
    assert_eq!(
        exchange(&w, launch(2)),
        AgentReply::Refused(PendingReason::InventoryConflict)
    );
    assert_eq!(w.starts(), 0);
}

#[test]
fn vanished_writer_keeps_capacity() {
    vanished_writer(true);
}

#[test]
fn vanished_writer_retains_earlier_outputs() {
    vanished_writer(false);
}

fn vanished_writer(check_capacity: bool) {
    let w = worker();
    let call = |c| exchange(&w, c);
    assert_eq!(call(AgentCommand::Enroll), AgentReply::Enrolled);
    let id = |job, number| AttemptId {
        job: JobId(job),
        number,
    };
    let mut req = request("retention");
    req.spec.resources.cpus = 4;
    let resolved = resolve(&req).unwrap();
    let launch = |attempt| {
        call(AgentCommand::Launch(Box::new(Launch {
            attempt,
            resolved: resolved.clone(),
            reservation: Reservation {
                cpus: 4,
                memory: 4 << 30,
                devices: vec![],
            },
        })))
    };
    let (a, b, c) = (id(1, 1), id(1, 2), id(1, 3));
    assert!(matches!(launch(a), AgentReply::Launched { .. }));
    w.set_output(a, "saved", b"abc".to_vec());
    w.finish(a, 0);
    assert!(matches!(launch(b), AgentReply::Launched { .. }));
    w.vanish(b);
    assert_eq!(
        call(AgentCommand::Collect {
            attempt: a,
            digest: resolved.digest.clone()
        }),
        AgentReply::Collected
    );
    if check_capacity {
        assert_eq!(
            launch(id(2, 1)),
            AgentReply::Refused(PendingReason::CpuPool)
        );
    }
    assert!(matches!(
        call(AgentCommand::Fence {
            attempt: b,
            digest: resolved.digest.clone(),
            grace_period: 0
        }),
        AgentReply::Fenced { .. }
    ));

    assert!(matches!(launch(c), AgentReply::Launched { .. }));
    let read = AgentCommand::ReadOutput {
        attempt: c,
        path: OutputPath::try_from("saved".to_owned()).unwrap(),
        offset: 0,
        limit: 3,
    };
    assert!(matches!(call(read),AgentReply::OutputChunk(chunk) if chunk.bytes == b"abc"));
}
