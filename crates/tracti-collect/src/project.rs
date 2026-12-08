//! Map a working directory to a canonical project.
//!
//! The same repository must become one project whether it was used from the
//! main checkout, a `git worktree`, a `.claude/worktrees/<name>` checkout or
//! another machine. The canonical id is the normalized remote URL
//! (`github.com/owner/repo`), falling back to `local:<root>`.
//!
//! Order of precedence:
//! 1. user rules (`[[rules]]` path globs in the config);
//! 2. git on disk (worktrees folded into their main repository);
//! 3. git metadata the tool recorded (e.g. Codex `session_meta.git`);
//! 4. unresolved.
//!
//! When the directory no longer exists (deleted worktrees are common), known
//! worktree layouts are stripped first (`…/.claude/worktrees/<x>`); failing
//! that, the nearest existing ancestor is used if it lies inside a repository
//! (never the home directory itself, which may be a dotfiles repository).

use globset::{Glob, GlobMatcher};
use std::path::{Path, PathBuf};
use tracti_model::{Project, ResolveMethod};

#[derive(Debug, Clone)]
pub struct Rule {
    pub pattern: String,
    matcher: GlobMatcher,
    pub project: String,
    pub name: Option<String>,
}

impl Rule {
    /// `pattern` is a path glob; `~/` expands to `home`. A pattern also
    /// matches everything below the directories it matches.
    pub fn new(
        pattern: &str,
        project: &str,
        name: Option<&str>,
        home: &Path,
    ) -> Result<Rule, globset::Error> {
        let expanded = match pattern.strip_prefix("~/") {
            Some(rest) => format!("{}/{rest}", home.display()),
            None => pattern.to_string(),
        };
        let expanded = expanded.trim_end_matches('/');
        let matcher = Glob::new(&format!("{{{expanded},{expanded}/**}}"))?.compile_matcher();
        Ok(Rule {
            pattern: pattern.to_string(),
            matcher,
            project: project.to_string(),
            name: name.map(str::to_string),
        })
    }

