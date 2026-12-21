use anyhow::{Context, Result, ensure};
use std::{env, fs::File, io::Read, path::PathBuf};
use tracti_jobs::{decode_yaml, job_file, package};
use tracti_model::jobs::*;

#[derive(clap::Args, Debug)]
pub struct Input {
    /// Path to the job YAML.
    #[arg(short, long)]
    file: PathBuf,
    #[arg(long)]
    name: Option<String>,
    #[arg(long)]
    project: Option<String>,
    #[arg(long,value_parser=priority)]
    priority: Option<Priority>,
    #[arg(long)]
    cpus: Option<u32>,
    #[arg(long,value_parser=Resources::parse_size)]
    memory: Option<u64>,
    #[arg(long)]
    node: Option<String>,
    /// Package only committed Git blobs.
    #[arg(long)]
    head: bool,
    /// Reuse a key when retrying the same submission.
    #[arg(long, alias = "key")]
    idempotency_key: Option<String>,
}

fn priority(s: &str) -> Result<Priority, String> {
    serde_json::from_value(serde_json::Value::String(s.into()))
        .map_err(|_| "expected high, normal, low or idle".into())
}

pub(super) fn nonce() -> Result<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

impl Input {
    pub fn prepare(
        &self,
        api: &dyn JobsApi,
        upload: bool,
        local: Option<&str>,
    ) -> Result<SubmitJob> {
        let mut spec = decode_yaml(&job_file(&self.file)?)?;
        if let Some(name) = &self.name {
            spec.name = name.clone();
        }
        if let Some(project) = &self.project {
            spec.project = Some(project.clone());
        }
        if let Some(priority) = self.priority {
            spec.priority = priority;
        }
        if let Some(cpus) = self.cpus {
            spec.resources.cpus = cpus;
        }
        if let Some(memory) = self.memory {
            spec.resources.memory = memory;
        }
        if let (Some(node), Some(here)) = (&self.node, local) {
            ensure!(node == here, "--node must name the local node");
        }
        if let Some(name) = local.or(self.node.as_deref()) {
            spec.placement.nodes = vec![name.into()];
        }
        if self.head {
            spec.source = Source {
                mode: SourceMode::Head,
                ..Default::default()
            };
        }
        spec.validate()?;
        ensure!(spec.resources.gpus == 0, "GPU launches arrive in phase 3");
        // Linux limits individual exec strings to 32 pages including NUL.
        ensure!(
            spec.command.iter().all(|a| a.len() < 131072)
                && spec.image.len() < 131072
                && spec
                    .env
                    .values()
                    .iter()
                    .all(|(k, v)| k.len() + v.len() + 1 < 131072),
            "Docker argument exceeds Linux exec limit"
        );
        let key = match &self.idempotency_key {
            Some(k) => k.clone(),
            None => nonce()?,
        };
        let file = self.file.canonicalize()?;
        let parent = file.parent().context("missing job file directory")?;
        let project = spec.project.clone().unwrap_or_else(|| {
            parent
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });
        let context = SubmissionContext {
            submitter: format!("uid:{}", rustix::process::geteuid().as_raw()),
            machine: std::fs::read_to_string("/proc/sys/kernel/hostname")?
                .trim()
                .into(),
            project,
            tags: env::var("TRACTI_TAG")
                .ok()
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect(),
            session: env::var("CODEX_THREAD_ID")
                .or_else(|_| env::var("CLAUDE_SESSION_ID"))
                .ok(),
            rex_pane: env::var("REX_BLOCK").ok(),
        };
        let mut artifact = None;
        if let Some(snapshot) = package(&self.file, &spec.source)? {
            if upload {
                let mut offset = 0;
                for bytes in snapshot.archive.chunks(MAX_CHUNK_BYTES as usize) {
                    let next = offset + bytes.len() as u64;
                    api.put_artifact(&ArtifactChunk {
                        sha256: snapshot.artifact.sha256.clone(),
                        offset,
                        bytes: bytes.to_vec(),
                        last: next == snapshot.archive.len() as u64,
                    })?;
                    offset = next;
                }
            }
            artifact = Some(snapshot.artifact);
        }
        Ok(SubmitJob {
            spec,
            artifact,
            idempotency_key: key,
            context,
        })
    }
}
