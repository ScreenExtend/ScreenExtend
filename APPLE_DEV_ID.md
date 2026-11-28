# Apple Developer ID signing

With the secrets below, the release workflow signs the macOS app, its updater archive and the audio driver package with your Developer ID, then notarizes and staples them. Without them it builds ad-hoc, as before.

## Secrets

Only the Account Holder can create Developer ID certificates.

| Secret | What to put | Where to get it |
| --- | --- | --- |
| `APPLE_CERTIFICATE` | Base64 of one `.p12` holding both certificates below with their private keys | Create "Developer ID Application" and "Developer ID Installer" in Xcode > Settings > Accounts > Manage Certificates (or developer.apple.com > Certificates). In Keychain Access > My Certificates, select both, Export Items as `.p12`, then `base64 -i certs.p12 \| pbcopy` |
| `APPLE_CERTIFICATE_PASSWORD` | The password you set when exporting the `.p12` | You choose it |
| `APPLE_SIGNING_IDENTITY` | `Developer ID Application: Your Name (TEAMID)` | Exact text from `security find-identity -v -p codesigning` |
| `SE_INSTALLER_IDENTITY` | `Developer ID Installer: Your Name (TEAMID)` | Exact text from `security find-identity -v` |
| `APPLE_TEAM_ID` | The 10 character Team ID | developer.apple.com/account > Membership details |
| `APPLE_API_KEY` | The Key ID of an App Store Connect API key | App Store Connect > Users and Access > Integrations > Team Keys > generate a key with Developer access |
| `APPLE_API_ISSUER` | The Issuer ID | Shown above the key list on the same page |
| `APPLE_API_KEY_P8` | Full contents of `AuthKey_<KeyID>.p8`, BEGIN and END lines included | Downloaded when you create the key (only once) |

## Add them on GitHub

GitHub repo > Settings > Secrets and variables > Actions > New repository secret, once per row above. Then merge `apple-dev-id` into `main`.

## Test CI without publishing

Actions > build > Run workflow, branch `main`, untick "Create and publish the GitHub release". The macOS job must run "set up Developer ID signing and notarization" and pass "macOS code identity is stable and Developer ID". The app is attached to the run.

## Local builds

1. `cp apple-signing.env.example apple-signing.env` (gitignored).
2. Fill it with the same values, with two differences:
   - `APPLE_API_KEY_PATH`: path to the `.p8` file, instead of its contents.
   - `APPLE_CERTIFICATE`: leave empty if both certificates are in your login keychain, otherwise the path to the `.p12` plus `APPLE_CERTIFICATE_PASSWORD`.
3. `pnpm build:mac:signed`. Add `--universal` for Apple Silicon and Intel in one app, or `--dry-run` to check the file without building. Output: `src-tauri/target/release/bundle/macos/` and `.../bundle/dmg/`.

With no file, or an empty one, the same command does the usual ad-hoc build.

## One-time permission reset

The first Developer ID build has a new code identity, so macOS asks again for Screen Recording, Accessibility and Microphone once. Later Developer ID updates keep the grants. To clear stale entries on your Mac: `tccutil reset All app.screenextend.desktop`.

After the first signed release, copy the designated requirement printed by the CI step into `src-tauri/resources/EXPECTED_DESIGNATED_REQUIREMENT.txt` so later releases fail if it ever changes.
