#!/bin/sh
# Pack an app into a disk image: open it, drag nanoctl to Applications.
set -eu
APP=$1
OUT=$2
here=$(CDPATH='' cd -- "$(dirname "$0")" && pwd)
staging=$(mktemp -d)
trap 'rm -rf "$staging"' EXIT
ditto "$APP" "$staging/nanoctl.app"
ln -s /Applications "$staging/Applications"
# The window's size and where both icons sit. Without a picture behind them, the window follows
# light and dark mode.
cp "$here/dmg.DS_Store" "$staging/.DS_Store"
# hdiutil sometimes reports a busy resource on CI machines.
attempt=1
until hdiutil create -quiet -ov -fs APFS -format ULFO -volname nanoctl -srcfolder "$staging" "$OUT"; do
  [ "$attempt" -lt 5 ] || exit 1
  attempt=$((attempt + 1))
  sleep 5
done
sign_identity=${NANOCTL_MACOS_SIGN_IDENTITY:--}
codesign --force --sign "$sign_identity" "$OUT"
