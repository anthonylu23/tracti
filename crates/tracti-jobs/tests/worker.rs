mod common;
use common::*;
use tracti_jobs::*;
use tracti_model::jobs::*;

fn exchange(worker: &FakeWorker, command: AgentCommand) -> AgentReply {
    let request = AgentRequest {
        protocol: JOBS_AGENT_PROTOCOL,
        request_id: 33,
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
    let sha256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_string();
    let put = |data: &[u8], offset, last| {
        call(PutArtifact {
            sha256: sha256.clone(),
            offset,
            bytes: data.to_vec(),
            last,
        })
    };
    assert_eq!(
        put(&vec![0; MAX_CHUNK_BYTES as usize + 1], 0, false),
        AgentReply::Invalid
    );
    assert_eq!(put(b"bad", 0, true), AgentReply::Invalid);
    assert_eq!(
        call(HasArtifact {
            sha256: sha256.clone()
        }),
        AgentReply::Artifact { present: false }
    );
    assert_eq!(put(b"a", 0, false), AgentReply::Artifact { present: false });
    assert_eq!(put(b"bc", 1, true), AgentReply::Artifact { present: true });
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
        let w = FakeWorker::new(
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
        AgentCommand::Logs(LogQuery {
            attempt,
            offset: 0,
            limit: 1,
        }),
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
