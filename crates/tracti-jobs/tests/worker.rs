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
