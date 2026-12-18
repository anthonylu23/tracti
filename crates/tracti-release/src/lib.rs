//! The public release feed used by both local and remote clients.

#[cfg(unix)]
pub mod install;

use semver::Version;
use serde::Deserialize;
use std::time::Duration;
use tracti_model::{ApiError, Release, UpdateChannel, api::ApiResult};

// CI stamps both workspaces without rewriting manifests or their lockfiles.
pub const VERSION: &str = match option_env!("TRACTI_BUILD_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

pub fn build_channel() -> UpdateChannel {
    if VERSION.contains("-dev.") {
        UpdateChannel::Development
    } else {
        UpdateChannel::Stable
    }
}

const DEVELOPMENT: &str =
    "https://api.github.com/repos/anthonylu23/tracti/releases/tags/development";

const LATEST: &str = "https://api.github.com/repos/anthonylu23/tracti/releases/latest";

#[derive(Deserialize)]
struct Entry {
    tag_name: String,
    name: Option<String>,
    draft: bool,
    prerelease: bool,
}

impl Entry {
    fn newer_than(self, current: &str, channel: UpdateChannel) -> Option<Release> {
        let tag = match channel {
            UpdateChannel::Stable if !self.draft && !self.prerelease => self.tag_name,
            UpdateChannel::Development
                if !self.draft && self.prerelease && self.tag_name == "development" =>
            {
                self.name?
            }
            _ => return None,
        };
        is_newer(&tag, current, channel).then_some(Release { tag })
    }
}

pub fn is_newer(tag: &str, current: &str, channel: UpdateChannel) -> bool {
    let Ok(version) = Version::parse(tag.strip_prefix('v').unwrap_or(tag)) else {
        return false;
    };
    let Ok(installed) = Version::parse(current) else {
        return false;
    };
    if !version.build.is_empty() {
        return false;
    }
    match channel {
        UpdateChannel::Stable => {
            version.pre.is_empty() && version.cmp_precedence(&installed).is_gt()
        }
        UpdateChannel::Development => {
            // A deliberate switch from stable may install a development build
            // of the same base version. Never cross back to an older base.
            let Some(run) = version.pre.as_str().strip_prefix("dev.") else {
                return false;
            };
            tag.starts_with('v')
                && run.parse::<u64>().is_ok_and(|n| n > 0)
                && (version.cmp_precedence(&installed).is_gt()
                    || (installed.pre.is_empty()
                        && (version.major, version.minor, version.patch)
                            == (installed.major, installed.minor, installed.patch)))
        }
    }
}

pub fn available_update(current: &str, channel: UpdateChannel) -> ApiResult<Option<Release>> {
    let url = match channel {
        UpdateChannel::Stable => LATEST,
        UpdateChannel::Development => DEVELOPMENT,
    };
    let response = ureq::get(url)
        .config()
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(5)))
        .user_agent("tracti")
        .build()
        .call()
        .map_err(|_| ApiError::unavailable("cannot reach the release feed"))?;
    if !response.status().is_success() {
        return Err(ApiError::unavailable("release feed unavailable"));
    }
    decode(response.into_body(), current, channel)
}

fn decode(
    mut body: ureq::Body,
    current: &str,
    channel: UpdateChannel,
) -> ApiResult<Option<Release>> {
    let entry: Entry = body
        .with_config()
        .limit(512 * 1024)
        .read_json()
        .map_err(|_| ApiError::unavailable("invalid release feed"))?;
    Ok(entry.newer_than(current, channel))
}

#[cfg(test)]
mod tests {
    use super::*;
    use UpdateChannel::*;

    #[test]
    fn only_the_tag_is_used_from_the_feed() {
        let body = ureq::Body::builder().data(
            r#"{
            "tag_name":"v1.0.0", "draft":false, "prerelease":false,
            "html_url":"https://example.com/other", "body":"Release notes"
        }"#,
        );
        let update = decode(body, "0.1.0", Stable).unwrap().unwrap();
        assert_eq!(
            update.url(),
            "https://github.com/anthonylu23/tracti/releases/tag/v1.0.0"
        );
        for invalid in ["{}", "unavailable", r#"{"tag_name":"v1.0.0"}"#] {
            assert!(decode(ureq::Body::builder().data(invalid), "0.1.0", Stable).is_err());
        }
    }

    fn entry(tag: &str) -> Entry {
        Entry {
            tag_name: tag.into(),
            name: None,
            draft: false,
            prerelease: false,
        }
    }

    #[test]
    fn stable_versions_use_semver_and_keep_the_original_tag() {
        let update = entry("v0.10.0").newer_than("0.9.9", Stable).unwrap();
        assert_eq!(
            update.url(),
            "https://github.com/anthonylu23/tracti/releases/tag/v0.10.0"
        );
        assert!(entry("1.0.0").newer_than("1.0.0-rc.1", Stable).is_some());
        for tag in [
            "v0.9.8",
            "v0.9.9",
            "v1.0.0-beta",
            "v1.0.0+build",
            "nightly",
            "v1.0.0\nexit",
        ] {
            assert!(entry(tag).newer_than("0.9.9", Stable).is_none());
        }
    }

    #[test]
    fn skip_unpublished_and_preview_releases_even_with_stable_tags() {
        for e in [
            Entry {
                draft: true,
                ..entry("v1.0.0")
            },
            Entry {
                prerelease: true,
                ..entry("v1.0.0")
            },
        ] {
            assert!(e.newer_than("0.1.0", Stable).is_none());
        }
    }

    #[test]
    fn development_requires_the_rolling_prerelease_and_monotone_build() {
        let entry = Entry {
            tag_name: "development".into(),
            draft: false,
            prerelease: true,
            name: Some("v1.2.3-dev.10".into()),
        };
        let release = entry.newer_than("1.2.3-dev.9", Development).unwrap();
        assert!(release.url().ends_with("/releases/tag/development"));
        assert!(!is_newer(&release.tag, "1.2.2", Stable));
        assert!(is_newer(&release.tag, "1.2.3", Development));
        assert!(is_newer("v1.2.3", "1.2.3-dev.10", Stable));
        for installed in ["1.2.3-dev.10", "1.2.3-dev.11", "1.2.4", "2.0.0-dev.1"] {
            assert!(!is_newer(&release.tag, installed, Development));
        }
        for bad in [
            "v1.2.3",
            "v1.2.3-dev.0",
            "v1.2.3-dev.01",
            "v1.2.3-dev.2+test",
            "v1.2.3-dev.2/extra",
            "1.2.3-dev.3",
            "v2.0.0-beta.1",
        ] {
            assert!(!is_newer(bad, "1.0.0", Development));
        }
        for (tag, draft, prerelease) in [
            ("other", false, true),
            ("development", true, true),
            ("development", false, false),
        ] {
            let e = Entry {
                tag_name: tag.into(),
                draft,
                prerelease,
                name: Some(release.tag.clone()),
            };
            assert!(e.newer_than("1.2.2", Development).is_none());
        }
    }
}
