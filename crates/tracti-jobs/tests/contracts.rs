use tracti_jobs::*;
use tracti_model::{ApiErrorKind, jobs::*};

const SPEC: &str = "name: demo\nimage: img\ncommand: [test]\nresources: {cpus: 1, memory: 6GiB}\n";
const GIB: u64 = 1 << 30;

#[test]
fn strict_defaults_and_field_errors() {
    let spec = parse_yaml(&format!("{SPEC}volumes: [{{name: data, target: /data}}]")).unwrap();
    assert_eq!(spec.resources.memory, 6 * GIB);
    assert_eq!(spec.resources.shm, Some(3 * GIB / 2));
    assert_eq!(spec.resources.gpus, 0);
    assert_eq!(spec.source.mode, SourceMode::Worktree);
    assert_eq!(spec.priority, Priority::Normal);
    assert_eq!(spec.network, Network::On);
    assert_eq!(spec.outputs, "/outputs");
    assert!(spec.volumes[0].read_only);
    assert_eq!(
        parse_yaml(&SPEC.replace("6GiB", "20Gi"))
            .unwrap()
            .resources
            .shm,
        Some(2 * GIB)
    );
    assert!(!serde_json::from_str::<WorkerPolicy>("{}").unwrap().enabled);
    for key in [
        "build",
        "after",
        "retries",
        "timeout",
        "gpu_memory",
        "hours",
    ] {
        let error = parse_yaml(&format!("{SPEC}{key}: 1")).unwrap_err();
        assert!(error.message.contains(key), "{error}");
    }
    for (text, field) in [
        ("source: {unknown: false}", "source.unknown"),
        ("placement: {node: here}", "placement.node"),
        (
            "volumes: [{name: data, target: /d, path: /tmp}]",
            "volumes[0].path",
        ),
        ("priority: urgent", "priority"),
    ] {
        let e = parse_yaml(&format!("{SPEC}{text}")).unwrap_err();
        assert!(e.message.contains(field), "{e}");
    }
    for (change, field) in [
        ("cpus: 1", "resources.memory"),
        ("memory: 99", "resources.cpus"),
        ("cpus: 1, memory: 99, gpu_memory: 4", "resources.gpu_memory"),
        ("cpus: 1, memory: 99, gpus: 0.5", "resources.gpus"),
        ("cpus: 1, memory: 99999999999TiB", "resources.memory"),
    ] {
        let e = parse_yaml(&SPEC.replace("cpus: 1, memory: 6GiB", change)).unwrap_err();
        assert!(e.message.contains(field), "{e}");
    }
}

#[test]
fn semantic_problems_are_aggregated() {
    let error = parse_yaml(&format!(
        "{}source: {{mode: head, include: [../x]}}\nvolumes: [{{name: /bad, target: /work/sub}}]",
        SPEC.replace("cpus: 1", "cpus: 0, shm: 6GiB, min_free_vram: 1")
    ))
    .unwrap_err();
    assert_eq!(error.kind, ApiErrorKind::InvalidArgument);
    for field in [
        "resources.cpus",
        "resources.shm",
        "resources.min_free_vram",
        "source.include[0]",
        "volumes[0].target",
        "volumes[0].name",
    ] {
        assert!(error.message.contains(field), "{error}");
    }
}

#[test]
fn credentials_are_never_accepted_as_assignments_or_echoed() {
    let sentinel = "test-value-123";
    for bad in [
        "env: {HF_TOKEN: test-value-123}",
        "env: {WANDB_API_KEY: test-value-123}",
        "secrets: {HF_TOKEN: test-value-123}",
        "secrets: [HF_TOKEN=test-value-123]",
        "secrets: [{name: HF_TOKEN, value: test-value-123}]",
        "env: {X: test-value-123}\nsecrets: [X]",
    ] {
        let error = parse_yaml(&format!("{SPEC}{bad}")).unwrap_err();
        assert!(!serde_json::to_string(&error).unwrap().contains(sentinel));
        assert!(
            error.message.contains("env") || error.message.contains("secrets"),
            "{error}"
        );
    }
    let good = parse_yaml(&format!(
        "{SPEC}secrets: [HF_TOKEN]\nenv: {{TOKENIZERS_PARALLELISM: 'false'}}"
    ))
    .unwrap();
    assert_eq!(good.secrets[0].as_str(), "HF_TOKEN");
    assert_eq!(
        serde_json::to_value(&good).unwrap()["secrets"][0],
        "HF_TOKEN"
    );
}

