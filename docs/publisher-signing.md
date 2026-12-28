# Optional publisher signing

The shared release workflow continues to verify signed updater packages. Operating system publisher signatures require a Windows code-signing certificate or an Apple Developer ID Application certificate. The local release builder accepts `npm run app:build -- --publisher` when those credentials are available. It also requires the usual updater signing key. The option is off by default.

Use a clean native build host. Keep private material in the OS certificate store, Keychain or a protected build environment. Keep certificates, passwords and keys out of the repository and build logs.

## Windows x64

1. Install [SignTool from the Windows SDK](https://learn.microsoft.com/en-us/windows/win32/seccrypto/signtool) on PATH. Install the publisher certificate for the current user and make its signing provider available.
2. Set `TRUONGCLIPS_WINDOWS_THUMBPRINT` to the 40-digit hex certificate thumbprint and `TRUONGCLIPS_TIMESTAMP_URL` to the issuer’s RFC 3161 service. The thumbprint identifies the certificate. File signatures use SHA-256.
3. Run the publisher build. The builder signs and verifies the recorder. [Tauri signs the desktop application and installer](https://v2.tauri.app/distribute/sign/windows/). Verification checks each signature, timestamp and publisher before staging release assets.
4. Test the final installer on a clean Windows machine. Verify the installed app and daemon with `Get-AuthenticodeSignature`. Check start at login, upgrades and uninstallation.

## Apple Silicon

1. Install a Developer ID Application certificate with its private key in the build account’s Keychain. Set `APPLE_SIGNING_IDENTITY` to its full identity, including the team ID.
2. Configure [Tauri notarization](https://v2.tauri.app/distribute/sign/macos/) with `APPLE_API_ISSUER`, `APPLE_API_KEY`, and `APPLE_API_KEY_PATH`. The supported Apple ID option uses `APPLE_ID`, `APPLE_PASSWORD` (an app-specific password), and `APPLE_TEAM_ID`.
3. Run the publisher build. It signs the staged helpers with the hardened runtime, preserving the camera and recorder entitlements. Tauri builds the app and submits it for notarization. The builder checks the app signature, team, stapled ticket and Gatekeeper assessment.
4. Validate the distributed disk image and the updater’s extracted app on a clean Mac. Confirm a successful install, update, screen capture, microphone, camera, and keyboard permissions. Verify any separate disk image notarization required for distribution before publication.

## CI rollout

The pinned shared workflow invokes Tauri directly. Local opt-in does not enable signing there. When publisher accounts are ready, use protected release runners, install their certificates, and connect the signing and verification steps to the shared build before creating updater signatures. Keep signing credentials out of pull requests and frontend builds. Test both updater manifests and verify hashes on a private release candidate. Changing signed files after assembly requires rebuilding the updater assets.

Run `node --test scripts/publisher-signing.test.mjs` to check configuration behavior without certificates. Live publisher signing and notarization still need the actual platform credentials.
