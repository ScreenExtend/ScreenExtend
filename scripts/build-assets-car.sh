#!/bin/bash
# Compiles src-tauri/icons/ScreenExtend.icon + Assets.xcassets into an Assets.car for macOS 26,
# leaving macOS 10.15-15 on ScreenExtend's own transparent bitmaps.
#
#   build-assets-car.sh <output dir>
#
# Writes <output dir>/Assets.car and <output dir>/car-info.json and exits 0 only when the catalog
# passed scripts/check-assets-car.py. Any other outcome exits non-zero with the reason on stderr,
# and the caller ships icon.icns alone.
#
# Only Xcode 26.0.x honours --enable-icon-stack-fallback-generation=disabled; 26.1+ derives the
# legacy bitmaps from the .icon, which puts the macOS 26 squircle on 10.15-15 (Apple Dev Forums
# 794485). An older Xcode on a newer host can need its first-launch setup before actool runs.
set -uo pipefail

out="${1:?usage: build-assets-car.sh <output dir>}"
root="$(cd "$(dirname "$0")/.." && pwd)"
mkdir -p "$out"

dev=""
for x in /Applications/Xcode_26.0.1.app /Applications/Xcode_26.0.app; do
  d="$x/Contents/Developer"
  [ -d "$d" ] || { echo "$x: not installed"; continue; }
  ask() { DEVELOPER_DIR="$d" xcrun actool --output-format=xml1 --version 2>"$out/actool-version.err"; }
  raw="$(ask)"
  if [ -z "$raw" ]; then
    echo "$x: actool did not answer:"; sed 's/^/  /' "$out/actool-version.err"
    echo "$x: running its first-launch setup and asking again"
    sudo DEVELOPER_DIR="$d" xcodebuild -runFirstLaunch 2>&1 | tail -5 | sed 's/^/  /'
    raw="$(ask)"
  fi
  # the string after short-bundle-version in actool's plist reply
  v="$(printf '%s\n' "$raw" | tr -d '\t ' | grep -A1 '<key>short-bundle-version</key>' \
      | sed -n 's|^<string>\(.*\)</string>$|\1|p' | head -1)"
  echo "$x: actool ${v:-unreadable}"
  [ -n "$raw" ] && [ -z "$v" ] && printf '%s\n' "$raw" | head -20 | sed 's/^/  /'
  case "$v" in 26.0|26.0.*) dev="$d"; break ;; esac
done
[ -n "$dev" ] || { echo "no usable Xcode 26.0.x actool" >&2; exit 2; }

tmp="$(mktemp -d)"
# the icon takes the package's name inside the catalog
cp -R "$root/src-tauri/icons/ScreenExtend.icon" "$tmp/AppIcon.icon"
if ! DEVELOPER_DIR="$dev" xcrun actool --output-format=human-readable-text \
       --notices --warnings --errors --platform=macosx --target-device=mac \
       --lightweight-asset-runtime-mode=enabled \
       --enable-icon-stack-fallback-generation=disabled --include-all-app-icons \
       --app-icon=AppIcon --minimum-deployment-target=10.15 \
       --output-partial-info-plist="$tmp/partial.plist" --compile="$tmp" \
       "$root/src-tauri/icons/Assets.xcassets" "$tmp/AppIcon.icon"; then
  echo "actool failed" >&2; exit 3
fi
plutil -p "$tmp/partial.plist" || true
[ -s "$tmp/Assets.car" ] || { echo "actool produced no Assets.car" >&2; exit 4; }
cp "$tmp/Assets.car" "$out/Assets.car"
xcrun assetutil --info "$out/Assets.car" > "$out/car-info.json"
# every legacy bitmap of AppIcon must be one of ours, so 10.15-15 keep the transparent icon
if ! python3 "$root/scripts/check-assets-car.py" "$out/car-info.json" \
       "$root/src-tauri/icons/Assets.xcassets/AppIcon.appiconset"; then
  rm -f "$out/Assets.car"
  echo "Assets.car would change the icon on macOS 10.15-15" >&2; exit 5
fi
echo "ok: $out/Assets.car"
