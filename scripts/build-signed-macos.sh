#!/usr/bin/env bash
# Build the macOS app locally, Developer ID signed and notarized when apple-signing.env is
# filled in, ad-hoc signed otherwise.
#
#   pnpm build:mac:signed                 # or: bash scripts/build-signed-macos.sh
#   pnpm build:mac:signed --universal     # Apple Silicon + Intel in one app
#   pnpm build:mac:signed --dry-run       # check the settings and print the plan, build nothing
#
# Signed (apple-signing.env has APPLE_SIGNING_IDENTITY): builds the audio driver .pkg signed and
# notarized, signs libopus.dylib, runs `tauri build` with Developer ID signing and notarization
# (Tauri staples the app), then verifies codesign, the stapled ticket and Gatekeeper.
#
# Ad-hoc (no file, or the file left empty): the day-to-day flow, unchanged. `tauri build
# --bundles app`, then an ad-hoc re-sign whose designated requirement is the bundle identifier,
# so TCC grants survive rebuilds on this Mac.
#
# Variables are described in APPLE_DEV_ID.md and apple-signing.env.example. Secret values are
# never printed.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ENV_FILE="${SE_SIGNING_ENV:-${ROOT}/apple-signing.env}"
BUNDLE_ID="app.screenextend.desktop"
ENTITLEMENTS="${ROOT}/src-tauri/Entitlements.plist"
DYLIB="${ROOT}/src-tauri/resources/libopus.dylib"

die() { echo "error: $*" >&2; exit 1; }
step() { echo; echo "==> $*"; }

DRY_RUN=0
UNIVERSAL=0
for arg in "$@"; do
  case "$arg" in
    --dry-run) DRY_RUN=1 ;;
    --universal) UNIVERSAL=1 ;;
    -h|--help) sed -n '2,17p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown option $arg (try --help)" ;;
  esac
done

[ "$(uname -s)" = "Darwin" ] || die "macOS only"

SIGNING_VARS=(APPLE_CERTIFICATE APPLE_CERTIFICATE_PASSWORD APPLE_SIGNING_IDENTITY
  SE_INSTALLER_IDENTITY APPLE_TEAM_ID APPLE_API_KEY APPLE_API_ISSUER APPLE_API_KEY_PATH
  APPLE_API_KEY_P8)
# only the file decides the mode: a stray APPLE_* in the shell must not flip it
for v in "${SIGNING_VARS[@]}"; do unset "$v"; done

if [ -f "${ENV_FILE}" ]; then
  # an empty updater key in the file must not wipe one already exported in the shell
  shell_key="${TAURI_SIGNING_PRIVATE_KEY:-}"
  shell_key_pass="${TAURI_SIGNING_PRIVATE_KEY_PASSWORD:-}"
  set -a
  # shellcheck disable=SC1090
  . "${ENV_FILE}"
  set +a
  if [ -z "${TAURI_SIGNING_PRIVATE_KEY:-}" ] && [ -n "${shell_key}" ]; then
    export TAURI_SIGNING_PRIVATE_KEY="${shell_key}"
    export TAURI_SIGNING_PRIVATE_KEY_PASSWORD="${shell_key_pass}"
  fi
  [ -n "${TAURI_SIGNING_PRIVATE_KEY:-}" ] || unset TAURI_SIGNING_PRIVATE_KEY TAURI_SIGNING_PRIVATE_KEY_PASSWORD
  # the updater key may be a path (relative to the repo root): Tauri resolves paths from src-tauri
  # and otherwise decodes the value as the key itself, so hand it the file's contents
  if [ -n "${TAURI_SIGNING_PRIVATE_KEY:-}" ]; then
    key_file="${TAURI_SIGNING_PRIVATE_KEY/#\~/$HOME}"
    case "${key_file}" in /*) ;; *) key_file="${ROOT}/${key_file}" ;; esac
    if [ -f "${key_file}" ]; then
      TAURI_SIGNING_PRIVATE_KEY="$(cat "${key_file}")"
      export TAURI_SIGNING_PRIVATE_KEY
    fi
    unset key_file
  fi
  unset shell_key shell_key_pass
  # SE_KEYCHAIN=login: sign from the identities already in the (unlocked) login keychain instead
  # of importing APPLE_CERTIFICATE into a temporary one. Needed over SSH, where only a keychain
  # unlocked in the same session can sign.
  if [ "${SE_KEYCHAIN:-}" = "login" ]; then unset APPLE_CERTIFICATE APPLE_CERTIFICATE_PASSWORD; fi
fi

any_set=0
for v in "${SIGNING_VARS[@]}"; do
  [ -n "${!v:-}" ] && any_set=1
done

if [ $UNIVERSAL -eq 1 ]; then
  TARGET_ARGS=(--target universal-apple-darwin)
  BUNDLE_DIR="${ROOT}/src-tauri/target/universal-apple-darwin/release/bundle/macos"
else
  TARGET_ARGS=()
  BUNDLE_DIR="${ROOT}/src-tauri/target/release/bundle/macos"
fi
APP="${BUNDLE_DIR}/ScreenExtend.app"

run() {
  if [ $DRY_RUN -eq 1 ]; then echo "  would run: $*"; else "$@"; fi
}

cd "${ROOT}"

# --- ad-hoc: the existing local flow ------------------------------------------------------
if [ $any_set -eq 0 ]; then
  if [ -f "${ENV_FILE}" ]; then
    echo "${ENV_FILE##*/} has no values set: building ad-hoc signed."
  else
    echo "No ${ENV_FILE##*/}: building ad-hoc signed (see APPLE_DEV_ID.md to sign with a Developer ID)."
  fi
  step "tauri build"
  run pnpm tauri build --bundles app ${TARGET_ARGS[@]+"${TARGET_ARGS[@]}"}
  step "Ad-hoc re-sign with an identifier designated requirement"
  run codesign --force --deep --options runtime --entitlements "${ENTITLEMENTS}" --sign - \
    -r="designated => identifier \"${BUNDLE_ID}\"" "${APP}"
  step "Verify"
  run bash "${ROOT}/scripts/check-macos-signature.sh" "${APP}"
  echo
  [ $DRY_RUN -eq 1 ] && echo "Dry run: nothing was built." || echo "Done (ad-hoc): ${APP}"
  exit 0
