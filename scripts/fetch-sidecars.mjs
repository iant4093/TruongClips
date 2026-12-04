#!/usr/bin/env node
// scripts/fetch-sidecars.mjs
// Downloads, cryptographically verifies (SHA-256), and stages FFmpeg & FFprobe binaries
// into src-tauri/resources/bin/ so TruongClips works with zero Homebrew/Winget setup
// on Windows x64 and macOS Apple Silicon.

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
  realpathSync,
  renameSync,
  rmSync,
  statSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve, sep } from 'node:path';
import { pipeline } from 'node:stream/promises';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const targetDir = join(root, 'src-tauri', 'resources', 'bin');

const isWin = process.platform === 'win32';
const isMac = process.platform === 'darwin';
const ext = isWin ? '.exe' : '';
const allowUnverified = process.argv.includes('--allow-unverified');

const ffmpegDest = join(targetDir, `ffmpeg${ext}`);
const ffprobeDest = join(targetDir, `ffprobe${ext}`);

mkdirSync(targetDir, { recursive: true });

if (existsSync(ffmpegDest) && existsSync(ffprobeDest) && !process.argv.includes('--force')) {
  const ffSize = statSync(ffmpegDest).size;
  const fpSize = statSync(ffprobeDest).size;
  if (ffSize > 1024 * 1024 && fpSize > 1024 * 1024) {
    try {
      execFileSync(ffmpegDest, ['-version'], { stdio: 'ignore' });
      execFileSync(ffprobeDest, ['-version'], { stdio: 'ignore' });
      console.log(`[sidecars] Already staged & verified: ${ffmpegDest} & ${ffprobeDest}`);
      process.exit(0);
    } catch {
      console.log('[sidecars] Cached binary failed health check; re-downloading...');
    }
  } else {
    console.log('[sidecars] Cached binary looks truncated/empty; re-downloading...');
  }
}

const cacheDir = mkdtempSync(join(tmpdir(), 'truongclips-sidecars-'));

async function sha256File(filePath) {
  const hash = createHash('sha256');
  await pipeline(createReadStream(filePath), hash);
  return hash.digest('hex');
}

async function fetchHttps(url, { timeoutMs, maxRedirects = 10 }) {
  let current = url;
  const deadline = Date.now() + timeoutMs;
  for (let hop = 0; hop <= maxRedirects; hop += 1) {
    let parsed;
    try {
      parsed = new URL(current);
    } catch {
      throw new Error(`Invalid URL: ${current}`);
    }
    if (parsed.protocol !== 'https:') {
      throw new Error(`Refusing non-HTTPS URL: ${current}`);
    }
    const remaining = Math.max(1000, deadline - Date.now());
    const res = await fetch(current, {
      redirect: 'manual',
      signal: AbortSignal.timeout(remaining),
      headers: { 'User-Agent': 'TruongClips-SidecarFetcher/1.0' },
    });
    if (res.status >= 300 && res.status < 400) {
      const loc = res.headers.get('location');
      if (!loc) {
        throw new Error(`HTTP ${res.status} redirect without Location header for ${current}`);
      }
      // Drain/cancel redirect body before following.
      await res.body?.cancel().catch(() => {});
      current = new URL(loc, parsed).toString();
      continue;
    }
    return res;
  }
  throw new Error(`Too many redirects (>${maxRedirects}) fetching ${url}`);
}

