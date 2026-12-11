//! Hosts named in `~/.ssh/config`: each concrete `Host` alias (no
//! wildcards, no negations), following `Include`. `ssh -G` then says where
//! an alias really goes, so it can be matched with a tailnet node.

use std::path::{Path, PathBuf};
use std::process::Command;

/// An alias and where `ssh -G` resolves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshHost {
    pub alias: String,
    /// `hostname` (the alias itself when the config sets none).
    pub hostname: Option<String>,
    pub user: Option<String>,
}

/// The concrete `Host` aliases in `~/.ssh/config` (and the files it
/// includes), in order, without duplicates.
pub fn aliases(home: &Path) -> Vec<String> {
    let ssh_dir = home.join(".ssh");
    let mut out = Vec::new();
    read_file(&ssh_dir.join("config"), &ssh_dir, home, 0, &mut out);
    let mut seen = std::collections::HashSet::new();
    out.retain(|a| seen.insert(a.clone()));
    out
}

fn read_file(path: &Path, ssh_dir: &Path, home: &Path, depth: usize, out: &mut Vec<String>) {
    // ssh allows 16 levels of Include; a loop should not hang us.
    if depth > 16 {
        return;
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    parse(&text, &mut |kind, args| match kind {
        Line::Host => out.extend(
            args.iter()
                .filter(|a| !a.contains(['*', '?', '!', '%']))
                .cloned(),
        ),
        Line::Include => {
            for pattern in args {
                for file in expand_include(&pattern, ssh_dir, home) {
                    read_file(&file, ssh_dir, home, depth + 1, out);
                }
            }
        }
    });
}

enum Line {
    Host,
    Include,
}

/// Call `f` with each `Host` and `Include` line's arguments.
fn parse(text: &str, f: &mut dyn FnMut(Line, Vec<String>)) {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // `Keyword value` or `Keyword=value`.
        let split = line
            .find(|c: char| c.is_whitespace() || c == '=')
            .unwrap_or(line.len());
        let (key, rest) = line.split_at(split);
        let rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '=');
        let kind = if key.eq_ignore_ascii_case("host") {
            Line::Host
        } else if key.eq_ignore_ascii_case("include") {
            Line::Include
        } else {
            continue;
        };
        f(kind, words(rest));
    }
}

/// Whitespace-separated words, `"quoted words"` kept whole.
fn words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in s.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The files an `Include` names: `~` expanded, relative to `~/.ssh`, with
/// wildcards in the file name.
fn expand_include(pattern: &str, ssh_dir: &Path, home: &Path) -> Vec<PathBuf> {
    let path = match pattern.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if Path::new(pattern).is_absolute() => PathBuf::from(pattern),
        None => ssh_dir.join(pattern),
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !name.contains(['*', '?', '[']) {
        return vec![path];
    }
    let (Some(dir), Ok(glob)) = (path.parent(), globset::Glob::new(&name)) else {
        return Vec::new();
    };
    let glob = glob.compile_matcher();
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.file_name().is_some_and(|n| glob.is_match(n)))
        .collect();
    files.sort();
    files
}

/// Where `alias` goes, as `ssh -G` resolves it (`Match` blocks and all).
pub fn resolve(program: &std::ffi::OsStr, alias: &str) -> SshHost {
    let out = Command::new(program)
        .args(["-G", "--", alias])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let text = match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => String::new(),
    };
    let field = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(k)?.strip_prefix(' '))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    SshHost {
        alias: alias.to_string(),
        hostname: field("hostname"),
        user: field("user"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_concrete_aliases_through_includes() {
        let home = tempfile::tempdir().unwrap();
        let ssh = home.path().join(".ssh");
        std::fs::create_dir_all(ssh.join("config.d")).unwrap();
        std::fs::write(
            ssh.join("config"),
            "# comment\nInclude config.d/*\nHost laptop desktop\n  HostName desktop.example\nHost *.corp !bad\nhost=\"quoted one\"\nMatch host x\n  User y\nHost laptop\n",
        )
        .unwrap();
        std::fs::write(ssh.join("config.d/a"), "Host mac\n  User me\n").unwrap();
        std::fs::write(ssh.join("config.d/b"), "HOST gpu-box\n").unwrap();
        assert_eq!(
            aliases(home.path()),
            vec!["mac", "gpu-box", "laptop", "desktop", "quoted one"]
        );
    }

    #[test]
    fn no_config_no_aliases() {
        let home = tempfile::tempdir().unwrap();
        assert!(aliases(home.path()).is_empty());
    }
}