#[test]
fn no_implicit_retry_or_resurrection() {
    assert!(job_transition(JobState::Queued, JobState::Running).is_err());
    assert!(job_transition(JobState::Uncertain, JobState::Queued).is_err());
    assert!(job_transition(JobState::CancelRequested, JobState::Succeeded).is_err());
    for state in [
        AttemptState::Succeeded,
        AttemptState::Cancelled,
        AttemptState::Failed,
    ] {
        assert!(attempt_transition(state, AttemptState::Dispatching).is_err());
    }
    assert!(attempt_transition(AttemptState::Uncertain, AttemptState::Failed).is_ok());
}

fn capabilities() -> Capabilities {
    Capabilities {
        enrolled: None,
        nvidia_registered: None,
        worker_id: "test-worker".into(),
        enabled: true,
        docker: true,
        pool: ResourcePool {
            cpus: 4,
            memory: 14 * GIB,
        },
        reserve: 2 * GIB,
        allowed_images: ["img".into()].into(),
        volumes: Default::default(),
        gpu_devices: ["GPU-A".into()].into(),
    }
}

#[test]
fn combined_growth_includes_pending_and_handles_overflow() {
    let mut spec = parse_yaml(SPEC).unwrap();
    let mut caps = capabilities();
    // 16 GiB host, 5 GiB outside use and 1 GiB already resident.
    let mut live = AdmissionEvidence {
        free_memory: 10 * GIB,
        pressured: false,
        devices: vec![],
    };
    let reservation = Reservation {
        cpus: 3,
        memory: 8 * GIB,
        devices: vec![],
    };
    let mut held = [Held {
        reservation: &reservation,
        resident: Some(GIB),
    }];
    assert_eq!(
        admit(&spec, &caps, &live, &held),
        Err(PendingReason::FreeMemory)
    );
    live.free_memory = 15 * GIB;
    assert!(admit(&spec, &caps, &live, &held).is_ok());
    held[0].resident = None;
    assert_eq!(
        admit(&spec, &caps, &live, &held),
        Err(PendingReason::FreeMemory)
    );
    live.free_memory = 16 * GIB;
    assert!(admit(&spec, &caps, &live, &held).is_ok());
    spec.resources.cpus = 2;
    assert_eq!(
        admit(&spec, &caps, &live, &held),
        Err(PendingReason::CpuPool)
    );
    caps.pool.cpus = 8;
    spec.resources.memory = u64::MAX;
    caps.pool.memory = u64::MAX;
    live.free_memory = u64::MAX;
    assert_eq!(
        admit(&spec, &caps, &live, &held),
        Err(PendingReason::MemoryPool)
    );
    assert_eq!(
        admit(&spec, &caps, &live, &[]),
        Err(PendingReason::FreeMemory)
    );
}

#[test]
fn gpu_evidence_and_exclusivity() {
    let mut spec = parse_yaml(SPEC).unwrap();
    spec.resources.gpus = 1;
    spec.resources.min_free_vram = GIB;
    let caps = capabilities();
    let mut live = AdmissionEvidence {
        free_memory: 16 * GIB,
        pressured: false,
        devices: vec![],
    };
    assert!(admit(&spec, &caps, &live, &[]).is_err());
    live.devices.push(GpuEvidence {
        name: Some("Synthetic GPU".into()),
        uuid: "GPU-A".into(),
        nvidia_runtime: Some(true),
        outside_cuda: None,
        total_vram: Some(8 * GIB),
        free_vram: Some(GIB),
    });
    assert!(admit(&spec, &caps, &live, &[]).is_err());
    live.devices[0].outside_cuda = Some(false);
    let reservation = admit(&spec, &caps, &live, &[]).unwrap();
    assert_eq!(reservation.devices, ["GPU-A"]);
    assert_eq!(
        admit(
            &spec,
            &caps,
            &live,
            &[Held {
                reservation: &reservation,
                resident: None
            }]
        ),
        Err(PendingReason::GpuBusy)
    );
    live.devices[0].total_vram = None;
    assert_eq!(
        admit(&spec, &caps, &live, &[]),
        Err(PendingReason::GpuEvidence)
    );
    live.devices[0].total_vram = Some(8 * GIB);
    live.devices[0].nvidia_runtime = None;
    assert_eq!(
        admit(&spec, &caps, &live, &[]),
        Err(PendingReason::GpuEvidence)
    );
}

