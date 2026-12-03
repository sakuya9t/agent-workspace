#!/usr/bin/env bash
# Build the asm-deck .deb for the M5Stack Cardputer Zero's APPLaunch launcher.
#
#   devices/cardputer-zero/build-deb.sh [OUT_DIR]     # prints the .deb's path
#
# Pure Python, so the package is Architecture: all and needs no cross-build.
# Layout follows the launcher's packaging guide: everything under
# /usr/share/APPLaunch, file names prefixed with the package name.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
VERSION="0.3.0"
OUT="${1:-$(mktemp -d)}"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
chmod 0755 "$STAGE"

install -D -m 0755 "$HERE/asm_deck.py" "$STAGE/usr/share/APPLaunch/bin/asm-deck"
install -D -m 0644 "$HERE/asm-deck.desktop" "$STAGE/usr/share/APPLaunch/applications/asm-deck.desktop"
install -D -m 0644 "$HERE/asm-deck.png" "$STAGE/usr/share/APPLaunch/share/images/asm-deck.png"
mkdir -p "$STAGE/DEBIAN"
cat > "$STAGE/DEBIAN/control" <<CONTROL
Package: asm-deck
Version: $VERSION
Architecture: all
Maintainer: Agent Session Manager <asm@localhost>
Section: APPLaunch
Priority: optional
Depends: python3, python3-pil, python3-numpy
Description: Agent Session Manager deck for the Cardputer Zero
 Lists the live agent sessions of an ASM daemon, puts the ones waiting
 for you first, and answers approval prompts from the keyboard.
CONTROL

mkdir -p "$OUT"
DEB="$OUT/asm-deck_${VERSION}_all.deb"
dpkg-deb --root-owner-group -b "$STAGE" "$DEB" >/dev/null
echo "$DEB"
