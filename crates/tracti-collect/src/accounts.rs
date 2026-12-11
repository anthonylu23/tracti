//! Detect logged-in accounts and their plans from each tool's local state.
//!
//! Only identifiers and plan names are read. Access and refresh tokens are
//! never copied, logged or stored.

use crate::Roots;
use base64::Engine as _;
use serde_json::Value;
use std::path::Path;
use tracti_model::{DetectedAccount, Provider};

/// A login cached before a subscription change does not become newer on scan.
pub fn plan_time(
    roots: &Roots,
    account: &DetectedAccount,
) -> Option<chrono::DateTime<chrono::Utc>> {
    let path = match account.provider {
        Provider::Claude if account.source == "~/.claude.json" => roots.home.join(".claude.json"),
        Provider::Claude => roots.claude.join(".credentials.json"),
        Provider::Codex => roots.codex.join("auth.json"),
        Provider::Antigravity => return None,
    };
    Some(path.metadata().ok()?.modified().ok()?.into())
}

/// All accounts detectable on this machine.
pub fn detect(roots: &Roots) -> Vec<DetectedAccount> {
    let mut out = Vec::new();
    out.extend(detect_claude(roots));
    out.extend(detect_codex(roots));
    out.extend(detect_antigravity(roots));
    out
}

/// Antigravity: nothing local names the account except agy's own logs
/// (`log/cli-*.log`, one per run), which record the signed-in Google
/// account. The newest log that does gives the account, hashed like the
/// plan-meter poll does ([`crate::plan_meters::antigravity::account_from_log`]);
/// no plan is known.
pub fn detect_antigravity(roots: &Roots) -> Option<DetectedAccount> {
    const NEWEST: usize = 5;
    const MAX_LOG: u64 = 256 * 1024;
    let mut logs: Vec<std::path::PathBuf> = std::fs::read_dir(roots.antigravity.join("log"))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("cli-") && n.ends_with(".log"))
        })
        .collect();
    // Names carry the start time (`cli-20261207_042508.log`).
    logs.sort();
    logs.iter().rev().take(NEWEST).find_map(|p| {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(p)
            .ok()?
            .take(MAX_LOG)
            .read_to_end(&mut bytes)
            .ok()?;
        let account_id =
            crate::plan_meters::antigravity::account_from_log(&String::from_utf8_lossy(&bytes))?;
        Some(DetectedAccount {
            provider: Provider::Antigravity,
            account_id,
            plan: None,
            tier: None,
            source: "agy_log".into(),
        })
    })
}

fn read_json(path: &Path) -> Option<Value> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn str_at<'a>(v: &'a Value, ptr: &str) -> Option<&'a str> {
    v.pointer(ptr)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// Claude Code: `~/.claude.json` (`oauthAccount`) names the account and the
/// plan's display name; `~/.claude/.credentials.json` (Linux; the macOS
/// Keychain holds it there) adds `subscriptionType` and `rateLimitTier`.
pub fn detect_claude(roots: &Roots) -> Option<DetectedAccount> {
    let profile = read_json(&roots.home.join(".claude.json"));
    let creds = read_json(&roots.claude.join(".credentials.json"));

    let account_id = profile
        .as_ref()
        .and_then(|p| str_at(p, "/oauthAccount/accountUuid"))
        .or_else(|| {
            creds
                .as_ref()
                .and_then(|c| str_at(c, "/claudeAiOauth/accountUuid"))
        })?
        .to_string();

    let display = profile
        .as_ref()
        .and_then(|p| str_at(p, "/oauthAccount/planDisplayName"));
    let subscription = creds
        .as_ref()
        .and_then(|c| str_at(c, "/claudeAiOauth/subscriptionType"));
    let tier = creds
        .as_ref()
        .and_then(|c| str_at(c, "/claudeAiOauth/rateLimitTier"))
        .or_else(|| {
            profile
                .as_ref()
                .and_then(|p| str_at(p, "/oauthAccount/userRateLimitTier"))
        })
        .or_else(|| {
            profile
                .as_ref()
                .and_then(|p| str_at(p, "/oauthAccount/organizationRateLimitTier"))
        });

    let (plan, source) = match display {
        Some(d) => (Some(d.to_string()), "~/.claude.json"),
        None => (
            claude_plan_from(subscription, tier),
            "~/.claude/.credentials.json",
        ),
    };
    Some(DetectedAccount {
        provider: Provider::Claude,
        account_id,
        plan,
        tier: tier.map(str::to_string),
        source: source.into(),
    })
}

/// `max` + `default_claude_max_5x` → "Max 5x"; `pro` → "Pro".
pub fn claude_plan_from(subscription: Option<&str>, tier: Option<&str>) -> Option<String> {
    let sub = subscription?;
    let mut plan = title_case(sub);
    if let Some(mult) = tier.and_then(|t| t.rsplit('_').next()).filter(|m| {
        m.ends_with('x') && m[..m.len() - 1].chars().all(|c| c.is_ascii_digit()) && m.len() > 1
    }) {
        plan = format!("{plan} {mult}");
    }
    Some(plan)
}

