# The macOS app icon

ScreenExtend's mark is three stacked screens on a transparent background. On macOS 10.15 to 15
the bundle icon is drawn exactly as authored. macOS 26 (Tahoe) puts any bundle icon whose edge
pixels are not opaque inside a grey squircle, and there is no Info.plist key or setting that
opts out. Each surface is handled separately:

| Surface (macOS 26) | Source | What it shows |
|---|---|---|
| Dock while running, Cmd-Tab | `src/macos_utils/dock_icon.rs` (`setApplicationIconImage`) | the transparent mark, no plate; follows light/dark |
| Dock tile of a quit app kept in the Dock | `macos/ScreenExtendDockTile` (NSDockTilePlugIn) | the transparent mark, no plate; follows light/dark |
| About panel | `build_menu` in `lib.rs` (`AboutMetadata.icon`) | the transparent mark |
| Finder, Spotlight, Launchpad, notifications | the bundle: `Assets.car` if present, else `icon.icns` | the Icon Composer squircle, or `icon.icns` in the grey squircle |

Before macOS 26 every surface shows `icon.icns` as drawn. The runtime icon there is the same
artwork, and the plug-in does nothing.

## Files

- `icon.icns`: the transparent icon for every macOS (`CFBundleIconFile`). All ten
  sizes are drawn separately from the vector mark (`icons/icon.svg`). The artwork is 824 px wide
  on the 1024 canvas and centred.
- `ScreenExtend.icon`: the Icon Composer icon for macOS 26. It has one layer
  group per screen, Liquid Glass, an opaque light body in the default appearance and navy in dark.
- `Assets.xcassets`: the same transparent bitmaps as `icon.icns`. These are the
  renditions older macOS reads from `Assets.car`.
- `icon.png` and `dock-light.png`: the runtime and plug-in images (dark and light
  appearance). `about-icon-256.rgba` is the About panel image as straight RGBA.
- `src-tauri/macos/ScreenExtendDockTile`: the plug-in source, its `Info.plist` and `build.sh`.

## Assets.car (release CI)

`Info.plist` names `AppIcon` in `CFBundleIconName`. With no `Assets.car` in the bundle, macOS
falls back to `CFBundleIconFile`. This was checked on 26.7.1.

Release CI (`build-release.yml`, step "compile the macOS app icon") builds `Assets.car` only
when it will not change macOS 10.15 to 15:

- It uses Xcode 26.0.x, the only actool that honours
  `--enable-icon-stack-fallback-generation=disabled`. Xcode 26.1 and later ignore the flag and
  derive squircle bitmaps for older systems from the `.icon` (Apple Dev Forums 794485). GitHub's
  `macos-15` and `macos-26` images include `/Applications/Xcode_26.0.1.app`.
- `scripts/check-assets-car.py` then rejects the catalog if any `AppIcon` bitmap is not one of
  the files in `Assets.xcassets`.
- If either check fails, the build ships `icon.icns` only and prints a warning.

If the runners drop Xcode 26.0.x, build the catalog once on a Mac that has it and commit it as
`src-tauri/icons/AppIcon.car`. CI then uses that file in place of compiling, after the same
check:

```sh
cd src-tauri/icons
tmp=$(mktemp -d); cp -R ScreenExtend.icon "$tmp/AppIcon.icon"
DEVELOPER_DIR=/Applications/Xcode_26.0.1.app/Contents/Developer xcrun actool \
  --output-format=human-readable-text --notices --warnings --errors \
  --platform=macosx --target-device=mac --lightweight-asset-runtime-mode=enabled \
  --enable-icon-stack-fallback-generation=disabled --include-all-app-icons \
  --app-icon=AppIcon --minimum-deployment-target=10.15 \
  --output-partial-info-plist="$tmp/partial.plist" --compile="$tmp" \
  Assets.xcassets "$tmp/AppIcon.icon"
xcrun assetutil --info "$tmp/Assets.car" > "$tmp/info.json"
python3 ../../scripts/check-assets-car.py "$tmp/info.json" Assets.xcassets/AppIcon.appiconset \
  && cp "$tmp/Assets.car" AppIcon.car
```

## The Dock tile plug-in

- **What it does.** It only sets the Dock tile image. It makes no network calls, launches no
  processes and writes no files.
- **Where it runs.** The Dock loads it into its own helper process
  (`com.apple.dock.external.extra`) at login or when the tile is added to the Dock. From macOS
  14.4 it loads only after the user has opened the app once.
- **Build and signing.** CI builds it universal (arm64 and x86_64) with a 10.15 deployment
  target and signs it before Tauri seals the app:
  - Developer ID, hardened runtime and a secure timestamp when the signing identity is set up.
  - Ad-hoc otherwise.

  Tauri 2.6 signs the app bundle without `--deep`, so nested code must already be signed when it
  is copied in. CI then adds `NSDockTilePlugIn` to the build's `Info.plist`. If the plug-in fails
  to build, the release still builds, without the plug-in or the key.
- **Security tools.** Endpoint-security write-ups list Dock tile plug-ins as a persistence
  technique (theevilbit, "Beyond the good ol' LaunchAgents" #32). Keeping the plug-in this small
  limits what a scanner can object to. No product is known to flag one today.
- **Testing it.**
  1. Open the app once.
  2. Right-click its Dock icon and choose Options > Keep in Dock.
  3. Quit the app. The tile keeps the transparent mark.

## For users: an unframed icon in Finder and Spotlight on macOS 26

The app never changes its own bundle on disk. That would break its code signature seal for
strict checks, and the updater replaces the bundle anyway. A user who wants Finder and Spotlight
to show the mark without the squircle can set a custom icon themselves. macOS 26 does not frame
custom icons.

1. Open `icon.png` from the ScreenExtend website or repository in Preview, choose Edit > Select
   All, then Edit > Copy.
2. In Finder, select ScreenExtend in Applications and choose File > Get Info.
3. Click the small icon at the top left of the Info window and press Command-V.

To undo it, select that icon in Get Info and press Delete. An update replaces the app bundle and
removes the custom icon, so repeat the steps after updating.
