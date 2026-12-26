#!/usr/bin/env bash
# Exercise publication offline. Every gh call goes to a local stub.
set -euo pipefail
publisher=$(cd "$(dirname "$0")" && pwd)/publish-development.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
export GITHUB_REF=refs/heads/main GITHUB_EVENT_NAME=push GITHUB_RUN_NUMBER=42
export GITHUB_REPOSITORY=example/tracti GITHUB_SERVER_URL=https://example.invalid GITHUB_SHA=abc
export TRACTI_BUILD_VERSION=0.1.5-dev.42
cat > gh <<'STUB'
#!/usr/bin/env bash
echo "$*" >> calls
case $2 in
  view) cat previous ;;
  upload) test ! -e fail ;;
esac
STUB
chmod +x gh
export PATH="$work:$PATH"
for name in tracti tracti-desktop; do
  for target in x86_64-unknown-linux-gnu aarch64-apple-darwin; do
    echo "$name" > "$name-v$TRACTI_BUILD_VERSION-$target.tar.gz"
  done
done
"$publisher" 2>/dev/null
grep -q '^release create development .*--prerelease --latest=false' calls
sha256sum --check "SHA256SUMS-v$TRACTI_BUILD_VERSION"
cat > previous <<'JSON'
{"name":"v0.1.5-dev.41","isPrerelease":true,"isDraft":false,"assets":[
  {"name":"SHA256SUMS-v0.1.5-dev.41"},
  {"name":"tracti-desktop-v0.1.5-dev.41-aarch64-apple-darwin.tar.gz"},
  {"name":"SHA256SUMS-v0.1.5-dev.40"},
  {"name":"other.txt"}]}
JSON
: > calls
"$publisher"
test "$(awk '{print $2}' calls | paste -sd ' ' -)" = 'view upload edit delete-asset'
grep -q 'delete-asset development SHA256SUMS-v0.1.5-dev.40 ' calls
: > calls
touch fail
if "$publisher"; then exit 1; fi
test "$(awk '{print $2}' calls | paste -sd ' ' -)" = 'view upload'
: > calls
sed 's/dev.41/dev.43/g' previous > newer
mv newer previous
"$publisher"
test "$(awk '{print $2}' calls)" = view
if GITHUB_REF=refs/heads/feature "$publisher"; then exit 1; fi
if TRACTI_BUILD_VERSION=0.1.5-dev.45 "$publisher"; then exit 1; fi
rm tracti-desktop-v*-aarch64-apple-darwin.tar.gz
if "$publisher"; then exit 1; fi
test "$(wc -l < calls)" -eq 1

# git ls-remote --exit-code: 0 finds the release tag, 2 does not, 128 fails.
cat > git <<'STUB'
#!/usr/bin/env bash
exit "$TAG_STATUS"
STUB
chmod +x git
check=$(dirname "$publisher")/check-development-base.sh
TAG_STATUS=2 "$check" 0.1.5
if TAG_STATUS=0 "$check" 0.1.5 2>/dev/null; then exit 1; fi
if TAG_STATUS=128 "$check" 0.1.5; then exit 1; fi
