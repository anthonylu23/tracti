//! In-process compute queue. No command, transport or container driver.
mod admission;
mod input;
mod state;
mod worker;

pub use admission::{Held, admit};
pub use input::{parse_yaml, resolve};
pub use state::{attempt_transition, job_transition};
pub use worker::{Clock, FakeWorker, LaunchFault, TransportError, Worker};
