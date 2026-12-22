//! `tracti-model`: the shared vocabulary of `tracti`.
//!
//! Every interface (CLI, TUI, `tracti serve` HTTP API, future web UI)
//! speaks in these types. They derive `serde` for the wire format and
//! `schemars::JsonSchema` so the API contract can be exported as JSON Schema
//! (`tracti schema`) and reused for generated clients.
//!
//! Nothing in this crate does I/O.

pub mod alloc;
pub mod api;
pub mod efficiency;
pub mod entity;
pub mod ids;
pub mod ingest;
pub mod jobs;
pub mod meter;
pub mod misc;
pub mod peers;
pub mod pricing;
pub mod query;
pub mod sync;
pub mod system;
pub mod tokens;
pub mod tree;

pub use alloc::*;
pub use api::{ApiError, ApiErrorKind, TractiApi};
pub use efficiency::*;
pub use entity::*;
pub use ids::{NodeId, Provider};
pub use ingest::*;
pub use jobs::JobsApi;
pub use meter::*;
pub use misc::*;
pub use peers::*;
pub use pricing::*;
pub use query::*;
pub use sync::*;
pub use system::*;
pub use tokens::{Cost, TokenCounts};
pub use tree::{PlanShare, TreeNode, TreeNodeKind, TreeQuery};
