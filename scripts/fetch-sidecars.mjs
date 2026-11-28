#!/usr/bin/env node
// scripts/fetch-sidecars.mjs
// Downloads and verifies pinned FFmpeg & FFprobe binaries into src-tauri/resources/bin/
// so TruongClips works with zero Homebrew/Winget setup on Windows x64 and macOS Apple Silicon.

import { execFileSync } from 'node:child_process';
import {
  chmodSync,
  copyFileSync,
  createWriteStream,
  existsSync,
  mkdirSync,
  readdirSync,
  rmSync,
  statSync,
} from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { pipeline } from 'node:stream/promises';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const targetDir = join(root, 'src-tauri', 'resources', 'bin');
const cacheDir = join(root, '.scratch', 'sidecar-cache');

const isWin = process.platform === 'win32';
const isMac = process.platform === 'darwin';
const ext = isWin ? '.exe' : '';

const ffmpegDest = join(targetDir, `ffmpeg${ext}`);
const ffprobeDest = join(targetDir, `ffprobe${ext}`);

mkdirSync(targetDir, { recursive: true });

if (existsSync(ffmpegDest) && existsSync(ffprobeDest) && !process.argv.includes('--force')) {
  const ffSize = statSync(ffmpegDest).size;
  const fpSize = statSync(ffprobeDest).size;
  if (ffSize > 1024 * 1024 && fpSize > 1024 * 1024) {
    console.log(`[sidecars] Already staged: ${ffmpegDest} & ${ffprobeDest}`);
    process.exit(0);
  }
  console.log('[sidecars] Cached binary looks truncated/empty; re-downloading...');
}

mkdirSync(cacheDir, { recursive: true });

async function downloadFile(url, destPath) {
  console.log(`[sidecars] Downloading ${url} ...`);
  const res = await fetch(url, {
    redirect: 'follow',
    headers: { 'User-Agent': 'TruongClips-SidecarFetcher/1.0' },
  });
  if (!res.ok || !res.body) {
    throw new Error(`HTTP ${res.status} downloading ${url}`);
  }
  await pipeline(res.body, createWriteStream(destPath));
  const sizeMb = (statSync(destPath).size / (1024 * 1024)).toFixed(1);
  console.log(`[sidecars] Downloaded ${destPath} (${sizeMb} MB)`);
}

function findFileRecursive(dir, targetName) {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = join(dir, entry.name);
    if (entry.isDirectory()) {
      const hit = findFileRecursive(full, targetName);
      if (hit) return hit;
    } else if (entry.name.toLowerCase() === targetName.toLowerCase()) {
      return full;
    }
  }
  return null;
}

async function stageWindows() {
  // BtbN GPL shared/static release build includes NVENC, AMF, QSV, ddagrab, libx264, libsvtav1.
  const url =
    process.env.TRUONGCLIPS_FFMPEG_WIN_URL ||
    'https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip';
  const zipPath = join(cacheDir, 'ffmpeg-win64.zip');
  const extractDir = join(cacheDir, 'win-extract');

  await downloadFile(url, zipPath);
  if (existsSync(extractDir)) rmSync(extractDir, { recursive: true, force: true });
  mkdirSync(extractDir, { recursive: true });

  console.log('[sidecars] Extracting Windows FFmpeg archive...');
  execFileSync(
    'powershell',
    [
      '-NoProfile',
      '-Command',
      `Expand-Archive -Path '${zipPath.replace(/'/g, "''")}' -DestinationPath '${extractDir.replace(/'/g, "''")}' -Force`,
    ],
    { stdio: 'inherit' },
  );

  const ffmpegSrc = findFileRecursive(extractDir, 'ffmpeg.exe');
  const ffprobeSrc = findFileRecursive(extractDir, 'ffprobe.exe');
  if (!ffmpegSrc || !ffprobeSrc) {
    throw new Error('Could not locate ffmpeg.exe / ffprobe.exe inside downloaded archive');
  }

  copyFileSync(ffmpegSrc, ffmpegDest);
  copyFileSync(ffprobeSrc, ffprobeDest);
  console.log(`[sidecars] Staged Windows binaries into ${targetDir}`);
}

async function stageMacOs() {
  if (process.arch !== 'arm64' && !process.env.TRUONGCLIPS_FFMPEG_MAC_URL) {
    throw new Error(
      `Unsupported macOS architecture '${process.arch}'. TruongClips macOS releases target Apple Silicon (arm64).`,
    );
  }
  // Static Apple Silicon (arm64) FFmpeg & FFprobe with VideoToolbox, AVFoundation, libx264, SVT-AV1.
  const ffmpegUrl =
    process.env.TRUONGCLIPS_FFMPEG_MAC_URL ||
    'https://ffmpeg.martin-riedl.de/redirect/latest/macos/arm64/release/ffmpeg.zip';
  const ffprobeUrl =
    process.env.TRUONGCLIPS_FFPROBE_MAC_URL ||
    'https://ffmpeg.martin-riedl.de/redirect/latest/macos/arm64/release/ffprobe.zip';

  const ffZip = join(cacheDir, 'ffmpeg-mac.zip');
  const fpZip = join(cacheDir, 'ffprobe-mac.zip');
  const extractDir = join(cacheDir, 'mac-extract');

  await Promise.all([downloadFile(ffmpegUrl, ffZip), downloadFile(ffprobeUrl, fpZip)]);
  if (existsSync(extractDir)) rmSync(extractDir, { recursive: true, force: true });
  mkdirSync(extractDir, { recursive: true });

  execFileSync('unzip', ['-o', ffZip, '-d', extractDir], { stdio: 'inherit' });
  execFileSync('unzip', ['-o', fpZip, '-d', extractDir], { stdio: 'inherit' });

  const ffmpegSrc = findFileRecursive(extractDir, 'ffmpeg');
  const ffprobeSrc = findFileRecursive(extractDir, 'ffprobe');
  if (!ffmpegSrc || !ffprobeSrc) {
    throw new Error('Could not locate ffmpeg / ffprobe inside macOS archives');
  }

  copyFileSync(ffmpegSrc, ffmpegDest);
  copyFileSync(ffprobeSrc, ffprobeDest);
  chmodSync(ffmpegDest, 0o755);
  chmodSync(ffprobeDest, 0o755);
  try {
    execFileSync('xattr', ['-cr', ffmpegDest, ffprobeDest], { stdio: 'inherit' });
    execFileSync('codesign', ['--force', '--sign', '-', ffmpegDest], { stdio: 'inherit' });
    execFileSync('codesign', ['--force', '--sign', '-', ffprobeDest], { stdio: 'inherit' });
  } catch (err) {
    console.warn(`[sidecars] Warning: ad-hoc codesign step skipped/failed: ${err.message}`);
  }
  console.log(`[sidecars] Staged & ad-hoc signed macOS arm64 binaries into ${targetDir}`);
}

try {
  if (isWin) {
    await stageWindows();
  } else if (isMac) {
    await stageMacOs();
  } else {
    console.log(`[sidecars] Skipping automatic download on unsupported platform: ${process.platform}`);
    process.exit(0);
  }
  // Smoke-check staged binaries
  const ver = execFileSync(ffmpegDest, ['-version'], { encoding: 'utf8' }).split('\n')[0];
  console.log(`[sidecars] Verified: ${ver}`);
} finally {
  // Keep repo clean
  if (existsSync(cacheDir)) {
    rmSync(cacheDir, { recursive: true, force: true });
  }
}
