#!/bin/sh
set -eu
ROOT=$(CDPATH= cd -- "$(dirname "$0")/../.." && pwd)
OUT=${1:-"$ROOT/target/desktop/Nanoctl.app"}
APP="$OUT"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cargo build --manifest-path "$ROOT/apps/desktop/Cargo.toml" --release
cp "$ROOT/apps/desktop/target/release/nanoctl-desktop" "$APP/Contents/MacOS/nanoctl-desktop"
if [ ! -x "$ROOT/crates/nanoctl-agent/target/release/nanoctl" ]; then
  (cd "$ROOT" && bun run scripts/cargo.ts build --release --features media)
fi
cp "$ROOT/crates/nanoctl-agent/target/release/nanoctl" "$APP/Contents/MacOS/nanoctl-agent"
cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleName</key><string>Nanoctl</string>
<key>CFBundleDisplayName</key><string>Nanoctl</string>
<key>CFBundleIdentifier</key><string>dev.nanoctl.desktop</string>
<key>CFBundleVersion</key><string>1</string>
<key>CFBundleShortVersionString</key><string>3.0.0-alpha.40</string>
<key>CFBundleExecutable</key><string>nanoctl-desktop</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>LSMinimumSystemVersion</key><string>14.0</string>
<key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST
chmod +x "$APP/Contents/MacOS/nanoctl-desktop" "$APP/Contents/MacOS/nanoctl-agent"
printf '%s\n' "$APP"
