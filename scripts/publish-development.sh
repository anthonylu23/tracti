#!/usr/bin/env bash
# Run from CI's dist directory after both platform builds have succeeded.
set -euo pipefail
[[ $GITHUB_REF == refs/heads/main && $GITHUB_EVENT_NAME == push ]]
tag="v$TRACTI_BUILD_VERSION"
pattern='^v[0-9]+\.[0-9]+\.[0-9]+-dev\.([1-9][0-9]*)$'
[[ $tag =~ $pattern && ${BASH_REMATCH[1]} == "$GITHUB_RUN_NUMBER" ]]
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

# A slow older CI run must never replace a newer successful build.
if ! previous=$(gh release view development --repo "$repo" --json name,isPrerelease,isDraft,assets); then
  gh release create development --repo "$repo" --target "$GITHUB_SHA" \
    --prerelease --latest=false --title "$tag" --notes "$notes" "${files[@]}"
  exit
fi
old=$(jq -er 'select(.isPrerelease and (.isDraft | not)) | .name' <<< "$previous")
[[ $old =~ $pattern ]]
if (( BASH_REMATCH[1] >= GITHUB_RUN_NUMBER )); then
  echo "Already published $old"
  exit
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
