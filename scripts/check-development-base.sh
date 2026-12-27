#!/usr/bin/env bash
# Refuse to publish a development build of a version that is already released.
#
#   scripts/check-development-base.sh MAJOR.MINOR.PATCH
#
# X.Y.Z-dev.N sorts before X.Y.Z, so after a release main must carry the next
# version. Otherwise Stable would offer the older release as an update.
set -euo pipefail
base=$1
status=0
git ls-remote --exit-code --tags "$GITHUB_SERVER_URL/$GITHUB_REPOSITORY" "refs/tags/v$base" >/dev/null || status=$?
case $status in
  2) ;; # No such tag.
  0)
    echo "::error::v$base is already released. Set the next version in Cargo.toml and desktop/Cargo.toml." >&2
    exit 1
    ;;
  *) exit "$status" ;;
esac
