#!/bin/sh
# Build Tierstore.app (native menu-bar + dashboard front end for the installed `tier`).
# Usage: scripts/build-app.sh [--install]   (--install copies it to ~/Applications)
set -eu
cd "$(dirname "$0")/.."
# Names: keep in step with src/brand.rs (PRODUCT, BUNDLE_ID). See docs/RENAME.md.
PRODUCT=Tierstore
BUNDLE_ID=dev.tierstore.app
OUT="target/app/$PRODUCT.app"
VER=$(git describe --always --dirty 2>/dev/null || echo dev)
rm -rf "$OUT"
mkdir -p "$OUT/Contents/MacOS" "$OUT/Contents/Resources"
swiftc -O -parse-as-library -target arm64-apple-macos13.0 \
  -framework SwiftUI -framework WebKit -framework AppKit \
  -o "$OUT/Contents/MacOS/$PRODUCT" app/TierstoreApp.swift
cat > "$OUT/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>${PRODUCT}</string>
  <key>CFBundleDisplayName</key><string>${PRODUCT}</string>
  <key>CFBundleIdentifier</key><string>${BUNDLE_ID}</string>
  <key>CFBundleExecutable</key><string>${PRODUCT}</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>CFBundleVersion</key><string>${VER}</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSUIElement</key><true/>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSAppTransportSecurity</key><dict><key>NSAllowsLocalNetworking</key><true/></dict>
</dict></plist>
PLIST
codesign --force --sign - "$OUT" >/dev/null 2>&1 || echo "warning: ad-hoc codesign failed"
echo "built $OUT ($VER)"
if [ "${1:-}" = "--install" ]; then
  mkdir -p "$HOME/Applications"
  rm -rf "$HOME/Applications/$PRODUCT.app"
  cp -R "$OUT" "$HOME/Applications/$PRODUCT.app"
  echo "installed $HOME/Applications/$PRODUCT.app"
fi
