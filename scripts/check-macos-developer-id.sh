#!/bin/bash
# Fail unless a macOS .app is Developer ID signed by the given team, notarized and stapled, and
# so is everything nested in it that Gatekeeper or coreaudiod will look at.
#
#   bash scripts/check-macos-developer-id.sh <App.app> <TEAM_ID>
#
# Run scripts/check-macos-signature.sh too: that one checks the signature is whole, this one
# checks who made it and that Apple has seen it.
#
# Exit 0 = all pass, 1 = a check failed, 2 = usage error.

set -uo pipefail

app="${1:-}"
team="${2:-}"
if [ -z "$app" ] || [ ! -d "$app/Contents" ] || [ -z "$team" ]; then
  echo "usage: $0 <App.app> <TEAM_ID>" >&2
  exit 2
fi
app="${app%/}"

fail=0
pass() { echo "ok    $*"; }
bad()  { echo "FAIL  $*"; fail=1; }

bundle_id=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$app/Contents/Info.plist" 2>/dev/null)
info=$(codesign -dvv "$app" 2>&1)

if grep -q '^Signature=adhoc' <<<"$info"; then
  bad "the app is ad-hoc signed"
fi
if grep -q '^Authority=Developer ID Application:' <<<"$info"; then
  pass "$(grep -m1 '^Authority=Developer ID Application:' <<<"$info")"
else
  bad "the app is not signed with a Developer ID Application certificate"
fi
signed_team=$(printf '%s\n' "$info" | sed -n 's/^TeamIdentifier=//p' | head -1)
if [ "$signed_team" = "$team" ]; then
  pass "TeamIdentifier=$signed_team"
else
  bad "TeamIdentifier=${signed_team:-<none>}, expected $team"
fi
if grep -q '^Timestamp=' <<<"$info"; then
  pass "$(grep -m1 '^Timestamp=' <<<"$info")"
else
  bad "the signature has no secure timestamp (notarization requires one)"
fi
if grep -q '^CodeDirectory.*flags=.*runtime' <<<"$info"; then
  pass "hardened runtime is on"
else
  bad "hardened runtime is off (notarization requires it)"
fi

# the requirement every Developer ID build of this app must meet, whatever the certificate
# serial: what TCC grants are checked against across releases
req="anchor apple generic and identifier \"$bundle_id\" and certificate leaf[subject.OU] = \"$team\""
if out=$(codesign --verify -R="$req" "$app" 2>&1); then
  pass "satisfies: $req"
else
  bad "does not satisfy: $req"; echo "$out" | sed 's/^/      /'
fi

if out=$(xcrun stapler validate "$app" 2>&1); then
  pass "notarization ticket is stapled"
else
  bad "no stapled notarization ticket:"; echo "$out" | sed 's/^/      /'
fi

out=$(spctl -a -vv -t exec "$app" 2>&1)
if [ $? -eq 0 ] && grep -q 'source=Notarized Developer ID' <<<"$out"; then
  pass "Gatekeeper: accepted, Notarized Developer ID"
else
  bad "Gatekeeper does not accept the app as Notarized Developer ID:"; echo "$out" | sed 's/^/      /'
fi

# every Mach-O under Resources (libopus.dylib) must carry the same team's signature, or the
# notary service rejects the app and library validation refuses to map it
while IFS= read -r -d '' f; do
  lipo -archs "$f" >/dev/null 2>&1 || continue
  rel="${f#"$app"/}"
  t=$(codesign -dvv "$f" 2>&1 | sed -n 's/^TeamIdentifier=//p' | head -1)
  if [ "$t" = "$team" ]; then
    pass "$rel TeamIdentifier=$t"
  else
    bad "$rel TeamIdentifier=${t:-<none>}, expected $team"
  fi
done < <(find "$app/Contents/Resources" -type f -print0 2>/dev/null)

# the audio driver installer, when bundled
pkg="$app/Contents/Resources/resources/ScreenExtendAudio.pkg"
if [ -f "$pkg" ]; then
  sig=$(pkgutil --check-signature "$pkg" 2>&1)
  if grep -q "Developer ID Installer: .*($team)" <<<"$sig"; then
    pass "ScreenExtendAudio.pkg is signed by Developer ID Installer ($team)"
  else
    bad "ScreenExtendAudio.pkg is not signed by a Developer ID Installer of $team:"
    echo "$sig" | sed 's/^/      /'
  fi
  if out=$(xcrun stapler validate "$pkg" 2>&1); then
    pass "ScreenExtendAudio.pkg notarization ticket is stapled"
  else
    bad "ScreenExtendAudio.pkg has no stapled ticket:"; echo "$out" | sed 's/^/      /'
  fi
  out=$(spctl -a -vv -t install "$pkg" 2>&1)
  if [ $? -eq 0 ] && grep -q 'Notarized Developer ID' <<<"$out"; then
    pass "Gatekeeper: ScreenExtendAudio.pkg accepted, Notarized Developer ID"
  else
    bad "Gatekeeper does not accept ScreenExtendAudio.pkg:"; echo "$out" | sed 's/^/      /'
  fi
else
  echo "      no ScreenExtendAudio.pkg in the bundle; skipped its checks"
fi

if [ $fail -ne 0 ]; then
  echo "check-macos-developer-id: FAILED for $app"
  exit 1
fi
echo "check-macos-developer-id: ok for $app"
