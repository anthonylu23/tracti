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
# git ls-remote --exit-code: 0 finds the release tag, 2 does not, 128 fails.
cat > git <<'STUB'
#!/usr/bin/env bash
[[ "$*" == "ls-remote --exit-code --tags https://example.invalid/example/tracti refs/tags/v"* ]] || exit 1
exit "${TAG_STATUS:-2}"
STUB
chmod +x gh git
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
# A tag that appeared during the build, or a failed lookup, publishes nothing.
for status in 0 128; do
  : > calls
  if TAG_STATUS=$status "$publisher" 2>/dev/null; then exit 1; fi
  test ! -s calls
done
# A lower version is refused whatever its run number, and a draft is reported.
sed 's/v0.1.5-dev.43/v0.1.10-dev.41/' previous > higher
sed 's/dev.43/dev.41/g; s/"isDraft":false/"isDraft":true/' previous > draft
for case in higher draft; do
  : > calls
  mv "$case" previous
  if "$publisher" 2>/dev/null; then exit 1; fi
  test "$(awk '{print $2}' calls)" = view
done
rm tracti-desktop-v*-aarch64-apple-darwin.tar.gz
if "$publisher"; then exit 1; fi
test "$(wc -l < calls)" -eq 1

check=$(dirname "$publisher")/check-development-base.sh
"$check" 0.1.5
if TAG_STATUS=0 "$check" 0.1.5 2>/dev/null; then exit 1; fi
if TAG_STATUS=128 "$check" 0.1.5; then exit 1; fi
