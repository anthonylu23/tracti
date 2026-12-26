#!/usr/bin/env bash
# Run from CI's dist directory after both platform builds have succeeded.
set -euo pipefail
[[ $GITHUB_REF == refs/heads/main && $GITHUB_EVENT_NAME == push ]]
tag="v$TRACTI_BUILD_VERSION"
pattern='^v([0-9]+\.[0-9]+\.[0-9]+)-dev\.([1-9][0-9]*)$'
[[ $tag =~ $pattern && ${BASH_REMATCH[2]} == "$GITHUB_RUN_NUMBER" ]]
base=${BASH_REMATCH[1]}
repo=$GITHUB_REPOSITORY
notes="Development build of [main at $GITHUB_SHA]($GITHUB_SERVER_URL/$repo/tree/$GITHUB_SHA). Use the versioned packages and checksums below. The source archives belong to the original rolling tag. The macOS app is signed ad hoc and is not notarized."
files=()
for target in x86_64-unknown-linux-gnu aarch64-apple-darwin; do
  for name in tracti tracti-desktop; do
    archive="$name-$tag-$target.tar.gz"
    [[ -s $archive ]]
    files+=("$archive")
  done
done
sha256sum "${files[@]}" > "SHA256SUMS-$tag"
files+=("SHA256SUMS-$tag")

# The version may have been released while this build ran.
"$(dirname "$0")/check-development-base.sh" "$base"

# A slow older CI run must never replace a newer successful build.
if ! previous=$(gh release view development --repo "$repo" --json name,isPrerelease,isDraft,assets); then
  gh release create development --repo "$repo" --target "$GITHUB_SHA" \
    --prerelease --latest=false --title "$tag" --notes "$notes" "${files[@]}"
  exit
fi
if jq -e .isDraft <<< "$previous" >/dev/null; then
  echo "::error::The first publication was interrupted. Delete the draft release named development, then run this job again." >&2
  exit 1
fi
old=$(jq -er 'select(.isPrerelease) | .name' <<< "$previous")
[[ $old =~ $pattern ]]
if (( BASH_REMATCH[2] >= GITHUB_RUN_NUMBER )); then
  echo "Already published $old"
  exit
fi
if [[ $(printf '%s\n' "${BASH_REMATCH[1]}" "$base" | sort -V | tail -1) != "$base" ]]; then
  echo "::error::$tag is an earlier version than $old, so nobody on Development would get it. Raise the version." >&2
  exit 1
fi
# Publish the new title only after every version-specific file is available.
gh release upload development --repo "$repo" --clobber "${files[@]}"
gh release edit development --repo "$repo" --prerelease --latest=false --title "$tag" --notes "$notes"

# Retain one previous build for downloads that were already in progress.
while read -r file; do
  case "$file" in
    *"-$old-"*|"SHA256SUMS-$old"|*"-$tag-"*|"SHA256SUMS-$tag") continue ;;
  esac
  if [[ $file =~ ^(SHA256SUMS-|tracti-(desktop-)?)(v[0-9]+\.[0-9]+\.[0-9]+-dev\.[0-9]+)(-(aarch64-apple-darwin|x86_64-unknown-linux-gnu)\.tar\.gz)?$ ]]; then
    gh release delete-asset development "$file" --repo "$repo" --yes
  fi
done < <(jq -r '.assets[].name' <<< "$previous")
