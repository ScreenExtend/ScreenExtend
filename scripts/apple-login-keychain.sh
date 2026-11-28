#!/bin/bash
# One-time: put the Developer ID identities from apple-signing/devid.p12 into the login keychain,
# with Apple's Developer ID intermediates, so `SE_KEYCHAIN=login pnpm build:mac:signed` can sign.
# Run it in the same SSH session as the build: over SSH only a keychain unlocked in that session
# can sign. Passwords are read from hidden prompts and never printed.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
P12="${1:-${ROOT}/apple-signing/devid.p12}"
LOGIN="${HOME}/Library/Keychains/login.keychain-db"
[ -f "${P12}" ] || { echo "no ${P12}" >&2; exit 1; }

ask() { local v; printf '%s: ' "$1" >&2; stty -echo; IFS= read -r v; stty echo; echo >&2; printf '%s' "$v"; }
LOGIN_PW="$(ask "Mac login password")"
P12_PW="$(ask ".p12 password (APPLE_CERTIFICATE_PASSWORD)")"

security unlock-keychain -p "${LOGIN_PW}" "${LOGIN}"

work="$(mktemp -d)"; trap 'rm -rf "${work}"' EXIT
for ca in DeveloperIDG2CA DeveloperIDCA; do
  curl -fsSL --retry 3 -o "${work}/${ca}.cer" "https://www.apple.com/certificateauthority/${ca}.cer"
  # an already-present certificate is not an error
  security import "${work}/${ca}.cer" -k "${LOGIN}" >/dev/null 2>&1 || true
done

security import "${P12}" -k "${LOGIN}" -f pkcs12 -P "${P12_PW}" \
  -T /usr/bin/codesign -T /usr/bin/productsign -T /usr/bin/productbuild -T /usr/bin/pkgbuild \
  >/dev/null 2>&1 || echo "note: identities already in the login keychain, keeping them" >&2

# lets codesign and the package tools use the keys without a dialog no one can click over SSH
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "${LOGIN_PW}" "${LOGIN}" >/dev/null

echo "Developer ID identities in the login keychain:"
security find-identity -v | grep "Developer ID" || true
