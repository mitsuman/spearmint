#!/usr/bin/env bash
# Package dist/Spearmint.app into a drag-to-Applications DMG.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "make-dmg.sh must be run on macOS." >&2
  exit 1
fi

VERSION="${VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)}"
ARCH="$(uname -m)"
APP="dist/Spearmint.app"

if [[ ! -d "$APP" ]]; then
  "$ROOT/scripts/bundle-macos.sh"
fi

STAGE="$(mktemp -d "${TMPDIR:-/tmp}/spearmint-dmg.XXXXXX")"
trap 'rm -rf "$STAGE"' EXIT
cp -R "$APP" "$STAGE/Spearmint.app"
ln -s /Applications "$STAGE/Applications"

DMG="dist/Spearmint-${VERSION}-macOS-${ARCH}.dmg"
rm -f "$DMG"
hdiutil create \
  -volname "Spearmint ${VERSION}" \
  -srcfolder "$STAGE" \
  -ov \
  -format UDZO \
  "$DMG" >/dev/null
echo "Built: $DMG"
