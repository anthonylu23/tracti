#!/usr/bin/env bash
# Build tracti's desktop app as a macOS .app bundle.
#
#   scripts/bundle-mac.sh [--install|--release]
#
# By default, write a separate Tracti Dev bundle in desktop/target.
# --install upgrades the installed app or installs it in ~/Applications.
# --release packages the production bundle for CI. All builds are signed
# ad hoc and are not notarized.
# Run on a Mac with the toolchain desktop/rust-toolchain.toml names.
set -euo pipefail

usage() {
  sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//' >&2
  exit 2
}

[[ $# -le 1 ]] || usage
install=false
id=io.github.anthonylu23.tracti
name=tracti
case ${1-} in
  "") id=$id.dev; name="Tracti Dev" ;;
  --release) ;;
  --install) install=true ;;
  *) usage ;;
esac
[[ $(uname -s) == Darwin ]] || { echo "bundle-mac: run this on macOS" >&2; exit 1; }

cd "$(dirname "$0")/../desktop"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
build=$version
if [[ ${TRACTI_BUILD_VERSION-} == "$version-dev."* ]]; then
  build=${TRACTI_BUILD_VERSION##*.}
  [[ $build =~ ^[1-9][0-9]*$ ]] || usage
fi
cargo build --release --locked

# Keep production bundles out of the build tree except during packaging.
work=$(mktemp -d target/.bundle.XXXXXXXX)
trap 'rm -rf "$work"' EXIT
app="$work/tracti.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp target/release/tracti-desktop "$app/Contents/MacOS/tracti-desktop"
# The cactus icon: every size iconutil wants, from the 1024 px master.
iconset=$work/AppIcon.iconset
mkdir -p "$iconset"
for px in 16 32 128 256 512; do
  sips -z $px $px ../assets/icon-1024.png --out "$iconset/icon_${px}x${px}.png" >/dev/null
  sips -z $((px * 2)) $((px * 2)) ../assets/icon-1024.png --out "$iconset/icon_${px}x${px}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/AppIcon.icns"

cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>$name</string>
  <key>CFBundleDisplayName</key><string>$name</string>
  <key>CFBundleIdentifier</key><string>$id</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundleExecutable</key><string>tracti-desktop</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${version}</string>
  <key>CFBundleVersion</key><string>${build}</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
</dict>
</plist>
PLIST
codesign --force --sign - "$app"
codesign --verify --strict "$app"
if $install; then
  "$app/Contents/MacOS/tracti-desktop" --install
else
  rm -rf target/tracti.app
  mv "$app" target/tracti.app
  echo "bundle-mac: $PWD/target/tracti.app ($version)"
fi