async function downloadFile(url, destPath, expectedSha256) {
  if (!expectedSha256 && !allowUnverified) {
    throw new Error(
      `Refusing unverified download of ${url}: expected SHA-256 digest is required (pass --allow-unverified for local dev override).`,
    );
  }
  console.log(`[sidecars] Downloading ${url} ...`);
  const res = await fetchHttps(url, { timeoutMs: 120_000 });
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

function findSafeRegularFile(rootDir, targetName) {
  const canonicalRoot = realpathSync(rootDir);
  const rootPrefix = canonicalRoot.endsWith(sep) ? canonicalRoot : `${canonicalRoot}${sep}`;

  function walk(dir) {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      if (entry.isSymbolicLink()) continue;
      const full = join(dir, entry.name);
      if (entry.isDirectory()) {
        const hit = walk(full);
        if (hit) return hit;
      } else if (entry.isFile() && entry.name.toLowerCase() === targetName.toLowerCase()) {
        const canonical = realpathSync(full);
        if (!canonical.startsWith(rootPrefix)) {
          throw new Error(`Blocked symlink/path escape outside extraction dir: ${canonical}`);
        }
        return canonical;
      }
    }
    return null;
  }

  return walk(rootDir);
}

function commitVerifiedBinary(stagedSrc, destPath) {
  const tmpDest = `${destPath}.${process.pid}.tmp`;
  copyFileSync(stagedSrc, tmpDest);
  try {
    if (!isWin) chmodSync(tmpDest, 0o755);
    renameSync(tmpDest, destPath);
  } catch (err) {
    rmSync(tmpDest, { force: true });
    throw err;
  }
}

async function stageWindows() {
  const customUrl = process.env.TRUONGCLIPS_FFMPEG_WIN_URL;
  const customSha = (process.env.TRUONGCLIPS_FFMPEG_WIN_SHA256 || '').trim();
  if (process.arch !== 'x64' && !customUrl) {
    throw new Error(
      `Unsupported Windows architecture '${process.arch}'. Provide TRUONGCLIPS_FFMPEG_WIN_URL and TRUONGCLIPS_FFMPEG_WIN_SHA256 or build on Windows x64.`,
    );
  }
  // Pinned immutable permanent monthly BtbN GPL build (NVENC, AMF, QSV, ddagrab, libx264, libsvtav1).
  const PINNED_WIN_URL =
    'https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/autobuild-2026-11-30-12-45/ffmpeg-n8.1.3-1018-g945159fc5b-win64-gpl-8.1.zip';
  const PINNED_WIN_SHA = '69f58130894c67902d03a475cc3faec8ed621118f803b32a954d430035762264';

  const url = customUrl || PINNED_WIN_URL;
  const expectedSha = customUrl ? customSha : customSha || PINNED_WIN_SHA;

  const zipPath = join(cacheDir, 'ffmpeg-win64.zip');
  const stageDir = join(cacheDir, 'win-stage');
  mkdirSync(stageDir, { recursive: true });

  await downloadFile(url, zipPath, expectedSha);

  // Extract ONLY regular ffmpeg.exe and ffprobe.exe entries via .NET ZipFile (prevents Zip-Slip).
  console.log('[sidecars] Extracting Windows FFmpeg binaries safely...');
  const psScript = [
    'Add-Type -AssemblyName System.IO.Compression.FileSystem',
    `$zip = [System.IO.Compression.ZipFile]::OpenRead('${zipPath.replace(/'/g, "''")}')`,
    'try {',
    '  foreach ($e in $zip.Entries) {',
    "    $norm = $e.FullName -replace '\\\\', '/'",
    "    if ($norm.StartsWith('/') -or $norm.Contains('..')) { throw \"Unsafe ZIP entry: $norm\" }",
    "    $leaf = [System.IO.Path]::GetFileName($norm).ToLowerInvariant()",
    "    if ($leaf -eq 'ffmpeg.exe' -or $leaf -eq 'ffprobe.exe') {",
    `      $dst = Join-Path '${stageDir.replace(/'/g, "''")}' $leaf`,
    '      [System.IO.Compression.ZipFileExtensions]::ExtractToFile($e, $dst, $true)',
    '    }',
    '  }',
    '} finally { $zip.Dispose() }',
  ].join('; ');
  execFileSync('powershell', ['-NoProfile', '-Command', psScript], { stdio: 'inherit' });

  const ffmpegStaged = findSafeRegularFile(stageDir, 'ffmpeg.exe');
  const ffprobeStaged = findSafeRegularFile(stageDir, 'ffprobe.exe');
  if (!ffmpegStaged || !ffprobeStaged) {
    throw new Error('Could not locate ffmpeg.exe / ffprobe.exe inside downloaded archive');
  }

  // Verify executables inside temporary stageDir BEFORE touching src-tauri/resources/bin/
  const ffVer = execFileSync(ffmpegStaged, ['-version'], { encoding: 'utf8' }).split('\n')[0];
  const fpVer = execFileSync(ffprobeStaged, ['-version'], { encoding: 'utf8' }).split('\n')[0];

  commitVerifiedBinary(ffmpegStaged, ffmpegDest);
  commitVerifiedBinary(ffprobeStaged, ffprobeDest);
  console.log(`[sidecars] Staged & verified Windows binaries into ${targetDir}`);
  console.log(`[sidecars] Verified: ${ffVer}`);
  console.log(`[sidecars] Verified: ${fpVer}`);
}