    pub fn matches(&self, cwd: &str) -> bool {
        self.matcher.is_match(cwd)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Resolution {
    pub project: Option<Project>,
    pub method: ResolveMethod,
}

#[derive(Debug, Clone, Default)]
pub struct Resolver {
    pub rules: Vec<Rule>,
    /// The home directory: never used as a fallback ancestor.
    pub home: Option<PathBuf>,
}

impl Resolver {
    pub fn new(rules: Vec<Rule>, home: Option<PathBuf>) -> Resolver {
        Resolver { rules, home }
    }

    /// The first `[[rules]]` entry matching `cwd`, if any. Needs no
    /// filesystem access, so it also applies to other machines' paths.
    pub fn resolve_rule(&self, cwd: &str) -> Option<Resolution> {
        let rule = self.rules.iter().find(|r| r.matches(cwd))?;
        let name = rule
            .name
            .clone()
            .unwrap_or_else(|| name_from_id(&rule.project));
        Some(Resolution {
            project: Some(Project {
                id: rule.project.clone(),
                name,
                root: None,
                remote: None,
            }),
            method: ResolveMethod::Rule,
        })
    }

    pub fn resolve(&self, cwd: &str, tool_remote: Option<&str>) -> Resolution {
        if let Some(r) = self.resolve_rule(cwd) {
            return r;
        }

        let path = Path::new(cwd);
        let (candidate, stripped) = if path.exists() {
            (Some(path.to_path_buf()), false)
        } else {
            match strip_worktree_layout(cwd) {
                Some(p) if p.exists() => (Some(p), true),
                _ => (self.existing_ancestor_in_repo(path), true),
            }
        };
        if let Some(dir) = candidate
            && let Some(repo) = inspect_git(&dir)
        {
            let method = if stripped {
                ResolveMethod::Heuristic
            } else {
                ResolveMethod::Git
            };
            return Resolution {
                project: Some(repo.into_project()),
                method,
            };
        }

        if let Some(remote) = tool_remote.and_then(normalize_remote) {
            return Resolution {
                project: Some(Project {
                    name: name_from_id(&remote),
                    id: remote.clone(),
                    root: None,
                    remote: Some(remote),
                }),
                method: ResolveMethod::ToolMetadata,
            };
        }
        Resolution {
            project: None,
            method: ResolveMethod::Unresolved,
        }
    }
}

impl Resolver {
    /// For a deleted directory: its nearest existing ancestor, if that
    /// ancestor is inside a repository whose root is neither the home
    /// directory nor above it.
    fn existing_ancestor_in_repo(&self, path: &Path) -> Option<PathBuf> {
        let ancestor = path.ancestors().skip(1).find(|a| a.exists())?;
        let home = self.home.as_deref();
        if Some(ancestor) == home || home.is_some_and(|h| h.starts_with(ancestor)) {
            return None;
        }
        let repo = inspect_git(ancestor)?;
        let root_ok = home.is_none_or(|h| repo.root != h && !h.starts_with(&repo.root));
        root_ok.then(|| ancestor.to_path_buf())
    }
}

/// `/r/.claude/worktrees/x/sub` → `/r`; also `.worktrees/` and `worktrees/`.
fn strip_worktree_layout(cwd: &str) -> Option<PathBuf> {
    for marker in ["/.claude/worktrees/", "/.worktrees/", "/worktrees/"] {
        if let Some(i) = cwd.find(marker) {
            return Some(PathBuf::from(&cwd[..i]));
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq)]
struct Repo {
    root: PathBuf,
    remote: Option<String>,
}

impl Repo {
    fn into_project(self) -> Project {
        let root = self.root.display().to_string();
        match self.remote {
            Some(r) => Project {
                name: name_from_id(&r),
                id: r.clone(),
                root: Some(root),
                remote: Some(r),
            },
            None => Project {
                name: self
                    .root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| root.clone()),
                id: format!("local:{root}"),
                root: Some(root),
                remote: None,
            },
        }
    }
}

/// Find the repository containing `dir`, folding linked worktrees into the
/// main repository. Reads `.git` files directly; never runs `git`.
fn inspect_git(dir: &Path) -> Option<Repo> {
    let mut cur = Some(dir);
    while let Some(d) = cur {
        let dotgit = d.join(".git");
        if dotgit.is_dir() {
            return Some(Repo {
                root: d.to_path_buf(),
                remote: remote_from_config(&dotgit.join("config")),
            });
        }
        if dotgit.is_file() {
            let content = std::fs::read_to_string(&dotgit).ok()?;
            let gitdir = content
                .lines()
                .find_map(|l| l.strip_prefix("gitdir:"))
                .map(str::trim)?;
            let gitdir = if Path::new(gitdir).is_absolute() {
                PathBuf::from(gitdir)
            } else {
                d.join(gitdir)
            };
            // Linked worktree: <common>/worktrees/<name>, with a `commondir` file.
            let common = std::fs::read_to_string(gitdir.join("commondir"))
                .ok()
                .map(|c| {
                    let c = c.trim();
                    if Path::new(c).is_absolute() {
                        PathBuf::from(c)
                    } else {
                        gitdir.join(c)
                    }
                })
                .and_then(|p| p.canonicalize().ok());
            return Some(match common {
                Some(common) => {
                    let root = if common.file_name().is_some_and(|n| n == ".git") {
                        common
                            .parent()
                            .map(Path::to_path_buf)
                            .unwrap_or_else(|| d.to_path_buf())
                    } else {
                        common.clone() // bare repository
                    };
                    Repo {
                        root,
                        remote: remote_from_config(&common.join("config")),
                    }
                }
                // Submodule or unusual layout: the gitdir holds the config.
                None => Repo {
                    root: d.to_path_buf(),
                    remote: remote_from_config(&gitdir.join("config")),
                },
            });
        }
        cur = d.parent();
    }
    None
}

/// The `origin` remote URL (else the first remote) from a git config file, normalized.
fn remote_from_config(config: &Path) -> Option<String> {
    let text = std::fs::read_to_string(config).ok()?;
    let mut section = String::new();
    let mut first: Option<String> = None;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            section = line.to_string();
            continue;
        }
        if !section.starts_with("[remote ") {
            continue;
        }
        if let Some(url) = line
            .strip_prefix("url")
            .map(str::trim_start)
            .and_then(|r| r.strip_prefix('='))
        {
            let url = url.trim();
            if section == "[remote \"origin\"]" {
                return normalize_remote(url);
            }
            first.get_or_insert_with(|| url.to_string());
        }
    }
    first.and_then(|u| normalize_remote(&u))
}

/// `git@github.com:Owner/Repo.git`, `https://user@github.com/Owner/Repo` →
/// `github.com/Owner/Repo`. Host is lowercased; path case is kept.
pub fn normalize_remote(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let rest = if let Some((_, r)) = url.split_once("://") {
        r.to_string()
    } else if let Some((host, path)) = url.split_once(':').filter(|(h, _)| !h.contains('/')) {
        format!("{host}/{path}") // scp-like syntax
    } else {
        return Some(format!("local:{}", url.trim_end_matches('/')));
    };
    let rest = rest.rsplit_once('@').map_or(rest.as_str(), |(_, r)| r);
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    let path = path
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .trim_end_matches('/');
    if path.is_empty() {
        return None;
    }
    Some(format!("{host}/{path}"))
}

