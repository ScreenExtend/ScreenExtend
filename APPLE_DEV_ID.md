# Apple Developer ID signing

Everything below runs in a browser on Windows, plus a few commands on the Mac over SSH.
The Windows commands copy files to and from the Mac at `sarvesh@172.16.11.87`. If the Mac's address changes, use whatever you put after `ssh`.

All key files live in `ScreenExtend/apple-signing/` (gitignored), so copying the `ScreenExtend` folder to another Mac carries them along. Back that folder up: the key in it cannot be downloaded again.

## 1. Make a key on the Mac (SSH)

```sh
cd ~/Downloads/ScreenExtend && mkdir -p apple-signing && cd apple-signing
/usr/bin/openssl genrsa -out devid.key 2048
/usr/bin/openssl req -new -key devid.key -out devid.csr -subj "/CN=ScreenExtend/C=US"
```

Copy the request to Windows (Command Prompt):

```bat
scp sarvesh@172.16.11.87:~/Downloads/ScreenExtend/apple-signing/devid.csr "%USERPROFILE%\Downloads"
```

## 2. Create both certificates (browser)

Must be signed in as the Account Holder.

1. Open https://developer.apple.com/account/resources/certificates/add
2. Choose **Developer ID Application**, Continue, pick **G2 Sub-CA**, upload `devid.csr`, Continue, **Download**.
3. Open the same link again and repeat with **Developer ID Installer**, same `devid.csr`.

You now have `developerID_application.cer` and `developerID_installer.cer` in Downloads. Send them to the Mac (Command Prompt):

```bat
scp "%USERPROFILE%\Downloads\developerID_application.cer" "%USERPROFILE%\Downloads\developerID_installer.cer" sarvesh@172.16.11.87:~/Downloads/ScreenExtend/apple-signing/
```

## 3. Package them as one .p12 (SSH)

```sh
cd ~/Downloads/ScreenExtend/apple-signing
/usr/bin/openssl x509 -inform der -in developerID_application.cer -out app.pem
/usr/bin/openssl x509 -inform der -in developerID_installer.cer -out installer.pem
/usr/bin/openssl pkcs12 -export -inkey devid.key -in app.pem -certfile installer.pem -out devid.p12
base64 -i devid.p12 | tr -d '\n' > devid.p12.b64
/usr/bin/openssl x509 -in app.pem -noout -subject
/usr/bin/openssl x509 -in installer.pem -noout -subject
```

The export asks for a password: choose one and keep it. The last two lines print the two certificate names after `CN=`, for example `Developer ID Application: Your Name (ABCDE12345)`. The 10 characters in brackets are your Team ID.

Copy the base64 file to Windows (Command Prompt):

```bat
scp sarvesh@172.16.11.87:~/Downloads/ScreenExtend/apple-signing/devid.p12.b64 "%USERPROFILE%\Downloads"
```

## 4. Create the notarization key (browser)

1. Open https://appstoreconnect.apple.com/access/integrations/api (the first time, click **Request Access** and accept).
2. Under **Team Keys**, click **+**, name it `ScreenExtend`, Access **Developer**, Generate.
3. Note the **Issuer ID** (above the table) and the key's **Key ID**.
4. Click **Download** on the key. You get `AuthKey_<KeyID>.p8`, and Apple lets you download it only once.

Send it to the Mac (Command Prompt), with your Key ID in the name:

```bat
scp "%USERPROFILE%\Downloads\AuthKey_<KeyID>.p8" sarvesh@172.16.11.87:~/Downloads/ScreenExtend/apple-signing/
```

## 5. Add the GitHub secrets (browser)

Open https://github.com/ScreenExtend/ScreenExtend/settings/secrets/actions and click **New repository secret** for each:

| Name | Value |
| --- | --- |
| `APPLE_CERTIFICATE` | Open `devid.p12.b64` in Notepad, paste everything |
| `APPLE_CERTIFICATE_PASSWORD` | The password from step 3 |
| `APPLE_SIGNING_IDENTITY` | The Application name from step 3, e.g. `Developer ID Application: Your Name (ABCDE12345)` |
| `SE_INSTALLER_IDENTITY` | The Installer name from step 3, e.g. `Developer ID Installer: Your Name (ABCDE12345)` |
| `APPLE_TEAM_ID` | The 10 characters in brackets |
| `APPLE_API_KEY` | Key ID from step 4 |
| `APPLE_API_ISSUER` | Issuer ID from step 4 |
| `APPLE_API_KEY_P8` | Open `AuthKey_<KeyID>.p8` in Notepad, paste everything including the BEGIN and END lines |

## 6. Fill the local file (SSH)

```sh
cd ~/Downloads/ScreenExtend
cp apple-signing.env.example apple-signing.env
nano apple-signing.env
```

Same values as the table, except these two, which are already filled in with paths:

- `APPLE_CERTIFICATE="apple-signing/devid.p12"`
- `APPLE_API_KEY_PATH="apple-signing/AuthKey_<KeyID>.p8"` (put your Key ID in the name)

Save with Ctrl+O, Enter, Ctrl+X. Then `pnpm build:mac:signed` builds a signed, notarized app.
