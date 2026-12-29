#!/usr/bin/env bash
# Build for Windows on a Debian or Ubuntu machine without root: scripts/windows-cross.sh <cargo args>
#
#   scripts/windows-cross.sh build --release --features media --manifest-path crates/nanoctl-agent/Cargo.toml
#
# The compiler is unpacked once into ~/.cache/nanoctl and reused by every checkout, and Cargo keeps its
# own build directory, so only the first build in a checkout starts from scratch. This checks and
# smoke-tests a change. Releases are still built on Windows.
set -euo pipefail

[ $# -gt 0 ] || { echo "usage: scripts/windows-cross.sh <cargo arguments>" >&2; exit 2; }
target=x86_64-pc-windows-gnu
cc=x86_64-w64-mingw32-gcc-posix
cxx=x86_64-w64-mingw32-g++-posix
gcc=gcc-mingw-w64-x86-64-posix
gxx=g++-mingw-w64-x86-64-posix

cache="${XDG_CACHE_HOME:-$HOME/.cache}/nanoctl"

if ! { command -v "$cc" && command -v "$cxx" && command -v cmake; } >/dev/null; then
  tools="$cache/windows-gnu"
  if [ ! -d "$tools" ]; then
    mkdir -p "$cache"
    # Unpack beside the final folder and rename it, so a stopped or parallel run never leaves half a
    # compiler behind.
    new="$(mktemp -d "$cache/windows-gnu.XXXXXX")"
    trap 'rm -rf "$new"' EXIT
    # A dry run names exactly the packages this computer does not have yet.
    missing="$(apt-get install --dry-run --no-install-recommends "$gcc" "$gxx" cmake |
      awk '$1 == "Inst" && $3 !~ /^\[/ { print $2 }')"
    (cd "$new" && xargs apt-get download <<<"$missing" >/dev/null)
    for deb in "$new"/*.deb; do dpkg-deb -x "$deb" "$new"; done
    rm "$new"/*.deb
    # The resource compiler calls gcc by its plain name, which the real packages add on install.
    [ -e "$new/usr/bin/x86_64-w64-mingw32-gcc" ] || ln -s "$cc" "$new/usr/bin/x86_64-w64-mingw32-gcc"
    mv -T "$new" "$tools" 2>/dev/null || [ -d "$tools" ]
  fi
  export PATH="$tools/usr/bin:$PATH"
  export LD_LIBRARY_PATH="$tools/usr/lib/x86_64-linux-gnu${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
  for root in "$tools"/usr/share/cmake-*; do
    [ ! -d "$root" ] || export CMAKE_ROOT="$root"
  done
fi

export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER="$cc"
export CC_x86_64_pc_windows_gnu="$cc" CXX_x86_64_pc_windows_gnu="$cxx"
export AR_x86_64_pc_windows_gnu=x86_64-w64-mingw32-ar
# The audio codec needs GCC's stack checks. Linked in, like the rest of GCC's runtime, so that the exe
# runs on a Windows computer without any extra DLL.
# The linker prefers the DLL form of the C++ library within a folder, so give it a folder without one.
static="$cache/windows-gnu-static"
mkdir -p "$static"
ln -sfn "$("$cxx" -print-file-name=libstdc++.a)" "$static/libstdc++.a"
libraries=("-L$static" -static -l:libssp.a -lmsvcrt -ladvapi32 -lkernel32)
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="${libraries[*]/#/-C link-arg=}"
# A test build has to be quick to repeat, not small or fast.
export CARGO_PROFILE_RELEASE_LTO="${CARGO_PROFILE_RELEASE_LTO:-false}"
export CARGO_PROFILE_RELEASE_INCREMENTAL="${CARGO_PROFILE_RELEASE_INCREMENTAL:-true}"

command="$1"
shift
exec cargo "$command" --target "$target" "$@"
