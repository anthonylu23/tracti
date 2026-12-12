//! Identifiers: providers and the uniform [`NodeId`] scheme.
//!
//! Every addressable thing in `tracti` has a typed string id, so any API that
//! takes "a node" accepts any kind of node:
//!
//! | Kind     | Form                              | Example                         |
//! |----------|-----------------------------------|---------------------------------|
//! | account  | `acct:<provider>:<account_id>`    | `acct:claude:fa5e…`             |
//! | project  | `proj:<project_id>`               | `proj:github.com/me/myproj`     |
//! | machine  | `machine:<name>`                  | `machine:box1`                  |
//! | session  | `sess:<provider>:<session_id>`    | `sess:codex:01a2…`              |
//! | provider | `provider:<provider>`             | `provider:codex`                |
//! | model    | `model:<model>`                   | `model:claude-opus-5-5`         |
//! | tag      | `tag:<tag>`                       | `tag:team/lane-3`               |
//! | misc     | `misc:<provider>:<account_id>`    | `misc:claude:fa5e…`             |
//! | misc (Claude/GPT) | `misc:antigravity:group:3p:<account_id>` | `misc:antigravity:group:3p:abc` |
//! | pane     | `pane:<REX_BLOCK>`                | `pane:block:01a2…`              |
//!
//! Account nodes use [`account_key`]. The key `unknown` denotes missing
//! ownership and `=unknown` denotes the literal account ID `unknown`.
//! Project ids may themselves contain `:` or `/`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// An agentic tool whose usage `tracti` tracks.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    /// Anthropic Claude Code.
    Claude,
    /// OpenAI Codex CLI.
    Codex,
    /// Google Antigravity CLI.
    Antigravity,
}

impl Provider {
    pub const ALL: [Provider; 3] = [Provider::Claude, Provider::Codex, Provider::Antigravity];

    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
            Provider::Antigravity => "antigravity",
        }
    }

    /// A short label for narrow columns (`agy` for Antigravity, as its CLI).
    pub fn short(self) -> &'static str {
        match self {
            Provider::Antigravity => "agy",
            p => p.as_str(),
        }
    }

    /// Two letters, for the narrowest columns.
    pub fn abbr(self) -> &'static str {
        match self {
            Provider::Claude => "cl",
            Provider::Codex => "cx",
            Provider::Antigravity => "ag",
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Provider {
    type Err = ParseIdError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "claude" => Ok(Provider::Claude),
            "codex" => Ok(Provider::Codex),
            "antigravity" | "agy" => Ok(Provider::Antigravity),
            other => Err(ParseIdError(format!("unknown provider `{other}`"))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ParseIdError(pub String);

/// A typed reference to any node in the usage tree. Serialized as its string form.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NodeId {
    Account {
        provider: Provider,
        account_id: String,
    },
    Project(String),
    Machine(String),
    Session {
        provider: Provider,
        session_id: String,
    },
    Provider(Provider),
    Model(String),
    /// A `TRACTI_TAG` tag; as a filter it matches the tag and every tag
    /// below it (`tag:team` matches `team/lane-3`).
    Tag(String),
    /// A Rex pane, by its `REX_BLOCK` value (e.g. `block:01a2…`).
    Pane(String),
    /// Account-level usage not explained by any machine-local session.
    Misc {
        provider: Provider,
        account_id: String,
        /// Empty for the default pool. Additional pools are addressed as
        /// `misc:antigravity:group:3p:<account>`.
        scope: String,
    },
}

/// Account grouping keys reserve `unknown` for requests with no owner.
/// The SQL expression for `Dim::Account` uses the same escaping.
pub fn account_key(id: &str) -> String {
    if id == "unknown" || id.starts_with('=') {
        format!("={id}")
    } else {
        id.to_owned()
    }
}

pub fn account_id(key: &str) -> Option<&str> {
    match key {
        "unknown" => None,
        "=unknown" => Some("unknown"),
        k if k.starts_with("==") => Some(&k[1..]),
        k => Some(k),
    }
}

impl NodeId {
    pub fn kind(&self) -> &'static str {
        match self {
            NodeId::Account { .. } => "acct",
            NodeId::Project(_) => "proj",
            NodeId::Machine(_) => "machine",
            NodeId::Session { .. } => "sess",
            NodeId::Provider(_) => "provider",
            NodeId::Model(_) => "model",
            NodeId::Tag(_) => "tag",
            NodeId::Pane(_) => "pane",
            NodeId::Misc { .. } => "misc",
        }
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NodeId::Account {
                provider,
                account_id,
            } => write!(f, "acct:{provider}:{account_id}"),
            NodeId::Project(p) => write!(f, "proj:{p}"),
            NodeId::Machine(m) => write!(f, "machine:{m}"),
            NodeId::Session {
                provider,
                session_id,
            } => write!(f, "sess:{provider}:{session_id}"),
            NodeId::Provider(p) => write!(f, "provider:{p}"),
            NodeId::Model(m) => write!(f, "model:{m}"),
            NodeId::Tag(t) => write!(f, "tag:{t}"),
            NodeId::Pane(b) => write!(f, "pane:{b}"),
            NodeId::Misc {
                provider,
                account_id,
                scope,
            } => {
                write!(f, "misc:{provider}:")?;
                if !scope.is_empty() {
                    write!(f, "{scope}:")?;
                }
                write!(f, "{account_id}")
            }
        }
    }
}

