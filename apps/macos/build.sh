#!/usr/bin/env bash
# Builds the Rust core + Swift viewer and bundles Continuum.app, with the
# host binary (Contents/MacOS/continuum-host) for hosting.
#   ./build.sh            release build → apps/macos/Continuum.app
#   ./build.sh debug      debug build
set -euo pipefail
cd "$(dirname "$0")"
profile="${1:-release}"
cargo_flags=(); [[ "$profile" == release ]] && cargo_flags=(--release)

cargo build "${cargo_flags[@]}" -p continuum-viewer-ffi --lib --manifest-path ../../Cargo.toml
# The host, bundled so the app can share this Mac too (Settings → Hosting).
cargo build "${cargo_flags[@]}" -p continuum-host --manifest-path ../../Cargo.toml
CONTINUUM_RUST_PROFILE="$profile" swift build -c "$profile"

app=Continuum.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS"
# SwiftPM records the deployment target as the SDK version (sdk 14.0), and
# macOS then gives the app its pre-Liquid Glass look (flat sidebars, borderless
# toolbars). Record the SDK it was really built with; it still runs on 14.
sdk="$(xcrun --show-sdk-version)"
xcrun vtool -set-build-version macos 14.0 "$sdk" -replace \
  -output "$app/Contents/MacOS/Continuum" ".build/$profile/ContinuumViewer"
cp "../../target/$profile/continuum-host" "$app/Contents/MacOS/continuum-host"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>Continuum</string>
  <key>CFBundleIdentifier</key><string>dev.continuum.viewer</string>
  <key>CFBundleName</key><string>Continuum</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSLocalNetworkUsageDescription</key><string>Continuum streams the screen of a computer on your local network, and lets other Macs stream this one.</string>
  <key>NSBonjourServices</key><array><string>_continuum._udp</string></array>
</dict>
</plist>
PLIST
codesign --force --sign - "$app/Contents/MacOS/continuum-host" >/dev/null
codesign --force --sign - "$app" >/dev/null
echo "built $(pwd)/$app"