function extractSafeMacBinary(zipPath, targetName, outPath) {
  // Inspect entry modes via `unzip -Z -s` to reject any symlink (`l`) or path traversal entry,
  // then stream ONLY the matched regular binary via `unzip -p` (zero directory/symlink creation).
  const listing = execFileSync('unzip', ['-Z', '-s', zipPath], { encoding: 'utf8' })
    .split(/\r?\n/)
    .filter((line) => line.length > 0 && !line.startsWith('Archive:') && !line.startsWith('Zip file size:') && !/^\d+\s+files?,/.test(line));
  let matchedEntry = null;
  for (const line of listing) {
    // Format: `<mode> <ver> <os> <size> <attr> <method> <date> <time> <name>`
    const m = line.match(/^([^\s]+)\s+\S+\s+\S+\s+\S+\s+\S+\s+\S+\s+\S+\s+\S+\s+(.+)$/);
    if (!m) continue;
    const mode = m[1];
    const name = m[2];
    if (name.startsWith('/') || name.includes('\\') || name.split('/').includes('..')) {
      throw new Error(`Unsafe ZIP entry path in ${zipPath}: ${name}`);
    }
    if (mode.startsWith('l')) {
      throw new Error(`Refusing symlink entry in macOS ZIP ${zipPath}: ${name}`);
    }
    if (!mode.startsWith('-') && !mode.startsWith('d')) {
      throw new Error(`Refusing non-regular ZIP entry (${mode}) in ${zipPath}: ${name}`);
    }
    const leaf = name.split('/').pop()?.toLowerCase() ?? '';
    if (mode.startsWith('-') && leaf === targetName.toLowerCase()) {
      if (matchedEntry !== null) {
        throw new Error(`Ambiguous multiple '${targetName}' entries in ${zipPath}`);
      }
      matchedEntry = name;
    }
  }
  if (!matchedEntry) {
    throw new Error(`Could not locate regular '${targetName}' entry inside ${zipPath}`);
  }
  const binary = execFileSync('unzip', ['-p', zipPath, matchedEntry], {
    maxBuffer: 256 * 1024 * 1024,
  });
  if (!binary || binary.length < 1024 * 1024) {
    throw new Error(`Extracted '${targetName}' from ${zipPath} looks truncated (${binary?.length ?? 0} bytes)`);
  }
  const ws = createWriteStream(outPath, { flags: 'wx', mode: 0o755 });
  return new Promise((resolvePromise, rejectPromise) => {
    ws.on('error', rejectPromise);
    ws.on('finish', () => resolvePromise(outPath));
    ws.end(binary);
  });
}

