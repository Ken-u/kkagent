// swift-tools-version:5.9
import PackageDescription

// SwiftPM wrapper over the Rust `kkagent-ffi` C ABI.
//
// The Rust static library is not built by SwiftPM (that would need a Rust
// toolchain inside every Xcode build). Build it first:
//
//     ./scripts/build-swift.sh            # macOS host + iOS targets
//
// then add this package to an app. `KKAgentC` exposes the C header, `KKAgent`
// is the typed Swift layer. See README.md in this directory.
let package = Package(
    name: "KKAgent",
    platforms: [
        .macOS(.v13),
        .iOS(.v16),
    ],
    products: [
        .library(name: "KKAgent", targets: ["KKAgent"]),
    ],
    targets: [
        // The C header and the static library built from `crates/kkagent-ffi`.
        // `Vendor/` is populated by scripts/build-swift.sh.
        .systemLibrary(
            name: "KKAgentC",
            path: "Sources/KKAgentC"
        ),
        .target(
            name: "KKAgent",
            dependencies: ["KKAgentC"],
            path: "Sources/KKAgent",
            linkerSettings: [
                // Where build-swift.sh stages libkkagent_ffi.a.
                .unsafeFlags(["-L", "Vendor"]),
                // Rust std needs the system libraries it links against.
                .linkedLibrary("c++"),
                .linkedLibrary("resolv"),
                .linkedFramework("Security"),
                .linkedFramework("CoreFoundation"),
                .linkedFramework("SystemConfiguration"),
            ]
        ),
        .testTarget(
            name: "KKAgentTests",
            dependencies: ["KKAgent"],
            path: "Tests/KKAgentTests"
        ),
    ]
)
