<div align="center">

<img src="public/app-icon.png" width="96" alt="TruongClips app icon">

# TruongClips

Instant replay, a clip library and a simple editor for games and your screen, on Mac and Windows.

[![Download for macOS](https://img.shields.io/badge/Download_for_macOS-0A84FF?style=for-the-badge&logo=apple&logoColor=white)](https://github.com/iant4093/TruongClips/releases/latest/download/TruongClips-macOS.dmg)
[![Download for Windows](https://img.shields.io/badge/Download_for_Windows-0A84FF?style=for-the-badge&logo=windows&logoColor=white)](https://github.com/iant4093/TruongClips/releases/latest/download/TruongClips-Windows-Setup.exe)

[![CI](https://github.com/iant4093/TruongClips/actions/workflows/ci.yml/badge.svg)](https://github.com/iant4093/TruongClips/actions/workflows/ci.yml)
![Platforms](https://img.shields.io/badge/macOS_(Apple_Silicon)_%7C_Windows_x64-555555)

</div>

TruongClips keeps the last few minutes of your screen and audio ready. Press your replay shortcut or say “Clip that” to save what just happened. Voice activation is optional and runs locally.

## Using TruongClips 2.0

**Recorder** has separate controls for Instant Replay and Screen Recording. Use **Save last** for a moment that already happened. Choose **Start recording** for a new session and **Stop & Save** to finish it. On Mac, replay pauses during a session and resumes afterward if it was on. The two modes share the same source, audio, quality and HDR settings. Under **Settings → Screen Recording**, you can give sessions a separate folder and file name.

**Settings → Commands** lets you add phrases, aliases and shortcuts. The existing phrase, post-roll and shortcuts carry over on upgrade. Add only the commands you want, then save the settings. You can test a typed phrase first. For a microphone test, turn on voice activation, wait for **Test active** and speak. Voice actions are suspended during the 12-second test.

| Optional example | What happens |
|---|---|
| Save the clutch | Saves 45 seconds before the command and 5 seconds of reactions. You can mark the replay as a favorite or file it in a collection. |
| Clip last 30 seconds | With the “Last duration” template, saves the 30 seconds ending at the command. |
| Clip 30 seconds ago | With the “Earlier moment” template, saves from 45 seconds ago to 15 seconds ago. If the moment is outside the buffer, the app tells you. |
| Scratch that | With Undo enabled, cancels the latest eligible voice replay or moves it to Recently Deleted. The default window is 15 seconds. |

Other actions include bookmarks, separate start and stop commands and muting the microphone. Voice needs an active microphone feed. Use the app or a hotkey to unmute. Voice undo cannot delete a standalone recording, a manual save or a replay you have already opened for editing or sharing.

**Clips** shows each save as it progresses. A countdown means the recorder is still capturing reactions. If the file is on disk but waiting for the library, use **Show file** to find it. Indexing retries automatically. You can cancel a replay independently while other saves finish.

**Quick Share** opens from the clip card. Choose the full edit, the last 15 or 30 seconds, or a custom range. The range follows the saved trim and cuts. Select the tracks to include and choose 10, 25 or 50 MB. A combined track cannot isolate voices. Muting audio leaves captions visible. Choose **Copy for Discord** to prepare an MP4 for pasting, or **Save a copy** to pick a destination. Discord copies convert HDR to SDR and leave the original and your saved edit unchanged. If you copy something else during export, use **Copy again** when you're ready.

## Capture and editing

- Hardware encoding with NVIDIA NVENC, AMD AMF, Intel QSV and Apple VideoToolbox, plus a CPU fallback.
- Replay buffering up to an hour with a disk space safeguard. Saving reuses the captured streams.
- Separate game, voice chat, system and mic audio with per-track levels, mute, sync adjustment, ducking and loudness normalization.
- Clip search, collections, tags, drive matching and Recently Deleted.
- Trim, middle cuts, crop presets, lossless Smart Cut, offline captions and montage stitching.

## Install

- **macOS** (Apple Silicon, macOS 14.2+): open the `.dmg` and drag TruongClips to Applications. The first time, open it from **System Settings › Privacy & Security › Open Anyway**, then allow Screen Recording, System Audio, Microphone and Input Monitoring when asked.
- **Windows** (x64, Windows 10 21H2+ or 11): run the setup `.exe`. If SmartScreen appears, choose **More info › Run anyway**.

## Tech

| Area | Stack |
|---|---|
| App | Tauri 2 (Rust), React 19, TypeScript, Vite, Zustand |
| Capture | Headless Rust helper (`truongclips-daemon`), DXGI Desktop Duplication / AVFoundation, WASAPI / Core Audio, bundled FFmpeg |
| Data | SQLite (`rusqlite`, WAL, FTS5) |
| Delivery | GitHub Actions, `.dmg` and NSIS installers, signed updater (`latest.json`), `SHA256SUMS` |

## Build and test

Needs Node 22+, Rust 1.90+ and the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/).

```bash
npm install
node scripts/fetch-sidecars.mjs  # FFmpeg and FFprobe
cargo run -p truongclips-daemon  # recorder, in one terminal
npm run app:dev                  # app with hot reload, in another
npm test                         # Vitest
cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
```

CI checks code changes on `main` and pull requests and builds both installers. Run **CI** on `main` with **publish** enabled to release the tested build to installed apps.

TruongClips is licensed under the [GNU General Public License v3.0](LICENSE).