async function stageMacOs() {
  const customFfmpeg = process.env.TRUONGCLIPS_FFMPEG_MAC_URL;
  const customFfprobe = process.env.TRUONGCLIPS_FFPROBE_MAC_URL;
  if (process.arch !== 'arm64' && !(customFfmpeg && customFfprobe)) {
    throw new Error(
      `Unsupported macOS architecture '${process.arch}'. Provide both TRUONGCLIPS_FFMPEG_MAC_URL and TRUONGCLIPS_FFPROBE_MAC_URL or build on Apple Silicon (arm64).`,
    );
  }
  // Pinned immutable Apple Silicon (arm64) FFmpeg 9.1 & FFprobe with VideoToolbox, AVFoundation, libx264, SVT-AV1.
  const PINNED_FFMPEG_URL =
    'https://ffmpeg.martin-riedl.de/download/macos/arm64/1795207104_9.1/ffmpeg.zip';
  const PINNED_FFMPEG_SHA =
    '1f66e9a690a7f1c9e60b012379f8869c11818d1797f45b21dbb2f2564ba61ae1';
  const PINNED_FFPROBE_URL =
    'https://ffmpeg.martin-riedl.de/download/macos/arm64/1795207104_9.1/ffprobe.zip';
  const PINNED_FFPROBE_SHA =
    '6ef2df5f575042923a28537ab37adf936f28bf3e7b85de23a1447ed447ec1dbd';

  const ffmpegUrl = customFfmpeg || PINNED_FFMPEG_URL;
  const ffprobeUrl = customFfprobe || PINNED_FFPROBE_URL;
  const ffmpegSha = customFfmpeg
    ? (process.env.TRUONGCLIPS_FFMPEG_MAC_SHA256 || '').trim()
    : (process.env.TRUONGCLIPS_FFMPEG_MAC_SHA256 || PINNED_FFMPEG_SHA).trim();
  const ffprobeSha = customFfprobe
    ? (process.env.TRUONGCLIPS_FFPROBE_MAC_SHA256 || '').trim()
    : (process.env.TRUONGCLIPS_FFPROBE_MAC_SHA256 || PINNED_FFPROBE_SHA).trim();

  const ffZip = join(cacheDir, 'ffmpeg-mac.zip');
  const fpZip = join(cacheDir, 'ffprobe-mac.zip');
  const extractDir = join(cacheDir, 'mac-extract');

  await Promise.all([
    downloadFile(ffmpegUrl, ffZip, ffmpegSha),
    downloadFile(ffprobeUrl, fpZip, ffprobeSha),
  ]);
  mkdirSync(extractDir, { recursive: true });

  const ffmpegStaged = await extractSafeMacBinary(ffZip, 'ffmpeg', join(extractDir, 'ffmpeg'));
  const ffprobeStaged = await extractSafeMacBinary(fpZip, 'ffprobe', join(extractDir, 'ffprobe'));

  // Prepare, sign, and execute-verify inside temporary extractDir BEFORE committing to targetDir.
  chmodSync(ffmpegStaged, 0o755);
  chmodSync(ffprobeStaged, 0o755);
  try {
    execFileSync('xattr', ['-cr', ffmpegStaged, ffprobeStaged], { stdio: 'inherit' });
  } catch (err) {
    console.warn(`[sidecars] Warning: xattr -cr skipped: ${err.message}`);
  }
  execFileSync('codesign', ['--force', '--sign', '-', ffmpegStaged], { stdio: 'inherit' });
  execFileSync('codesign', ['--force', '--sign', '-', ffprobeStaged], { stdio: 'inherit' });

  const ffVer = execFileSync(ffmpegStaged, ['-version'], { encoding: 'utf8' }).split('\n')[0];
  const fpVer = execFileSync(ffprobeStaged, ['-version'], { encoding: 'utf8' }).split('\n')[0];

  commitVerifiedBinary(ffmpegStaged, ffmpegDest);
  commitVerifiedBinary(ffprobeStaged, ffprobeDest);
  console.log(`[sidecars] Staged & ad-hoc signed macOS arm64 binaries into ${targetDir}`);
  console.log(`[sidecars] Verified: ${ffVer}`);
  console.log(`[sidecars] Verified: ${fpVer}`);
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
} finally {
  if (existsSync(cacheDir)) {
    rmSync(cacheDir, { recursive: true, force: true });
  }
}