/// Codex: `~/.codex/auth.json` holds `tokens.account_id` and an OpenID
/// `id_token` whose claims include `chatgpt_plan_type`. The JWT payload is
/// decoded without verification: it is only used as a label.
pub fn detect_codex(roots: &Roots) -> Option<DetectedAccount> {
    let auth = read_json(&roots.codex.join("auth.json"))?;
    let claims = str_at(&auth, "/tokens/id_token").and_then(jwt_claims);
    let account_id = str_at(&auth, "/tokens/account_id")
        .map(str::to_string)
        .or_else(|| {
            claims.as_ref().and_then(|c| {
                str_at(c, "/https:~1~1api.openai.com~1auth/chatgpt_account_id").map(str::to_string)
            })
        })?;
    let plan_raw = claims.as_ref().and_then(|c| {
        str_at(c, "/https:~1~1api.openai.com~1auth/chatgpt_plan_type").map(str::to_string)
    });
    Some(DetectedAccount {
        provider: Provider::Codex,
        account_id,
        plan: plan_raw.as_deref().map(title_case),
        tier: plan_raw,
        source: "~/.codex/auth.json id_token".into(),
    })
}

pub(crate) fn jwt_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn title_case(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_plan_names() {
        assert_eq!(
            claude_plan_from(Some("max"), Some("default_claude_max_5x")).as_deref(),
            Some("Max 5x")
        );
        assert_eq!(
            claude_plan_from(Some("max"), Some("default_claude_max_20x")).as_deref(),
            Some("Max 20x")
        );
        assert_eq!(claude_plan_from(Some("pro"), None).as_deref(), Some("Pro"));
        assert_eq!(
            claude_plan_from(Some("pro"), Some("default_claude_ai")).as_deref(),
            Some("Pro")
        );
        assert_eq!(claude_plan_from(None, Some("x")), None);
    }

    #[test]
    fn detects_both_providers_without_touching_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let roots = Roots::under(dir.path());
        std::fs::create_dir_all(&roots.claude).unwrap();
        std::fs::create_dir_all(&roots.codex).unwrap();
        std::fs::write(
            dir.path().join(".claude.json"),
            r#"{"oauthAccount":{"accountUuid":"c-1","planDisplayName":"Ultra"}}"#,
        )
        .unwrap();
        std::fs::write(
            roots.claude.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"SECRET","subscriptionType":"max","rateLimitTier":"default_claude_max_5x"}}"#,
        )
        .unwrap();
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"https://api.openai.com/auth":{"chatgpt_plan_type":"plus","chatgpt_account_id":"o-1"}}"#);
        std::fs::write(
            roots.codex.join("auth.json"),
            format!(r#"{{"tokens":{{"id_token":"h.{claims}.s","access_token":"SECRET","account_id":"o-1"}}}}"#),
        )
        .unwrap();

        let found = detect(&roots);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].account_id, "c-1");
        assert_eq!(found[0].plan.as_deref(), Some("Ultra"));
        assert_eq!(found[0].tier.as_deref(), Some("default_claude_max_5x"));
        assert_eq!(found[1].account_id, "o-1");
        assert_eq!(found[1].plan.as_deref(), Some("Plus"));
        let dump = format!("{found:?}");
        assert!(!dump.contains("SECRET"));
    }

    #[test]
    fn antigravity_account_comes_from_the_newest_signed_in_log() {
        let dir = tempfile::tempdir().unwrap();
        let roots = Roots::under(dir.path());
        assert_eq!(detect_antigravity(&roots), None);
        let log = roots.antigravity.join("log");
        std::fs::create_dir_all(&log).unwrap();
        let line = |e: &str| {
            format!("I1207 server_oauth.go:221] applyAuthResult: email={e}, authMethod=consumer\n")
        };
        std::fs::write(log.join("cli-20261130_055455.log"), line("old@example.com")).unwrap();
        std::fs::write(log.join("cli-20261207_042508.log"), line("new@example.com")).unwrap();
        // The newest run was signed out: the one before it counts.
        std::fs::write(log.join("cli-20261207_050000.log"), "not logged in\n").unwrap();
        std::fs::write(log.join("other.log"), line("ignored@example.com")).unwrap();
        let a = detect_antigravity(&roots).unwrap();
        assert_eq!(a.provider, Provider::Antigravity);
        assert_eq!(
            Some(a.account_id),
            crate::plan_meters::antigravity::account_from_log(&line("new@example.com"))
        );
        assert_eq!((a.plan, a.source.as_str()), (None, "agy_log"));
        assert!(
            detect(&roots)
                .iter()
                .any(|a| a.provider == Provider::Antigravity)
        );
    }
}
