// swift-tools-version: 6.0
import Foundation
import PackageDescription

// The Rust core (crates/continuum-viewer-ffi) is built by `build.sh` into the
// workspace's target directory as libcontinuum_viewer.a.
let packageDir = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
let rustProfile = ProcessInfo.processInfo.environment["CONTINUUM_RUST_PROFILE"] ?? "release"
let rustLibDir = packageDir.appendingPathComponent("../../target/\(rustProfile)").standardized.path

let package = Package(
  name: "ContinuumViewer",
  platforms: [.macOS(.v14)],
  dependencies: [
    .package(url: "https://github.com/Aeastr/SettingsKit.git", from: "3.1.0"),
  ],
  targets: [
    .systemLibrary(name: "CContinuum", path: "Sources/CContinuum"),
    .executableTarget(
      name: "ContinuumViewer",
      dependencies: [
        "CContinuum",
        .product(name: "SettingsKit", package: "SettingsKit"),
      ],
      linkerSettings: [
        .unsafeFlags(["-L", rustLibDir]),
        .linkedFramework("AppKit"),
        .linkedFramework("CoreMedia"),
        .linkedFramework("CoreVideo"),
        .linkedFramework("Metal"),
        .linkedFramework("QuartzCore"),
        .linkedFramework("VideoToolbox"),
      ]
    ),
  ],
  swiftLanguageModes: [.v5]
)
