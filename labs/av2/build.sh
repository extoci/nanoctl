#!/usr/bin/env bash
# Build the AV2 worker into a folder: labs/av2/build.sh <windows|macos|linux> <folder>
#
#   windows   from Debian or Ubuntu, with mingw-w64, glslc, spirv-tools, libvulkan-dev and nasm
#   macos     on a Mac. Only decodes, which is all the Mac app needs
#   linux     for the smoke test
#
# All need git, python3, meson and ninja. Releases carry the result, see packaging/release.sh.
set -euo pipefail
platform="$1"
mkdir -p "$2"
out="$(cd "$2" && pwd)"
here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d "$out/.av2.XXXXXX")"
trap 'rm -rf "$work"' EXIT
cd "$work"

fetch() {
  git init -q "$1"
  git -C "$1" fetch -q --depth 1 "$2" "$3"
  git -C "$1" checkout -q --detach FETCH_HEAD
}
fetch dec https://code.videolan.org/videolan/dav2d.git 293407c3042636831bc246392bde470ed79307ce

cxx=(c++)
options=(--buildtype=release --default-library=static -Denable_tools=false -Denable_tests=false)
libraries=() # Empty on a Mac, whose old bash then calls it unset. Hence the + below.
exe=nanoctl-av2-v1
case "$platform" in
  windows)
    cxx=(x86_64-w64-mingw32-g++-posix)
    options+=(--cross-file dec/package/crossfiles/x86_64-w64-mingw32.meson)
    exe+=.exe
    ;;
  macos)
    export MACOSX_DEPLOYMENT_TARGET=13.0
    ;;
  linux) ;;
  *) echo "unknown platform: $platform" >&2; exit 1 ;;
esac

meson setup build dec "${options[@]}" >meson.log || { cat meson.log; exit 1; }
meson compile -C build
sources=("$here/worker.cpp")
includes=(-Idec/include -Ibuild/include)
mkdir av2
if [ "$platform" = macos ]; then
  cxx+=(-DDECODE_ONLY)
else
  fetch enc https://github.com/mizuyoukanao/anygpuav1.git 8881f119610aceab9cc88e9b291684f4185c5228
  python3 enc/tools/solo_av2_tables.py --snapshot-only
  sources+=(enc/src/solo_av2_core.cpp)
  includes+=(-Ienc/src)
  cp enc/build/solo_av2.spv enc/build/av2_tables.bin enc/docs/solo-av2-notices.md av2/
  cp enc/LICENSE av2/anygpuav1-LICENSE.txt
  libraries+=(-lvulkan)
fi
if [ "$platform" = windows ]; then
  # Load Vulkan on first use. Computers that only decode then work without it.
  {
    printf 'LIBRARY vulkan-1.dll\nEXPORTS\n'
    grep -ohE '\bvk[A-Z][A-Za-z0-9]*\(' enc/src/solo_av2_* | tr -d '(' | sort -u
  } >vulkan-1.def
  x86_64-w64-mingw32-dlltool -d vulkan-1.def -y libvulkan.a
  # Only the Vulkan headers of this computer, not its own C library.
  mkdir -p headers && ln -s /usr/include/vulkan /usr/include/vk_video headers/
  includes+=(-Iheaders)
  libraries=(-L. -lvulkan -static -s)
fi
"${cxx[@]}" -std=c++17 -O2 "${includes[@]}" "${sources[@]}" \
  "$(find build/src -name '*dav2d.a' | head -1)" ${libraries[@]+"${libraries[@]}"} -o "av2/$exe"
cp dec/COPYING av2/dav2d-COPYING.txt

cp av2/* "$out/"
ls -l "$out"
