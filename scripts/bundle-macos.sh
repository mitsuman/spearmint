#!/usr/bin/env bash
# Build a self-contained macOS .app bundle in dist/Spearmint.app.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "bundle-macos.sh must be run on macOS." >&2
  exit 1
fi

VERSION="${VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)}"
ARCH="$(uname -m)"

if [[ "${SKIP_BUILD:-0}" != "1" ]]; then
  cargo build --release --locked
fi

BIN="target/release/spearmint"
if [[ ! -x "$BIN" ]]; then
  echo "Missing $BIN. Run 'cargo build --release' first." >&2
  exit 1
fi

APP="dist/Spearmint.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/Spearmint"
cp assets/icons/icon.icns "$APP/Contents/Resources/icon.icns"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>ja</string>
    <key>CFBundleDisplayName</key>
    <string>Spearmint</string>
    <key>CFBundleExecutable</key>
    <string>Spearmint</string>
    <key>CFBundleIconFile</key>
    <string>icon.icns</string>
    <key>CFBundleIdentifier</key>
    <string>com.mitsuman.spearmint</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Spearmint</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.utilities</string>
    <key>LSMinimumSystemVersion</key>
    <string>11.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSHumanReadableCopyright</key>
    <string>Copyright © 2026 mitsuman. MIT License.</string>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
</dict>
</plist>
PLIST

if command -v codesign >/dev/null 2>&1; then
  # Ad-hoc signing is enough for local use. Distributing outside the machine
  # requires a Developer ID signature and notarization by the distributor.
  if ! codesign --force --sign - "$APP" >/dev/null 2>&1; then
    echo "warning: ad-hoc codesign failed; the app still runs locally." >&2
  fi
fi

echo "Built: $APP (Spearmint $VERSION, $ARCH)"