#[test]
fn public_compute_variables_are_allowed() {
    let spec = parse_yaml(&format!(
        "{SPEC}env: {{PAD_TOKEN_ID: '0', TOKEN_BUDGET: '4096', KEY_DIM: '64', CACHE_KEY: v1}}"
    ))
    .unwrap();
    assert_eq!(spec.env.values().len(), 4);
}

#[test]
fn credential_errors_name_the_variable_and_never_its_value() {
    for (key, value) in [
        ("HF_TOKEN", "test-sentinel"),
        ("CI_JOB_TOKEN", "test-sentinel"),
        ("CLOUDFLARE_API_TOKEN", "test-sentinel"),
        ("DOCKER_AUTH_CONFIG", "test-sentinel"),
        ("WANDB_API_KEY", "test-sentinel"),
        ("SERVICE_AUTH_TOKEN", "test-sentinel"),
        ("AWS_SECRET_ACCESS_KEY", "test-sentinel"),
        ("PASSWORD", "test-sentinel"),
        ("PUBLIC", "sk-test-sentinel"),
    ] {
        let e = parse_yaml(&format!("{SPEC}env: {{{key}: {value}}}")).unwrap_err();
        assert!(
            e.message.contains(key) && e.message.contains("credential"),
            "{e}"
        );
        assert!(!serde_json::to_string(&e).unwrap().contains(value));
    }
}

#[test]
fn invalid_outputs_do_not_contaminate_valid_targets() {
    let e = parse_yaml(&format!(
        "{SPEC}outputs: ''\nvolumes: [{{name: data, target: /data}}]"
    ))
    .unwrap_err();
    assert!(e.message.contains("outputs"));
    assert!(!e.message.contains("volumes"));
}

#[test]
fn grace_is_bounded_and_only_worktrees_take_includes() {
    assert_eq!(parse_yaml(SPEC).unwrap().grace_period, 30);
    for mode in ["head", "none"] {
        let e = parse_yaml(&format!(
            "{SPEC}source: {{mode: {mode}, include: [src/main.rs]}}"
        ))
        .unwrap_err();
        assert!(e.message.contains("source.include"));
    }
    assert!(parse_yaml(&format!("{SPEC}grace_period: 300")).is_ok());
    assert!(
        parse_yaml(&format!("{SPEC}grace_period: 301"))
            .unwrap_err()
            .message
            .contains("grace_period")
    );
}

#[test]
fn admission_requires_clean_unique_devices_and_read_only_data() {
    let mut spec = parse_yaml(&format!("{SPEC}volumes: [{{name: data, target: /input}}]")).unwrap();
    spec.resources.gpus = 1;
    let mut caps = capabilities();
    caps.volumes.insert("data".into(), true);
    let device = GpuEvidence {
        name: Some("Synthetic GPU".into()),
        uuid: "GPU-A".into(),
        nvidia_runtime: Some(true),
        outside_cuda: Some(false),
        total_vram: Some(8 * GIB),
        free_vram: Some(GIB),
    };
    let mut live = AdmissionEvidence {
        free_memory: 8 * GIB,
        pressured: false,
        devices: vec![device.clone()],
    };
    let reservation = Reservation {
        cpus: 1,
        memory: 8 * GIB,
        devices: vec![],
    };
    let held = [Held {
        reservation: &reservation,
        resident: Some(10 * GIB),
    }];
    assert!(admit(&spec, &caps, &live, &held).is_ok());
    live.free_memory -= 1;
    assert_eq!(
        admit(&spec, &caps, &live, &held),
        Err(PendingReason::FreeMemory)
    );
    live.free_memory += 1;
    spec.volumes[0].read_only = false;
    assert_eq!(
        admit(&spec, &caps, &live, &held),
        Err(PendingReason::Policy)
    );
    spec.volumes[0].read_only = true;
    live.devices[0].outside_cuda = Some(true);
    assert_eq!(
        admit(&spec, &caps, &live, &held),
        Err(PendingReason::GpuBusy)
    );
    live.devices[0].outside_cuda = Some(false);
    live.devices[0].nvidia_runtime = Some(false);
    assert_eq!(
        admit(&spec, &caps, &live, &held),
        Err(PendingReason::GpuEvidence)
    );
    live.devices = vec![device.clone(), device];
    assert_eq!(
        admit(&spec, &caps, &live, &held),
        Err(PendingReason::GpuEvidence)
    );
}
