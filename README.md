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

## Using TruongClips 2.1

**Recorder** has separate controls for Instant Replay and Screen Recording. Use **Save last** for a moment that already happened. Choose **Start recording** for a new session and **Stop & Save** to finish it. On Mac, replay pauses during a session and resumes afterward if it was on. The two modes share the same source, audio, quality and HDR settings. Under **Settings → Storage → Screen Recording**, you can give sessions a separate folder and file name.

**Recorder → Display** lets you choose a specific screen. If you unplug that display, TruongClips pauses replay and finishes any recording it can save. Reconnect it or choose another display to continue. On Mac, if you pinned a display in an older version, select it again once after updating. **Main screen** follows the system default.

Facecam is off by default. In **Settings → Audio & camera**, choose **Find cameras**, select a camera, and optionally check **Test frame**. Enable **Instant Replay**, **Screen Recording**, or both, then select **Save Changes**. With replay facecam enabled, the camera runs while the replay buffer is active, including in the background. With only recording facecam enabled, it runs during a standalone recording. The Recorder shows the camera status and lets you turn both switches off. Muting the microphone only affects audio.

**Editor** opens the original video and plays the combined audio until you change the mix. You can play or scrub while the waveform loads. Recent recordings keep a small, temporary copy of their audio to speed up the first open. Older clips may take a few seconds to fill in the waveform the first time.

**Crop & Framing → Custom** lets you move the selection while the clip plays. Drag an edge or corner to resize, or drag outside the selection to draw a new one. Choose **Free** or lock an aspect ratio. For precise adjustments, enter the width, height, left and top in source pixels, or use the arrow keys on a handle. **Done cropping** previews one frame for the entire clip, including across cuts. **No Crop** restores the full picture.

**Facecam in the editor** lets you position the camera after capture. Pick a corner or choose **Custom**. Drag the camera on the video and pull a corner to resize it. You can also enter the width, height, left and top in pixels. The camera keeps its 16:9 shape and stays inside your crop. Arrow keys move a focused handle by 2 pixels and Shift increases the step to 20 pixels. Press Escape to cancel a drag. **Done** hides the handles. The editor saves one position for the whole clip.

Quick Share starts from your saved edit. Camera changes in the popup apply only to that copy. The Discord shortcut on the save notification shares gameplay without facecam. When you include facecam with an HDR recording, the export converts gameplay to SDR before adding the camera. Hide the camera to export full-quality HDR with conversion off.

The silent 640 × 360, 30 fps camera file lives in `.truongclips-facecam` beside the gameplay file. Keep the folder with your clips when moving them to another drive. Hiding a camera in an edit keeps that file. Deleting both files from disk through Recently Deleted removes it. Trims and cuts apply to both tracks in an export. **Trim File** is unavailable for paired clips. Turning the camera off or changing devices during a recording ends that camera track and keeps earlier footage. Start a new recording to use the camera again.

**Settings → Commands** lets you add phrases, aliases and shortcuts. The existing phrase, post-roll and shortcuts carry over on upgrade. Add only the commands you want, then save the settings. You can test a typed phrase first. For a microphone test, turn on voice activation, wait for **Test active** and speak. Voice actions are suspended during the 12-second test.

| Optional example | What happens |
|---|---|
| Save the clutch | Saves 45 seconds before the command and 5 seconds of reactions. You can mark the replay as a favorite or file it in a collection. |
| Clip last 30 seconds | With the “Last duration” template, saves the 30 seconds ending at the command. |
| Clip 30 seconds ago | With the “Earlier moment” template, saves from 45 seconds ago to 15 seconds ago. If the moment is outside the buffer, the app tells you. |
| Scratch that | With Undo enabled, cancels the latest eligible voice replay or moves it to Recently Deleted. The default window is 15 seconds. |

Other actions include bookmarks, separate start and stop commands and muting the microphone. Voice needs an active microphone feed. Use the app or a hotkey to unmute. Voice undo cannot delete a standalone recording, a manual save or a replay you have already opened for editing or sharing.

**Clips** shows each save as it progresses. A countdown means the recorder is still capturing reactions. If the file is on disk but waiting for the library, use **Show file** to find it. Indexing retries automatically. You can cancel a replay independently while other saves finish.

Click the **Quick Share** icon beside the pencil under a clip. Choose the full clip or a custom range. The last 15 and 30 seconds are available on longer clips. The range follows the saved trim and cuts. Select the tracks to include and choose 10, 25 or 50 MB. A combined track cannot isolate voices. Muting audio leaves captions visible. Choose **Copy for Discord** to prepare an MP4 for pasting, or **Save a copy** to pick a destination. Discord copies convert HDR to SDR and leave the original and your saved edit unchanged. If you copy something else during export, use **Copy again** when you're ready. To reopen a minimized export, click the same share icon.

## Capture and editing

- Hardware encoding with NVIDIA NVENC, AMD AMF, Intel QSV and Apple VideoToolbox, plus a CPU fallback.
- Replay buffering up to an hour with a disk space safeguard. Saving reuses the captured streams.
- Separate game, voice chat, system and mic audio with per-track levels, mute, sync adjustment, ducking and loudness normalization.
- Clip search, collections, tags, drive matching and Recently Deleted.
- Trim, middle cuts, crop presets and custom framing, lossless Smart Cut, offline captions and montage stitching.

On Windows x64, **Convert HDR to SDR** can run directly on an NVIDIA GPU for unscaled H.264 monitor capture up to 2560×1440 and 120 FPS. TruongClips checks the display and color conversion at startup. If the native capture path is unavailable, TruongClips tries FFmpeg with the same color conversion. If conversion is unavailable on a detected HDR display, the recorder retries and shows the problem. Your game’s FPS limit and recording settings stay unchanged.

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
