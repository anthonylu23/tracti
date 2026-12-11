//! The public release feed used by both local and remote clients.

use semver::Version;
use serde::Deserialize;
use std::time::Duration;
use tracti_model::{ApiError, Release, api::ApiResult};

const LATEST: &str = "https://api.github.com/repos/anthonylu23/tracti/releases/latest";

#[derive(Deserialize)]
struct Entry {
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

impl Entry {
    fn newer_than(self, current: &str) -> Option<Release> {
        if self.draft || self.prerelease {
            return None;
        }
        let tag = self.tag_name;
        let version = Version::parse(tag.strip_prefix('v').unwrap_or(&tag)).ok()?;
        let installed = Version::parse(current).ok()?;
        // A tag is also shown in a shell command. Accept only stable
        // major.minor.patch releases, as produced by the release workflow.
        (version.pre.is_empty()
            && version.build.is_empty()
            && version.cmp_precedence(&installed).is_gt())
        .then_some(Release { tag })
    }
}

pub fn available_update(current: &str) -> ApiResult<Option<Release>> {
    let response = ureq::get(LATEST)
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
    decode(response.into_body(), current)
}

fn decode(mut body: ureq::Body, current: &str) -> ApiResult<Option<Release>> {
    let entry: Entry = body
        .with_config()
        .limit(512 * 1024)
        .read_json()
        .map_err(|_| ApiError::unavailable("invalid release feed"))?;
    Ok(entry.newer_than(current))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_tag_is_used_from_the_feed() {
        let body = ureq::Body::builder().data(
            r#"{
            "tag_name":"v1.0.0", "draft":false, "prerelease":false,
            "html_url":"https://example.com/other", "body":"Release notes"
        }"#,
        );
        let update = decode(body, "0.1.0").unwrap().unwrap();
        assert_eq!(
            update.url(),
            "https://github.com/anthonylu23/tracti/releases/tag/v1.0.0"
        );
        for invalid in ["{}", "unavailable", r#"{"tag_name":"v1.0.0"}"#] {
            assert!(decode(ureq::Body::builder().data(invalid), "0.1.0").is_err());
        }
    }

    fn entry(tag: &str) -> Entry {
        Entry {
            tag_name: tag.into(),
            draft: false,
            prerelease: false,
        }
    }

    #[test]
    fn stable_versions_use_semver_and_keep_the_original_tag() {
        let update = entry("v0.10.0").newer_than("0.9.9").unwrap();
        assert_eq!(
            update.url(),
            "https://github.com/anthonylu23/tracti/releases/tag/v0.10.0"
        );
        assert!(entry("1.0.0").newer_than("1.0.0-rc.1").is_some());
        for tag in [
            "v0.9.8",
            "v0.9.9",
            "v1.0.0-beta",
            "v1.0.0+build",
            "nightly",
            "v1.0.0\nexit",
        ] {
            assert!(entry(tag).newer_than("0.9.9").is_none());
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
            assert!(e.newer_than("0.1.0").is_none());
        }
    }
}
