#!/bin/sh
# Source this file before building the host. Keep one matching set of headers and
# static objects so the installed app never needs a system codec package.
build_svt() {
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    version=4.3.0
    src="$work/SVT-AV1-$version"
    curl -fsSL --retry 3 "https://codeload.github.com/AOMediaCodec/SVT-AV1/tar.gz/refs/tags/v$version" -o "$work/svt.tar.gz"
    (cd "$work" && echo '687da7bc19b7f1bc8a18325d4ce2a468ecb41e3e59a807a5bd3393c537c95363  svt.tar.gz' | check_sha256)
    tar -xzf "$work/svt.tar.gz" -C "$work"
    case "$(uname -s)" in
        MINGW*|MSYS*)
            if ! command -v nasm >/dev/null; then
                curl -fsSL --retry 3 https://www.nasm.us/pub/nasm/releasebuilds/2.16.03/win64/nasm-2.16.03-win64.zip -o "$work/nasm.zip"
                (cd "$work" && echo '3ee4782247bcb874378d02f7eab4e294a84d3d15f3f6ee2de2f47a46aa7226e6  nasm.zip' | check_sha256)
                unzip -q "$work/nasm.zip" -d "$work"
                export PATH="$work/nasm-2.16.03:$PATH"
            fi
            set -- -A x64
            ;;
        *) set -- ;;
    esac
    cmake -S "$src" -B "$work/build" "$@" -DCMAKE_BUILD_TYPE=Release \
        -DBUILD_SHARED_LIBS=OFF -DBUILD_APPS=OFF -DSVT_AV1_LTO=OFF -DEXCLUDE_HASH=ON \
        -DCMAKE_ARCHIVE_OUTPUT_DIRECTORY_RELEASE="$work/lib" -DCMAKE_OUTPUT_DIRECTORY="$work/lib"
    cmake --build "$work/build" --config Release --target SvtAv1Enc --parallel 4
    NANOCTL_SVT_AV1_INCLUDE="$src/Source/API"
    NANOCTL_SVT_AV1_STATIC="$work/lib"
    if command -v cygpath >/dev/null; then
        NANOCTL_SVT_AV1_INCLUDE=$(cygpath -m "$NANOCTL_SVT_AV1_INCLUDE")
        NANOCTL_SVT_AV1_STATIC=$(cygpath -m "$NANOCTL_SVT_AV1_STATIC")
    fi
    export NANOCTL_SVT_AV1_INCLUDE NANOCTL_SVT_AV1_STATIC
}
check_sha256() {
    if command -v sha256sum >/dev/null; then sha256sum -c -; else shasum -a 256 -c -; fi
}
