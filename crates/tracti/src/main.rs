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
    ) {
        if let Err(err) = lock_process() {
            eprintln!("tracti: cannot initialize locked agent ({err})");
            std::process::exit(1)
        }
    }
    init(args);
}

#[cfg(target_os = "linux")]
fn lock_process() -> std::io::Result<()> {
    // Before opening files, initializing logging or starting any threads.
    std::env::set_current_dir("/")?;
    rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
    let inherited: Vec<_> = std::fs::read_dir("/proc/self/fd")?
        .map(|entry| {
            entry?
                .file_name()
                .to_string_lossy()
                .parse::<i32>()
                .map_err(std::io::Error::other)
        })
        .collect::<std::io::Result<_>>()?;
    for fd in inherited.into_iter().filter(|n| *n > 2) {
        match nix::unistd::close(fd) {
            Ok(()) | Err(nix::errno::Errno::EBADF) => (),
            Err(e) => return Err(std::io::Error::other(e)),
        }
    }
    if std::env::vars_os().next().is_some() {
        // Before logging, path discovery or spawning any worker program.
        // No environment sentinel can let a caller skip the scrub.
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new("/proc/self/exe")
            .env_clear()
            .args(std::env::args_os().skip(1))
            .exec();
        return Err(err);
    }
    Ok(())
}

fn init(args: cli::Cli) {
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
