//! `tracti skill`: an agent skill that teaches Claude Code, Codex and
//! Antigravity to answer usage questions with the `tracti` CLI.
//!
//! The installed `SKILL.md` is a stub: it tells the agent to run
//! `tracti skill guide`, which prints the guide compiled into this binary, so
//! the instructions always match the installed version.

use crate::cli::Cli;
use anyhow::{Context, Result, bail};
use clap::Subcommand;
use serde::Serialize;
use std::path::{Path, PathBuf};
use tracti_collect::Roots;

/// The guide `tracti skill guide` prints.
pub const GUIDE: &str = include_str!("skill/guide.md");

/// Marks a `SKILL.md` as tracti's own: install replaces it, uninstall removes it.
const MARKER: &str =
    "<!-- Installed by \"tracti skill install\". Remove it with \"tracti skill uninstall\". -->";

/// The skill's name and folder.
const NAME: &str = "tracti";

#[derive(Subcommand, Debug)]
pub enum SkillAction {
    /// Install the `tracti` skill for Claude Code, Codex (`~/.agents/skills`) and
    /// Antigravity, wherever the tool is set up.
    Install {
        /// List what would be written and write nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove the skill (only folders tracti installed).
    Uninstall {
        /// List what would be removed and remove nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Where the skill is installed.
    Status,
    /// Print the guide the skill points agents to.
    Guide,
}

/// The stub `SKILL.md`.
pub fn skill_md() -> String {
    format!(
        "---
name: {NAME}
description: Answer questions about agent usage and cost with the tracti CLI. Use when the user asks how much Claude Code, Codex or Antigravity they used, what it cost (API-equivalent), how close they are to their 5-hour or weekly plan limits, when a plan window resets, whether they will run out, which project, machine, session, model, tag or Rex pane used the most, or about usage allocations and budgets.
---
{MARKER}

Run `tracti skill guide` and follow the guide it prints. It comes from the
installed tracti, so it describes the commands this version has.

If `tracti` is not on PATH, tell the user tracti is not installed on this machine.
"
    )
}

/// One place a skill can go.
#[derive(Debug, Clone, Serialize)]
pub struct Target {
    /// Which agents read this folder.
    pub agents: &'static str,
    /// `<skills dir>/tracti`.
    pub dir: PathBuf,
    /// The agent's own home (the skill is installed only if it exists).
    pub agent_home: PathBuf,
}

impl Target {
    fn skill_file(&self) -> PathBuf {
        self.dir.join("SKILL.md")
    }
}

/// Claude Code (`~/.claude/skills`), Codex (`~/.agents/skills`, the shared
/// user skills folder) and Antigravity (`~/.gemini/config/skills`).
pub fn targets(roots: &Roots) -> Vec<Target> {
    let gemini_config = roots
        .antigravity
        .parent()
        .map_or_else(|| roots.home.join(".gemini"), Path::to_path_buf)
        .join("config");
    vec![
        Target {
            agents: "Claude Code",
            dir: roots.claude.join("skills").join(NAME),
            agent_home: roots.claude.clone(),
        },
        Target {
            agents: "Codex",
            dir: roots.home.join(".agents").join("skills").join(NAME),
            agent_home: roots.codex.clone(),
        },
        Target {
            agents: "Antigravity",
            dir: gemini_config.join("skills").join(NAME),
            agent_home: gemini_config,
        },
    ]
}

/// The state of one target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// The agent is not set up on this machine.
    NoAgent,
    NotInstalled,
    Installed,
    /// tracti's skill, but not this version's stub.
    Outdated,
    /// A `tracti` skill tracti did not write: left alone.
    Foreign,
}

pub fn state(t: &Target) -> State {
    match std::fs::read_to_string(t.skill_file()) {
        Ok(text) if text == skill_md() => State::Installed,
        Ok(text) if text.contains(MARKER) => State::Outdated,
        Ok(_) => State::Foreign,
        Err(_) if t.dir.exists() => State::Foreign,
        Err(_) if !t.agent_home.is_dir() => State::NoAgent,
        Err(_) => State::NotInstalled,
    }
}

#[derive(Debug, Serialize)]
pub struct StatusRow {
    #[serde(flatten)]
    pub target: Target,
    pub state: State,
}

pub fn status(roots: &Roots) -> Vec<StatusRow> {
    targets(roots)
        .into_iter()
        .map(|t| StatusRow {
            state: state(&t),
            target: t,
        })
        .collect()
}

/// Write the stub wherever the agent exists and nothing foreign is in the way.
/// Returns the folders written.
pub fn install(roots: &Roots, dry_run: bool) -> Result<Vec<PathBuf>> {
    let mut written = Vec::new();
    for t in targets(roots) {
        match state(&t) {
            State::NotInstalled | State::Outdated => {
                if !dry_run {
                    std::fs::create_dir_all(&t.dir)
                        .with_context(|| format!("creating {}", t.dir.display()))?;
                    std::fs::write(t.skill_file(), skill_md())
                        .with_context(|| format!("writing {}", t.skill_file().display()))?;
                }
                written.push(t.dir);
            }
            State::Installed | State::NoAgent | State::Foreign => {}
        }
    }
    Ok(written)
}

/// Remove tracti's skill folders. Returns the folders removed.
pub fn uninstall(roots: &Roots, dry_run: bool) -> Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    for t in targets(roots) {
        if !matches!(state(&t), State::Installed | State::Outdated) {
            continue;
        }
        if !dry_run {
            std::fs::remove_file(t.skill_file())
                .with_context(|| format!("removing {}", t.skill_file().display()))?;
            // Only the folder tracti made; anything else the user put there stays.
            let _ = std::fs::remove_dir(&t.dir);
        }
        removed.push(t.dir);
    }
    Ok(removed)
}

