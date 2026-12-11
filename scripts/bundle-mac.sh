#!/usr/bin/env bash
# Build tracti's desktop app as a macOS .app bundle.
#
#   scripts/bundle-mac.sh [--install]
#
# Builds desktop/ in release mode and writes desktop/target/tracti.app with an
# Info.plist, signed ad hoc (codesign -s -) so it runs on this Mac. With
# --install, copies it to ~/Applications. It is not notarized: copied to
# another Mac, Gatekeeper asks before the first launch (right-click > Open).
# Run on a Mac with the toolchain desktop/rust-toolchain.toml names.
set -euo pipefail

usage() {
  sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//' >&2
  exit 2
}

install=false
case ${1-} in
  "") ;;
  --install) install=true ;;
  *) usage ;;
esac
[[ $(uname -s) == Darwin ]] || { echo "bundle-mac: run this on macOS" >&2; exit 1; }

cd "$(dirname "$0")/../desktop"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
cargo build --release --locked

app=target/tracti.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp target/release/tracti-desktop "$app/Contents/MacOS/tracti-desktop"
# The cactus icon: every size iconutil wants, from the 1024 px master.
iconset=$(mktemp -d)/AppIcon.iconset
mkdir -p "$iconset"
for px in 16 32 128 256 512; do
  sips -z $px $px ../assets/icon-1024.png --out "$iconset/icon_${px}x${px}.png" >/dev/null
  sips -z $((px * 2)) $((px * 2)) ../assets/icon-1024.png --out "$iconset/icon_${px}x${px}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/AppIcon.icns"
rm -rf "$(dirname "$iconset")"

cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>tracti</string>
  <key>CFBundleDisplayName</key><string>tracti</string>
  <key>CFBundleIdentifier</key><string>io.github.anthonylu23.tracti</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundleExecutable</key><string>tracti-desktop</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${version}</string>
  <key>CFBundleVersion</key><string>${version}</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
</dict>
</plist>
PLIST
codesign --force --sign - "$app"
echo "bundle-mac: $PWD/$app ($version)"

if $install; then
  mkdir -p ~/Applications
  rm -rf ~/Applications/tracti.app
  cp -R "$app" ~/Applications/tracti.app
  echo "bundle-mac: installed ~/Applications/tracti.app"
fi
