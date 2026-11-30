# Releases and signing keys

How a Random Frame release is cut, and who holds the keys that make updates work. No secret values live in this repository; every key below is stored as a GitHub Actions secret or an offline file.

## Release order

The Release workflow (`.github/workflows/release.yml`) runs on a `v*` tag push, or by hand with a tag via workflow dispatch.

1. **Draft.** The resolve job pins every job to the commit the tag points at and rejects a tag that does not match the version in `package.json`. The desktop build job runs the full gate (typecheck, lint, frontend tests, Rust fmt/clippy/tests, AppImage verification), then tauri-action creates the release as a **draft** and attaches the installers (`.deb`, `.AppImage`, `-setup.exe`, `.msi`), a `.sig` for each updatable bundle (`.AppImage`, `-setup.exe`, `.msi`), and `latest.json`. Nothing public points at a draft, so the updater serves the release that came before it until publish.
2. **Approval.** The android-build job signs the APK, checks its certificate against the `ANDROID_CERT_SHA256` repository variable, and uploads it as a workflow artifact; android-smoke runs a debug build of the same commit on the emulator. The publish job then waits for a review in the `android-release-verified` environment, which is granted only after the exact APK from this run was tested on a physical device.
3. **Publish.** After approval, publish verifies the artifact belongs to this run, attaches `Random-Frame-v<version>-android-arm64.apk` and its `.sha256` to the draft, checks every expected asset is present — `.deb`, `.AppImage` with `.sig`, `-setup.exe` with `.sig`, `.msi` with `.sig`, `latest.json`, the APK and its checksum — and only then marks the release published.

Keep a release a draft until every check has passed.

## Desktop updater signing key

Tauri signs each desktop update artifact with a minisign private key:

- The Release workflow reads the key from the `TAURI_SIGNING_PRIVATE_KEY` and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` secrets (the "Build and publish" step).
- The matching public key is pinned in `src-tauri/tauri.conf.json` under `plugins.updater.pubkey`. An installed app verifies every downloaded update against the pubkey compiled into that installed version, not against anything served alongside the update.
- Custody: the private key and its password are held by the maintainer, Adrian Mokrzycki (contact@amokrzycki.ovh), and stored offline — the key file in encrypted storage plus a second copy in a separate physical location. Generate a key with `npx tauri signer generate -w ~/.tauri/random-frame.key`.
- Losing the private key without a backup leaves existing desktop installs unable to update; they need a fresh install. Treat the offline copies as the source of truth; the GitHub secret is a working copy.

### Rotating the updater key

An installed app only accepts updates signed by the key whose pubkey it was built with, so a rotation is a transition release, not a switch:

1. Generate the new keypair offline (`npx tauri signer generate`) and back it up like the first.
2. Pin the new public key in `plugins.updater.pubkey` in `src-tauri/tauri.conf.json`.
3. Ship that release signed with the current private key: the GitHub secrets still hold it, so tauri-action signs the artifacts, and existing installs accept the update because they pin the current public key. The release installs the new pubkey on every device that takes it.
4. Once that release is the installed base, replace `TAURI_SIGNING_PRIVATE_KEY` and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` with the new key; every release after the transition is signed with it.
5. Retire the previous private key — delete the secret, keep the offline backup for the lifetime of installs that still pin its pubkey — only after the transition release has been out long enough that remaining installs are rare.

## Android signing key

The "Prepare signing key" step of the android-build job decodes the `ANDROID_KEYSTORE_BASE64` secret into a temporary keystore on the runner and writes `keystore.properties` from `ANDROID_KEYSTORE_PASSWORD` and `ANDROID_KEY_ALIAS`; the "Remove signing key" step deletes both on every exit path. The APK certificate is verified against the `ANDROID_CERT_SHA256` repository variable at build time and again before publish.

- Custody: the keystore file and its passwords are held by the maintainer and stored offline like the updater key. The GitHub secrets are working copies for CI.
- Android installs an update only over an APK signed with the same certificate, so losing the keystore means no phone can upgrade in place; a replacement certificate would force users through a fresh install. Back it up before the first Android release, not after.
