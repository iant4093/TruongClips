<div align="center">

<img src="public/app-icon.png" width="96" alt="TruongClips app icon">

# TruongClips

Instant replay, a clip library and a simple editor for games and your screen, on Mac and Windows.

[![Download for macOS](https://img.shields.io/badge/Download_for_macOS-0A84FF?style=for-the-badge&logo=apple&logoColor=white)](https://github.com/iant4093/TruongClips/releases/latest/download/TruongClips-macOS.dmg)
[![Download for Windows](https://img.shields.io/badge/Download_for_Windows-0A84FF?style=for-the-badge&logo=windows&logoColor=white)](https://github.com/iant4093/TruongClips/releases/latest/download/TruongClips-Windows-Setup.exe)

[![CI](https://github.com/iant4093/TruongClips/actions/workflows/ci.yml/badge.svg)](https://github.com/iant4093/TruongClips/actions/workflows/ci.yml)
![Platforms](https://img.shields.io/badge/macOS_(Apple_Silicon)_%7C_Windows_x64-555555)

</div>

TruongClips keeps the last few minutes of your screen and audio ready. Press your replay shortcut or say “Clip that” to save what just happened, then trim it and paste it into Discord. Everything, voice commands included, runs on your computer.

## Screenshots

<table>
  <tr>
    <td width="50%"><img src="docs/screenshots/1-clips.webp" alt="Library of saved clips with thumbnails"><p align="center"><sub><b>Clips</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/2-editor.webp" alt="Trimming a clip with audio mix and crop options"><p align="center"><sub><b>Editor</b></sub></p></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/screenshots/3-recorder.webp" alt="Instant replay and screen recording controls"><p align="center"><sub><b>Recorder</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/4-quick-share.webp" alt="Sharing a clip under a size limit"><p align="center"><sub><b>Quick Share</b></sub></p></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/screenshots/5-collections.webp" alt="A collection of two clips"><p align="center"><sub><b>Collections</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/6-commands.webp" alt="Voice and keyboard commands for saving clips"><p align="center"><sub><b>Commands</b></sub></p></td>
  </tr>
</table>

<sub>Clips shown: [Sintel](https://durian.blender.org/) and [Big Buck Bunny](https://peach.blender.org/), © Blender Foundation, [CC BY 3.0](https://creativecommons.org/licenses/by/3.0/).</sub>

## Features

- **Instant Replay and Screen Recording:** save up to the last hour, or record a whole session, from a game or a chosen display, with hardware encoding (NVIDIA NVENC, AMD AMF, Intel QSV, Apple VideoToolbox) and a CPU fallback.
- **Separate audio tracks:** game, voice chat, system and mic, each with its own level, mute and sync, plus ducking and loudness leveling.
- **Voice and shortcuts:** your own phrases and keys, such as “Clip last 30 seconds”, “Clip 30 seconds ago” or “Scratch that”, with a built-in test. Voice is off until you turn it on.
- **Facecam:** off by default; recorded as its own file, so you can move, resize or hide it later. It sits in `.truongclips-facecam` beside the clip, so move both together.
- **Editor:** trim, cut out the middle, crop to any shape, place the facecam, add offline captions, stitch clips into a montage, and export losslessly where possible.
- **Quick Share:** pick a range, tracks and a size (10, 25 or 50 MB), then copy an MP4 for Discord. The original and your edit stay unchanged.
- **Library:** search, collections, tags, favorites, clips found again after a drive changes, and Recently Deleted.
- **HDR:** records HDR, or converts it to SDR on an NVIDIA GPU or through FFmpeg.

If you pinned a display in an older Mac version, choose it again once under **Recorder › Display**.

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

On a Windows NVIDIA system, run `cargo test -p truongclips-daemon --lib native_hdr::tests -- --ignored --test-threads=1` with the bundled FFmpeg to compare generated HDR patterns with the original converter. These tests use synthetic images. To troubleshoot a driver issue, launch the recorder with `TRUONGCLIPS_NATIVE_HDR=0` to use the previous capture path.

For a local editor and export check, run `cargo test -p truongclips-media --test ffmpeg_e2e -- --include-ignored --test-threads=1 --nocapture` with FFmpeg and FFprobe available. The tests generate their own footage, time waveform loading, compare the 4K Discord preview with the export and check camera placement after cropping. The recorder test `cargo test -p truongclips-daemon --lib live_camera_saves_during_recording -- --ignored --nocapture` uses a generated camera feed.

CI checks code changes on `main` and pull requests and builds both installers. Run **CI** on `main` with **publish** enabled to release the tested build to installed apps.

TruongClips is licensed under the [GNU General Public License v3.0](LICENSE).
