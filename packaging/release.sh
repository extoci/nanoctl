#!/bin/sh
# Build the downloads for this computer's system, with their checksums, into a folder.
# Run it on a Mac or in Git Bash on Windows. NANOCTL_AV2 names the folder with the AV2 Lab's
# worker from labs/av2/build.sh. Without it, the downloads have no AV2.
set -eu
ROOT=$(CDPATH='' cd -- "$(dirname "$0")/.." && pwd)
OUT=${1:-"$ROOT/dist"}
mkdir -p "$OUT"
OUT=$(CDPATH='' cd -- "$OUT" && pwd)

case "$(uname -s)" in
  Darwin)
    # Updates and install.sh use the zip. People use the disk image.
    assets='nanoctl-macos-arm64.zip nanoctl-macos-arm64.dmg'
    app="$ROOT/target/app/nanoctl.app"
    "$ROOT/packaging/macos/build-app.sh" "$app"
    ditto -c -k --sequesterRsrc --keepParent "$app" "$OUT/nanoctl-macos-arm64.zip"
    "$ROOT/packaging/macos/build-dmg.sh" "$app" "$OUT/nanoctl-macos-arm64.dmg"
    ;;
  MINGW* | MSYS*)
    assets=nanoctl-windows-x64.exe
    # The window has its own toolchain file, which only counts from inside its folder.
    (cd "$ROOT/apps/nanoctl" && cargo build --release --locked)
    (
        . "$ROOT/packaging/build-svt.sh"
        build_svt
        NANOCTL_APP=$(cygpath -m "$ROOT/apps/nanoctl/target/release/nanoctl-app.exe") \
          cargo build --release --locked --features svt-av1 \
          --manifest-path "$ROOT/crates/nanoctl-agent/Cargo.toml"
    )
    cp "$ROOT/crates/nanoctl-agent/target/release/nanoctl.exe" "$OUT/$assets"
    "$OUT/$assets" --version
    ;;
  *)
    printf 'Releases are built on macOS and Windows.\n' >&2
    exit 1
    ;;
esac

cd "$OUT"
for asset in $assets; do
  if command -v sha256sum >/dev/null; then
    sha256sum "$asset" >"$asset.sha256"
  else
    shasum -a 256 "$asset" >"$asset.sha256"
  fi
  printf '%s\n' "$OUT/$asset"
done
