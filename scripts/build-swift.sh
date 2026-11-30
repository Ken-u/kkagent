#!/usr/bin/env bash
#
# Build `kkagent-ffi` and stage it where the Swift package can link it.
#
#   ./scripts/build-swift.sh                 # host architecture only (fastest)
#   ./scripts/build-swift.sh --all-apple     # macOS (arm64+x86_64) + iOS device & simulator
#   ./scripts/build-swift.sh --ios           # iOS device + simulator
#
# Output:
#   sdk/swift/Vendor/libkkagent_ffi.a      static library SwiftPM links against
#   sdk/swift/Vendor/include/kkagent_ffi.h  header used by Sources/KKAgentC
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
        sed -n '2,20p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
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
    cargo build --release -p kkagent-ffi --target "$target" \
        --manifest-path "$REPO_ROOT/Cargo.toml" >&2
    echo "$REPO_ROOT/target/$target/release/libkkagent_ffi.a"
}

lipo_outputs=()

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
        dev="$(build_target aarch64-apple-ios)"
        sim="$(build_target aarch64-apple-ios-sim)"
        lipo -create "$dev" "$sim" -output "$VENDOR/libkkagent_ffi.a"
        lipo_outputs=("$VENDOR/libkkagent_ffi.a")
        ;;
    all-apple)
        arm="$(build_target aarch64-apple-darwin)"
        intel="$(build_target x86_64-apple-darwin)"
        lipo -create "$arm" "$intel" -output "$VENDOR/libkkagent_ffi.a"
        lipo_outputs=("$VENDOR/libkkagent_ffi.a")

        dev="$(build_target aarch64-apple-ios)"
        sim="$(build_target aarch64-apple-ios-sim)"
        lipo -create "$dev" "$sim" -output "$VENDOR/ios/libkkagent_ffi.a"
        lipo_outputs+=("$VENDOR/ios/libkkagent_ffi.a")
        ;;
esac

echo
echo "==> staged:"
for lib in "${lipo_outputs[@]}"; do
    echo "    $lib"
    lipo -info "$lib" 2>/dev/null | sed 's/^/    /'
done
echo "    $VENDOR/include/kkagent_ffi.h"
echo
echo "SwiftPM links this through Sources/KKAgentC/module.modulemap."
echo "To run the Swift tests:"
echo "    cd sdk/swift && swift test"