fi

# --- Developer ID ---------------------------------------------------------------------------
step "Checking ${ENV_FILE##*/}"
missing=()
for v in APPLE_SIGNING_IDENTITY SE_INSTALLER_IDENTITY APPLE_TEAM_ID APPLE_API_KEY APPLE_API_ISSUER; do
  [ -n "${!v:-}" ] || missing+=("$v")
done
[ -n "${APPLE_API_KEY_PATH:-}${APPLE_API_KEY_P8:-}" ] || missing+=("APPLE_API_KEY_PATH")
if [ -n "${APPLE_CERTIFICATE:-}" ] && [ -z "${APPLE_CERTIFICATE_PASSWORD+x}" ]; then
  missing+=("APPLE_CERTIFICATE_PASSWORD")
fi
[ ${#missing[@]} -eq 0 ] || die "set these in ${ENV_FILE}: ${missing[*]}"

case "${APPLE_SIGNING_IDENTITY}" in
  "Developer ID Application: "*"(${APPLE_TEAM_ID})") ;;
  *) die "APPLE_SIGNING_IDENTITY must look like \"Developer ID Application: Name (${APPLE_TEAM_ID})\"" ;;
esac
case "${SE_INSTALLER_IDENTITY}" in
  "Developer ID Installer: "*"(${APPLE_TEAM_ID})") ;;
  *) die "SE_INSTALLER_IDENTITY must look like \"Developer ID Installer: Name (${APPLE_TEAM_ID})\"" ;;
