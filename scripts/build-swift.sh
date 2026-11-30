#!/usr/bin/env bash
#
# Build `kkagent-ffi` and stage it where the Swift package can link it.
#
#   ./scripts/build-swift.sh                 # host architecture only (fastest)
#   ./scripts/build-swift.sh --all-apple     # macOS (arm64+x86_64) + iOS device & simulator
#   ./scripts/build-swift.sh --ios           # iOS device + simulator
#
# Output:
#   sdk/swift/Vendor/libkkagent_ffi.a        macOS static library SwiftPM links against
#   sdk/swift/Vendor/include/kkagent_ffi.h   header used by Sources/KKAgentC
#   sdk/swift/Vendor/ios/device/libkkagent_ffi.a      iOS device (arm64)
#   sdk/swift/Vendor/ios/simulator/libkkagent_ffi.a   iOS simulator (arm64)
#   sdk/swift/Vendor/KKAgentFFI.xcframework  iOS device + simulator, when Xcode is installed
#
# iOS device and simulator are both arm64, so they cannot share one `lipo`
# archive; they are kept apart and packaged as an XCFramework, which is the
# form Xcode links.
#
# Extra cargo flags for kkagent-ffi go in KKAGENT_FFI_FLAGS. The default build
# has the library's own HTTPS client (rustls + ring); with
#   KKAGENT_FFI_FLAGS=--no-default-features ./scripts/build-swift.sh
# there is no TLS library and no image codecs in the binary, and the app
# installs its own network layer (URLSession) with kk_set_http_transport.
#
# The Rust library is not built by SwiftPM on purpose: that would require a Rust
# toolchain inside every Xcode build. Build it here, commit or cache the result.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VENDOR="$REPO_ROOT/sdk/swift/Vendor"
HEADER_SRC="$REPO_ROOT/crates/kkagent-ffi/include/kkagent_ffi.h"

MODE="host"
case "${1:-}" in
    --all-apple) MODE="all-apple" ;;
    --ios)       MODE="ios" ;;
    --host|"")   MODE="host" ;;
    -h|--help)
        sed -n '2,21p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
        exit 0
        ;;
    *)
        echo "unknown option: $1" >&2
        exit 2
        ;;
esac

if ! command -v cargo >/dev/null 2>&1; then
    echo "error: cargo not found; install the Rust toolchain first" >&2
    exit 1
fi

mkdir -p "$VENDOR/include"
cp "$HEADER_SRC" "$VENDOR/include/kkagent_ffi.h"

# Static library per target, then lipo them into one fat archive.
build_target() {
    local target="$1"
    # Diagnostics go to stderr: stdout is captured by the caller as the path.
    echo "==> building kkagent-ffi for $target" >&2
    # shellcheck disable=SC2086  # the flags are meant to word-split
    cargo build --release -p kkagent-ffi --target "$target" ${KKAGENT_FFI_FLAGS:-} \
        --manifest-path "$REPO_ROOT/Cargo.toml" >&2
    echo "$REPO_ROOT/target/$target/release/libkkagent_ffi.a"
}

lipo_outputs=()

# iOS device and simulator, kept as separate archives (see the header comment),
# plus an XCFramework when `xcodebuild` is available.
build_ios() {
    local dev sim
    dev="$(build_target aarch64-apple-ios)"
    sim="$(build_target aarch64-apple-ios-sim)"
    mkdir -p "$VENDOR/ios/device" "$VENDOR/ios/simulator"
    cp "$dev" "$VENDOR/ios/device/libkkagent_ffi.a"
    cp "$sim" "$VENDOR/ios/simulator/libkkagent_ffi.a"
    lipo_outputs+=("$VENDOR/ios/device/libkkagent_ffi.a" "$VENDOR/ios/simulator/libkkagent_ffi.a")

    if command -v xcodebuild >/dev/null 2>&1 && xcodebuild -version >/dev/null 2>&1; then
        # A module map in the headers directory is what lets Swift `import KKAgentC`
        # from the XCFramework.
        local headers="$VENDOR/xcframework-headers"
        rm -rf "$headers" "$VENDOR/KKAgentFFI.xcframework"
        mkdir -p "$headers"
        cp "$HEADER_SRC" "$headers/kkagent_ffi.h"
        cat > "$headers/module.modulemap" <<'MODULEMAP'
module KKAgentC {
    header "kkagent_ffi.h"
    export *
}
MODULEMAP
        xcodebuild -create-xcframework \
            -library "$VENDOR/ios/device/libkkagent_ffi.a" -headers "$headers" \
            -library "$VENDOR/ios/simulator/libkkagent_ffi.a" -headers "$headers" \
            -output "$VENDOR/KKAgentFFI.xcframework" >&2
        lipo_outputs+=("$VENDOR/KKAgentFFI.xcframework")
    else
        echo "note: xcodebuild not found (needs full Xcode); skipped the XCFramework." >&2
        echo "      Link Vendor/ios/device and Vendor/ios/simulator per SDK in your app target." >&2
    fi
}

case "$MODE" in
    host)
        # The host triple already produces a library the local Swift compiler can use.
        arch="$(uname -m)"
        if [ "$arch" = "arm64" ]; then
            target="aarch64-apple-darwin"
        else
            target="x86_64-apple-darwin"
        fi
        lib="$(build_target "$target")"
        cp "$lib" "$VENDOR/libkkagent_ffi.a"
        lipo_outputs=("$VENDOR/libkkagent_ffi.a")
        ;;
    ios)
        build_ios
        ;;
    all-apple)
        arm="$(build_target aarch64-apple-darwin)"
        intel="$(build_target x86_64-apple-darwin)"
        lipo -create "$arm" "$intel" -output "$VENDOR/libkkagent_ffi.a"
        lipo_outputs=("$VENDOR/libkkagent_ffi.a")

        build_ios
        ;;
esac

echo
echo "==> staged:"
for lib in "${lipo_outputs[@]}"; do
    echo "    $lib"
    if [ -f "$lib" ]; then
        lipo -info "$lib" 2>/dev/null | sed 's/^/    /'
    fi
done
echo "    $VENDOR/include/kkagent_ffi.h"
echo
echo "SwiftPM links this through Sources/KKAgentC/module.modulemap."
echo "To run the Swift tests:"
echo "    cd sdk/swift && swift test"
