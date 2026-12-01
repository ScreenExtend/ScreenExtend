#!/usr/bin/env python3
"""Fail unless an Assets.car leaves macOS 10.15-15 on ScreenExtend's own transparent icon.

    xcrun assetutil --info Assets.car > info.json
    python3 scripts/check-assets-car.py info.json src-tauri/icons/Assets.xcassets/AppIcon.appiconset

Xcode 26.1+ derives the 16-512 px bitmaps older macOS reads from the Icon Composer icon, which
puts the macOS 26 squircle on 10.15-15 (Apple Dev Forums 794485). Every bitmap of AppIcon must
therefore be one of the catalog's own files. Exit 0 = fine, 1 = not.
"""
import json
import os
import sys

info = json.load(open(sys.argv[1]))
ours = set(os.listdir(sys.argv[2]))
icons = [e for e in info if isinstance(e, dict) and e.get("Name") == "AppIcon"]
for e in icons:
    print(e.get("AssetType"), e.get("RenditionName"), e.get("PixelWidth"), e.get("PixelHeight"))
if not icons:
    sys.exit("Assets.car holds no AppIcon")
foreign = [
    e for e in icons if e.get("AssetType") == "Icon Image" and e.get("RenditionName") not in ours
]
if foreign:
    sys.exit(
        "Assets.car holds AppIcon bitmaps that are not ours: "
        + ", ".join(str(e.get("RenditionName")) for e in foreign)
    )
print("ok: every AppIcon bitmap comes from the asset catalog")