pub fn run(cli: &Cli, action: &SkillAction) -> Result<()> {
    let roots = Roots::from_env().context("cannot determine the home directory")?;
    let verb = |dry: bool, done: &'static str, would: &'static str| if dry { would } else { done };
    match action {
        SkillAction::Guide => {
            if cli.json {
                bail!("`tracti skill guide` prints Markdown; --json does not apply");
            }
            print!("{GUIDE}");
        }
        SkillAction::Install { dry_run } => {
            let dirs = install(&roots, *dry_run)?;
            for d in &dirs {
                println!(
                    "{} {}",
                    verb(*dry_run, "installed", "would install"),
                    d.display()
                );
            }
            for row in status(&roots) {
                match row.state {
                    State::Foreign => println!(
                        "skipped {}: a `tracti` skill tracti did not write is there",
                        row.target.dir.display()
                    ),
                    State::Installed if !dirs.contains(&row.target.dir) => {
                        println!("up to date: {}", row.target.dir.display());
                    }
                    _ => {}
                }
            }
            if dirs.is_empty() && !status(&roots).iter().any(|r| r.state == State::Installed) {
                println!("no agent found (Claude Code, Codex or Antigravity): nothing installed");
            }
        }
        SkillAction::Uninstall { dry_run } => {
            let dirs = uninstall(&roots, *dry_run)?;
            if dirs.is_empty() {
                println!("the tracti skill is not installed");
            }
            for d in &dirs {
                println!(
                    "{} {}",
                    verb(*dry_run, "removed", "would remove"),
                    d.display()
                );
            }
        }
        SkillAction::Status => {
            let rows = status(&roots);
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
                return Ok(());
            }
            for r in rows {
                let state = match r.state {
                    State::NoAgent => "agent not set up",
                    State::NotInstalled => "not installed",
                    State::Installed => "installed",
                    State::Outdated => "outdated (run `tracti skill install`)",
                    State::Foreign => "another `tracti` skill (not tracti's)",
                };
                println!(
                    "{:<12} {:<34} {}",
                    r.target.agents,
                    state,
                    r.target.dir.display()
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots(home: &Path) -> Roots {
        Roots::under(home)
    }

    #[test]
    fn installs_only_for_agents_that_exist_and_round_trips() {
        let home = tempfile::tempdir().unwrap();
        let r = roots(home.path());
        std::fs::create_dir_all(&r.claude).unwrap();
        std::fs::create_dir_all(&r.codex).unwrap();

        let written = install(&r, false).unwrap();
        assert_eq!(written.len(), 2, "no Antigravity config: skipped");
        let claude = r.claude.join("skills/tracti/SKILL.md");
        let text = std::fs::read_to_string(&claude).unwrap();
        assert!(text.starts_with("---\nname: tracti\ndescription: "));
        assert!(text.contains("tracti skill guide"));
        assert!(home.path().join(".agents/skills/tracti/SKILL.md").is_file());

        assert!(install(&r, false).unwrap().is_empty(), "idempotent");

        let removed = uninstall(&r, false).unwrap();
        assert_eq!(removed.len(), 2);
        assert!(!r.claude.join("skills/tracti").exists());
        assert!(r.claude.join("skills").is_dir(), "the skills folder stays");
    }

    #[test]
    fn leaves_a_foreign_tracti_skill_alone_and_updates_an_old_stub() {
        let home = tempfile::tempdir().unwrap();
        let r = roots(home.path());
        let mine = r.claude.join("skills/tracti");
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::write(mine.join("SKILL.md"), "---\nname: tracti\n---\nmine").unwrap();
        let old = home.path().join(".agents/skills/tracti");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&r.codex).unwrap();
        std::fs::write(old.join("SKILL.md"), format!("old\n{MARKER}\n")).unwrap();

        let written = install(&r, false).unwrap();
        assert_eq!(written, vec![old.clone()]);
        assert_eq!(
            std::fs::read_to_string(mine.join("SKILL.md")).unwrap(),
            "---\nname: tracti\n---\nmine"
        );
        assert_eq!(
            std::fs::read_to_string(old.join("SKILL.md")).unwrap(),
            skill_md()
        );
        assert!(uninstall(&r, false).unwrap() == vec![old]);
        assert!(
            mine.join("SKILL.md").is_file(),
            "never removes a foreign skill"
        );
    }

    #[test]
    fn the_guide_names_only_commands_that_exist() {
        use clap::CommandFactory;
        let cmd = Cli::command();
        let names: Vec<&str> = cmd.get_subcommands().map(|c| c.get_name()).collect();
        let mut linux_jobs = false;
        for line in GUIDE.lines() {
            if line.starts_with('#') {
                linux_jobs = line == "## Compute jobs (Linux)";
            }
            for part in line.split('`').skip(1).step_by(2) {
                if let Some(rest) = part.strip_prefix("tracti ") {
                    let sub = rest.split_whitespace().next().unwrap_or_default();
                    if sub.starts_with('-') || sub.is_empty() {
                        continue;
                    }
                    assert!(
                        names.contains(&sub)
                            || (!cfg!(target_os = "linux") && linux_jobs && sub == "jobs"),
                        "guide mentions `tracti {sub}`, which does not exist"
                    );
                }
            }
        }
    }
}
