# Apple Developer ID signing

With these secrets set, releases are signed with your Developer ID and notarized. Without them, builds stay ad-hoc.

## Secrets

Only the Account Holder can create Developer ID certificates.

| Secret | What to put | Where to get it |
| --- | --- | --- |
| `APPLE_CERTIFICATE` | Base64 of one `.p12` holding both certificates below with their private keys | Create "Developer ID Application" and "Developer ID Installer" in Xcode > Settings > Accounts > Manage Certificates. In Keychain Access > My Certificates, select both, Export Items as `.p12`, then `base64 -i certs.p12 \| pbcopy` |
| `APPLE_CERTIFICATE_PASSWORD` | The password you set when exporting the `.p12` | You choose it |
| `APPLE_SIGNING_IDENTITY` | `Developer ID Application: Your Name (TEAMID)` | Exact text from `security find-identity -v -p codesigning` |
| `SE_INSTALLER_IDENTITY` | `Developer ID Installer: Your Name (TEAMID)` | Exact text from `security find-identity -v` |
| `APPLE_TEAM_ID` | The 10 character Team ID | developer.apple.com/account > Membership details |
| `APPLE_API_KEY` | Key ID of an App Store Connect API key | App Store Connect > Users and Access > Integrations > Team Keys > generate a key with Developer access |
| `APPLE_API_ISSUER` | The Issuer ID | Shown above the key list on the same page |
| `APPLE_API_KEY_P8` | Full contents of `AuthKey_<KeyID>.p8`, BEGIN and END lines included | Downloaded when you create the key (only once) |

## GitHub

Repo > Settings > Secrets and variables > Actions > New repository secret, once per row.

## Local

1. `cp apple-signing.env.example apple-signing.env` (gitignored) and fill it with the same values, except:
   - `APPLE_API_KEY_PATH`: path to the `.p8` file instead of its contents.
   - `APPLE_CERTIFICATE`: leave empty if both certificates are in your login keychain.
2. `pnpm build:mac:signed`