esac
if [ -n "${APPLE_API_KEY_PATH:-}" ]; then
  APPLE_API_KEY_PATH="${APPLE_API_KEY_PATH/#\~/$HOME}"
  case "${APPLE_API_KEY_PATH}" in /*) ;; *) APPLE_API_KEY_PATH="${ROOT}/${APPLE_API_KEY_PATH}" ;; esac
  [ -f "${APPLE_API_KEY_PATH}" ] || die "APPLE_API_KEY_PATH does not point at a file"
fi
# a .p12 path may be relative to the repo root (apple-signing/devid.p12), so the folder can move
if [ -n "${APPLE_CERTIFICATE:-}" ]; then
  cert="${APPLE_CERTIFICATE/#\~/$HOME}"
  case "${cert}" in /*) ;; *) cert="${ROOT}/${cert}" ;; esac
  if [ -f "${cert}" ]; then APPLE_CERTIFICATE="${cert}"; fi
fi
for tool in xcrun codesign security spctl pnpm; do
  command -v "$tool" >/dev/null 2>&1 || die "$tool is not on PATH"
done
xcrun notarytool --help >/dev/null 2>&1 || die "notarytool is unavailable (needs Xcode 13+)"
echo "  application identity: ${APPLE_SIGNING_IDENTITY}"
echo "  installer identity:   ${SE_INSTALLER_IDENTITY}"
echo "  certificates from:    $([ -n "${APPLE_CERTIFICATE:-}" ] && echo "APPLE_CERTIFICATE (temporary keychain)" || echo "your keychain")"
echo "  notarization:         App Store Connect API key"

if [ $DRY_RUN -eq 1 ] && [ -n "${APPLE_CERTIFICATE:-}" ]; then
  echo "  (dry run: the certificate is not imported, so the identities are not looked up)"
fi

WORK="$(mktemp -d)"
DYLIB_BACKUP="${WORK}/libopus.dylib"
KEYCHAIN_MADE=0
cleanup() {
  # libopus.dylib is tracked and checksummed (SHA256SUMS): put the committed bytes back
  if [ -f "${DYLIB_BACKUP}" ]; then cp -p "${DYLIB_BACKUP}" "${DYLIB}"; fi
  if [ $KEYCHAIN_MADE -eq 1 ]; then bash "${ROOT}/scripts/apple-keychain.sh" cleanup || true; fi
  rm -rf "${WORK}"
}
trap cleanup EXIT

if [ -n "${APPLE_CERTIFICATE:-}" ] && [ $DRY_RUN -eq 0 ]; then
  step "Importing the certificates into a temporary keychain"
  KEYCHAIN_MADE=1
  bash "${ROOT}/scripts/apple-keychain.sh" setup
fi
if [ $DRY_RUN -eq 0 ] || [ -z "${APPLE_CERTIFICATE:-}" ]; then
  security find-identity -v -p codesigning | grep -F "\"${APPLE_SIGNING_IDENTITY}\"" >/dev/null \
    || die "\"${APPLE_SIGNING_IDENTITY}\" is not a valid identity in your keychain: missing, expired or untrusted (security find-identity -v -p codesigning)"
  security find-identity -v | grep -F "\"${SE_INSTALLER_IDENTITY}\"" >/dev/null \
    || die "\"${SE_INSTALLER_IDENTITY}\" is not a valid identity in your keychain: missing, expired or untrusted (security find-identity -v)"
  echo "  both identities found"
fi

if [ -z "${APPLE_API_KEY_PATH:-}" ]; then
  APPLE_API_KEY_PATH="${WORK}/AuthKey_${APPLE_API_KEY}.p8"
  printf '%s\n' "${APPLE_API_KEY_P8}" > "${APPLE_API_KEY_PATH}"
  chmod 600 "${APPLE_API_KEY_PATH}"
fi

# the .pkg is a resource of the app, so it must be final before Tauri seals the bundle
step "Audio driver package (signed and notarized)"
run env SE_SIGN_IDENTITY="${APPLE_SIGNING_IDENTITY}" \
  SE_INSTALLER_IDENTITY="${SE_INSTALLER_IDENTITY}" \
  SE_NOTARY_KEY="${APPLE_API_KEY_PATH}" SE_NOTARY_KEY_ID="${APPLE_API_KEY}" \
  SE_NOTARY_ISSUER="${APPLE_API_ISSUER}" \
  SE_ARCHS="x86_64 arm64" \
  bash "${ROOT}/src-tauri/macos/ScreenExtendAudio/scripts/release.sh"

# Tauri signs the executable and the bundle, not Mach-O files under Resources
step "Signing libopus.dylib"
cp -p "${DYLIB}" "${DYLIB_BACKUP}"
run codesign --force --options runtime --timestamp --sign "${APPLE_SIGNING_IDENTITY}" "${DYLIB}"

step "tauri build (Developer ID signing and notarization; takes a few minutes)"
EXTRA_CONFIG=()
if [ -z "${TAURI_SIGNING_PRIVATE_KEY:-}" ]; then
  echo "  TAURI_SIGNING_PRIVATE_KEY is not set: skipping the updater archive"
  EXTRA_CONFIG=(--config '{"bundle":{"createUpdaterArtifacts":false}}')
fi
# Tauri reads these; APPLE_CERTIFICATE is unset so it uses the keychain instead of importing
# the .p12 a second time
export APPLE_SIGNING_IDENTITY APPLE_TEAM_ID APPLE_API_KEY APPLE_API_ISSUER APPLE_API_KEY_PATH
unset APPLE_CERTIFICATE APPLE_CERTIFICATE_PASSWORD APPLE_API_KEY_P8 APPLE_ID APPLE_PASSWORD
export MACOSX_DEPLOYMENT_TARGET=10.15
run pnpm tauri build --bundles app,dmg ${TARGET_ARGS[@]+"${TARGET_ARGS[@]}"} \
  --config src-tauri/tauri.macos.release.conf.json \
  ${EXTRA_CONFIG[@]+"${EXTRA_CONFIG[@]}"}

step "Verify"
run bash "${ROOT}/scripts/check-macos-signature.sh" "${APP}"
run bash "${ROOT}/scripts/check-macos-developer-id.sh" "${APP}" "${APPLE_TEAM_ID}"

echo
if [ $DRY_RUN -eq 1 ]; then
  echo "Dry run: settings look complete; nothing was built."
else
  echo "Done (Developer ID, notarized): ${APP}"
  ls "${BUNDLE_DIR}/../dmg/"*.dmg 2>/dev/null | sed 's/^/  dmg: /' || true
fi
