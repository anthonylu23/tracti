//! `tracti`: usage tracker and allocator for agentic coding tools.
//!
//! Every read command goes through [`tracti_model::TractiApi`]; `--json` prints the
//! API response unchanged, so the CLI doubles as a scripting interface.

mod cli;
mod fmt;
mod hook;
mod hooks_install;
#[cfg(target_os = "linux")]
mod jobs;
mod render;
mod render_alloc;
mod render_compute;
mod render_efficiency;
mod render_meters;
mod render_misc;
mod skill;
mod time;

use anyhow::Result;
use clap::Parser;

fn main() {
    let args = cli::Cli::parse();
    #[cfg(target_os = "linux")]
    if matches!(
        &args.command,
        cli::Command::Jobs {
            action: jobs::Action::Agent { forced: true, .. }
        }
    ) && std::env::vars_os().next().is_some()
    {
        // Before logging, path discovery or spawning any worker program.
        // No environment sentinel can let a caller skip the scrub.
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new("/proc/self/exe")
            .env_clear()
            .args(std::env::args_os().skip(1))
            .exec();
        eprintln!("tracti: cannot start locked agent ({err})");
        std::process::exit(1);
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("TRACTI_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .init();
    if let Err(e) = run(args) {
        eprintln!("tracti: {e:#}");
        std::process::exit(1);
    }
}

fn run(args: cli::Cli) -> Result<()> {
    cli::run(args)
}
