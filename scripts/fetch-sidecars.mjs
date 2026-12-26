#!/usr/bin/env node
// scripts/fetch-sidecars.mjs
// Downloads, cryptographically verifies (SHA-256), and stages FFmpeg, FFprobe, and
// sherpa-onnx-offline (NVIDIA Parakeet ONNX runtime) binaries into src-tauri/resources/bin/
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
const sherpaDest = join(targetDir, `sherpa-onnx-offline${ext}`);
const sherpaLibs = isMac ? ['libonnxruntime.dylib'] : [];

mkdirSync(targetDir, { recursive: true });

function ffmpegAlreadyStaged() {
  if (process.argv.includes('--force')) return false;
  if (!existsSync(ffmpegDest) || !existsSync(ffprobeDest)) return false;
  if (statSync(ffmpegDest).size <= 1024 * 1024 || statSync(ffprobeDest).size <= 1024 * 1024) {
    return false;
  }
  try {
    execFileSync(ffmpegDest, ['-version'], { stdio: 'ignore' });
    execFileSync(ffprobeDest, ['-version'], { stdio: 'ignore' });
    // A cached pre-facecam helper needs to be restaged with camera access.
    if (isMac) {
      const entitlements = execFileSync('codesign', ['-d', '--entitlements', '-', ffmpegDest], {
        encoding: 'utf8',
        stdio: ['ignore', 'pipe', 'ignore'],
      });
      if (!entitlements.includes('com.apple.security.device.camera')) return false;
    }
    return true;
  } catch {
    return false;
  }
}

function sherpaAlreadyStaged() {
  if (process.argv.includes('--force')) return false;
  // On Windows, require the self-contained static executable (>= 10 MB) so Windows' inbox
  // System32\onnxruntime.dll (1.17.1) can never hijack the ONNX Runtime API version.
  const minBinBytes = isWin ? 10 * 1024 * 1024 : 512 * 1024;
  if (!existsSync(sherpaDest) || statSync(sherpaDest).size < minBinBytes) return false;
  for (const lib of sherpaLibs) {
    const p = join(targetDir, lib);
    if (!existsSync(p) || statSync(p).size <= 16 * 1024) return false;
  }
  try {
    execFileSync(sherpaDest, ['--help'], { stdio: 'ignore' });
    return true;
  } catch {
    return false;
  }
}

const needFfmpeg = !ffmpegAlreadyStaged();
const needSherpa = !sherpaAlreadyStaged();

if (!needFfmpeg && !needSherpa) {
  console.log(
    `[sidecars] Already staged & verified: ${ffmpegDest}, ${ffprobeDest} & ${sherpaDest}`,
  );
  process.exit(0);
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
    '    $leaf = [System.IO.Path]::GetFileName($norm).ToLowerInvariant()',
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
    .filter(
      (line) =>
        line.length > 0 &&
        !line.startsWith('Archive:') &&
        !line.startsWith('Zip file size:') &&
        !/^\d+\s+files?,/.test(line),
    );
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
    throw new Error(
      `Extracted '${targetName}' from ${zipPath} looks truncated (${binary?.length ?? 0} bytes)`,
    );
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
  const PINNED_FFMPEG_SHA = '1f66e9a690a7f1c9e60b012379f8869c11818d1797f45b21dbb2f2564ba61ae1';
  const PINNED_FFPROBE_URL =
    'https://ffmpeg.martin-riedl.de/download/macos/arm64/1795207104_9.1/ffprobe.zip';
  const PINNED_FFPROBE_SHA = '6ef2df5f575042923a28537ab37adf936f28bf3e7b85de23a1447ed447ec1dbd';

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
  // AVFoundation is opened by this helper. The GUI requests permission
  // first. Only the recorder and GUI need the audio-input entitlement.
  execFileSync(
    'codesign',
    [
      '--force',
      '--sign',
      '-',
      '--entitlements',
      join(root, 'src-tauri', 'CameraEntitlements.plist'),
      ffmpegStaged,
    ],
    { stdio: 'inherit' },
  );
  execFileSync('codesign', ['--force', '--sign', '-', ffprobeStaged], { stdio: 'inherit' });

  const ffVer = execFileSync(ffmpegStaged, ['-version'], { encoding: 'utf8' }).split('\n')[0];
  const fpVer = execFileSync(ffprobeStaged, ['-version'], { encoding: 'utf8' }).split('\n')[0];

  commitVerifiedBinary(ffmpegStaged, ffmpegDest);
  commitVerifiedBinary(ffprobeStaged, ffprobeDest);
  console.log(`[sidecars] Staged & ad-hoc signed macOS arm64 binaries into ${targetDir}`);
  console.log(`[sidecars] Verified: ${ffVer}`);
  console.log(`[sidecars] Verified: ${fpVer}`);
}

