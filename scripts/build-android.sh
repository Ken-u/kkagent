#!/usr/bin/env bash
#
# Build `kkagent-ffi` for Android and stage the .so files for a JNI wrapper.
#
#   ./scripts/build-android.sh
#   ANDROID_NDK_HOME=~/Android/Sdk/ndk/27.0.12077973 ./scripts/build-android.sh
#   ./scripts/build-android.sh --abi arm64-v8a
#
# Output (a normal Android jniLibs layout):
#   sdk/android/src/main/jniLibs/arm64-v8a/libkkagent_ffi.so
#   sdk/android/src/main/jniLibs/armeabi-v7a/libkkagent_ffi.so
#   sdk/android/src/main/jniLibs/x86_64/libkkagent_ffi.so
#   sdk/android/src/main/jniLibs/x86/libkkagent_ffi.so
#   sdk/android/src/main/jniLibs/kkagent_ffi.h
#
# Prerequisites:
#   1. Rust toolchain plus the Android targets:
#        rustup target add aarch64-linux-android armv7-linux-androideabi \
#                          x86_64-linux-android i686-linux-android
#   2. Android NDK r25 or newer. The script finds it via ANDROID_NDK_HOME,
#      ANDROID_NDK_ROOT, or the newest `ndk/*` under the standard SDK paths.
#
# Why rustls matters: kkagent's HTTP client uses rustls, not OpenSSL, so the
# cross build needs no per-ABI OpenSSL. The library links no database at all:
# SQLite is an optional feature that kkagent-ffi / kkagent-sdk leave off (see
# scripts/check-portable-core.sh), so there is no SQLite to cross-compile.
#
# Extra cargo flags for kkagent-ffi go in KKAGENT_FFI_FLAGS. With
#   KKAGENT_FFI_FLAGS=--no-default-features ./scripts/build-android.sh
# even the TLS library (and so the C compiler step) disappears: the app carries
# the model calls with OkHttp through kk_set_http_transport.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_ROOT="$REPO_ROOT/sdk/android/src/main/jniLibs"
HEADER_SRC="$REPO_ROOT/crates/kkagent-ffi/include/kkagent_ffi.h"

API_LEVEL="${ANDROID_API_LEVEL:-24}"
ONLY_ABI=""
while [ $# -gt 0 ]; do
    case "$1" in
        --abi) ONLY_ABI="${2:-}"; shift 2 ;;
        -h|--help)
            sed -n '2,32p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
            exit 0 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done

# --- locate the NDK -------------------------------------------------------

find_ndk() {
    for candidate in "${ANDROID_NDK_HOME:-}" "${ANDROID_NDK_ROOT:-}"; do
        if [ -n "$candidate" ] && [ -d "$candidate" ]; then
            echo "$candidate"
            return 0
        fi
    done
    for sdk in "${ANDROID_SDK_ROOT:-}" "${ANDROID_HOME:-}" \
               "$HOME/Library/Android/sdk" "$HOME/Android/Sdk" /usr/local/lib/android/sdk; do
        if [ -n "$sdk" ] && [ -d "$sdk/ndk" ]; then
            # Newest NDK by version sort.
            local newest
            newest="$(ls -1 "$sdk/ndk" | sort -V | tail -1)"
            if [ -n "$newest" ]; then
                echo "$sdk/ndk/$newest"
                return 0
            fi
        fi
    done
    return 1
}

if ! NDK="$(find_ndk)"; then
    cat >&2 <<'EOF'
error: Android NDK not found.

Set ANDROID_NDK_HOME (or ANDROID_NDK_ROOT) to the NDK directory, e.g.

    export ANDROID_NDK_HOME=$HOME/Library/Android/sdk/ndk/27.0.12077973

Install it from Android Studio's SDK Manager under "NDK (Side by side)".
EOF
    exit 1
fi
echo "==> using NDK: $NDK"

HOST_TAG="$(uname -s | tr '[:upper:]' '[:lower:]')-$(uname -m)"
case "$HOST_TAG" in
    darwin-arm64)   TOOLCHAIN="darwin-x86_64" ;;   # NDK ships one darwin toolchain
    darwin-x86_64)  TOOLCHAIN="darwin-x86_64" ;;
    linux-x86_64)   TOOLCHAIN="linux-x86_64" ;;
    linux-aarch64)  TOOLCHAIN="linux-x86_64" ;;    # run under emulation if needed
    *)
        echo "error: unsupported host $HOST_TAG" >&2
        exit 1
        ;;
esac
BIN="$NDK/toolchains/llvm/prebuilt/$TOOLCHAIN/bin"
if [ ! -d "$BIN" ]; then
    echo "error: NDK toolchain not found at $BIN" >&2
    exit 1
fi

# --- build each ABI -------------------------------------------------------

# `linker_prefix` differs from the Rust triple for armeabi-v7a (`armv7a-…`).
build_abi() {
    local abi="$1" target="$2" linker_prefix="$3"
    echo "==> building $abi ($target)" >&2
    local upper lower
    upper="$(echo "$target" | tr 'a-z-' 'A-Z_')"
    lower="$(echo "$target" | tr '-' '_')"
    local clang="$BIN/${linker_prefix}${API_LEVEL}-clang"
    export "CARGO_TARGET_${upper}_LINKER=$clang"
    # The C dependency (ring, unless built with --no-default-features) is
    # compiled by cc-rs, which does not use the Cargo linker setting: without these it falls back to a
    # host compiler and the cross build breaks on the first C file.
    export "CC_${lower}=$clang"
    export "AR_${lower}=$BIN/llvm-ar"
    # shellcheck disable=SC2086  # the flags are meant to word-split
    cargo build --release -p kkagent-ffi --target "$target" ${KKAGENT_FFI_FLAGS:-} \
        --manifest-path "$REPO_ROOT/Cargo.toml" >&2
    local lib="$REPO_ROOT/target/$target/release/libkkagent_ffi.so"
    if [ ! -f "$lib" ]; then
        echo "error: expected $lib" >&2
        exit 1
    fi
    mkdir -p "$OUT_ROOT/$abi"
    cp "$lib" "$OUT_ROOT/$abi/libkkagent_ffi.so"
    echo "    -> $OUT_ROOT/$abi/libkkagent_ffi.so"
}

want() {
    [ -z "$ONLY_ABI" ] || [ "$ONLY_ABI" = "$1" ]
}

if want arm64-v8a; then
    build_abi arm64-v8a aarch64-linux-android aarch64-linux-android
fi
if want armeabi-v7a; then
    build_abi armeabi-v7a armv7-linux-androideabi armv7a-linux-androideabi
fi
if want x86_64; then
    build_abi x86_64 x86_64-linux-android x86_64-linux-android
fi
if want x86; then
    build_abi x86 i686-linux-android i686-linux-android
fi

mkdir -p "$OUT_ROOT"
cp "$HEADER_SRC" "$OUT_ROOT/kkagent_ffi.h"

echo
echo "==> staged in $OUT_ROOT"
find "$OUT_ROOT" -name '*.so' -o -name '*.h' | sed "s|$OUT_ROOT/|    |"
echo
echo "Point your app's jniLibs at sdk/android/src/main/jniLibs and load it with:"
echo '    System.loadLibrary("kkagent_ffi")'
