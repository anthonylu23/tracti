use super::{Clock, TestWorker, parse_yaml};
use chrono::{TimeZone, Utc};
use std::sync::Arc;
use tracti_model::jobs::*;

pub fn clock() -> Clock {
    Arc::new(|| Utc.timestamp_millis_opt(1_800_000_000_000).unwrap())
}

pub fn worker() -> Arc<TestWorker> {
    Arc::new(TestWorker::new(
        WorkerPolicy {
            enabled: true,
            pool: ResourcePool {
                cpus: 4,
                memory: 16 << 30,
            },
            reserve: 2 << 30,
            allowed_images: ["img".into()].into(),
            ..Default::default()
        },
        AdmissionEvidence {
            free_memory: 18 << 30,
            pressured: false,
            devices: vec![],
        },
        clock(),
    ))
}

pub fn request(key: &str) -> SubmitJob {
    SubmitJob {
        spec: parse_yaml("name: hello\nimage: img\nsource: {mode: none}\ncommand: [test]\nresources: {cpus: 1, memory: 4GiB}").unwrap(),
        artifact: None,
        context: SubmissionContext {transport:None,submitter: "caller".into(), machine: "here".into(), project: "alpha".into(),
            tags: vec![], session: None, rex_pane: None},
        idempotency_key: key.into(),
    }
}
