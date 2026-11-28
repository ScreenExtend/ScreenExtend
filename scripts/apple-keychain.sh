#!/usr/bin/env bash
# Import the Developer ID certificates into a throwaway keychain, and remove it again.
#
#   APPLE_CERTIFICATE=... APPLE_CERTIFICATE_PASSWORD=... bash scripts/apple-keychain.sh setup
#   bash scripts/apple-keychain.sh cleanup
#
# APPLE_CERTIFICATE is a .p12 holding the Developer ID Application and Developer ID Installer
# certificates with their private keys, either base64-encoded (the GitHub secret) or a path to
# the .p12 file. setup creates the keychain, unlocks it for the whole build, lets codesign and
# productbuild use the keys without a prompt, and puts it first in the user search list, so
# `codesign -s "<identity>"` and `productbuild --sign "<identity>"` find it with no --keychain.
# cleanup takes it off the search list and deletes it. Nothing secret is printed.
#
# SE_KEYCHAIN overrides the keychain path (default: $RUNNER_TEMP or $TMPDIR).
set -euo pipefail

die() { echo "error: $*" >&2; exit 1; }

KEYCHAIN="${SE_KEYCHAIN:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}/screenextend-signing.keychain-db}"
KEYCHAIN="${KEYCHAIN//\/\//\/}"

WORK=""
trap '[ -z "${WORK}" ] || rm -rf "${WORK}"' EXIT

search_list() {
  security list-keychains -d user | sed -e 's/^[[:space:]]*"//' -e 's/"[[:space:]]*$//'
}

setup() {
  [ -n "${APPLE_CERTIFICATE:-}" ] || die "APPLE_CERTIFICATE is empty"
  [ -n "${APPLE_CERTIFICATE_PASSWORD+x}" ] || die "APPLE_CERTIFICATE_PASSWORD is not set"

  local p12 kc_pass
  # the decoded .p12 holds private keys: removed by the EXIT trap, whatever happens
  WORK="$(mktemp -d)"
  p12="${WORK}/cert.p12"
  if [ -f "${APPLE_CERTIFICATE}" ]; then
    cp "${APPLE_CERTIFICATE}" "${p12}"
  else
    printf '%s' "${APPLE_CERTIFICATE}" | tr -d '[:space:]' > "${WORK}/cert.b64"
    base64 --decode -i "${WORK}/cert.b64" -o "${p12}" 2>/dev/null \
      || base64 -D -i "${WORK}/cert.b64" -o "${p12}" 2>/dev/null \
      || die "APPLE_CERTIFICATE is neither a .p12 path nor valid base64"
  fi
  [ -s "${p12}" ] || die "APPLE_CERTIFICATE decoded to an empty file"

  # a leftover from an interrupted run would make create-keychain fail
  [ -e "${KEYCHAIN}" ] && cleanup >/dev/null 2>&1 || true

  kc_pass="$(openssl rand -hex 24)"
  security create-keychain -p "${kc_pass}" "${KEYCHAIN}"
  # no auto-lock: a universal build plus two notarization round trips takes well over the
  # default 5 minutes
  security set-keychain-settings "${KEYCHAIN}"
  security unlock-keychain -p "${kc_pass}" "${KEYCHAIN}"

  security import "${p12}" -k "${KEYCHAIN}" -f pkcs12 -P "${APPLE_CERTIFICATE_PASSWORD}" \
    -T /usr/bin/codesign -T /usr/bin/productbuild -T /usr/bin/productsign \
    -T /usr/bin/pkgbuild -T /usr/bin/security >/dev/null \
    || die "could not import APPLE_CERTIFICATE (wrong APPLE_CERTIFICATE_PASSWORD?)"

  # the Developer ID intermediates, so the identities are valid even on a machine that lacks
  # them; best effort, a .p12 exported with its chain does not need them
  local ca
  for ca in DeveloperIDG2CA DeveloperIDCA; do
    if curl -fsSL --retry 3 -o "${WORK}/${ca}.cer" "https://www.apple.com/certificateauthority/${ca}.cer"; then
      security import "${WORK}/${ca}.cer" -k "${KEYCHAIN}" >/dev/null 2>&1 || true
    else
      echo "warning: could not download the ${ca} intermediate certificate" >&2
    fi
  done

  # without this, the first codesign on a headless machine waits forever on a keychain prompt
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "${kc_pass}" \
    "${KEYCHAIN}" >/dev/null

  local existing=()
  while IFS= read -r line; do
    [ -n "${line}" ] && [ "${line}" != "${KEYCHAIN}" ] && existing+=("${line}")
  done < <(search_list)
  security list-keychains -d user -s "${KEYCHAIN}" ${existing[@]+"${existing[@]}"}

  echo "keychain ready: ${KEYCHAIN}"
  echo "identities in it:"
  security find-identity "${KEYCHAIN}" | sed -n -E 's/^ *[0-9]+\) [0-9A-F]+ /  /p' | sort -u
}

cleanup() {
  local remaining=()
  while IFS= read -r line; do
    [ -n "${line}" ] && [ "${line}" != "${KEYCHAIN}" ] && remaining+=("${line}")
  done < <(search_list)
  if [ ${#remaining[@]} -gt 0 ]; then
    security list-keychains -d user -s "${remaining[@]}"
  fi
  if [ -e "${KEYCHAIN}" ]; then
    security delete-keychain "${KEYCHAIN}" 2>/dev/null || rm -f "${KEYCHAIN}"
    echo "keychain removed: ${KEYCHAIN}"
  fi
}

case "${1:-}" in
  setup) setup ;;
  cleanup) cleanup ;;
  *) echo "usage: $0 setup|cleanup" >&2; exit 2 ;;
esac
