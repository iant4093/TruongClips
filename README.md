<div align="center">

<img src="public/app-icon.png" width="96" alt="TruongClips app icon">

# TruongClips

Instant replay, a clip library and a simple editor for games and your screen, on Mac and Windows.

[![Download for macOS](https://img.shields.io/badge/Download_for_macOS-0A84FF?style=for-the-badge&logo=apple&logoColor=white)](https://github.com/iant4093/TruongClips/releases/latest/download/TruongClips-macOS.dmg)
[![Download for Windows](https://img.shields.io/badge/Download_for_Windows-0A84FF?style=for-the-badge&logo=windows&logoColor=white)](https://github.com/iant4093/TruongClips/releases/latest/download/TruongClips-Windows-Setup.exe)

[![CI](https://github.com/iant4093/TruongClips/actions/workflows/ci.yml/badge.svg)](https://github.com/iant4093/TruongClips/actions/workflows/ci.yml)
![Platforms](https://img.shields.io/badge/macOS_(Apple_Silicon)_%7C_Windows_x64-555555)

</div>

TruongClips keeps the last few minutes of your screen and audio ready, so a hotkey or saying "clip that" saves what just happened. Recording runs in a small background helper (about 15–20 MB of RAM, almost no CPU when idle); the editor only opens when you want it. It only uses the system's own screen and audio capture, with no game hooks or drivers, so it is safe with anti-cheat.

## Features

- **Instant replay:** RAM or crash-safe disk buffer, screen-size recording up to 4K, true constant frame rate `.mp4`, and a pause when the disk runs low.
- **Hardware encoding:** NVIDIA NVENC, AMD AMF, Intel QSV and Apple VideoToolbox, with a CPU fallback.
- **Audio:** game, voice chat and mic on separate tracks, with per-track volume, mute, sync nudge, ducking, -14 LUFS normalize and a privacy mode.
- **Library:** SQLite (WAL, FTS5) with sessions, collections, friend tags, drive matching and a Recently Deleted trash.
- **Editor:** trim, middle cuts, bookmarks, crop presets, lossless Smart Cut and a montage stitcher.
- **Export:** cancellable exports, Discord 10 / 25 / 50 MB presets with one-click copy even while a game is open, HDR to SDR.
- **Voice and captions:** "Clip that" wake word and offline captions with Whisper (`whisper.cpp`), downloaded only if you want them.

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

CI runs the same checks and builds both installers on every push. Releases are published by running **CI** on `main` with **publish** on; installed apps update from that release.

TruongClips is licensed under the [GNU General Public License v3.0](LICENSE).
