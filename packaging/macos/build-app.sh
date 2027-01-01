#!/bin/sh
set -eu
ROOT=$(CDPATH='' cd -- "$(dirname "$0")/../.." && pwd)
OUT=${1:-"$ROOT/target/app/nanoctl.app"}
APP="$OUT"
VERSION=$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$ROOT/apps/nanoctl/Cargo.toml" | head -n 1)
if [ -z "$VERSION" ]; then
  printf 'could not read version from %s\n' "$ROOT/apps/nanoctl/Cargo.toml" >&2
  exit 1
fi
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
# The window has its own toolchain file, which only counts from inside its folder.
(cd "$ROOT/apps/nanoctl" && cargo build --release --locked)
cp "$ROOT/apps/nanoctl/target/release/nanoctl-app" "$APP/Contents/MacOS/nanoctl-app"
ICON_TMP=$(mktemp -d)
trap 'rm -rf "$ICON_TMP"' EXIT
ICONSET="$ICON_TMP/nanoctl.iconset"
mkdir -p "$ICONSET"
make_icon() {
  sips -z "$2" "$2" "$ROOT/apps/nanoctl/assets/icon.png" --out "$ICONSET/$1" >/dev/null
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
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/nanoctl.icns"
(
    . "$ROOT/packaging/build-svt.sh"
    build_svt
    cargo build --release --locked --features svt-av1 \
      --manifest-path "$ROOT/crates/nanoctl-agent/Cargo.toml"
)
cp "$ROOT/crates/nanoctl-agent/target/release/nanoctl" "$APP/Contents/MacOS/nanoctl"
if [ -n "${NANOCTL_AV2:-}" ]; then
  mkdir -p "$APP/Contents/Helpers"
  cp "$NANOCTL_AV2/nanoctl-av2-v1" "$APP/Contents/Helpers/"
  cp "$NANOCTL_AV2/dav2d-COPYING.txt" "$APP/Contents/Resources/"
  chmod +x "$APP/Contents/Helpers/nanoctl-av2-v1"
  codesign --force --identifier dev.nanoctl.app --sign "${NANOCTL_MACOS_SIGN_IDENTITY:--}" \
    "$APP/Contents/Helpers/nanoctl-av2-v1"
fi
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleName</key><string>nanoctl</string>
<key>CFBundleDisplayName</key><string>nanoctl</string>
<key>CFBundleIdentifier</key><string>dev.nanoctl.app</string>
<key>CFBundleVersion</key><string>1</string>
<key>CFBundleShortVersionString</key><string>$VERSION</string>
<key>CFBundleExecutable</key><string>nanoctl-app</string>
<key>CFBundleIconFile</key><string>nanoctl</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>LSMinimumSystemVersion</key><string>14.0</string>
<key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST
chmod +x "$APP/Contents/MacOS/nanoctl-app" "$APP/Contents/MacOS/nanoctl"
# macOS gives permissions to this identifier and certificate. Both programs share the identifier,
# so what one of them was allowed counts for the other. Without a certificate, every build looks
# like a different program.
sign_identity=${NANOCTL_MACOS_SIGN_IDENTITY:--}
for code in "$APP/Contents/MacOS/nanoctl" "$APP"; do
  codesign --force --identifier dev.nanoctl.app --sign "$sign_identity" "$code"
done
codesign --verify --deep --strict "$APP"
printf '%s\n' "$APP"
