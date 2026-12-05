#!/bin/sh
set -eu
ROOT=$(CDPATH='' cd -- "$(dirname "$0")/../.." && pwd)
OUT=${1:-"$ROOT/target/desktop/Nanoctl.app"}
APP="$OUT"
VERSION=$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$ROOT/apps/desktop/Cargo.toml" | head -n 1)
if [ -z "$VERSION" ]; then
  printf 'could not read version from %s\n' "$ROOT/apps/desktop/Cargo.toml" >&2
  exit 1
fi
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cargo build --manifest-path "$ROOT/apps/desktop/Cargo.toml" --release
cp "$ROOT/apps/desktop/target/release/nanoctl-desktop" "$APP/Contents/MacOS/nanoctl-desktop"
ICON_TMP=$(mktemp -d)
trap 'rm -rf "$ICON_TMP"' EXIT
ICONSET="$ICON_TMP/Nanoctl.iconset"
mkdir -p "$ICONSET"
make_icon() {
  sips -z "$2" "$2" "$ROOT/apps/desktop/assets/icon.png" --out "$ICONSET/$1" >/dev/null
}
make_icon icon_16x16.png 16
make_icon icon_16x16@2x.png 32
make_icon icon_32x32.png 32
make_icon icon_32x32@2x.png 64
make_icon icon_128x128.png 128
make_icon icon_128x128@2x.png 256
make_icon icon_256x256.png 256
make_icon icon_256x256@2x.png 512
make_icon icon_512x512.png 512
make_icon icon_512x512@2x.png 1024
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/Nanoctl.icns"
if [ ! -x "$ROOT/crates/nanoctl-agent/target/release/nanoctl" ]; then
  (cd "$ROOT" && bun run scripts/cargo.ts build --release --features media)
fi
cp "$ROOT/crates/nanoctl-agent/target/release/nanoctl" "$APP/Contents/MacOS/nanoctl-agent"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleName</key><string>Nanoctl</string>
<key>CFBundleDisplayName</key><string>Nanoctl</string>
<key>CFBundleIdentifier</key><string>dev.nanoctl.desktop</string>
<key>CFBundleVersion</key><string>1</string>
<key>CFBundleShortVersionString</key><string>$VERSION</string>
<key>CFBundleExecutable</key><string>nanoctl-desktop</string>
<key>CFBundleIconFile</key><string>Nanoctl</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>LSMinimumSystemVersion</key><string>14.0</string>
<key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST
chmod +x "$APP/Contents/MacOS/nanoctl-desktop" "$APP/Contents/MacOS/nanoctl-agent"
sign_identity=${NANOCTL_MACOS_SIGN_IDENTITY:--}
sign_code() {
  if [ "$sign_identity" = - ]; then
    codesign --force --sign - "$1"
  else
    codesign --force --options runtime --timestamp --sign "$sign_identity" "$1"
  fi
}
sign_code "$APP/Contents/MacOS/nanoctl-agent"
sign_code "$APP"
codesign --verify --deep --strict "$APP"
printf '%s\n' "$APP"
