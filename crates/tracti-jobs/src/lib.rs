//! Compute queue, scheduler and local workers.
#[cfg(target_os = "linux")]
mod docker;
#[cfg(target_os = "linux")]
pub use docker::DockerWorker;
mod admission;
mod input;
mod inventory;
mod manifest;
mod orchestrator;
mod schedule;
mod spool;
mod state;
mod store;
mod worker;

pub use admission::{Held, admit};
pub use input::{decode_yaml, parse_yaml, resolve};
pub use orchestrator::Orchestrator;
pub use state::{attempt_transition, job_transition};
pub use worker::{Clock, FakeWorker, LaunchFault, TransportError, Worker};

#[cfg(target_os = "linux")]
mod process;
#[cfg(target_os = "linux")]
pub use process::{JobShutdown, ProcessWorker};
#[cfg(target_os = "linux")]
mod host;
#[cfg(target_os = "linux")]
pub use host::{ForegroundHost, LocalJobs, SchedulerHost, validate_local};
#[cfg(target_os = "linux")]
mod snapshot;
#[cfg(target_os = "linux")]
pub use snapshot::{Snapshot, job_file, package};

// Integration tests can hold a synchronous operation past process exit.
// The fixture holds an exclusive lock and watches for the ready marker.
#[cfg(all(target_os = "linux", feature = "test-deadlines"))]
fn pause_fixture(name: &str) {
    if let Some(dir) = std::env::var_os("TRACTI_TEST_JOBS_PAUSES") {
        let path = std::path::Path::new(&dir).join(name);
        if let Ok(gate) = std::fs::File::open(&path) {
            std::fs::write(path.with_extension("ready"), []).unwrap();
            gate.lock().unwrap();
        }
    }
}