impl FromStr for NodeId {
    type Err = ParseIdError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (kind, rest) = s
            .split_once(':')
            .ok_or_else(|| ParseIdError(format!("node id `{s}` has no `kind:` prefix")))?;
        let nonempty = |v: &str| -> Result<String, ParseIdError> {
            if v.is_empty() {
                Err(ParseIdError(format!("node id `{s}` has an empty value")))
            } else {
                Ok(v.to_string())
            }
        };
        let provider_pair = || -> Result<(Provider, String), ParseIdError> {
            let (p, id) = rest.split_once(':').ok_or_else(|| {
                ParseIdError(format!("node id `{s}` needs `{kind}:<provider>:<id>`"))
            })?;
            Ok((p.parse()?, nonempty(id)?))
        };
        Ok(match kind {
            "acct" | "account" => {
                let (provider, account_id) = provider_pair()?;
                NodeId::Account {
                    provider,
                    account_id,
                }
            }
            "sess" | "session" => {
                let (provider, session_id) = provider_pair()?;
                NodeId::Session {
                    provider,
                    session_id,
                }
            }
            "misc" => {
                let (provider, account_id) = provider_pair()?;
                let (scope, account_id) = match (provider, account_id.strip_prefix("group:3p:")) {
                    (Provider::Antigravity, Some(id)) => ("group:3p".to_string(), nonempty(id)?),
                    _ => (String::new(), account_id),
                };
                NodeId::Misc {
                    provider,
                    account_id,
                    scope,
                }
            }
            "proj" | "project" => NodeId::Project(nonempty(rest)?),
            "machine" => NodeId::Machine(nonempty(rest)?),
            "provider" => NodeId::Provider(rest.parse()?),
            "model" => NodeId::Model(nonempty(rest)?),
            "tag" => NodeId::Tag(nonempty(rest)?),
            "pane" => NodeId::Pane(nonempty(rest)?),
            other => {
                return Err(ParseIdError(format!(
                    "unknown node kind `{other}` in `{s}`"
                )));
            }
        })
    }
}

impl Serialize for NodeId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for NodeId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for NodeId {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "NodeId".into()
    }
    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "description": "Typed node id: acct:<provider>:<id> | proj:<id> | machine:<name> | sess:<provider>:<id> | provider:<p> | model:<m> | tag:<t> | misc:<provider>:<id> | pane:<rex block>",
            "pattern": "^(acct|proj|machine|sess|provider|model|tag|misc|pane):.+$"
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_ids_round_trip() {
        for s in [
            "acct:claude:fa5e-1",
            "proj:github.com/me/myproj",
            "proj:local:/home/me/x",
            "machine:box1",
            "sess:codex:01a2:b",
            "provider:antigravity",
            "model:gpt-6.2-sol",
            "tag:team/lane-3",
            "misc:codex:acc",
            "misc:antigravity:group:3p:acc",
            "pane:block:01a2",
        ] {
            let id: NodeId = s.parse().unwrap();
            assert_eq!(id.to_string(), s, "round trip of {s}");
        }
    }

    #[test]
    fn node_id_errors() {
        assert!("nope".parse::<NodeId>().is_err());
        assert!("acct:claude".parse::<NodeId>().is_err());
        assert!("acct:bogus:x".parse::<NodeId>().is_err());
        assert!("proj:".parse::<NodeId>().is_err());
        assert!("pane:".parse::<NodeId>().is_err());
    }

    #[test]
    fn node_id_serde_is_a_string() {
        let id = NodeId::Machine("box1".into());
        assert_eq!(serde_json::to_string(&id).unwrap(), "\"machine:box1\"");
        let back: NodeId = serde_json::from_str("\"machine:box1\"").unwrap();
        assert_eq!(back, id);
    }
}
