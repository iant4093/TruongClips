<div align="center">

<img src="public/app-icon.png" width="96" alt="TruongClips app icon">

# TruongClips

A native macOS and Windows instant replay recorder, clip library, and non-destructive clip studio built in Rust and Tauri 2 — combining a zero-bloat headless capture daemon, universal multi-GPU hardware encoding, and an on-demand dark studio editor.

[Download for macOS](https://github.com/iant4093/TruongClips/releases/latest/download/TruongClips-macOS.dmg) · [Download for Windows](https://github.com/iant4093/TruongClips/releases/latest/download/TruongClips-Windows-Setup.exe) · [Releases](https://github.com/iant4093/TruongClips/releases) · [Build status](https://github.com/iant4093/TruongClips/actions) · [Report an issue](https://github.com/iant4093/TruongClips/issues)

[![Download for macOS](https://img.shields.io/badge/Download_for_macOS-0A84FF?style=for-the-badge&logo=apple&logoColor=white)](https://github.com/iant4093/TruongClips/releases/latest/download/TruongClips-macOS.dmg)
[![Download for Windows](https://img.shields.io/badge/Download_for_Windows-0A84FF?style=for-the-badge&logo=windows&logoColor=white)](https://github.com/iant4093/TruongClips/releases/latest/download/TruongClips-Windows-Setup.exe)

![Tauri](https://img.shields.io/badge/Tauri-2-24C8DB?logo=tauri&logoColor=white)
![React](https://img.shields.io/badge/React-19-61DAFB?logo=react&logoColor=black)
![Rust](https://img.shields.io/badge/Rust-1.90%2B-000000?logo=rust&logoColor=white)
![Platforms](https://img.shields.io/badge/platforms-macOS_(Apple_Silicon)_%7C_Windows_x64-555555)
[![CI](https://github.com/iant4093/TruongClips/actions/workflows/ci.yml/badge.svg)](https://github.com/iant4093/TruongClips/actions/workflows/ci.yml)

</div>

---

TruongClips is a local-first, zero-subscription replacement for NVIDIA Instant Replay (ShadowPlay), AMD ReLive, and macOS screen recorders. It splits capture from UI: a lightweight headless Rust daemon (`truongclips-daemon`) runs quietly in the background (~15–20 MB RAM, near-0% idle CPU) while the Tauri 2 + React 19 studio interface (`truongclips`) launches strictly on demand when browsing, editing, or exporting clips.

100% anti-cheat safe by design — TruongClips uses strictly user-mode OS screen capture (DXGI Desktop Duplication `ddagrab` with GDI fallback on Windows, AVFoundation on macOS) and standard OS audio APIs (WASAPI / Core Audio device enumeration) with zero DLL injection, zero DirectX/Vulkan hooking, zero kernel drivers, and zero in-game overlays.

## Features

**Capture, Multi-GPU Encoding & Reliability**

- Zero-bloat headless Rust daemon with RAM-only or crash-safe disk ring buffers and Low-Disk Safety Brake
- Hardware encoding across NVIDIA (NVENC), AMD (AMF), Intel (QSV/oneVPL), and Apple Silicon (VideoToolbox) with automatic CPU fallback
- True Constant Frame Rate (CFR) `.mp4` output, GPU downscaling, and NVIDIA-compatible folder/naming templates
- Multi-track audio mixing & non-destructive track editing (volume, mute, sync nudge, spot-mute, ducking, -14 LUFS normalization) with Audio-Only Privacy Mode and mic soft limiter

**Library, Non-Destructive Editor & Local AI**

- Local SQLite (WAL + FTS5) clip library with Session Grouping, Collections, Friend/Squad tagging, Volume UUID drive matching, and Recently Deleted trash
- Built-in HTML5 `<video>` studio playback with live volume preview, FFmpeg multi-track audio mixing, non-destructive trim, middle-cut, sync nudge, bookmarks, crop presets, and atomic lossless Smart Cut
- Fast background export queue (auto-pauses when a game launches) with Discord 10/25/50 MB presets and HDR-to-SDR tonemapping
- Optional on-demand offline Whisper captions (downloads GGML models locally; uses `whisper-cli` from `whisper.cpp`) and Quick Montage Stitcher

## Install

Download the latest installers from [GitHub Releases](https://github.com/iant4093/TruongClips/releases/latest). Installed apps update themselves from there.

**macOS** (Apple Silicon, macOS 14.2 or later)

1. Download [TruongClips-macOS.dmg](https://github.com/iant4093/TruongClips/releases/latest/download/TruongClips-macOS.dmg) and drag TruongClips into Applications.
2. Open TruongClips. Because release builds are ad-hoc signed, go to **System Settings › Privacy & Security** and click **Open Anyway** once. Grant Screen Recording and System Audio Recording permissions when prompted.

**Windows** (x64, Windows 10 21H2+ / Windows 11)

1. Download [TruongClips-Windows-Setup.exe](https://github.com/iant4093/TruongClips/releases/latest/download/TruongClips-Windows-Setup.exe) and run it.
2. If SmartScreen appears, choose **More info › Run anyway**.

Installed copies can check for updates from **Settings › Updates**, inspect release notes, and install signed updates in place.

## Tech stack

| Area | Technologies |
|---|---|
| App shell | Tauri 2 (Rust), WKWebView on macOS, WebView2 on Windows |
| Interface | React 19, TypeScript, Vite, Zustand, `lucide-react`, Codex neutral dark theme |
| Storage | SQLite (`rusqlite` bundled with WAL mode + FTS5 full-text search) |
| Delivery | GitHub Actions, macOS `.dmg`, Windows NSIS installer, signed auto-updates (`latest.json`), SHA-256 checksums |

## Build locally

Requires **Node 20+ / 22+**, **Rust 1.90 or newer** (CI runs on Rust 1.94.0) and the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/) for your platform.

```bash
npm install

# Stage bundled FFmpeg & FFprobe sidecars once
node scripts/fetch-sidecars.mjs

# Run the headless capture daemon in one terminal
cargo run -p truongclips-daemon

# Desktop app with hot reload
npm run app:dev

# Release build: compiles daemon, stages sidecars, builds signed installers & writes latest.json
npm run app:build
```

`app:build` signs updates with `~/.tauri/truongclips.key` or `$TAURI_SIGNING_PRIVATE_KEY`. Generate a key once with `npx tauri signer generate -w ~/.tauri/truongclips.key`. Without it, run `npm run app:build -- --unsigned` for a complete unsigned local build with the bundled daemon and sidecars.

## Tests

```bash
# Frontend unit and component tests (Vitest)
npm test

# TypeScript check and production frontend build
npm run build

# Rust format, strict Clippy lints, and workspace unit/integration tests
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

## Repository layout

```text
.
├── src/                    React 19 desktop UI (Zustand, lucide-react, codex-dark)
├── crates/
│   ├── core/               Shared types, SQLite WAL/FTS5 schema, config, naming templates, IPC protocol
│   ├── capture-traits/     OS-agnostic capture, audio, encoder, and app-detector traits
│   ├── platform-win/       Windows DXGI GPU probing, WASAPI device enumeration, Win32 integration
│   ├── platform-mac/       macOS VideoToolbox probing, Core Audio enumeration, TCC & LaunchAgent
│   ├── media/              Ring buffers, CFR muxer, FFmpeg export, waveform & sprite gen
│   ├── ai-local/           On-demand Whisper GGML downloader, whisper-cli transcription & SRT parser
│   └── daemon/             Headless background capture daemon (truongclips-daemon)
├── src-tauri/              Tauri 2 desktop host (IPC client, FFmpeg/SQLite commands, updater, capabilities)
├── tests/                  Vitest unit and component tests
├── scripts/                Release and sidecar staging scripts
├── public/                 App icon (app-icon.png)
├── .github/                CI/release workflow and Dependabot
├── index.html              Main desktop window entry
└── README.md
```

TruongClips is licensed under the [GNU General Public License v3.0](LICENSE).
