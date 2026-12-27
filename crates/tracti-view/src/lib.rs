//! What every tracti client shows, independent of how it draws: the jobs a
//! view asks for, the data they bring back (assembled from [`TractiApi`]
//! calls on a worker thread), and the human formatting of figures.
//!
//! The TUI (`tracti-tui`) and the desktop app (`desktop/tracti-desktop`) both build
//! on it, so the two read the same numbers the same way. It depends only
//! on `tracti-model`: no terminal, no GPU.
//!
//! [`TractiApi`]: tracti_model::TractiApi

pub mod cache;
pub mod compute;
pub mod fmt;
pub mod jobs;
pub mod nav;
pub mod peers;
pub mod plan;
pub mod updates;
pub mod usage;
pub mod worker;

/// A hook run on the worker thread before each refresh (e.g. a local
/// rescan in local mode). Returns how many rows it stored, so a client
/// reloads only when something changed.
pub type RefreshHook = Box<dyn FnMut() -> anyhow::Result<u64> + Send>;
