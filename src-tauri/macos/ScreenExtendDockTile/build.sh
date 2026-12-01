#!/bin/bash
# Builds and signs ScreenExtendDockTile.docktileplugin (universal arm64 + x86_64, macOS 10.15+).
#
#   build.sh <output dir> [signing identity]
#
# The identity defaults to "-" (ad-hoc, matching signingIdentity "-" in tauri.macos.conf.json).
# A Developer ID identity signs with the hardened runtime and a secure timestamp, which
# notarization requires of nested code. Tauri signs the app bundle without --deep, so the
# plug-in must be signed here, before it is copied into Contents/PlugIns and the app is sealed.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
icons="$here/../../icons"
out="${1:?usage: build.sh <output dir> [signing identity]}"
identity="${2:--}"

plugin="$out/ScreenExtendDockTile.docktileplugin"
rm -rf "$plugin"
mkdir -p "$plugin/Contents/MacOS" "$plugin/Contents/Resources"
cp "$here/Info.plist" "$plugin/Contents/Info.plist"
# the same artwork the running app sets (src/macos_utils/dock_icon.rs)
cp "$icons/icon.png" "$plugin/Contents/Resources/dock-dark.png"
cp "$icons/dock-light.png" "$plugin/Contents/Resources/dock-light.png"

xcrun clang -bundle -fobjc-arc -O2 -Wall -Wextra -Werror \
    -arch arm64 -arch x86_64 -mmacosx-version-min=10.15 \
    -framework AppKit -framework Foundation \
    -o "$plugin/Contents/MacOS/ScreenExtendDockTile" "$here/DockTilePlugIn.m"
plutil -lint "$plugin/Contents/Info.plist"

if [ "$identity" = "-" ]; then
    codesign --force --sign - "$plugin"
else
    codesign --force --options runtime --timestamp --sign "$identity" "$plugin"
fi
codesign --verify --strict --verbose=2 "$plugin"
lipo -archs "$plugin/Contents/MacOS/ScreenExtendDockTile"
echo "$plugin"