fn name_from_id(id: &str) -> String {
    id.trim_end_matches('/')
        .rsplit(['/', ':'])
        .next()
        .unwrap_or(id)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_remotes() {
        for (input, want) in [
            ("git@github.com:Owner/Repo.git", "github.com/Owner/Repo"),
            ("https://github.com/Owner/Repo.git", "github.com/Owner/Repo"),
            (
                "https://user:tok@GitHub.com/Owner/Repo/",
                "github.com/Owner/Repo",
            ),
            (
                "ssh://git@github.com:22/Owner/Repo.git",
                "github.com/Owner/Repo",
            ),
        ] {
            assert_eq!(normalize_remote(input).as_deref(), Some(want), "{input}");
        }
        assert_eq!(
            normalize_remote("/srv/git/repo.git").as_deref(),
            Some("local:/srv/git/repo.git")
        );
    }

    fn init_repo(root: &Path, remote: Option<&str>) {
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let cfg = match remote {
            Some(r) => format!(
                "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = {r}\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n"
            ),
            None => "[core]\n\tbare = false\n".into(),
        };
        std::fs::write(root.join(".git/config"), cfg).unwrap();
    }

    #[test]
    fn worktree_folds_into_main_repo() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("repo");
        init_repo(&main, Some("git@github.com:me/repo.git"));
        // A linked worktree elsewhere.
        let wt = dir.path().join("repo-wt-feature");
        let admin = main.join(".git/worktrees/feature");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        std::fs::create_dir_all(wt.join("src")).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();

        let r = Resolver::default();
        let a = r.resolve(main.to_str().unwrap(), None);
        let b = r.resolve(wt.join("src").to_str().unwrap(), None);
        assert_eq!(a.method, ResolveMethod::Git);
        assert_eq!(a.project.as_ref().unwrap().id, "github.com/me/repo");
        assert_eq!(
            b.project,
            a.project.clone().map(|mut p| {
                p.root = b.project.as_ref().unwrap().root.clone();
                p
            })
        );
        assert_eq!(b.project.unwrap().name, "repo");
    }

    #[test]
    fn local_repo_without_remote() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("scratch");
        init_repo(&main, None);
        let res = Resolver::default().resolve(main.to_str().unwrap(), None);
        let p = res.project.unwrap();
        assert!(p.id.starts_with("local:"));
        assert_eq!(p.name, "scratch");
    }

    #[test]
    fn deleted_claude_worktree_strips_to_repo() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("repo");
        init_repo(&main, Some("https://github.com/me/repo"));
        let gone = main.join(".claude/worktrees/audit-x/sub");
        let res = Resolver::default().resolve(gone.to_str().unwrap(), None);
        assert_eq!(res.method, ResolveMethod::Heuristic);
        assert_eq!(res.project.unwrap().id, "github.com/me/repo");
    }

    #[test]
    fn deleted_subdirectory_falls_back_to_enclosing_repo_but_not_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let main = home.join("code/repo");
        init_repo(&main, Some("https://github.com/me/repo"));
        let r = Resolver::new(vec![], Some(home.clone()));
        let res = r.resolve(main.join("lanes/claude-1/lean").to_str().unwrap(), None);
        assert_eq!(res.method, ResolveMethod::Heuristic);
        assert_eq!(res.project.unwrap().id, "github.com/me/repo");

        // A deleted sibling of the repo must not be claimed by anything.
        let res = r.resolve(home.join("code/repo-wt-gone").to_str().unwrap(), None);
        assert_eq!(res.method, ResolveMethod::Unresolved);

        // Even when the home directory itself is a (dotfiles) repository.
        init_repo(&home, Some("https://github.com/me/dotfiles"));
        let res = r.resolve(home.join("code/repo-wt-gone").to_str().unwrap(), None);
        assert_eq!(res.method, ResolveMethod::Unresolved);
        let res = r.resolve(home.join("deleted-dir").to_str().unwrap(), None);
        assert_eq!(res.method, ResolveMethod::Unresolved);
    }

    #[test]
    fn rules_win_and_tool_metadata_is_a_fallback() {
        let home = Path::new("/home/me");
        let rules = vec![
            Rule::new(
                "~/.local/share/myproj",
                "github.com/me/myproj",
                Some("myproj"),
                home,
            )
            .unwrap(),
        ];
        let r = Resolver::new(rules, None);
        let res = r.resolve("/home/me/.local/share/myproj/lanes/claude-1", None);
        assert_eq!(res.method, ResolveMethod::Rule);
        assert_eq!(res.project.unwrap().name, "myproj");

        let res = r.resolve(
            "/nonexistent/path",
            Some("https://github.com/me/trading.git"),
        );
        assert_eq!(res.method, ResolveMethod::ToolMetadata);
        assert_eq!(res.project.unwrap().id, "github.com/me/trading");

        let res = r.resolve("/nonexistent/path", None);
        assert_eq!(
            res,
            Resolution {
                project: None,
                method: ResolveMethod::Unresolved
            }
        );
    }
}
