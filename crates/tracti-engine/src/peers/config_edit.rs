//! Adding and removing `[[peers]]` in `config.toml`, keeping everything
//! else in the file (comments, order, other tables) as the user wrote it.

use crate::config::{Config, PeerConfig};
use std::path::Path;
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, value};
use tracti_model::ApiError;
use tracti_model::api::ApiResult;

fn read(path: &Path) -> ApiResult<DocumentMut> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(ApiError::internal(format!(
                "reading {}: {e}",
                path.display()
            )));
        }
    };
    text.parse::<DocumentMut>()
        .map_err(|e| ApiError::invalid(format!("{} is not valid TOML: {e}", path.display())))
}

/// Check the edited file still loads, then replace the old one in one step.
fn write(path: &Path, doc: &DocumentMut) -> ApiResult<()> {
    let text = doc.to_string();
    toml::from_str::<Config>(&text).map_err(|e| {
        ApiError::invalid(format!(
            "the edit would leave {} invalid: {e}",
            path.display()
        ))
    })?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| ApiError::internal(format!("creating {}: {e}", dir.display())))?;
    }
    let tmp = path.with_extension("toml.tracti-tmp");
    std::fs::write(&tmp, text)
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            ApiError::internal(format!("writing {}: {e}", path.display()))
        })
}

fn peers(doc: &DocumentMut) -> ApiResult<Option<&ArrayOfTables>> {
    match doc.get("peers") {
        None => Ok(None),
        Some(Item::ArrayOfTables(a)) => Ok(Some(a)),
        Some(_) => Err(ApiError::invalid(
            "`peers` in the config is not a list of [[peers]] tables; edit it by hand",
        )),
    }
}

/// Append a `[[peers]]` entry. Invalid if one with the same `ssh` exists.
pub fn add_peer(path: &Path, peer: &PeerConfig) -> ApiResult<()> {
    let ssh = peer.ssh.trim();
    if ssh.is_empty() || ssh.starts_with('-') || ssh.contains(char::is_whitespace) {
        return Err(ApiError::invalid(format!(
            "`{}` is not an SSH destination (host, user@host or a ~/.ssh/config alias)",
            peer.ssh
        )));
    }
    let mut doc = read(path)?;
    if peers(&doc)?.is_some_and(|a| {
        a.iter()
            .any(|t| t.get("ssh").and_then(|v| v.as_str()) == Some(ssh))
    }) {
        return Err(ApiError::invalid(format!("{ssh} is already a peer")));
    }
    let mut t = Table::new();
    t.insert("ssh", value(ssh));
    if let Some(c) = peer
        .command
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        t.insert("command", value(c));
    }
    match doc.get_mut("peers") {
        Some(Item::ArrayOfTables(a)) => a.push(t),
        _ => {
            let mut a = ArrayOfTables::new();
            a.push(t);
            doc.insert("peers", Item::ArrayOfTables(a));
        }
    }
    write(path, &doc)
}

/// Remove the `[[peers]]` entry with this `ssh`. Not found if there is none.
pub fn remove_peer(path: &Path, ssh: &str) -> ApiResult<()> {
    let mut doc = read(path)?;
    let at = peers(&doc)?.and_then(|a| {
        a.iter()
            .position(|t| t.get("ssh").and_then(|v| v.as_str()) == Some(ssh))
    });
    let Some(i) = at else {
        return Err(ApiError::not_found(format!("{ssh} is not a peer")));
    };
    let Some(Item::ArrayOfTables(a)) = doc.get_mut("peers") else {
        unreachable!("checked above");
    };
    a.remove(i);
    if a.is_empty() {
        doc.remove("peers");
    }
    write(path, &doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracti_model::ApiErrorKind;

    const CONFIG: &str = r#"# My machines.
[machine]
name = "box"

[[peers]]
ssh = "you@desktop" # the big one

# Old checkouts.
[[rules]]
path = "~/old"
project = "github.com/x/y"
"#;

    fn peer(ssh: &str) -> PeerConfig {
        PeerConfig {
            ssh: ssh.into(),
            command: None,
        }
    }

    #[test]
    fn adds_and_removes_keeping_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, CONFIG).unwrap();

        add_peer(
            &path,
            &PeerConfig {
                ssh: "laptop.tail0.ts.net".into(),
                command: Some("/opt/tracti sync export".into()),
            },
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# My machines.\n[machine]"));
        assert!(text.contains("ssh = \"you@desktop\" # the big one"));
        assert!(text.contains("# Old checkouts.\n[[rules]]"));
        let cfg = Config::load(&path).unwrap();
        assert_eq!(
            cfg.peers.iter().map(|p| p.ssh.as_str()).collect::<Vec<_>>(),
            ["you@desktop", "laptop.tail0.ts.net"]
        );
        assert_eq!(
            cfg.peers[1].command.as_deref(),
            Some("/opt/tracti sync export")
        );
        assert_eq!(cfg.rules.len(), 1);

        let dup = add_peer(&path, &peer("you@desktop")).unwrap_err();
        assert_eq!(dup.kind, ApiErrorKind::InvalidArgument);
        let bad = add_peer(&path, &peer("-oProxyCommand=x")).unwrap_err();
        assert_eq!(bad.kind, ApiErrorKind::InvalidArgument);

        remove_peer(&path, "you@desktop").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("you@desktop"));
        assert!(text.contains("# Old checkouts."));
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.peers.len(), 1);
        assert_eq!(
            remove_peer(&path, "you@desktop").unwrap_err().kind,
            ApiErrorKind::NotFound
        );
        remove_peer(&path, "laptop.tail0.ts.net").unwrap();
        assert!(Config::load(&path).unwrap().peers.is_empty());
        assert!(!std::fs::read_to_string(&path).unwrap().contains("peers"));
    }

    #[test]
    fn creates_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/config.toml");
        add_peer(&path, &peer("box")).unwrap();
        assert_eq!(Config::load(&path).unwrap().peers, vec![peer("box")]);
        assert_eq!(
            remove_peer(&dir.path().join("none.toml"), "box")
                .unwrap_err()
                .kind,
            ApiErrorKind::NotFound
        );
    }

    #[test]
    fn refuses_to_break_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "peers = 3\n").unwrap();
        assert_eq!(
            add_peer(&path, &peer("box")).unwrap_err().kind,
            ApiErrorKind::InvalidArgument
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "peers = 3\n");
    }
}
