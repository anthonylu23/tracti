//! No usage engine, sync, scans, or CLI-selected controller settings here.
use anyhow::{Context, Result};
use std::{
    io::{self, BufRead, Read, Write},
    path::PathBuf,
};
use tracti_jobs::{DockerWorker, TransportError, Worker};
use tracti_model::jobs::*;

#[derive(clap::Subcommand, Debug)]
pub enum Action {
    /// Answer worker protocol requests on stdin until EOF.
    Agent,
    /// Show this machine's worker identity, policy and runtime probes.
    Worker,
}

fn path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|p| !p.is_empty())
        .map(Into::into)
}

fn paths() -> Result<(PathBuf, PathBuf)> {
    let config = path("TRACTI_JOBS_CONFIG")
        .or_else(|| {
            tracti_engine::config::default_config_path().map(|p| p.with_file_name("jobs.toml"))
        })
        .context("cannot determine worker settings directory")?;
    let root = path("TRACTI_JOBS_STATE")
        .or_else(|| tracti_engine::config::default_db_path().map(|p| p.with_file_name("worker")))
        .context("cannot determine worker data directory")?;
    Ok((root, config))
}

pub fn scheduler() -> Result<Option<tracti_jobs::SchedulerHost>> {
    let (root, config) = paths()?;
    let local = tracti_jobs::LocalJobs::load(root, &config)?;
    Ok(local.enabled().then(|| local.start()).transpose()?)
}

pub fn run(action: &Action, json: bool) -> Result<()> {
    let (root, config) = paths()?;
    let worker = DockerWorker::new(root, config);
    match action {
        Action::Agent => serve(&worker, io::stdin().lock(), io::stdout().lock()),
        Action::Worker => {
            let status = worker.status()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
                return Ok(());
            }
            let caps = status.capabilities;
            println!("Enabled  {}", caps.enabled);
            println!("Worker   {}", caps.worker_id);
            println!(
                "Controller  {}",
                status
                    .controller_id
                    .as_deref()
                    .unwrap_or("(none)")
                    .escape_default()
            );
            println!(
                "Pool  {} CPUs, {} bytes, {} bytes reserved",
                caps.pool.cpus, caps.pool.memory, caps.reserve
            );
            println!(
                "Volumes  {}",
                caps.volumes
                    .keys()
                    .map(|s| s.escape_default().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            println!("Docker usable  {}", caps.docker);
            println!(
                "NVIDIA runtime  {}",
                match status.nvidia_runtime_registered {
                    Some(false) => "unavailable",
                    Some(true) => "registered, unqualified",
                    None => "unknown",
                }
            );
            for d in status.evidence.devices {
                println!(
                    "{}  free/total bytes {:?}/{:?}  outside CUDA {:?}",
                    d.uuid, d.free_vram, d.total_vram, d.outside_cuda
                );
            }
            Ok(())
        }
    }
}

fn serve(worker: &dyn Worker, mut input: impl BufRead, mut output: impl Write) -> Result<()> {
    let mut frame = Vec::new();
    loop {
        frame.clear();
        let bytes = input
            .by_ref()
            .take(MAX_FRAME_BYTES as u64 + 1)
            .read_until(b'\n', &mut frame)?;
        if bytes == 0 {
            return Ok(());
        }
        if frame.last() == Some(&b'\n') {
            frame.pop();
        } else if bytes > MAX_FRAME_BYTES {
            input.skip_until(b'\n')?;
        }
        let mut request_id = 0;
        let result = if frame.len() <= MAX_FRAME_BYTES
            && let Ok(request) = serde_json::from_slice::<AgentRequest>(&frame)
        {
            request_id = request.request_id;
            worker.call(request)
        } else {
            Err(TransportError::InvalidFrame)
        };
        let response = result.unwrap_or_else(|error| {
            tracing::warn!(?error, "jobs agent exchange failed");
            AgentResponse {
                protocol: JOBS_AGENT_PROTOCOL,
                request_id,
                reply: match error {
                    TransportError::InvalidFrame => AgentReply::Invalid,
                    TransportError::Lost | TransportError::Unreachable => {
                        AgentReply::Refused(PendingReason::Unreachable)
                    }
                },
            }
        });
        serde_json::to_writer(&mut output, &response)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
}
