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
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
# The icon: icon/make-icon.swift draws it (run it after changing the design).
cp icon/AppIcon.icns "$app/Contents/Resources/AppIcon.icns"
# SwiftPM records the deployment target as the SDK version (sdk 14.0), and
# macOS then gives the app its pre-Liquid Glass look (flat sidebars, borderless
# toolbars). Record the SDK it was really built with; it still runs on 14.
sdk="$(xcrun --sdk macosx --show-sdk-version)"
xcrun vtool -set-build-version macos 14.0 "$sdk" -replace \
  -output "$app/Contents/MacOS/Continuum" ".build/$profile/ContinuumViewer"
cp "../../target/$profile/continuum-host" "$app/Contents/MacOS/continuum-host"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>Continuum</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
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
# macOS ties Screen Recording and Accessibility grants to the signature's
# designated requirement. Ad hoc, that is the binary's hash, so every rebuild
# needs the permissions again; with a certificate it's the bundle id +
# certificate, which survives rebuilds. CONTINUUM_SIGN_IDENTITY picks one (a
# name or hash; "-" for ad hoc). By default a self-signed "Continuum Local
# Signing" certificate is used if the keychain has one. Apple Development
# certificates aren't picked automatically: one that had been revoked still
# showed as valid here, and macOS then blocked the app as malware.
identity="${CONTINUUM_SIGN_IDENTITY:-}"
if [[ -z "$identity" ]]; then
  identity="$(security find-identity -p codesigning 2>/dev/null |
    awk '/"Continuum Local Signing"/ { print $2; exit }')"
fi
identity="${identity:--}"
codesign --force --sign "$identity" --identifier dev.continuum.host \
  "$app/Contents/MacOS/continuum-host" >/dev/null
codesign --force --sign "$identity" "$app" >/dev/null
if [[ "$identity" == - ]]; then
  echo "signed ad hoc: Screen Recording and Accessibility must be granted again after each build"
fi
echo "built $(pwd)/$app"
