#!/usr/bin/env node
// scripts/fetch-sidecars.mjs
// Downloads and verifies FFmpeg & FFprobe binaries into src-tauri/resources/bin/
// so TruongClips works with zero Homebrew/Winget setup on Windows x64 and macOS Apple Silicon.

import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  chmodSync,
  copyFileSync,
  createReadStream,
  createWriteStream,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  rmSync,
  statSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { pipeline } from 'node:stream/promises';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const targetDir = join(root, 'src-tauri', 'resources', 'bin');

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

const cacheDir = mkdtempSync(join(tmpdir(), 'truongclips-sidecars-'));

async function sha256File(filePath) {
  const hash = createHash('sha256');
  await pipeline(createReadStream(filePath), hash);
  return hash.digest('hex');
}

async function downloadFile(url, destPath, expectedSha256) {
  console.log(`[sidecars] Downloading ${url} ...`);
  const res = await fetch(url, {
    redirect: 'follow',
    signal: AbortSignal.timeout(120_000),
    headers: { 'User-Agent': 'TruongClips-SidecarFetcher/1.0' },
  });
  if (!res.ok || !res.body) {
    throw new Error(`HTTP ${res.status} downloading ${url}`);
  }
  await pipeline(res.body, createWriteStream(destPath));
  const sizeMb = (statSync(destPath).size / (1024 * 1024)).toFixed(1);
  const digest = await sha256File(destPath);
  console.log(`[sidecars] Downloaded ${destPath} (${sizeMb} MB, sha256=${digest})`);
  if (expectedSha256 && digest.toLowerCase() !== expectedSha256.trim().toLowerCase()) {
    throw new Error(
      `SHA-256 mismatch for ${url}: expected ${expectedSha256.trim()}, got ${digest}`,
    );
  }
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
  // BtbN GPL builds include NVENC, AMF, QSV, ddagrab, libx264, and libsvtav1.
  // Prefer the current stable release branch and fall back to master-latest if BtbN rotates tags.
  const urls = process.env.TRUONGCLIPS_FFMPEG_WIN_URL
    ? [process.env.TRUONGCLIPS_FFMPEG_WIN_URL]
    : [
        'https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-n8.1-latest-win64-gpl-8.1.zip',
        'https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip',
      ];
  const expectedSha = process.env.TRUONGCLIPS_FFMPEG_WIN_SHA256 || '';
  const zipPath = join(cacheDir, 'ffmpeg-win64.zip');
  const extractDir = join(cacheDir, 'win-extract');

  let lastErr;
  for (const url of urls) {
    try {
      await downloadFile(url, zipPath, expectedSha);
      lastErr = null;
      break;
    } catch (err) {
      lastErr = err;
      console.warn(`[sidecars] Failed to fetch ${url}: ${err.message}`);
    }
  }
  if (lastErr) throw lastErr;
  mkdirSync(extractDir, { recursive: true });

  console.log('[sidecars] Extracting Windows FFmpeg archive...');
  execFileSync(
    'powershell',
    [
      '-NoProfile',
      '-Command',
      `Expand-Archive -LiteralPath '${zipPath.replace(/'/g, "''")}' -DestinationPath '${extractDir.replace(/'/g, "''")}' -Force`,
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
  const customFfmpeg = process.env.TRUONGCLIPS_FFMPEG_MAC_URL;
  const customFfprobe = process.env.TRUONGCLIPS_FFPROBE_MAC_URL;
  if (process.arch !== 'arm64' && !(customFfmpeg && customFfprobe)) {
    throw new Error(
      `Unsupported macOS architecture '${process.arch}'. Provide both TRUONGCLIPS_FFMPEG_MAC_URL and TRUONGCLIPS_FFPROBE_MAC_URL or build on Apple Silicon (arm64).`,
    );
  }
  // Static Apple Silicon (arm64) FFmpeg & FFprobe with VideoToolbox, AVFoundation, libx264, SVT-AV1.
  const ffmpegUrl =
    customFfmpeg || 'https://ffmpeg.martin-riedl.de/redirect/latest/macos/arm64/release/ffmpeg.zip';
  const ffprobeUrl =
    customFfprobe ||
    'https://ffmpeg.martin-riedl.de/redirect/latest/macos/arm64/release/ffprobe.zip';

  const ffZip = join(cacheDir, 'ffmpeg-mac.zip');
  const fpZip = join(cacheDir, 'ffprobe-mac.zip');
  const extractDir = join(cacheDir, 'mac-extract');

  await Promise.all([
    downloadFile(ffmpegUrl, ffZip, process.env.TRUONGCLIPS_FFMPEG_MAC_SHA256 || ''),
    downloadFile(ffprobeUrl, fpZip, process.env.TRUONGCLIPS_FFPROBE_MAC_SHA256 || ''),
  ]);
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
  } catch (err) {
    console.warn(`[sidecars] Warning: xattr -cr skipped: ${err.message}`);
  }
  // Ad-hoc signing is mandatory on Apple Silicon; fail loudly if codesign errors.
  execFileSync('codesign', ['--force', '--sign', '-', ffmpegDest], { stdio: 'inherit' });
  execFileSync('codesign', ['--force', '--sign', '-', ffprobeDest], { stdio: 'inherit' });
  console.log(`[sidecars] Staged & ad-hoc signed macOS arm64 binaries into ${targetDir}`);
}

try {
  if (isWin) {
    await stageWindows();
  } else if (isMac) {
    await stageMacOs();
  } else {
    console.log(
      `[sidecars] Skipping automatic download on unsupported platform: ${process.platform}`,
    );
    process.exit(0);
  }
  const ffVer = execFileSync(ffmpegDest, ['-version'], { encoding: 'utf8' }).split('\n')[0];
  const fpVer = execFileSync(ffprobeDest, ['-version'], { encoding: 'utf8' }).split('\n')[0];
  console.log(`[sidecars] Verified: ${ffVer}`);
  console.log(`[sidecars] Verified: ${fpVer}`);
} finally {
  if (existsSync(cacheDir)) {
    rmSync(cacheDir, { recursive: true, force: true });
  }
}