function resolveTarBinary() {
  if (isWin) {
    // Under Git Bash (`shell: bash`), MSYS GNU `tar` appears first on PATH and treats `C:\...`
    // as a remote host `C` ("Cannot connect to C: resolve failed"). Windows' built-in bsdtar
    // handles native drive paths cleanly.
    const systemRoot = process.env.SystemRoot || 'C:\\Windows';
    const winTar = join(systemRoot, 'System32', 'tar.exe');
    if (existsSync(winTar)) return winTar;
  }
  return 'tar';
}

function extractSafeTarBz2Members(archivePath, wantedMap, outDir) {
  const tarBin = resolveTarBinary();
  // Inspect archive listing first via `tar -tvjf` to reject symlinks, hardlinks, and path
  // traversal, then extract ONLY the exact matched regular entries via `tar -xjf` into outDir.
  const listing = execFileSync(tarBin, ['-tvjf', archivePath], {
    encoding: 'utf8',
    maxBuffer: 16 * 1024 * 1024,
  }).split(/\r?\n/);

  const matched = new Map();
  for (const line of listing) {
    const trimmed = line.trim();
    if (!trimmed) continue;
    const mode = trimmed[0];
    // Extract path token after the timestamp field (supports both GNU tar and BSD tar formats).
    const parts = trimmed.split(/\s+/);
    if (parts.length < 6) continue;
    // Entry name is everything after the 8th column in BSD/GNU verbose tar (`mode links owner group size mon day time name`),
    // or 6th column in ISO-date GNU tar (`mode owner/group size yyyy-mm-dd hh:mm name`).
    const isoIdx = parts.findIndex((p) => /^\d{4}-\d{2}-\d{2}$/.test(p));
    const nameStartCol = isoIdx >= 0 ? isoIdx + 2 : 8;
    if (parts.length <= nameStartCol) continue;
    const rawName = parts.slice(nameStartCol).join(' ');
    const cleanName = rawName.split(' -> ')[0].replace(/^\.\//, '');
    if (
      cleanName.startsWith('/') ||
      cleanName.includes('\\') ||
      cleanName.split('/').includes('..')
    ) {
      throw new Error(`Unsafe tar entry path in ${archivePath}: ${cleanName}`);
    }
    if (mode !== '-') continue;
    for (const [key, predicate] of Object.entries(wantedMap)) {
      if (predicate(cleanName)) {
        matched.set(key, cleanName);
      }
    }
  }

  for (const key of Object.keys(wantedMap)) {
    if (!matched.has(key)) {
      throw new Error(`Could not locate required entry '${key}' inside ${archivePath}`);
    }
  }

  const extractTmp = join(outDir, 'raw');
  mkdirSync(extractTmp, { recursive: true });
  execFileSync(tarBin, ['-xjf', archivePath, '-C', extractTmp, ...matched.values()], {
    stdio: 'inherit',
  });

  const outPaths = {};
  const canonRoot = realpathSync(extractTmp);
  const rootPrefix = canonRoot.endsWith(sep) ? canonRoot : `${canonRoot}${sep}`;
  for (const [key, entryName] of matched.entries()) {
    const full = join(extractTmp, ...entryName.split('/'));
    const canon = realpathSync(full);
    if (!canon.startsWith(rootPrefix) || !statSync(canon).isFile()) {
      throw new Error(`Blocked unsafe extracted file for '${key}': ${canon}`);
    }
    const flatDest = join(outDir, key);
    copyFileSync(canon, flatDest);
    outPaths[key] = flatDest;
  }
  return outPaths;
}

async function stageSherpaWindows() {
  if (process.arch !== 'x64') {
    throw new Error(`Unsupported Windows architecture '${process.arch}' for sherpa-onnx.`);
  }
  // Use the statically linked MT Release build so `sherpa-onnx-offline.exe` has zero dependency
  // on `onnxruntime.dll` and can never be hijacked by Windows 11's inbox System32\onnxruntime.dll (1.17.1).
  const PINNED_URL =
    'https://github.com/k2-fsa/sherpa-onnx/releases/download/v1.13.8/sherpa-onnx-v1.13.8-win-x64-static-MT-Release-no-tts.tar.bz2';
  const PINNED_SHA = 'd2ce464a9e28d9128ab1fd15720df6f0e5e19053f725035d630af20a09c17e36';

  const archivePath = join(cacheDir, 'sherpa-win64-static.tar.bz2');
  const stageDir = join(cacheDir, 'sherpa-win-stage');
  mkdirSync(stageDir, { recursive: true });

  await downloadFile(PINNED_URL, archivePath, PINNED_SHA);

  console.log(
    '[sidecars] Extracting Windows static sherpa-onnx-offline (NVIDIA Parakeet runtime)...',
  );
  const staged = extractSafeTarBz2Members(
    archivePath,
    {
      'sherpa-onnx-offline.exe': (p) => p.endsWith('/bin/sherpa-onnx-offline.exe'),
    },
    stageDir,
  );

  // Verify the self-contained static executable runs cleanly before committing.
  execFileSync(staged['sherpa-onnx-offline.exe'], ['--help'], { stdio: 'ignore' });

  // Remove any leftover shared ONNX Runtime DLLs from earlier builds so resources/bin stays clean.
  for (const staleDll of ['onnxruntime.dll', 'onnxruntime_providers_shared.dll']) {
    rmSync(join(targetDir, staleDll), { force: true });
  }
  commitVerifiedBinary(staged['sherpa-onnx-offline.exe'], sherpaDest);
  console.log(`[sidecars] Staged & verified Windows static sherpa-onnx-offline into ${targetDir}`);
}

async function stageSherpaMacOs() {
  if (process.arch !== 'arm64') {
    throw new Error(`Unsupported macOS architecture '${process.arch}' for sherpa-onnx.`);
  }
  const PINNED_URL =
    'https://github.com/k2-fsa/sherpa-onnx/releases/download/v1.13.8/sherpa-onnx-v1.13.8-osx-arm64-shared-no-tts.tar.bz2';
  const PINNED_SHA = '91b96512c4fa1960f8a9ed5360a6c8dda53a4b5015d0590244f14086a234557a';

  const archivePath = join(cacheDir, 'sherpa-mac-arm64.tar.bz2');
  const stageDir = join(cacheDir, 'sherpa-mac-stage');
  mkdirSync(stageDir, { recursive: true });

  await downloadFile(PINNED_URL, archivePath, PINNED_SHA);

  console.log('[sidecars] Extracting macOS arm64 sherpa-onnx-offline (NVIDIA Parakeet runtime)...');
  const staged = extractSafeTarBz2Members(
    archivePath,
    {
      'sherpa-onnx-offline': (p) => p.endsWith('/bin/sherpa-onnx-offline'),
      'libonnxruntime.dylib': (p) => p.endsWith('/lib/libonnxruntime.dylib'),
    },
    stageDir,
  );

  const binStaged = staged['sherpa-onnx-offline'];
  const dylibStaged = staged['libonnxruntime.dylib'];
  chmodSync(binStaged, 0o755);
  chmodSync(dylibStaged, 0o755);
  try {
    execFileSync('xattr', ['-cr', binStaged, dylibStaged], { stdio: 'inherit' });
  } catch (err) {
    console.warn(`[sidecars] Warning: xattr -cr skipped: ${err.message}`);
  }
  execFileSync('codesign', ['--force', '--sign', '-', dylibStaged], { stdio: 'inherit' });
  execFileSync('codesign', ['--force', '--sign', '-', binStaged], { stdio: 'inherit' });

  // Verify the signed binary loads adjacent libonnxruntime.dylib via @loader_path before committing.
  execFileSync(binStaged, ['--help'], { stdio: 'ignore' });

  commitVerifiedBinary(dylibStaged, join(targetDir, 'libonnxruntime.dylib'));
  commitVerifiedBinary(binStaged, sherpaDest);
  console.log(
    `[sidecars] Staged & ad-hoc signed macOS arm64 sherpa-onnx-offline into ${targetDir}`,
  );
}

try {
  if (isWin) {
    if (needFfmpeg) await stageWindows();
    if (needSherpa) await stageSherpaWindows();
  } else if (isMac) {
    if (needFfmpeg) await stageMacOs();
    if (needSherpa) await stageSherpaMacOs();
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
